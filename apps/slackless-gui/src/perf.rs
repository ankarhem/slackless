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
/// Frame-to-frame interval (ms) during continuous scrolling that indicates >2 missed 60fps frames
/// (catching GPU `CAMetalLayer nextDrawable` stalls as well as CPU layout/paint work).
const SLOW_SCROLL_CADENCE_MS: f64 = 34.0;
/// Maximum frame-to-frame interval treated as a continuous-scroll stall rather than an idle gap.
const MAX_SCROLL_CADENCE_GAP: Duration = Duration::from_millis(2000);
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
    frame_prepaint_start: Option<Instant>,
    last_frame_end: Option<Instant>,
    prev_frame_scrolling: bool,
    frame_row_count: u32,
    frame_row_render_ms: f64,
}

thread_local! {
    static PERF: RefCell<PerfState> = RefCell::new(PerfState::default());
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    PERF.with(|state| *state.borrow_mut() = PerfState::default());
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

/// Whether the user has scrolled within [`ACTIVE_SCROLL_WINDOW`].
pub fn is_actively_scrolling() -> bool {
    is_actively_scrolling_at(Instant::now())
}

fn is_actively_scrolling_at(now: Instant) -> bool {
    PERF.with(|state| {
        state
            .borrow()
            .last_scroll
            .is_some_and(|t| now.saturating_duration_since(t) <= ACTIVE_SCROLL_WINDOW)
    })
}

/// Time remaining until the active scroll window settles (`last_scroll + ACTIVE_SCROLL_WINDOW`),
/// or `None` if scrolling has already settled.
pub fn scroll_settle_remaining() -> Option<Duration> {
    scroll_settle_remaining_at(Instant::now())
}

fn scroll_settle_remaining_at(now: Instant) -> Option<Duration> {
    PERF.with(|state| {
        let last = state.borrow().last_scroll?;
        ACTIVE_SCROLL_WINDOW.checked_sub(now.saturating_duration_since(last))
    })
}

/// Mark the start of the root window's `prepaint` pass and reset per-frame list-row counters.
pub fn begin_frame_prepaint() {
    begin_frame_prepaint_at(Instant::now());
}

fn begin_frame_prepaint_at(now: Instant) {
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        state.frame_prepaint_start = Some(now);
        state.frame_row_count = 0;
        state.frame_row_render_ms = 0.0;
    });
}

/// Accumulate one virtualized list row's render time (ms) into the current frame's stats.
pub fn record_list_row_render(elapsed_ms: f64) {
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        state.frame_row_count = state.frame_row_count.saturating_add(1);
        state.frame_row_render_ms += elapsed_ms;
    });
}

/// Finish the root window's frame measurement during `paint`, recording full-frame draw jank
/// (`("Window", "draw")`) and continuous-scroll cadence stalls (`("Window", "scroll_cadence")`).
/// `detail` is evaluated lazily only when a frame exceeds a threshold.
pub fn finish_frame_paint(detail: impl FnOnce() -> String) {
    let (draw_report, cadence_report) = finish_frame_paint_at(detail, Instant::now());
    if let Some(report) = draw_report {
        emit_report(&report);
    }
    if let Some(report) = cadence_report {
        emit_report(&report);
    }
}

fn finish_frame_paint_at(
    detail: impl FnOnce() -> String,
    now: Instant,
) -> (Option<PerfReport>, Option<PerfReport>) {
    let (start, prev_end, prev_scrolling, last_scroll, rows, row_render_ms) = PERF.with(|state| {
        let mut state = state.borrow_mut();
        let start = state.frame_prepaint_start.take();
        let prev_end = state.last_frame_end.replace(now);
        let prev_scrolling = state.prev_frame_scrolling;
        let last_scroll = state.last_scroll;
        let scrolling =
            last_scroll.is_some_and(|t| now.saturating_duration_since(t) <= ACTIVE_SCROLL_WINDOW);
        state.prev_frame_scrolling = scrolling;
        let rows = state.frame_row_count;
        let row_render_ms = state.frame_row_render_ms;
        state.frame_row_count = 0;
        state.frame_row_render_ms = 0.0;
        (
            start,
            prev_end,
            prev_scrolling,
            last_scroll,
            rows,
            row_render_ms,
        )
    });

    let draw_ms = start.map_or(0.0, |s| {
        now.saturating_duration_since(s).as_secs_f64() * 1000.0
    });
    let interval_ms = prev_end.and_then(|prev| {
        let scroll_active = prev_scrolling || last_scroll.is_some_and(|t| t >= prev);
        if !scroll_active {
            return None;
        }
        let gap = now.saturating_duration_since(prev);
        (gap <= MAX_SCROLL_CADENCE_GAP).then_some(gap.as_secs_f64() * 1000.0)
    });

    let slow_draw = draw_ms >= SLOW_RENDER_MS;
    let slow_cadence = interval_ms.is_some_and(|ms| ms >= SLOW_SCROLL_CADENCE_MS);
    if !slow_draw && !slow_cadence {
        return (None, None);
    }

    let ctx_detail = detail();
    let draw_report = if slow_draw {
        record_sample_at(
            "Window",
            "draw",
            draw_ms,
            || {
                if ctx_detail.is_empty() {
                    format!("rows={rows} row_render_ms={row_render_ms:.1}")
                } else {
                    format!("rows={rows} row_render_ms={row_render_ms:.1} {ctx_detail}")
                }
            },
            now,
        )
    } else {
        None
    };
    let cadence_report = if let Some(interval_ms) =
        interval_ms.filter(|ms| *ms >= SLOW_SCROLL_CADENCE_MS)
    {
        record_sample_at(
            "Window",
            "scroll_cadence",
            interval_ms,
            || {
                if ctx_detail.is_empty() {
                    format!("draw_ms={draw_ms:.1} rows={rows} row_render_ms={row_render_ms:.1}")
                } else {
                    format!(
                        "draw_ms={draw_ms:.1} rows={rows} row_render_ms={row_render_ms:.1} {ctx_detail}"
                    )
                }
            },
            now,
        )
    } else {
        None
    };
    (draw_report, cadence_report)
}

fn emit_report(report: &PerfReport) {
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
        emit_report(&report);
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

    #[test]
    fn is_actively_scrolling_reflects_recent_scroll_activity() {
        reset_for_test();
        assert!(!is_actively_scrolling());
        record_scroll_activity();
        assert!(is_actively_scrolling());
        reset_for_test();
        assert!(!is_actively_scrolling());
    }

    #[test]
    fn frame_draw_reports_slow_prepaint_paint_with_row_stats() {
        reset_for_test();
        let t0 = Instant::now();

        // Fast frame: zero detail evaluation and resets row counters cleanly.
        let mut called = false;
        begin_frame_prepaint_at(t0);
        record_list_row_render(1.5);
        record_list_row_render(2.0);
        let (draw, cadence) = finish_frame_paint_at(
            || {
                called = true;
                "channel=C0FAST".to_owned()
            },
            t0 + Duration::from_millis(8),
        );
        assert!(draw.is_none());
        assert!(cadence.is_none());
        assert!(!called);

        // Slow frame (>= JANK_RENDER_MS) reports immediately with accumulated row stats.
        let t1 = t0 + Duration::from_millis(200);
        begin_frame_prepaint_at(t1);
        record_list_row_render(12.25);
        record_list_row_render(18.75);
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0SLOW thread_ts=1700.1".to_owned(),
            t1 + Duration::from_millis(62),
        );
        let draw = draw.expect("slow draw frame above 50ms must report immediately");
        assert_eq!(draw.view, "Window");
        assert_eq!(draw.op, "draw");
        assert!((draw.elapsed_ms - 62.0).abs() < 0.1);
        assert_eq!(
            draw.detail,
            "rows=2 row_render_ms=31.0 channel=C0SLOW thread_ts=1700.1"
        );
        assert!(cadence.is_none());
    }

    #[test]
    fn scroll_cadence_reports_continuous_scroll_stalls_and_ignores_idle_gaps() {
        reset_for_test();
        let t0 = Instant::now();
        record_scroll_activity_at(t0);

        // First frame establishes `last_frame_end`.
        begin_frame_prepaint_at(t0);
        let (draw, cadence) =
            finish_frame_paint_at(|| "channel=C0ENG".to_owned(), t0 + Duration::from_millis(5));
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Continuous scroll frame 60ms after previous frame (within 120ms active window, >= 50ms
        // severe jank): CPU draw itself is fast (4ms) so only `scroll_cadence` fires!
        let t1 = t0 + Duration::from_millis(65);
        record_scroll_activity_at(t1);
        begin_frame_prepaint_at(t1 - Duration::from_millis(4));
        record_list_row_render(1.2);
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0ENG".to_owned(), t1);
        assert!(draw.is_none(), "fast CPU draw must not fire Window/draw");
        let cadence = cadence.expect("60ms scroll cadence stall must report immediately");
        assert_eq!(cadence.view, "Window");
        assert_eq!(cadence.op, "scroll_cadence");
        assert!(cadence.scrolling);
        assert!((cadence.elapsed_ms - 60.0).abs() < 0.1);
        assert_eq!(
            cadence.detail,
            "draw_ms=4.0 rows=1 row_render_ms=1.2 channel=C0ENG"
        );

        // Idle gap (> 2000ms since `last_frame_end`, past cooldown): even when a fresh scroll
        // starts on this frame, it must NOT false-alarm `scroll_cadence`.
        let t_idle = t1 + LOG_COOLDOWN + Duration::from_millis(250);
        record_scroll_activity_at(t_idle);
        begin_frame_prepaint_at(t_idle - Duration::from_millis(3));
        let mut called = false;
        let (draw, cadence) = finish_frame_paint_at(
            || {
                called = true;
                "channel=C0ENG".to_owned()
            },
            t_idle,
        );
        assert!(draw.is_none());
        assert!(
            cadence.is_none(),
            "idle gap >2000ms must never alarm scroll_cadence"
        );
        assert!(!called);
    }

    #[test]
    fn scroll_settle_remaining_tracks_active_window() {
        reset_for_test();
        let t0 = Instant::now();
        assert_eq!(scroll_settle_remaining_at(t0), None);
        record_scroll_activity_at(t0);
        assert_eq!(
            scroll_settle_remaining_at(t0 + Duration::from_millis(50)),
            Some(Duration::from_millis(70))
        );
        assert_eq!(
            scroll_settle_remaining_at(t0 + Duration::from_millis(200)),
            None
        );
    }

    #[test]
    fn scroll_cadence_reports_150ms_scroll_stall_and_ignores_2500ms_idle_gap() {
        reset_for_test();
        let t0 = Instant::now();
        record_scroll_activity_at(t0);

        // First scrolling frame establishes `last_frame_end` and `prev_frame_scrolling = true`.
        begin_frame_prepaint_at(t0);
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0STALL".to_owned(),
            t0 + Duration::from_millis(5),
        );
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // 150ms scroll freeze (> ACTIVE_SCROLL_WINDOW 120ms, <= 2000ms): must be reported!
        let t_stall = t0 + Duration::from_millis(155);
        begin_frame_prepaint_at(t_stall - Duration::from_millis(4));
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0STALL".to_owned(), t_stall);
        assert!(draw.is_none());
        let cadence = cadence.expect("150ms scroll stall must be reported by scroll_cadence");
        assert_eq!(cadence.view, "Window");
        assert_eq!(cadence.op, "scroll_cadence");
        assert!((cadence.elapsed_ms - 150.0).abs() < 0.1);

        // 2500ms idle gap (> 2000ms): must be ignored even when a new scroll gesture starts.
        let t_idle = t_stall + Duration::from_millis(2500);
        record_scroll_activity_at(t_idle);
        begin_frame_prepaint_at(t_idle - Duration::from_millis(3));
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0STALL".to_owned(), t_idle);
        assert!(draw.is_none());
        assert!(
            cadence.is_none(),
            "2500ms idle gap must be ignored by scroll_cadence"
        );

        // A 150ms gap between two non-scrolling frames must never alarm scroll_cadence.
        reset_for_test();
        let t_ns = Instant::now();
        begin_frame_prepaint_at(t_ns);
        let (_, cadence) = finish_frame_paint_at(String::new, t_ns + Duration::from_millis(4));
        assert!(cadence.is_none());
        begin_frame_prepaint_at(t_ns + Duration::from_millis(150));
        let (_, cadence) = finish_frame_paint_at(String::new, t_ns + Duration::from_millis(154));
        assert!(cadence.is_none());
    }
}
