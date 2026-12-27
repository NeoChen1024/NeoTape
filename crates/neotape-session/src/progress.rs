//! Thread-safe stderr diagnostics and periodic mbuffer-style progress display.

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct ConsoleState {
    progress_visible: bool,
}

fn console_lock() -> &'static Mutex<ConsoleState> {
    static LOCK: OnceLock<Mutex<ConsoleState>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(ConsoleState { progress_visible: false }))
}

/// Write a diagnostic line to stderr, clearing any active in-place progress line first.
pub fn write_diagnostic(line: &str) {
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut err = io::stderr().lock();
    if state.progress_visible {
        let _ = writeln!(err);
        state.progress_visible = false;
    }
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

/// Render an in-place carriage-return progress status line when stderr is a terminal.
pub fn write_progress(line: &str) {
    if !io::stderr().is_terminal() {
        return;
    }
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut err = io::stderr().lock();
    let _ = write!(err, "\r{line}");
    let _ = err.flush();
    state.progress_visible = true;
}

/// Clear any trailing in-place progress line.
pub fn finish_progress_line() {
    let mut state = console_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.progress_visible {
        let mut err = io::stderr().lock();
        let _ = writeln!(err);
        let _ = err.flush();
        state.progress_visible = false;
    }
}

/// Format a byte count or rate with binary IEC-style single-letter suffixes (`K`, `M`, `G`, `T`).
#[must_use]
pub fn humanize_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    #[expect(clippy::cast_precision_loss)]
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes}{}", UNITS[idx])
    } else if val >= 100.0 {
        format!("{val:.0}{}", UNITS[idx])
    } else {
        format!("{val:.1}{}", UNITS[idx])
    }
}

/// Compute clamped `0..=100` buffer occupancy percentage.
#[must_use]
pub fn buffer_percent(used: usize, capacity: usize) -> u8 {
    if capacity == 0 {
        return 0;
    }
    let pct = (u128::try_from(used).unwrap_or(0) * 100) / u128::try_from(capacity).unwrap_or(1);
    u8::try_from(pct.min(100)).unwrap_or(100)
}

/// Instantaneous throughput rates computed between periodic samples.
#[derive(Debug, Clone, Copy, Default)]
pub struct RateSample {
    pub input_bps: u64,
    pub output_bps: u64,
    pub items_per_sec: u64,
}

/// Computes per-second rates from monotonic cumulative counters.
#[derive(Debug)]
pub struct RateSampler {
    time: Instant,
    input: u64,
    output: u64,
    items: u64,
}

impl Default for RateSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl RateSampler {
    #[must_use]
    pub fn new() -> Self {
        Self {
            time: Instant::now(),
            input: 0,
            output: 0,
            items: 0,
        }
    }

    pub fn sample(&mut self, input: u64, output: u64, items: u64) -> RateSample {
        let now = Instant::now();
        let dt = now.duration_since(self.time).as_secs_f64();
        self.time = now;
        let di = input.saturating_sub(self.input);
        let do_ = output.saturating_sub(self.output);
        let dit = items.saturating_sub(self.items);
        self.input = input;
        self.output = output;
        self.items = items;
        if dt <= 0.0 {
            return RateSample::default();
        }
        #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        RateSample {
            input_bps: ((di as f64) / dt) as u64,
            output_bps: ((do_ as f64) / dt) as u64,
            items_per_sec: ((dit as f64) / dt) as u64,
        }
    }
}

/// Background 1-second timer calling a progress render closure until stopped or dropped.
pub struct PeriodicProgress {
    stop_flag: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for PeriodicProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeriodicProgress").finish_non_exhaustive()
    }
}

impl PeriodicProgress {
    #[must_use]
    pub fn start<F>(mut render: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        let stop_flag = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_clone = Arc::clone(&stop_flag);
        let handle = thread::spawn(move || {
            let (lock, cv) = &*stop_clone;
            let mut stopped = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*stopped {
                let (guard, _) = cv
                    .wait_timeout(stopped, Duration::from_secs(1))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                stopped = guard;
                if *stopped {
                    break;
                }
                drop(stopped);
                render();
                stopped = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        });
        Self {
            stop_flag,
            handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        let (lock, cv) = &*self.stop_flag;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cv.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        finish_progress_line();
    }
}

impl Drop for PeriodicProgress {
    fn drop(&mut self) {
        self.stop();
    }
}
