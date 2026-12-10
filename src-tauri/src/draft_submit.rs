use handy_keys::{Hotkey, Key, KeyboardListener, Modifiers};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};

static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn cancel() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Target(usize, usize);

pub fn target() -> Option<Target> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(0, &mut info) }.ok()?;
    if info.hwndActive.0.is_null() || info.hwndFocus.0.is_null() {
        return None;
    }
    Some(Target(
        info.hwndActive.0 as usize,
        info.hwndFocus.0 as usize,
    ))
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Wait,
    Submit,
    Cancel,
}

#[derive(Default)]
struct Gesture {
    pressed: bool,
    released: bool,
}

impl Gesture {
    fn update(
        &mut self,
        shortcut: Hotkey,
        key: Option<Key>,
        modifiers: Modifiers,
        down: bool,
    ) -> Decision {
        if key == shortcut.key && down && shortcut.modifiers.matches(modifiers) {
            self.pressed = true;
        } else if key == shortcut.key && !down && self.pressed {
            self.released = true;
        } else if down
            && ((matches!(key, Some(Key::Return | Key::KeypadEnter))
                && !modifiers.intersects(Modifiers::SHIFT))
                || (self.pressed && key.is_some()))
        {
            return Decision::Cancel;
        }
        if self.released && modifiers.is_empty() {
            Decision::Submit
        } else {
            Decision::Wait
        }
    }
}

pub fn parse_binding(value: &str) -> Result<Hotkey, String> {
    let key = value.parse::<Hotkey>().map_err(|e| e.to_string())?;
    if key.key.is_none() {
        return Err("Choose a key or a combination containing a non-modifier key".into());
    }
    Ok(key)
}

/// Only the chosen shortcut is consumed, and only while a pasted draft is pending.
pub fn arm(
    original: Target,
    shortcut: Hotkey,
    submit: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    if target() != Some(original) {
        return Ok(());
    }
    let blocked = Arc::new(Mutex::new(HashSet::from([shortcut])));
    let listener = KeyboardListener::new_with_blocking(blocked).map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let active =
            || GENERATION.load(Ordering::SeqCst) == generation && target() == Some(original);
        let mut gesture = Gesture::default();
        while active() {
            match listener.recv_timeout(Duration::from_millis(20)) {
                Ok(event) => {
                    match gesture.update(shortcut, event.key, event.modifiers, event.is_key_down) {
                        Decision::Wait => {}
                        Decision::Cancel => break,
                        Decision::Submit => {
                            drop(listener);
                            if active() {
                                submit();
                            }
                            return;
                        }
                    }
                }
                Err(handy_keys::Error::Timeout) => continue,
                Err(_) => break,
            }
        }
    });
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_of_selected_key_is_required() {
        let shortcut: Hotkey = "escape".parse().unwrap();
        let mut gesture = Gesture::default();
        for down in [true, true] {
            assert_eq!(
                gesture.update(shortcut, Some(Key::Escape), Modifiers::empty(), down),
                Decision::Wait
            );
        }
        assert_eq!(
            gesture.update(shortcut, Some(Key::Escape), Modifiers::empty(), false),
            Decision::Submit
        );
    }

    #[test]
    fn edit_then_submit_with_custom_chord() {
        let shortcut: Hotkey = "ctrl+f8".parse().unwrap();
        let mut gesture = Gesture::default();
        assert_eq!(
            gesture.update(shortcut, Some(Key::A), Modifiers::empty(), true),
            Decision::Wait
        );
        assert_eq!(
            gesture.update(shortcut, Some(Key::F8), Modifiers::CTRL_LEFT, true),
            Decision::Wait
        );
        assert_eq!(
            gesture.update(shortcut, Some(Key::F8), Modifiers::CTRL_LEFT, false),
            Decision::Wait
        );
        assert_eq!(
            gesture.update(shortcut, None, Modifiers::empty(), false),
            Decision::Submit
        );
    }

    #[test]
    fn ordinary_enter_disarms_but_shift_enter_allows_editing() {
        let shortcut: Hotkey = "escape".parse().unwrap();
        let mut gesture = Gesture::default();
        assert_eq!(
            gesture.update(shortcut, Some(Key::Return), Modifiers::SHIFT_LEFT, true),
            Decision::Wait
        );
        assert_eq!(
            gesture.update(shortcut, Some(Key::Return), Modifiers::empty(), true),
            Decision::Cancel
        );
    }
}
