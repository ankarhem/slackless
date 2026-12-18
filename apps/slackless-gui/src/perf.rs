//! Lightweight retrospective performance and jank telemetry.
//!
//! Fast renders (< [`SLOW_RENDER_MS`]) only measure two `Instant::now()` calls with zero heap
//! allocation and zero logging. Whenever a render or UI operation exceeds the frame budget, we
//! aggregate samples per `(view, op)` bucket and emit a rate-limited structured `tracing::warn!`
//! (`target: "slackless::perf"`) into `slackless.log` containing elapsed, peak, sample count, and
//! contextual metadata (channel, thread, row counts) so day-to-day sluggishness can be diagnosed
//! in retrospect without reproducing it live.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Renders slower than this (ms) are counted as slow frames (> 60fps 16.6ms budget with margin).
pub const SLOW_RENDER_MS: f64 = 24.0;
/// Renders slower than this (ms) log immediately as severe jank (still rate-limited per bucket).
pub const JANK_RENDER_MS: f64 = 50.0;
/// Minimum interval between log lines for the same `(view, op)` bucket so bursts never spam logs.
const LOG_COOLDOWN: Duration = Duration::from_secs(2);
/// Active scroll window used to identify scroll-time jank and coalesce transient hover churn.
const ACTIVE_SCROLL_WINDOW: Duration = Duration::from_millis(120);

#[derive(Debug, Default)]
struct BucketStats {
    last_logged: Option<Instant>,
    slow_count: u32,
    total_ms: f64,
    max_ms: f64,
    last_detail: String,
}

#[derive(Default)]
struct PerfState {
    buckets: HashMap<(&'static str, &'static str), BucketStats>,
    last_scroll: Option<Instant>,
}

thread_local! {
    static PERF: RefCell<PerfState> = RefCell::new(PerfState::default());
}

/// Record that the user scrolled on the current UI frame.
pub fn record_scroll_activity() {
    record_scroll_activity_at(Instant::now());
}

fn record_scroll_activity_at(now: Instant) {
    PERF.with(|state| {
        state.borrow_mut().last_scroll = Some(now);
    });
}

#[cfg(test)]
fn is_actively_scrolling_at(now: Instant) -> bool {
    PERF.with(|state| {
        state
            .borrow()
            .last_scroll
            .is_some_and(|t| now.saturating_duration_since(t) <= ACTIVE_SCROLL_WINDOW)
    })
}

/// Summary emitted when a bucket flushes a rate-limited slow-operation warning.
#[derive(Debug, Clone, PartialEq)]
pub struct PerfReport {
    pub view: &'static str,
    pub op: &'static str,
    pub elapsed_ms: f64,
    pub max_ms: f64,
    pub avg_ms: f64,
    pub slow_count: u32,
    pub scrolling: bool,
    pub detail: String,
}

fn record_sample_at(
    view: &'static str,
    op: &'static str,
    elapsed_ms: f64,
    detail: impl FnOnce() -> String,
    now: Instant,
) -> Option<PerfReport> {
    if elapsed_ms < SLOW_RENDER_MS {
        return None;
    }
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        let scrolling = state
            .last_scroll
            .is_some_and(|t| now.saturating_duration_since(t) <= ACTIVE_SCROLL_WINDOW);
        let bucket = state.buckets.entry((view, op)).or_default();
        bucket.slow_count = bucket.slow_count.saturating_add(1);
        bucket.total_ms += elapsed_ms;
        if elapsed_ms > bucket.max_ms {
            bucket.max_ms = elapsed_ms;
        }
        let detail_str = detail();
        if !detail_str.is_empty() {
            bucket.last_detail = detail_str;
        }
        let cooldown_ready = bucket
            .last_logged
            .is_none_or(|last| now.saturating_duration_since(last) >= LOG_COOLDOWN);
        if !cooldown_ready {
            return None;
        }
        // Only emit on the first slow frame if it's severe jank OR once at least 2 slow frames
        // occurred within the window, preventing one-off cold-cache noise while catching spikes.
        if elapsed_ms < JANK_RENDER_MS && bucket.slow_count < 2 && bucket.last_logged.is_none() {
            return None;
        }
        let count = bucket.slow_count.max(1);
        let report = PerfReport {
            view,
            op,
            elapsed_ms,
            max_ms: bucket.max_ms,
            avg_ms: bucket.total_ms / count as f64,
            slow_count: count,
            scrolling,
            detail: bucket.last_detail.clone(),
        };
        bucket.last_logged = Some(now);
        bucket.slow_count = 0;
        bucket.total_ms = 0.0;
        bucket.max_ms = 0.0;
        Some(report)
    })
}

/// Record a completed UI operation duration; logs only if it exceeds [`SLOW_RENDER_MS`] and the
/// bucket's rate-limit window allows it. `detail` is evaluated lazily only on slow samples.
pub fn record_op(
    view: &'static str,
    op: &'static str,
    elapsed: Duration,
    detail: impl FnOnce() -> String,
) {
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    if elapsed_ms < SLOW_RENDER_MS {
        return;
    }
    if let Some(report) = record_sample_at(view, op, elapsed_ms, detail, Instant::now()) {
        tracing::warn!(
            target: "slackless::perf",
            view = report.view,
            op = report.op,
            elapsed_ms = format_args!("{:.1}", report.elapsed_ms),
            max_ms = format_args!("{:.1}", report.max_ms),
            avg_ms = format_args!("{:.1}", report.avg_ms),
            slow_count = report.slow_count,
            scrolling = report.scrolling,
            detail = %report.detail,
            "slow UI operation"
        );
    }
}

/// RAII timer for `render()` methods; zero allocation on fast frames.
pub struct RenderTimer<F: FnOnce() -> String> {
    view: &'static str,
    started: Instant,
    detail: Option<F>,
}

impl<F: FnOnce() -> String> RenderTimer<F> {
    #[inline]
    pub fn start(view: &'static str, detail: F) -> Self {
        Self {
            view,
            started: Instant::now(),
            detail: Some(detail),
        }
    }
}

impl<F: FnOnce() -> String> Drop for RenderTimer<F> {
    #[inline]
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        if elapsed.as_secs_f64() * 1000.0 >= SLOW_RENDER_MS
            && let Some(detail) = self.detail.take()
        {
            record_op(self.view, "render", elapsed, detail);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset_for_test() {
        PERF.with(|s| *s.borrow_mut() = PerfState::default());
    }

    #[test]
    fn fast_samples_never_report_or_evaluate_detail() {
        reset_for_test();
        let now = Instant::now();
        let mut called = false;
        let report = record_sample_at(
            "ThreadPanel",
            "render",
            8.5,
            || {
                called = true;
                "should not run".to_owned()
            },
            now,
        );
        assert!(report.is_none());
        assert!(!called);
    }

    #[test]
    fn jank_reports_immediately_and_rate_limits_bursts() {
        reset_for_test();
        let t0 = Instant::now();
        record_scroll_activity_at(t0);

        let first = record_sample_at("ThreadPanel", "render", 82.0, || "rows=40".to_owned(), t0)
            .expect("jank above 50ms reports immediately");
        assert_eq!(first.view, "ThreadPanel");
        assert_eq!(first.slow_count, 1);
        assert!(first.scrolling);
        assert_eq!(first.detail, "rows=40");

        // Burst within cooldown is aggregated, not spammed.
        assert!(
            record_sample_at(
                "ThreadPanel",
                "render",
                30.0,
                || "rows=41".to_owned(),
                t0 + Duration::from_millis(500),
            )
            .is_none()
        );
        assert!(
            record_sample_at(
                "ThreadPanel",
                "render",
                90.0,
                || "rows=42".to_owned(),
                t0 + Duration::from_millis(900),
            )
            .is_none()
        );

        // After cooldown, the aggregated burst flushes with peak + count.
        let flushed = record_sample_at(
            "ThreadPanel",
            "render",
            45.0,
            || "rows=43".to_owned(),
            t0 + LOG_COOLDOWN + Duration::from_millis(10),
        )
        .expect("flushes after cooldown");
        assert_eq!(flushed.slow_count, 3);
        assert!((flushed.max_ms - 90.0).abs() < 0.01);
        assert!(!flushed.scrolling);
        assert_eq!(flushed.detail, "rows=43");
    }

    #[test]
    fn active_scroll_window_expires() {
        reset_for_test();
        let t0 = Instant::now();
        record_scroll_activity_at(t0);
        assert!(is_actively_scrolling_at(t0 + Duration::from_millis(50)));
        assert!(!is_actively_scrolling_at(t0 + Duration::from_millis(200)));
    }
}
