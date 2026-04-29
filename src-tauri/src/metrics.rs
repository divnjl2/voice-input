//! In-process counters and rolling windows for the transcribe→paste pipeline.
//!
//! Three-pillar observability: `metrics` complements `log!` (logs) and the
//! Tauri events emitted from `actions.rs` (traces). All numbers are owned by
//! a single `Mutex<MetricsState>` and exposed as a snapshot via the
//! `get_metrics_snapshot` Tauri command for the Debug settings panel.
//!
//! The mutex is deliberately not `Lazy<Atomic*>` per field — the snapshot
//! must be self-consistent (e.g. paste_total >= paste_ok) and concurrent
//! `record_paste` calls must not interleave with reads.

use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

/// Cap on the rolling window so a multi-day session doesn't grow unbounded.
const ROLLING_WINDOW: usize = 256;

#[derive(Debug, Clone, Copy)]
pub enum PasteOutcome {
    Ok,
    Error,
}

#[derive(Default)]
struct MetricsState {
    paste_ok: u64,
    paste_err: u64,
    paste_durations_ms: VecDeque<u64>,
    transcribe_ok: u64,
    transcribe_err: u64,
    transcribe_durations_ms: VecDeque<u64>,
}

static METRICS: Lazy<Mutex<MetricsState>> = Lazy::new(|| Mutex::new(MetricsState::default()));

fn push_capped(buf: &mut VecDeque<u64>, value: u64) {
    if buf.len() == ROLLING_WINDOW {
        buf.pop_front();
    }
    buf.push_back(value);
}

pub fn record_paste(duration: Duration, outcome: PasteOutcome) {
    if let Ok(mut m) = METRICS.lock() {
        match outcome {
            PasteOutcome::Ok => m.paste_ok += 1,
            PasteOutcome::Error => m.paste_err += 1,
        }
        push_capped(&mut m.paste_durations_ms, duration.as_millis() as u64);
    }
}

pub fn record_transcribe(duration: Duration, success: bool) {
    if let Ok(mut m) = METRICS.lock() {
        if success {
            m.transcribe_ok += 1;
        } else {
            m.transcribe_err += 1;
        }
        push_capped(&mut m.transcribe_durations_ms, duration.as_millis() as u64);
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct MetricsSnapshot {
    pub paste_ok: u64,
    pub paste_err: u64,
    pub paste_p50_ms: u64,
    pub paste_p95_ms: u64,
    pub transcribe_ok: u64,
    pub transcribe_err: u64,
    pub transcribe_p50_ms: u64,
    pub transcribe_p95_ms: u64,
    pub window_size: usize,
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tauri::command]
#[specta::specta]
pub fn get_metrics_snapshot() -> MetricsSnapshot {
    let m = match METRICS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    let mut paste_sorted: Vec<u64> = m.paste_durations_ms.iter().copied().collect();
    paste_sorted.sort_unstable();
    let mut tr_sorted: Vec<u64> = m.transcribe_durations_ms.iter().copied().collect();
    tr_sorted.sort_unstable();

    MetricsSnapshot {
        paste_ok: m.paste_ok,
        paste_err: m.paste_err,
        paste_p50_ms: percentile(&paste_sorted, 0.5),
        paste_p95_ms: percentile(&paste_sorted, 0.95),
        transcribe_ok: m.transcribe_ok,
        transcribe_err: m.transcribe_err,
        transcribe_p50_ms: percentile(&tr_sorted, 0.5),
        transcribe_p95_ms: percentile(&tr_sorted, 0.95),
        window_size: ROLLING_WINDOW,
    }
}
