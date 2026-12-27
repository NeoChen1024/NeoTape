//! Thread-safe stderr diagnostics and periodic mbuffer-style progress display.

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Operator-requested progress display policy (`--progress <auto|always|never>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressMode {
    /// Show 1-second inline progress on stderr when stderr is a TTY and stdout is not
    /// streaming conflicting output to a TTY.
    #[default]
    Auto,
    /// Always emit 1-second progress (inline `\r` on a TTY, newline-terminated otherwise).
    Always,
    /// Never emit periodic progress lines.
    Never,
}

/// Concrete rendering behavior resolved from [`ProgressMode`] and terminal detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressRenderMode {
    Disabled,
    InlineTty,
    LinePerTick,
}

/// Resolve whether and how periodic progress should render on stderr.
///
/// Pass `stdout_streams_text = true` for commands that write output to stdout so `Auto`
/// suppresses inline `\r` progress if stdout is also a terminal.
#[must_use]
pub fn resolve_progress_mode(mode: ProgressMode, stdout_streams_text: bool) -> ProgressRenderMode {
    let stderr_tty = io::stderr().is_terminal();
    match mode {
        ProgressMode::Never => ProgressRenderMode::Disabled,
        ProgressMode::Auto => {
            if stderr_tty && !(stdout_streams_text && io::stdout().is_terminal()) {
                ProgressRenderMode::InlineTty
            } else {
                ProgressRenderMode::Disabled
            }
        }
        ProgressMode::Always => {
            if stderr_tty {
                ProgressRenderMode::InlineTty
            } else {
                ProgressRenderMode::LinePerTick
            }
        }
    }
}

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

/// Render a progress line according to `render_mode`.
pub fn write_progress_rendered(render_mode: ProgressRenderMode, line: &str) {
    match render_mode {
        ProgressRenderMode::Disabled => {}
        ProgressRenderMode::InlineTty => {
            let mut state = console_lock()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut err = io::stderr().lock();
            let _ = write!(err, "\r{line}\x1b[K");
            let _ = err.flush();
            state.progress_visible = true;
        }
        ProgressRenderMode::LinePerTick => {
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
    }
}

/// Render an in-place carriage-return progress status line when stderr is a terminal.
pub fn write_progress(line: &str) {
    let mode = if io::stderr().is_terminal() {
        ProgressRenderMode::InlineTty
    } else {
        ProgressRenderMode::Disabled
    };
    write_progress_rendered(mode, line);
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

/// Format a per-second item count using compact SI suffixes (`k`, `M`).
#[must_use]
pub fn count_rate(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        #[expect(clippy::cast_precision_loss)]
        let val = (n as f64) / 1_000.0;
        format!("{val:.1}k")
    } else {
        #[expect(clippy::cast_precision_loss)]
        let val = (n as f64) / 1_000_000.0;
        format!("{val:.1}M")
    }
}

/// Format an elapsed or remaining duration as `MM:SS` or `H:MM:SS`.
#[must_use]
pub fn format_duration(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins:02}:{rem:02}")
    }
}

/// Format cumulative total bytes, elapsed time, and optional percentage + ETA when `total_bytes`
/// is known and non-zero.
#[must_use]
pub fn format_total_and_timing(
    done_bytes: u64,
    total_bytes: Option<u64>,
    elapsed: Duration,
) -> String {
    let elapsed_str = format_duration(elapsed.as_secs());
    let Some(total) = total_bytes.filter(|&t| t > 0) else {
        return format!("{:>6} total, {elapsed_str}", humanize_bytes(done_bytes));
    };

    let clamped = done_bytes.min(total);
    #[expect(clippy::cast_precision_loss)]
    let pct = ((clamped as f64) * 100.0 / (total as f64)).clamp(0.0, 100.0);
    let eta = if done_bytes >= total {
        "00:00".to_owned()
    } else {
        let elapsed_secs = elapsed.as_secs_f64();
        if done_bytes > 0 && elapsed_secs >= 0.5 {
            #[expect(clippy::cast_precision_loss)]
            let avg_bps = (done_bytes as f64) / elapsed_secs;
            #[expect(clippy::cast_precision_loss)]
            let remaining_secs = ((total - done_bytes) as f64) / avg_bps;
            if remaining_secs.is_finite() && (0.0..360_000.0).contains(&remaining_secs) {
                #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rounded = remaining_secs.round() as u64;
                format_duration(rounded)
            } else {
                "--:--".to_owned()
            }
        } else {
            "--:--".to_owned()
        }
    };
    format!(
        "{}/{} ({pct:4.1}%), {elapsed_str} eta {eta}",
        humanize_bytes(done_bytes),
        humanize_bytes(total)
    )
}

/// Format a non-zero sequence number or `"-"` when not yet observed.
#[must_use]
pub fn fmt_seq_or_dash(val: u64) -> String {
    if val > 0 {
        val.to_string()
    } else {
        "-".to_owned()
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

/// Lock-free progress counters shared between a streaming loop and a [`PeriodicProgress`] thread.
#[derive(Debug, Default)]
pub struct TransferCounters {
    pub input_bytes: AtomicU64,
    pub output_bytes: AtomicU64,
    pub items: AtomicU64,
    pub volume: AtomicU64,
    pub slice: AtomicU64,
    pub frame: AtomicU64,
    pub skipped: AtomicU64,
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
    started: Instant,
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
        let now = Instant::now();
        Self {
            started: now,
            time: now,
            input: 0,
            output: 0,
            items: 0,
        }
    }

    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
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
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        RateSample {
            input_bps: ((di as f64) / dt) as u64,
            output_bps: ((do_ as f64) / dt) as u64,
            items_per_sec: ((dit as f64) / dt) as u64,
        }
    }
}

/// Background periodic timer calling a progress render closure until stopped or dropped.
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
    pub fn start<F>(render: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        Self::start_with_interval(Duration::from_secs(1), render)
    }

    /// Start a 1-second progress thread only when `render_mode != ProgressRenderMode::Disabled`.
    #[must_use]
    pub fn start_if_enabled<F>(render_mode: ProgressRenderMode, render: F) -> Option<Self>
    where
        F: FnMut() + Send + 'static,
    {
        if render_mode == ProgressRenderMode::Disabled {
            None
        } else {
            Some(Self::start(render))
        }
    }

    #[must_use]
    pub fn start_with_interval<F>(interval: Duration, mut render: F) -> Self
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
                    .wait_timeout(stopped, interval)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_rate_and_duration_formatting() {
        assert_eq!(count_rate(0), "0");
        assert_eq!(count_rate(999), "999");
        assert_eq!(count_rate(1_250), "1.2k");
        assert_eq!(count_rate(2_500_000), "2.5M");

        assert_eq!(format_duration(0), "00:00");
        assert_eq!(format_duration(65), "01:05");
        assert_eq!(format_duration(3661), "1:01:01");
    }

    #[test]
    fn total_and_timing_formats_unknown_and_known_totals() {
        let unknown = format_total_and_timing(10 * 1024 * 1024, None, Duration::from_secs(62));
        assert_eq!(unknown, " 10.0M total, 01:02");

        let half = format_total_and_timing(
            50 * 1024 * 1024,
            Some(100 * 1024 * 1024),
            Duration::from_secs(10),
        );
        assert_eq!(half, "50.0M/100M (50.0%), 00:10 eta 00:10");

        let complete = format_total_and_timing(
            120 * 1024 * 1024,
            Some(100 * 1024 * 1024),
            Duration::from_secs(20),
        );
        assert_eq!(complete, "120M/100M (100.0%), 00:20 eta 00:00");
    }
}
