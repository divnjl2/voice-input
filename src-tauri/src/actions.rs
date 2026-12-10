#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::apple_intelligence;
use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::{is_microphone_access_denied, is_no_input_device_error};
use crate::managers::audio::AudioRecordingManager;
use crate::managers::history::HistoryManager;
use crate::managers::transcription::TranscriptionManager;
use crate::settings::{get_settings, AppSettings, APPLE_INTELLIGENCE_PROVIDER_ID};
use crate::shortcut;
use crate::tray::{change_tray_icon, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay,
};
use crate::metrics::{record_paste, record_transcribe, PasteOutcome};
use crate::TranscriptionCoordinator;
use ferrous_opencc::{config::BuiltinConfig, OpenCC};
use log::{debug, error, info, warn};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tauri::Manager;
use tauri::{AppHandle, Emitter};

/// Monotonic correlation id for one transcribe lifecycle (start→paste).
/// Carried in every log line + emitted event so a session can be traced end-to-end.
static TRANSCRIBE_TID: AtomicU64 = AtomicU64::new(1);
fn next_tid() -> u64 {
    TRANSCRIBE_TID.fetch_add(1, Ordering::Relaxed)
}

/// Global handle the cancel path uses to stop any running streaming loop
/// without needing a reference to the specific `TranscribeAction` Arc.
/// Set by `start()` of whichever variant is active; cleared by `stop()` /
/// cancel. The `bool` is the streaming-loop's run flag.
static ACTIVE_STREAMING_FLAG: once_cell::sync::Lazy<
    std::sync::Mutex<Option<Arc<AtomicBool>>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));

/// Public entry point used by `utils::cancel_current_operation` to stop the
/// streaming-transcription loop without keeping a reference to the action.
pub fn stop_active_streaming() {
    if let Ok(slot) = ACTIVE_STREAMING_FLAG.lock() {
        if let Some(flag) = slot.as_ref() {
            flag.store(false, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, serde::Serialize)]
struct TranscriptionErrorEvent {
    tid: u64,
    detail: String,
}

#[derive(Clone, serde::Serialize)]
struct PasteStageEvent {
    tid: u64,
    stage: &'static str,
    foreground_window: Option<String>,
    text_len: usize,
    duration_ms: u128,
}

#[derive(Clone, serde::Serialize)]
struct RecordingErrorEvent {
    error_type: String,
    detail: Option<String>,
}

/// Drop guard that notifies the [`TranscriptionCoordinator`] when the
/// transcription pipeline finishes — whether it completes normally or panics.
struct FinishGuard(AppHandle);
impl Drop for FinishGuard {
    fn drop(&mut self) {
        if let Some(c) = self.0.try_state::<TranscriptionCoordinator>() {
            c.notify_processing_finished();
        }
    }
}

// Shortcut Action Trait
pub trait ShortcutAction: Send + Sync {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
}

// Transcribe Action
struct TranscribeAction {
    post_process: bool,
    /// Whether the streaming-transcription loop is currently running.
    /// Used by stop() to signal the loop to exit, and by start() to
    /// guard against concurrent loop spawns.
    streaming_active: Arc<AtomicBool>,
    /// Handle to the streaming-loop thread; stop() joins it before final paste.
    streaming_handle: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// Last text the streaming loop displayed in the overlay; stop() reads
    /// this to skip a redundant full transcription when no post-processing
    /// is needed.
    streaming_final_text: Arc<std::sync::Mutex<Option<String>>>,
}

const WHISPER_SAMPLE_RATE: usize = 16000;

/// Field name for structured output JSON schema
const TRANSCRIPTION_FIELD: &str = "transcription";

/// Strip invisible Unicode characters that some LLMs may insert
fn strip_invisible_chars(s: &str) -> String {
    s.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

/// Build a system prompt from the user's prompt template.
/// Removes `${output}` placeholder since the transcription is sent as the user message.
fn build_system_prompt(prompt_template: &str) -> String {
    prompt_template.replace("${output}", "").trim().to_string()
}

async fn post_process_transcription(settings: &AppSettings, transcription: &str) -> Option<String> {
    let provider = match settings.active_post_process_provider().cloned() {
        Some(provider) => provider,
        None => {
            debug!("Post-processing enabled but no provider is selected");
            return None;
        }
    };

    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return None;
    }

    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id.clone(),
        None => {
            debug!("Post-processing skipped because no prompt is selected");
            return None;
        }
    };

    let prompt = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| prompt.id == selected_prompt_id)
    {
        Some(prompt) => prompt.prompt.clone(),
        None => {
            debug!(
                "Post-processing skipped because prompt '{}' was not found",
                selected_prompt_id
            );
            return None;
        }
    };

    if prompt.trim().is_empty() {
        debug!("Post-processing skipped because the selected prompt is empty");
        return None;
    }

    debug!(
        "Starting LLM post-processing with provider '{}' (model: {})",
        provider.id, model
    );

    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    // Disable reasoning for providers where post-processing rarely benefits from it.
    // - custom: top-level reasoning_effort (works for local OpenAI-compat servers)
    // - openrouter: nested reasoning object; exclude:true also keeps reasoning text
    //   out of the response so it can't pollute structured-output JSON parsing
    let (reasoning_effort, reasoning) = match provider.id.as_str() {
        "custom" => (Some("none".to_string()), None),
        "openrouter" => (
            None,
            Some(crate::llm_client::ReasoningConfig {
                effort: Some("none".to_string()),
                exclude: Some(true),
            }),
        ),
        _ => (None, None),
    };

    if provider.supports_structured_output {
        debug!("Using structured outputs for provider '{}'", provider.id);

        let system_prompt = build_system_prompt(&prompt);
        let user_content = transcription.to_string();

        // Handle Apple Intelligence separately since it uses native Swift APIs
        if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                if !apple_intelligence::check_apple_intelligence_availability() {
                    debug!(
                        "Apple Intelligence selected but not currently available on this device"
                    );
                    return None;
                }

                let token_limit = model.trim().parse::<i32>().unwrap_or(0);
                return match apple_intelligence::process_text_with_system_prompt(
                    &system_prompt,
                    &user_content,
                    token_limit,
                ) {
                    Ok(result) => {
                        if result.trim().is_empty() {
                            debug!("Apple Intelligence returned an empty response");
                            None
                        } else {
                            let result = strip_invisible_chars(&result);
                            debug!(
                                "Apple Intelligence post-processing succeeded. Output length: {} chars",
                                result.len()
                            );
                            Some(result)
                        }
                    }
                    Err(err) => {
                        error!("Apple Intelligence post-processing failed: {}", err);
                        None
                    }
                };
            }

            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                debug!("Apple Intelligence provider selected on unsupported platform");
                return None;
            }
        }

        // Define JSON schema for transcription output
        let json_schema = serde_json::json!({
            "type": "object",
            "properties": {
                (TRANSCRIPTION_FIELD): {
                    "type": "string",
                    "description": "The cleaned and processed transcription text"
                }
            },
            "required": [TRANSCRIPTION_FIELD],
            "additionalProperties": false
        });

        match crate::llm_client::send_chat_completion_with_schema(
            &provider,
            api_key.clone(),
            &model,
            user_content,
            Some(system_prompt),
            Some(json_schema),
            reasoning_effort.clone(),
            reasoning.clone(),
        )
        .await
        {
            Ok(Some(content)) => {
                // Parse the JSON response to extract the transcription field
                match serde_json::from_str::<serde_json::Value>(&content) {
                    Ok(json) => {
                        if let Some(transcription_value) =
                            json.get(TRANSCRIPTION_FIELD).and_then(|t| t.as_str())
                        {
                            let result = strip_invisible_chars(transcription_value);
                            debug!(
                                "Structured output post-processing succeeded for provider '{}'. Output length: {} chars",
                                provider.id,
                                result.len()
                            );
                            return Some(result);
                        } else {
                            error!("Structured output response missing 'transcription' field");
                            return Some(strip_invisible_chars(&content));
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to parse structured output JSON: {}. Returning raw content.",
                            e
                        );
                        return Some(strip_invisible_chars(&content));
                    }
                }
            }
            Ok(None) => {
                error!("LLM API response has no content");
                return None;
            }
            Err(e) => {
                warn!(
                    "Structured output failed for provider '{}': {}. Falling back to legacy mode.",
                    provider.id, e
                );
                // Fall through to legacy mode below
            }
        }
    }

    // Legacy mode: Replace ${output} variable in the prompt with the actual text
    let processed_prompt = prompt.replace("${output}", transcription);
    debug!("Processed prompt length: {} chars", processed_prompt.len());

    match crate::llm_client::send_chat_completion(
        &provider,
        api_key,
        &model,
        processed_prompt,
        reasoning_effort,
        reasoning,
    )
    .await
    {
        Ok(Some(content)) => {
            let content = strip_invisible_chars(&content);
            debug!(
                "LLM post-processing succeeded for provider '{}'. Output length: {} chars",
                provider.id,
                content.len()
            );
            Some(content)
        }
        Ok(None) => {
            error!("LLM API response has no content");
            None
        }
        Err(e) => {
            error!(
                "LLM post-processing failed for provider '{}': {}. Falling back to original transcription.",
                provider.id,
                e
            );
            None
        }
    }
}

async fn maybe_convert_chinese_variant(
    settings: &AppSettings,
    transcription: &str,
) -> Option<String> {
    // Check if language is set to Simplified or Traditional Chinese
    let is_simplified = settings.selected_language == "zh-Hans";
    let is_traditional = settings.selected_language == "zh-Hant";

    if !is_simplified && !is_traditional {
        debug!("selected_language is not Simplified or Traditional Chinese; skipping translation");
        return None;
    }

    debug!(
        "Starting Chinese translation using OpenCC for language: {}",
        settings.selected_language
    );

    // Use OpenCC to convert based on selected language
    let config = if is_simplified {
        // Convert Traditional Chinese to Simplified Chinese
        BuiltinConfig::Tw2sp
    } else {
        // Convert Simplified Chinese to Traditional Chinese
        BuiltinConfig::S2tw
    };

    match OpenCC::from_config(config) {
        Ok(converter) => {
            let converted = converter.convert(transcription);
            debug!(
                "OpenCC translation completed. Input length: {}, Output length: {}",
                transcription.len(),
                converted.len()
            );
            Some(converted)
        }
        Err(e) => {
            error!("Failed to initialize OpenCC converter: {}. Falling back to original transcription.", e);
            None
        }
    }
}

pub(crate) struct ProcessedTranscription {
    pub final_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
}

pub(crate) async fn process_transcription_output(
    app: &AppHandle,
    transcription: &str,
    post_process: bool,
) -> ProcessedTranscription {
    let settings = get_settings(app);
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;

    if let Some(converted_text) = maybe_convert_chinese_variant(&settings, transcription).await {
        final_text = converted_text;
    }

    if post_process {
        if let Some(processed_text) = post_process_transcription(&settings, &final_text).await {
            post_processed_text = Some(processed_text.clone());
            final_text = processed_text;

            if let Some(prompt_id) = &settings.post_process_selected_prompt_id {
                if let Some(prompt) = settings
                    .post_process_prompts
                    .iter()
                    .find(|prompt| &prompt.id == prompt_id)
                {
                    post_process_prompt = Some(prompt.prompt.clone());
                }
            }
        }
    } else if final_text != transcription {
        post_processed_text = Some(final_text.clone());
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
    }
}

/// Background thread that periodically peeks the in-flight recording, runs a
/// partial transcribe, and emits `streaming-text` so the overlay shows the
/// transcription as the user speaks.
///
/// Runs while `streaming_active` is true; exits when `stop()` clears the flag.
/// Stores the last displayed text into `final_text_out` so the synchronous
/// stop() path can decide whether to skip a redundant full re-transcribe.
fn streaming_transcription_loop(
    streaming_active: Arc<AtomicBool>,
    final_text_out: Arc<std::sync::Mutex<Option<String>>>,
    app: AppHandle,
) {
    let rm = app.state::<Arc<AudioRecordingManager>>();
    let tm = app.state::<Arc<TranscriptionManager>>();

    // Wait briefly for model + audio to accumulate (~400ms) before first peek.
    // Short enough that even 2-3s recordings get at least one streaming update,
    // long enough to avoid peeking before the model is ready.
    info!("Streaming loop: starting (warmup 400ms)");
    for _ in 0..8 {
        if !streaming_active.load(Ordering::Relaxed) {
            info!("Streaming loop: cancelled during warmup");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // ── Chunked streaming state ──
    // Audio is processed in bounded chunks to keep transcription fast on long
    // recordings. When a chunk exceeds MAX_CHUNK_SAMPLES and the partial text
    // stabilizes, we "finalize" it: save the text and advance the offset so
    // only new audio is transcribed on subsequent iterations.
    const MAX_CHUNK_SECS: usize = 15;
    const MAX_CHUNK_SAMPLES: usize = WHISPER_SAMPLE_RATE * MAX_CHUNK_SECS;
    const FORCE_FINALIZE_SECS: usize = 20;
    const FORCE_FINALIZE_SAMPLES: usize = WHISPER_SAMPLE_RATE * FORCE_FINALIZE_SECS;
    const STABILIZE_ITERS: usize = 2;

    let mut finalized_text = String::new();
    let mut finalized_offset: usize = 0;
    let mut prev_partial = String::new();
    let mut stable_count: usize = 0;
    let mut prev_displayed = String::new();

    let mut iter: u64 = 0;
    while streaming_active.load(Ordering::Relaxed) {
        iter += 1;
        // Bounded peek: recorder returns only samples since `finalized_offset`,
        // so memory churn stays low during 5-minute recordings.
        let chunk = match rm.peek_samples(finalized_offset) {
            Some(c) => c,
            None => {
                if iter <= 3 {
                    info!("Streaming iter {}: peek_samples=None (recording not ready?)", iter);
                }
                Vec::new()
            }
        };
        // The chunk_len now means "samples since last finalize" directly.
        let chunk_len = chunk.len();

        if iter <= 5 || iter % 10 == 0 {
            info!(
                "Streaming iter {}: chunk={}s offset={} buf_total={}s",
                iter,
                chunk_len as f64 / WHISPER_SAMPLE_RATE as f64,
                finalized_offset,
                (finalized_offset + chunk_len) as f64 / WHISPER_SAMPLE_RATE as f64
            );
        }

            // Need at least 0.5s of new audio to attempt partial transcription.
            if chunk_len > WHISPER_SAMPLE_RATE / 2 {
                info!(
                    "Streaming: chunk {:.1}s, calling transcribe_partial",
                    chunk_len as f64 / WHISPER_SAMPLE_RATE as f64,
                );

                match tm.transcribe_partial(chunk) {
                    Ok(partial) => {
                        let full_text = match (finalized_text.is_empty(), partial.is_empty()) {
                            (true, _) => partial.clone(),
                            (_, true) => finalized_text.clone(),
                            _ => format!("{} {}", finalized_text, partial),
                        };

                        // Track text stability for chunk finalization
                        if !partial.is_empty() && partial == prev_partial {
                            stable_count += 1;
                        } else {
                            stable_count = 0;
                        }

                        let should_finalize = (chunk_len >= MAX_CHUNK_SAMPLES
                            && stable_count >= STABILIZE_ITERS)
                            || chunk_len >= FORCE_FINALIZE_SAMPLES;
                        if should_finalize {
                            info!(
                                "Streaming: finalizing chunk at offset {} ({:.1}s total)",
                                finalized_offset + chunk_len,
                                (finalized_offset + chunk_len) as f64
                                    / WHISPER_SAMPLE_RATE as f64,
                            );
                            finalized_text = full_text.clone();
                            finalized_offset += chunk_len;
                            prev_partial.clear();
                            stable_count = 0;
                        } else {
                            prev_partial = partial;
                        }

                        if full_text != prev_displayed {
                            crate::overlay::emit_streaming_text(&app, &full_text);
                            prev_displayed = full_text;
                        }
                    }
                    Err(e) => {
                        debug!("Streaming partial transcribe failed: {}", e);
                    }
                }
            }

        // Sleep ~500ms between peeks, but check the flag every 50ms for fast exit.
        for _ in 0..10 {
            if !streaming_active.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    if !prev_displayed.is_empty() {
        info!(
            "Streaming: final streamed text {} chars",
            prev_displayed.chars().count()
        );
        if let Ok(mut slot) = final_text_out.lock() {
            *slot = Some(prev_displayed);
        }
    }
}

impl ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let start_time = Instant::now();
        #[cfg(target_os = "windows")]
        crate::draft_submit::cancel();
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        // Load model in the background
        let tm = app.state::<Arc<TranscriptionManager>>();
        let rm = app.state::<Arc<AudioRecordingManager>>();

        // Load ASR model and VAD model in parallel
        tm.initiate_model_load();
        let rm_clone = Arc::clone(&rm);
        std::thread::spawn(move || {
            if let Err(e) = rm_clone.preload_vad() {
                debug!("VAD pre-load failed: {}", e);
            }
        });

        // Spawn the streaming-transcription loop. Resets per-cycle state so a
        // re-trigger after a previous "done" overlay starts clean.
        *self.streaming_final_text.lock().unwrap() = None;
        if !self.streaming_active.swap(true, Ordering::Relaxed) {
            let streaming_flag = self.streaming_active.clone();
            // Publish the flag globally so cancel_current_operation can stop
            // us without holding a reference to this TranscribeAction.
            if let Ok(mut slot) = ACTIVE_STREAMING_FLAG.lock() {
                *slot = Some(streaming_flag.clone());
            }
            let final_text_out = self.streaming_final_text.clone();
            let app_clone = app.clone();
            let handle = std::thread::spawn(move || {
                streaming_transcription_loop(streaming_flag, final_text_out, app_clone);
            });
            *self.streaming_handle.lock().unwrap() = Some(handle);
        }

        let binding_id = binding_id.to_string();
        change_tray_icon(app, TrayIconState::Recording);
        show_recording_overlay(app);

        // Get the microphone mode to determine audio feedback timing
        let settings = get_settings(app);
        let is_always_on = settings.always_on_microphone;
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<String> = None;
        if is_always_on {
            // Always-on mode: Play audio feedback immediately, then apply mute after sound finishes
            debug!("Always-on mode: Playing audio feedback immediately");
            let rm_clone = Arc::clone(&rm);
            let app_clone = app.clone();
            // The blocking helper exits immediately if audio feedback is disabled,
            // so we can always reuse this thread to ensure mute happens right after playback.
            std::thread::spawn(move || {
                play_feedback_sound_blocking(&app_clone, SoundType::Start);
                rm_clone.apply_mute();
            });

            if let Err(e) = rm.try_start_recording(&binding_id) {
                debug!("Recording failed: {}", e);
                recording_error = Some(e);
            }
        } else {
            // On-demand mode: Start recording first, then play audio feedback, then apply mute
            // This allows the microphone to be activated before playing the sound
            debug!("On-demand mode: Starting recording first, then audio feedback");
            let recording_start_time = Instant::now();
            match rm.try_start_recording(&binding_id) {
                Ok(()) => {
                    debug!("Recording started in {:?}", recording_start_time.elapsed());
                    // Small delay to ensure microphone stream is active
                    let app_clone = app.clone();
                    let rm_clone = Arc::clone(&rm);
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        debug!("Handling delayed audio feedback/mute sequence");
                        // Helper handles disabled audio feedback by returning early, so we reuse it
                        // to keep mute sequencing consistent in every mode.
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                        rm_clone.apply_mute();
                    });
                }
                Err(e) => {
                    debug!("Failed to start recording: {}", e);
                    recording_error = Some(e);
                }
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock
            shortcut::register_cancel_shortcut(app);
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            utils::hide_recording_overlay(app);
            change_tray_icon(app, TrayIconState::Idle);
            if let Some(err) = recording_error {
                let error_type = if is_microphone_access_denied(&err) {
                    "microphone_permission_denied"
                } else if is_no_input_device_error(&err) {
                    "no_input_device"
                } else {
                    "unknown"
                };
                let _ = app.emit(
                    "recording-error",
                    RecordingErrorEvent {
                        error_type: error_type.to_string(),
                        detail: Some(err),
                    },
                );
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        // Unregister the cancel shortcut when transcription stops
        shortcut::unregister_cancel_shortcut(app);

        let stop_time = Instant::now();
        let tid = next_tid();
        info!("[tid={}] TranscribeAction::stop binding={}", tid, binding_id);

        // Signal the streaming loop to exit. Joining happens inside the async
        // task so we don't block the caller (the shortcut handler).
        self.streaming_active.store(false, Ordering::Relaxed);
        let streaming_handle = self.streaming_handle.clone();
        let streaming_final_text = self.streaming_final_text.clone();

        let ah = app.clone();
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());

        change_tray_icon(app, TrayIconState::Transcribing);
        show_transcribing_overlay(app);

        // Unmute before playing audio feedback so the stop sound is audible
        rm.remove_mute();

        // Play audio feedback for recording stop
        play_feedback_sound(app, SoundType::Stop);

        let binding_id = binding_id.to_string(); // Clone binding_id for the async task
        let post_process = self.post_process;

        tauri::async_runtime::spawn(async move {
            let _guard = FinishGuard(ah.clone());
            debug!(
                "[tid={}] Starting async transcription task for binding: {}",
                tid, binding_id
            );

            // Wait for the streaming loop to wind down so it stops poking the
            // recorder before we tear it down. Run on a blocking thread so we
            // don't park the async runtime worker on a JoinHandle.
            let _ = tauri::async_runtime::spawn_blocking(move || {
                if let Some(handle) = streaming_handle.lock().unwrap().take() {
                    let _ = handle.join();
                }
            })
            .await;
            // Take the text the streaming loop already produced. If post-
            // processing is off and we got streamed text, we skip the
            // expensive full re-transcribe entirely.
            let streamed_text = streaming_final_text.lock().unwrap().take();
            debug!(
                "[tid={}] streamed_text = {:?} chars",
                tid,
                streamed_text.as_ref().map(|s| s.chars().count())
            );

            let stop_recording_time = Instant::now();
            if let Some(samples) = rm.stop_recording(&binding_id) {
                debug!(
                    "Recording stopped and samples retrieved in {:?}, sample count: {}",
                    stop_recording_time.elapsed(),
                    samples.len()
                );

                if samples.is_empty() {
                    debug!("Recording produced no audio samples; skipping persistence");
                    utils::hide_recording_overlay(&ah);
                    change_tray_icon(&ah, TrayIconState::Idle);
                } else {
                    // Save WAV concurrently with transcription
                    let sample_count = samples.len();
                    let file_name = format!("handy-{}.wav", chrono::Utc::now().timestamp());
                    let wav_path = hm.recordings_dir().join(&file_name);
                    let wav_path_for_verify = wav_path.clone();
                    let samples_for_wav = samples.clone();
                    let wav_handle = tauri::async_runtime::spawn_blocking(move || {
                        crate::audio_toolkit::save_wav_file(&wav_path, &samples_for_wav)
                    });

                    // Transcribe concurrently with WAV save
                    let transcription_time = Instant::now();
                    let transcription_result = tm.transcribe(samples);

                    // Await WAV save and verify
                    let wav_saved = match wav_handle.await {
                        Ok(Ok(())) => {
                            match crate::audio_toolkit::verify_wav_file(
                                &wav_path_for_verify,
                                sample_count,
                            ) {
                                Ok(()) => true,
                                Err(e) => {
                                    error!("WAV verification failed: {}", e);
                                    false
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            error!("Failed to save WAV file: {}", e);
                            false
                        }
                        Err(e) => {
                            error!("WAV save task panicked: {}", e);
                            false
                        }
                    };

                    match transcription_result {
                        Ok(transcription) => {
                            let transcribe_dur = transcription_time.elapsed();
                            info!(
                                "[tid={}] Transcription ok in {:?} chars={}",
                                tid,
                                transcribe_dur,
                                transcription.chars().count()
                            );
                            record_transcribe(transcribe_dur, true);

                            if post_process {
                                show_processing_overlay(&ah);
                            }
                            let processed =
                                process_transcription_output(&ah, &transcription, post_process)
                                    .await;

                            // Save to history if WAV was saved
                            if wav_saved {
                                if let Err(err) = hm.save_entry(
                                    file_name,
                                    transcription,
                                    post_process,
                                    processed.post_processed_text.clone(),
                                    processed.post_process_prompt.clone(),
                                ) {
                                    error!("Failed to save history entry: {}", err);
                                }
                            }

                            // If post-processing returned empty but the streaming
                            // loop already showed text, surface the streamed text
                            // in the sticky done overlay so the user can still
                            // copy what they spoke (no auto-paste in that case).
                            let final_text_or_streamed = if processed.final_text.is_empty() {
                                streamed_text.clone().unwrap_or_default()
                            } else {
                                processed.final_text.clone()
                            };

                            if final_text_or_streamed.is_empty() {
                                info!(
                                    "[tid={}] final_text empty after post-process; nothing to show",
                                    tid
                                );
                                utils::hide_recording_overlay(&ah);
                                change_tray_icon(&ah, TrayIconState::Idle);
                            } else if processed.final_text.is_empty() {
                                info!(
                                    "[tid={}] post-process empty; showing streamed text in sticky done",
                                    tid
                                );
                                crate::overlay::emit_overlay_done(&ah, &final_text_or_streamed);
                                change_tray_icon(&ah, TrayIconState::Idle);
                            } else {
                                let ah_clone = ah.clone();
                                let paste_time = Instant::now();
                                let final_text = processed.final_text;
                                let text_len = final_text.chars().count();
                                let fg_window = utils::foreground_window_title();
                                // Cloned for the overlay-done emit after paste,
                                // since `final_text` moves into the closure.
                                let done_text = final_text.clone();
                                // Window title can contain PII (URLs, doc names) so it goes
                                // to debug-level + Tauri event only, never the default-visible
                                // info console.
                                info!("[tid={}] paste begin chars={}", tid, text_len);
                                debug!(
                                    "[tid={}] paste fg_window={:?}",
                                    tid, fg_window
                                );
                                let _ = ah.emit(
                                    "paste-stage",
                                    PasteStageEvent {
                                        tid,
                                        stage: "begin",
                                        foreground_window: fg_window.clone(),
                                        text_len,
                                        duration_ms: 0,
                                    },
                                );
                                ah.run_on_main_thread(move || {
                                    match utils::paste(final_text, ah_clone.clone()) {
                                        Ok(()) => {
                                            let dur = paste_time.elapsed();
                                            info!("[tid={}] paste ok in {:?}", tid, dur);
                                            debug!(
                                                "[tid={}] paste ok fg_window={:?}",
                                                tid, fg_window
                                            );
                                            record_paste(dur, PasteOutcome::Ok);
                                            let _ = ah_clone.emit(
                                                "paste-stage",
                                                PasteStageEvent {
                                                    tid,
                                                    stage: "ok",
                                                    foreground_window: fg_window,
                                                    text_len,
                                                    duration_ms: dur.as_millis(),
                                                },
                                            );
                                        }
                                        Err(e) => {
                                            error!(
                                                "[tid={}] paste failed: {}",
                                                tid, e
                                            );
                                            record_paste(
                                                paste_time.elapsed(),
                                                PasteOutcome::Error,
                                            );
                                            let _ = ah_clone.emit("paste-error", ());
                                        }
                                    }
                                    // Sticky overlay: transition to "done" state with
                                    // copy/close buttons. Stays visible until user
                                    // closes it OR re-presses the hotkey to start a
                                    // new cycle.
                                    crate::overlay::emit_overlay_done(&ah_clone, &done_text);
                                    change_tray_icon(&ah_clone, TrayIconState::Idle);
                                })
                                .unwrap_or_else(|e| {
                                    error!(
                                        "[tid={}] paste main_thread dispatch failed: {:?}",
                                        tid, e
                                    );
                                    record_paste(paste_time.elapsed(), PasteOutcome::Error);
                                    let _ = ah.emit("paste-error", ());
                                    utils::hide_recording_overlay(&ah);
                                    change_tray_icon(&ah, TrayIconState::Idle);
                                });
                            }
                        }
                        Err(err) => {
                            error!("[tid={}] Transcription failed: {}", tid, err);
                            record_transcribe(transcription_time.elapsed(), false);
                            let _ = ah.emit(
                                "transcription-error",
                                TranscriptionErrorEvent {
                                    tid,
                                    detail: err.to_string(),
                                },
                            );
                            // Save entry with empty text so user can retry
                            if wav_saved {
                                if let Err(save_err) = hm.save_entry(
                                    file_name,
                                    String::new(),
                                    post_process,
                                    None,
                                    None,
                                ) {
                                    error!("Failed to save failed history entry: {}", save_err);
                                }
                            }
                            utils::hide_recording_overlay(&ah);
                            change_tray_icon(&ah, TrayIconState::Idle);
                        }
                    }
                }
            } else {
                debug!("No samples retrieved from recording stop");
                utils::hide_recording_overlay(&ah);
                change_tray_icon(&ah, TrayIconState::Idle);
            }
        });

        debug!(
            "TranscribeAction::stop completed in {:?}",
            stop_time.elapsed()
        );
    }
}

// Toggle Settings Window Action
struct ToggleSettingsAction;

impl ShortcutAction for ToggleSettingsAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        if let Some(main_window) = app.get_webview_window("main") {
            if main_window.is_visible().unwrap_or(false) {
                let _ = main_window.hide();
                #[cfg(target_os = "macos")]
                {
                    let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
            } else {
                let _ = main_window.show();
                let _ = main_window.set_focus();
                #[cfg(target_os = "macos")]
                {
                    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
                }
            }
        }
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Nothing to do on stop for toggle settings
    }
}

// Cancel Action
struct CancelAction;

impl ShortcutAction for CancelAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        utils::cancel_current_operation(app);
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Nothing to do on stop for cancel
    }
}

// Test Action
struct TestAction;

impl ShortcutAction for TestAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Started - {} (App: {})", // Changed "Pressed" to "Started" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Stopped - {} (App: {})", // Changed "Released" to "Stopped" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }
}

// Static Action Map
pub static ACTION_MAP: Lazy<HashMap<String, Arc<dyn ShortcutAction>>> = Lazy::new(|| {
    let mut map = HashMap::new();
    map.insert(
        "transcribe".to_string(),
        Arc::new(TranscribeAction {
            post_process: false,
            streaming_active: Arc::new(AtomicBool::new(false)),
            streaming_handle: Arc::new(std::sync::Mutex::new(None)),
            streaming_final_text: Arc::new(std::sync::Mutex::new(None)),
        }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "transcribe_with_post_process".to_string(),
        Arc::new(TranscribeAction {
            post_process: true,
            streaming_active: Arc::new(AtomicBool::new(false)),
            streaming_handle: Arc::new(std::sync::Mutex::new(None)),
            streaming_final_text: Arc::new(std::sync::Mutex::new(None)),
        }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "toggle_settings".to_string(),
        Arc::new(ToggleSettingsAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "cancel".to_string(),
        Arc::new(CancelAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "test".to_string(),
        Arc::new(TestAction) as Arc<dyn ShortcutAction>,
    );
    map
});
