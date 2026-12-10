use crate::input;
use crate::settings;
use crate::settings::OverlayPosition;
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize};

static LAST_EMIT_MICROS: AtomicU64 = AtomicU64::new(0);

/// Clip the native window as well as its web content: CSS pointer-events does
/// not let mouse input through to other Windows applications.
#[cfg(target_os = "windows")]
fn set_mouse_region(
    window: &tauri::WebviewWindow,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    unsafe {
        let region = CreateRoundRectRgn(
            (x * scale).floor() as i32,
            (y * scale).floor() as i32,
            ((x + width) * scale).ceil() as i32 + 1,
            ((y + height) * scale).ceil() as i32 + 1,
            (36.0 * scale).round() as i32,
            (36.0 * scale).round() as i32,
        );
        if region.0.is_null() {
            return Err("Failed to create overlay mouse region".into());
        }
        if SetWindowRgn(hwnd, Some(region), true) == 0 {
            // Windows takes ownership only after a successful SetWindowRgn.
            let _ = DeleteObject(region.into());
            return Err("Failed to set overlay mouse region".into());
        }
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn set_overlay_bounds(
    window: tauri::WebviewWindow,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    if window.label() != "recording_overlay" {
        return Err("Invalid overlay bounds".into());
    }
    #[cfg(target_os = "windows")]
    {
        if ![x, y, width, height].iter().all(|value| value.is_finite())
            || x < 0.0
            || y < 0.0
            || width <= 0.0
            || height <= 0.0
            || x + width > STREAMING_OVERLAY_ENVELOPE_WIDTH + 1.0
            || y + height > STREAMING_OVERLAY_ENVELOPE_HEIGHT + 1.0
        {
            return Err("Invalid overlay bounds".into());
        }
        set_mouse_region(&window, x, y, width, height)?;
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (x, y, width, height);
    Ok(())
}

#[cfg(not(target_os = "macos"))]
use log::debug;

#[cfg(not(target_os = "macos"))]
use tauri::WebviewWindowBuilder;

#[cfg(target_os = "macos")]
use tauri::WebviewUrl;

#[cfg(target_os = "macos")]
use tauri_nspanel::{tauri_panel, CollectionBehavior, PanelBuilder, PanelLevel};

#[cfg(target_os = "linux")]
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

#[cfg(target_os = "linux")]
use std::env;

#[cfg(target_os = "macos")]
tauri_panel! {
    panel!(RecordingOverlayPanel {
        config: {
            can_become_key_window: false,
            is_floating_panel: true
        }
    })
}

const OVERLAY_WIDTH: f64 = 172.0;
const OVERLAY_HEIGHT: f64 = 36.0;

#[cfg(target_os = "macos")]
const OVERLAY_TOP_OFFSET: f64 = 46.0;
#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_TOP_OFFSET: f64 = 4.0;

#[cfg(target_os = "macos")]
const OVERLAY_BOTTOM_OFFSET: f64 = 15.0;

#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_BOTTOM_OFFSET: f64 = 0.0;

#[cfg(target_os = "linux")]
fn update_gtk_layer_shell_anchors(overlay_window: &tauri::webview::WebviewWindow) {
    let window_clone = overlay_window.clone();
    let _ = overlay_window.run_on_main_thread(move || {
        // Try to get the GTK window from the Tauri webview
        if let Ok(gtk_window) = window_clone.gtk_window() {
            let settings = settings::get_settings(window_clone.app_handle());
            match settings.overlay_position {
                OverlayPosition::Top => {
                    gtk_window.set_anchor(Edge::Top, true);
                    gtk_window.set_anchor(Edge::Bottom, false);
                }
                OverlayPosition::Bottom | OverlayPosition::None => {
                    gtk_window.set_anchor(Edge::Bottom, true);
                    gtk_window.set_anchor(Edge::Top, false);
                }
            }
        }
    });
}

/// Returns true when the environment variable is set to a truthy value
/// (e.g. "1", "true", "yes", "on").
/// "0", "false", "no", "off" and empty string are treated as falsy (case-insensitive).
/// Returns false when the variable is not set.
#[cfg(target_os = "linux")]
fn env_flag_enabled(name: &str) -> bool {
    match env::var(name) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

/// Initializes GTK layer shell for Linux overlay window
/// Returns true if layer shell was successfully initialized, false otherwise
#[cfg(target_os = "linux")]
fn init_gtk_layer_shell(overlay_window: &tauri::webview::WebviewWindow) -> bool {
    if env_flag_enabled("HANDY_NO_GTK_LAYER_SHELL") {
        debug!("Skipping GTK layer shell init (HANDY_NO_GTK_LAYER_SHELL is enabled)");
        return false;
    }

    if !gtk_layer_shell::is_supported() {
        return false;
    }

    // Try to get the GTK window from the Tauri webview
    if let Ok(gtk_window) = overlay_window.gtk_window() {
        // Initialize layer shell
        gtk_window.init_layer_shell();
        gtk_window.set_layer(Layer::Overlay);
        gtk_window.set_keyboard_mode(KeyboardMode::None);
        gtk_window.set_exclusive_zone(0);

        update_gtk_layer_shell_anchors(overlay_window);

        return true;
    }
    false
}

/// Forces a window to be topmost using Win32 API (Windows only)
/// This is more reliable than Tauri's set_always_on_top which can be overridden
#[cfg(target_os = "windows")]
fn force_overlay_topmost(overlay_window: &tauri::webview::WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    };

    // Clone because run_on_main_thread takes 'static
    let overlay_clone = overlay_window.clone();

    // Make sure the Win32 call happens on the UI thread
    let _ = overlay_clone.clone().run_on_main_thread(move || {
        if let Ok(hwnd) = overlay_clone.hwnd() {
            unsafe {
                // Force Z-order: make this window topmost without changing size/pos or stealing focus
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    });
}

/// Returns the monitor under the foreground window. Falls back to cursor
/// monitor if the foreground window cannot be queried. Foreground-window-
/// based tracking is more accurate for "follow the user's input field"
/// than cursor-based, since the user's focus may move via Alt+Tab or click
/// without cursor crossing the monitor boundary.
fn get_monitor_with_foreground_window(app_handle: &AppHandle) -> Option<tauri::Monitor> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.0.is_null() {
                let target_hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                if !target_hmon.0.is_null() {
                    if let Ok(monitors) = app_handle.available_monitors() {
                        // Tauri doesn't expose HMONITOR directly; match by name +
                        // top-left corner via WIN32 GetMonitorInfo.
                        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
                        let mut info = MONITORINFO {
                            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        if GetMonitorInfoW(target_hmon, &mut info).as_bool() {
                            let target_x = info.rcMonitor.left;
                            let target_y = info.rcMonitor.top;
                            for m in monitors {
                                if m.position().x == target_x && m.position().y == target_y {
                                    return Some(m);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    get_monitor_with_cursor(app_handle)
}

fn get_monitor_with_cursor(app_handle: &AppHandle) -> Option<tauri::Monitor> {
    if let Some(mouse_location) = input::get_cursor_position(app_handle) {
        if let Ok(monitors) = app_handle.available_monitors() {
            for monitor in monitors {
                // Tauri's monitor position/size are physical pixels, but enigo
                // may return logical coordinates (confirmed on macOS via
                // NSEvent::mouseLocation; on Windows, GetCursorPos behavior
                // depends on the process DPI-awareness context). Dividing by
                // scale_factor normalizes to logical, which is safe regardless:
                // if enigo returns logical it matches directly, and if it returns
                // physical on a scale=1 monitor the division is a no-op.
                let scale = monitor.scale_factor();
                let pos = PhysicalPosition::new(
                    (monitor.position().x as f64 / scale) as i32,
                    (monitor.position().y as f64 / scale) as i32,
                );
                let size = PhysicalSize::new(
                    (monitor.size().width as f64 / scale) as u32,
                    (monitor.size().height as f64 / scale) as u32,
                );
                if is_mouse_within_monitor(mouse_location, &pos, &size) {
                    return Some(monitor);
                }
            }
        }
    }

    app_handle.primary_monitor().ok().flatten()
}

fn is_mouse_within_monitor(
    mouse_pos: (i32, i32),
    monitor_pos: &PhysicalPosition<i32>,
    monitor_size: &PhysicalSize<u32>,
) -> bool {
    let (mouse_x, mouse_y) = mouse_pos;
    let PhysicalPosition {
        x: monitor_x,
        y: monitor_y,
    } = *monitor_pos;
    let PhysicalSize {
        width: monitor_width,
        height: monitor_height,
    } = *monitor_size;

    mouse_x >= monitor_x
        && mouse_x < (monitor_x + monitor_width as i32)
        && mouse_y >= monitor_y
        && mouse_y < (monitor_y + monitor_height as i32)
}

/// Returns overlay position in logical coordinates (points on macOS).
///
/// Uses monitor position/size directly rather than work_area(), which can
/// return incorrect coordinates on macOS for monitors with negative positions.
/// The per-platform OVERLAY_TOP_OFFSET / OVERLAY_BOTTOM_OFFSET constants
/// already account for system chrome (menu bar, taskbar).
///
/// We must use LogicalPosition (not PhysicalPosition) because Tauri/tao
/// converts PhysicalPosition using the scale factor of the monitor the window
/// is *currently* on, which is wrong when moving cross-monitor.
/// Position the OS window so its envelope is centered horizontally on the
/// active monitor and its bottom edge sits at `monitor_bottom -
/// OVERLAY_BOTTOM_OFFSET`. The visible pill inside is anchored to the
/// envelope's bottom-center via CSS (`flex` + `align-items: flex-end`), so
/// the pill always sits at the same screen position regardless of recording
/// state.
fn calculate_overlay_position(app_handle: &AppHandle) -> Option<(f64, f64)> {
    let monitor = get_monitor_with_foreground_window(app_handle)?;
    let scale = monitor.scale_factor();
    let monitor_x = monitor.position().x as f64 / scale;
    let monitor_y = monitor.position().y as f64 / scale;
    let monitor_width = monitor.size().width as f64 / scale;
    let monitor_height = monitor.size().height as f64 / scale;

    let settings = settings::get_settings(app_handle);

    let x = monitor_x + (monitor_width - STREAMING_OVERLAY_ENVELOPE_WIDTH) / 2.0;
    let y = match settings.overlay_position {
        OverlayPosition::Top => monitor_y + OVERLAY_TOP_OFFSET,
        OverlayPosition::Bottom | OverlayPosition::None => {
            monitor_y + monitor_height - STREAMING_OVERLAY_ENVELOPE_HEIGHT - OVERLAY_BOTTOM_OFFSET
        }
    };

    Some((x, y))
}

/// Creates the recording overlay window and keeps it hidden by default
#[cfg(not(target_os = "macos"))]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    // On Linux (Wayland), monitor detection often fails, but we don't need exact coordinates
    // for Layer Shell as we use anchors. On other platforms, we require a monitor.
    #[cfg(not(target_os = "linux"))]
    {
        let position = calculate_overlay_position(app_handle);
        if position.is_none() {
            debug!("Failed to determine overlay position, not creating overlay window");
            return;
        }
    }

    // Position starts unset — update_overlay_position() sets the correct
    // LogicalPosition before the overlay is shown.
    let mut builder = WebviewWindowBuilder::new(
        app_handle,
        "recording_overlay",
        tauri::WebviewUrl::App("src/overlay/index.html".into()),
    )
    .title("Recording")
    .resizable(false)
    // Single allocation to the outer envelope; never resized during a
    // recording cycle. CSS inside grows the visible pill from compact
    // 172×36 up to STREAMING_OVERLAY_MAX_*. See ADR note in this file's
    // header about why we decouple OS window from visible content.
    .inner_size(
        STREAMING_OVERLAY_ENVELOPE_WIDTH,
        STREAMING_OVERLAY_ENVELOPE_HEIGHT,
    )
    .shadow(false)
    .maximizable(false)
    .minimizable(false)
    .closable(false)
    .accept_first_mouse(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .transparent(true)
    .focused(false)
    .visible(false);

    // Initial focus alone does not prevent subsequent clicks from activating
    // the overlay and taking the caret/selection away from the destination.
    #[cfg(target_os = "windows")]
    {
        builder = builder.focusable(false);
    }

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    #[allow(unused_variables)]
    match builder.build() {
        Ok(window) => {
            #[cfg(target_os = "windows")]
            if let Err(error) = set_mouse_region(
                &window,
                (STREAMING_OVERLAY_ENVELOPE_WIDTH - OVERLAY_WIDTH) / 2.0,
                STREAMING_OVERLAY_ENVELOPE_HEIGHT - OVERLAY_HEIGHT,
                OVERLAY_WIDTH,
                OVERLAY_HEIGHT,
            ) {
                log::warn!("{}", error);
            }
            #[cfg(target_os = "linux")]
            {
                // Try to initialize GTK layer shell, ignore errors if compositor doesn't support it
                if init_gtk_layer_shell(&window) {
                    debug!("GTK layer shell initialized for overlay window");
                } else {
                    debug!("GTK layer shell not available, falling back to regular window");
                }
            }

            debug!("Recording overlay window created successfully (hidden)");
        }
        Err(e) => {
            debug!("Failed to create recording overlay window: {}", e);
        }
    }
}

/// Creates the recording overlay panel and keeps it hidden by default (macOS)
#[cfg(target_os = "macos")]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    if let Some((x, y)) = calculate_overlay_position(app_handle) {
        // PanelBuilder creates a Tauri window then converts it to NSPanel.
        // The window remains registered, so get_webview_window() still works.
        match PanelBuilder::<_, RecordingOverlayPanel>::new(app_handle, "recording_overlay")
            .url(WebviewUrl::App("src/overlay/index.html".into()))
            .title("Recording")
            .position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))
            .level(PanelLevel::Status)
            .size(tauri::Size::Logical(tauri::LogicalSize {
                width: OVERLAY_WIDTH,
                height: OVERLAY_HEIGHT,
            }))
            .has_shadow(false)
            .transparent(true)
            .no_activate(true)
            .corner_radius(0.0)
            .with_window(|w| w.decorations(false).transparent(true))
            .collection_behavior(
                CollectionBehavior::new()
                    .can_join_all_spaces()
                    .full_screen_auxiliary(),
            )
            .build()
        {
            Ok(panel) => {
                let _ = panel.hide();
            }
            Err(e) => {
                log::error!("Failed to create recording overlay panel: {}", e);
            }
        }
    }
}

fn show_overlay_state(app_handle: &AppHandle, state: &str) {
    // Check if overlay should be shown based on position setting
    let settings = settings::get_settings(app_handle);
    if settings.overlay_position == OverlayPosition::None {
        return;
    }

    // Reposition the OS window only when first making it visible — the
    // envelope-window approach means subsequent state transitions
    // (recording → transcribing → done) must NOT call set_position; the
    // pill stays put because its position is owned by CSS inside a
    // fixed-size envelope. Repositioning on every transition is what
    // caused the cross-state teleport in the previous architecture.
    let is_hidden_currently = app_handle
        .get_webview_window("recording_overlay")
        .and_then(|w| w.is_visible().ok())
        .map(|v| !v)
        .unwrap_or(true);
    if is_hidden_currently {
        update_overlay_position(app_handle);
    }

    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        // Windows show() uses SW_SHOW after the first display, which may
        // activate the overlay. SetWindowPos below both shows it and preserves focus.
        #[cfg(not(target_os = "windows"))]
        let _ = overlay_window.show();

        // On Windows, aggressively re-assert "topmost" in the native Z-order after showing
        #[cfg(target_os = "windows")]
        force_overlay_topmost(&overlay_window);

        let _ = overlay_window.emit("show-overlay", state);
    }
}

/// Shows the recording overlay window with fade-in animation
pub fn show_recording_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "recording");
}

/// Shows the transcribing overlay window
pub fn show_transcribing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "transcribing");
}

/// Shows the processing overlay window
pub fn show_processing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "processing");
}

/// Updates the overlay window position based on current settings.
pub fn update_overlay_position(app_handle: &AppHandle) {
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        #[cfg(target_os = "linux")]
        {
            update_gtk_layer_shell_anchors(&overlay_window);
        }

        if let Some((x, y)) = calculate_overlay_position(app_handle) {
            let _ = overlay_window
                .set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
        }
    }
}

/// Hides the recording overlay window with fade-out animation
pub fn hide_recording_overlay(app_handle: &AppHandle) {
    // Always hide the overlay regardless of settings - if setting was changed while recording,
    // we still want to hide it properly
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        // Emit event to trigger fade-out animation
        let _ = overlay_window.emit("hide-overlay", ());
        // Hide the window after a short delay to allow animation to complete,
        // then reset size to default for next recording.
        let window_clone = overlay_window.clone();
        let app_clone = app_handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = window_clone.hide();
            reset_overlay_size(&app_clone);
        });
    }
}

/// Logical CSS bounds for the visible pill. The pill is allowed to grow up
/// to these inside the OS window via CSS (`max-width`, `max-height`); past
/// that, text scrolls inside.
const STREAMING_OVERLAY_MAX_WIDTH: f64 = OVERLAY_WIDTH * 2.0;
const STREAMING_OVERLAY_MAX_HEIGHT: f64 = OVERLAY_HEIGHT * 2.0;

/// Outer envelope for the OS window. The window is allocated to this size
/// once and NEVER resized during a recording cycle — CSS inside grows the
/// visible pill from compact (172×36) up to the MAX bounds. This decouples
/// OS-level window from visible content, eliminating the async-`set_size`
/// race that caused cross-state teleport. The envelope leaves a transparent
/// margin around the pill. On Windows, set_overlay_bounds clips the native
/// window to the pill so that margin lets clicks reach apps underneath.
const STREAMING_OVERLAY_ENVELOPE_WIDTH: f64 = 600.0;
const STREAMING_OVERLAY_ENVELOPE_HEIGHT: f64 = 140.0;

/// Anchor = the unmoving reference point at the bottom-center (or top-center)
/// of the compact recording overlay. The overlay grows symmetrically around
/// this point: width expands outward from center_x, height expands away from
/// the screen edge.
///
/// Captured per recording cycle, but invalidated when the cursor moves to a
/// different monitor so the overlay follows the user across screens.
struct OverlayAnchor {
    /// Horizontal CENTER of the compact overlay (not the left edge).
    center_x: f64,
    /// For Bottom mode: monitor_bottom - bottom_offset (the bottom edge stays here).
    /// For Top mode: monitor_y + top_offset (the top edge stays here).
    edge_y: f64,
    is_bottom: bool,
    /// Bounds of the monitor this anchor was captured on. If the cursor
    /// later leaves these bounds, the anchor is recomputed for the new
    /// monitor (so the overlay follows the user between screens).
    monitor_min_x: f64,
    monitor_min_y: f64,
    monitor_max_x: f64,
    monitor_max_y: f64,
}

static OVERLAY_ANCHOR: once_cell::sync::Lazy<std::sync::Mutex<Option<OverlayAnchor>>> =
    once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));

/// Capture or refresh the anchor:
/// * If unset → capture for the cursor-current monitor.
/// * If set but the cursor has moved to a different monitor → re-capture
///   for the new monitor so the overlay follows between screens.
/// * If set and cursor still on the same monitor → no-op.
fn capture_anchor_if_unset(app_handle: &AppHandle) {
    let mut slot = match OVERLAY_ANCHOR.lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    let Some(monitor) = get_monitor_with_foreground_window(app_handle) else {
        return;
    };
    let scale = monitor.scale_factor();
    let monitor_x = monitor.position().x as f64 / scale;
    let monitor_y = monitor.position().y as f64 / scale;
    let monitor_width = monitor.size().width as f64 / scale;
    let monitor_height = monitor.size().height as f64 / scale;
    let monitor_max_x = monitor_x + monitor_width;
    let monitor_max_y = monitor_y + monitor_height;

    // If we already have an anchor on the SAME monitor, keep it.
    if let Some(existing) = slot.as_ref() {
        if (existing.monitor_min_x - monitor_x).abs() < 1.0
            && (existing.monitor_min_y - monitor_y).abs() < 1.0
            && (existing.monitor_max_x - monitor_max_x).abs() < 1.0
            && (existing.monitor_max_y - monitor_max_y).abs() < 1.0
        {
            return;
        }
    }

    let settings = settings::get_settings(app_handle);
    let center_x = monitor_x + monitor_width / 2.0;
    let (edge_y, is_bottom) = match settings.overlay_position {
        OverlayPosition::Top => (monitor_y + OVERLAY_TOP_OFFSET, false),
        OverlayPosition::Bottom | OverlayPosition::None => {
            (monitor_y + monitor_height - OVERLAY_BOTTOM_OFFSET, true)
        }
    };
    *slot = Some(OverlayAnchor {
        center_x,
        edge_y,
        is_bottom,
        monitor_min_x: monitor_x,
        monitor_min_y: monitor_y,
        monitor_max_x,
        monitor_max_y,
    });
}

/// Emit streaming partial transcription text to the overlay. The OS-level
/// window stays at its envelope size and position — CSS inside grows the
/// visible pill upward (anchored at the envelope's bottom-center via
/// flex). The window itself does NOT resize, so all three lifecycle
/// states (recording → transcribing → done) render at the same screen
/// position.
///
/// On foreground-window monitor change, repositions the envelope to the
/// new monitor (via a single `set_position` call). No `set_size` ever.
pub fn emit_streaming_text(app_handle: &AppHandle, text: &str) {
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        let _ = overlay_window.emit("streaming-text", text);

        // Cross-monitor follow: if the foreground window jumped to a new
        // monitor, re-anchor + reposition the envelope there. The anchor's
        // monitor bounds are captured the first time and refreshed only
        // when the active monitor changes — single set_position per cross.
        capture_anchor_if_unset(app_handle);
        if let Ok(slot) = OVERLAY_ANCHOR.lock() {
            if let Some(anchor) = slot.as_ref() {
                let new_x = anchor.center_x - STREAMING_OVERLAY_ENVELOPE_WIDTH / 2.0;
                let new_y = if anchor.is_bottom {
                    anchor.edge_y - STREAMING_OVERLAY_ENVELOPE_HEIGHT
                } else {
                    anchor.edge_y
                };
                let _ =
                    overlay_window.set_position(tauri::Position::Logical(tauri::LogicalPosition {
                        x: new_x,
                        y: new_y,
                    }));
            }
        }
    }
}

/// Notify the overlay that transcription finished. Frontend transitions to
/// the sticky "done" state with copy/close buttons. Position is left
/// unchanged — the streaming resize loop already has the window at the
/// correct bottom-center anchor on the active monitor.
pub fn emit_overlay_done(app_handle: &AppHandle, final_text: &str) {
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        let _ = overlay_window.emit("overlay-done", final_text);
    }
}

/// Reset state for the next recording cycle. The OS window keeps its
/// envelope size — only the anchor is invalidated so the next cursor-
/// monitor check can re-capture for whichever monitor the user is on.
/// CSS handles compact-vs-expanded; no `set_size` is needed here.
pub fn reset_overlay_size(_app_handle: &AppHandle) {
    if let Ok(mut slot) = OVERLAY_ANCHOR.lock() {
        *slot = None;
    }
}

pub fn emit_levels(app_handle: &AppHandle, levels: &Vec<f32>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64;
    let last = LAST_EMIT_MICROS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 100_000 {
        return;
    }
    LAST_EMIT_MICROS.store(now, Ordering::Relaxed);

    let _ = app_handle.emit("mic-level", levels);

    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        let _ = overlay_window.emit("mic-level", levels);
    }
}
