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
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use gpui_kit::gpui::{
    App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Point, ScrollEvent, Window,
};

/// Renders slower than this (ms) are counted as slow frames (> 60fps 16.6ms budget with margin).
pub const SLOW_RENDER_MS: f64 = 24.0;
/// Renders slower than this (ms) log immediately as severe jank (still rate-limited per bucket).
pub const JANK_RENDER_MS: f64 = 50.0;
/// Frame-to-frame interval (ms) during continuous scrolling that indicates >2 missed 60fps frames
/// (catching GPU `CAMetalLayer nextDrawable` stalls as well as CPU layout/paint work).
const SLOW_SCROLL_CADENCE_MS: f64 = 34.0;
/// Maximum frame-to-frame interval treated as a continuous-scroll stall rather than an idle gap.
const MAX_SCROLL_CADENCE_GAP: Duration = Duration::from_millis(2000);
/// Maximum scroll-event-to-paint latency treated as real first-frame input lag rather than a stale
/// scroll timestamp left over from a clamped edge, zero-delta momentum event, or popout window.
const MAX_SCROLL_INPUT_LAG: Duration = Duration::from_millis(500);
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

#[derive(Clone, Copy, Default)]
struct FrameCounts {
    render_ms: Option<f64>,
    rows: u32,
    row_render_ms: f64,
    paragraphs_painted: u32,
    paragraphs_culled: u32,
}

impl FrameCounts {
    fn append_detail(self, out: &mut String, ctx_detail: &str) {
        if let Some(render_ms) = self.render_ms {
            if !out.is_empty() {
                out.push(' ');
            }
            let _ = write!(out, "render_ms={render_ms:.1}");
        }
        if !out.is_empty() {
            out.push(' ');
        }
        let _ = write!(
            out,
            "rows={} row_render_ms={:.1}",
            self.rows, self.row_render_ms
        );
        if self.paragraphs_painted > 0 || self.paragraphs_culled > 0 {
            let _ = write!(
                out,
                " para_painted={} para_culled={}",
                self.paragraphs_painted, self.paragraphs_culled
            );
        }
        if !ctx_detail.is_empty() {
            out.push(' ');
            out.push_str(ctx_detail);
        }
    }
}

#[derive(Default)]
struct PerfState {
    buckets: HashMap<(&'static str, &'static str), BucketStats>,
    last_scroll: Option<Instant>,
    frame_render_start: Option<Instant>,
    frame_prepaint_start: Option<Instant>,
    last_frame_end: Option<Instant>,
    prev_frame_scrolling: bool,
    frame_row_count: u32,
    frame_row_render_ms: f64,
    frame_paragraphs_painted: u32,
    frame_paragraphs_culled: u32,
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

/// Transparent element wrapper that records scroll activity in [`DispatchPhase::Capture`] before
/// `child` paints.
///
/// Scroll containers such as `MessageScroller` (`gpui_base::ScrollBounce`) register a Capture-phase
/// [`ScrollEvent`] listener and call `cx.stop_propagation()`. A bubble-phase `.on_scroll(...)`
/// listener on a parent `div` therefore never fires during scrolling. Registering our Capture
/// listener before painting `child` guarantees it runs before descendant Capture listeners (GPUI
/// dispatches Capture listeners in forward registration order), adds zero layout/hitbox overhead,
/// and never stops propagation.
pub struct ScrollActivityCapture<E> {
    child: E,
}

/// Wrap `child` in a transparent Capture-phase scroll activity observer.
pub fn capture_scroll_activity<E: IntoElement>(child: E) -> ScrollActivityCapture<E::Element> {
    ScrollActivityCapture {
        child: child.into_element(),
    }
}

impl<E: Element> Element for ScrollActivityCapture<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.child.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.child.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.child.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child
            .prepaint(id, inspector_id, bounds, request_layout, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, _| {
            if phase == DispatchPhase::Capture
                && bounds.contains(&event.position)
                && event.delta.pixel_delta(window.line_height()) != Point::default()
            {
                record_scroll_activity();
            }
        });
        self.child.paint(
            id,
            inspector_id,
            bounds,
            request_layout,
            prepaint,
            window,
            cx,
        );
    }
}

/// Mark the start of the root window's `render` pass (before `request_layout` and `prepaint`)
/// and reset per-frame counters.
pub fn begin_frame_render() {
    begin_frame_render_at(Instant::now());
}

fn begin_frame_render_at(now: Instant) {
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        state.frame_render_start = Some(now);
        state.frame_prepaint_start = None;
        state.frame_row_count = 0;
        state.frame_row_render_ms = 0.0;
        state.frame_paragraphs_painted = 0;
        state.frame_paragraphs_culled = 0;
    });
}

/// Mark the start of the root window's `prepaint` pass, resetting per-frame counters if
/// [`begin_frame_render`] was not called for this frame.
pub fn begin_frame_prepaint() {
    begin_frame_prepaint_at(Instant::now());
}

fn begin_frame_prepaint_at(now: Instant) {
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        state.frame_prepaint_start = Some(now);
        if state.frame_render_start.is_none() {
            state.frame_row_count = 0;
            state.frame_row_render_ms = 0.0;
            state.frame_paragraphs_painted = 0;
            state.frame_paragraphs_culled = 0;
        }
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

/// Record that one paragraph was painted during the current frame.
pub fn record_paragraph_painted() {
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        state.frame_paragraphs_painted = state.frame_paragraphs_painted.saturating_add(1);
    });
}

/// Record that one offscreen paragraph was culled before shaping/painting during the current frame.
pub fn record_paragraph_culled() {
    PERF.with(|state| {
        let mut state = state.borrow_mut();
        state.frame_paragraphs_culled = state.frame_paragraphs_culled.saturating_add(1);
    });
}

/// Finish the root window's frame measurement during `paint`, recording full-frame draw jank
/// (`("Window", "draw")`), continuous-scroll cadence stalls (`("Window", "scroll_cadence")`), and
/// first-frame scroll input lag (`("Window", "scroll_input")`). `detail` is evaluated lazily only
/// when a frame exceeds a threshold.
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
    let (render_start, prepaint_start, prev_end, prev_scrolling, last_scroll, mut counts) = PERF
        .with(|state| {
            let mut state = state.borrow_mut();
            let render_start = state.frame_render_start.take();
            let prepaint_start = state.frame_prepaint_start.take();
            let prev_end = state.last_frame_end.replace(now);
            let prev_scrolling = state.prev_frame_scrolling;
            let last_scroll = state.last_scroll;
            let scrolling = last_scroll
                .is_some_and(|t| now.saturating_duration_since(t) <= ACTIVE_SCROLL_WINDOW);
            state.prev_frame_scrolling = scrolling;
            let counts = FrameCounts {
                render_ms: None,
                rows: state.frame_row_count,
                row_render_ms: state.frame_row_render_ms,
                paragraphs_painted: state.frame_paragraphs_painted,
                paragraphs_culled: state.frame_paragraphs_culled,
            };
            state.frame_row_count = 0;
            state.frame_row_render_ms = 0.0;
            state.frame_paragraphs_painted = 0;
            state.frame_paragraphs_culled = 0;
            (
                render_start,
                prepaint_start,
                prev_end,
                prev_scrolling,
                last_scroll,
                counts,
            )
        });

    counts.render_ms = match (render_start, prepaint_start) {
        (Some(r), Some(p)) => Some(p.saturating_duration_since(r).as_secs_f64() * 1000.0),
        _ => None,
    };
    let frame_start = render_start.or(prepaint_start);
    let draw_ms = frame_start.map_or(0.0, |s| {
        now.saturating_duration_since(s).as_secs_f64() * 1000.0
    });
    let post_paint_ms = match (frame_start, prev_end) {
        (Some(s), Some(prev)) => s.saturating_duration_since(prev).as_secs_f64() * 1000.0,
        _ => 0.0,
    };
    let scroll_since_prev = last_scroll.filter(|t| prev_end.is_none_or(|prev| *t >= prev));
    let scroll_lag_ms =
        scroll_since_prev.map(|t| now.saturating_duration_since(t).as_secs_f64() * 1000.0);
    let max_input_lag_ms = MAX_SCROLL_INPUT_LAG.as_secs_f64() * 1000.0;
    let prev_gap = prev_end.map(|prev| now.saturating_duration_since(prev));
    let idle_after_scroll =
        prev_scrolling && prev_gap.is_some_and(|gap| gap > MAX_SCROLL_CADENCE_GAP);
    let interval_ms = prev_end.and_then(|prev| {
        if !(prev_scrolling && last_scroll.is_some_and(|t| t >= prev)) {
            return None;
        }
        let gap = now.saturating_duration_since(prev);
        (gap <= MAX_SCROLL_CADENCE_GAP).then_some(gap.as_secs_f64() * 1000.0)
    });

    let slow_draw = draw_ms >= SLOW_RENDER_MS;
    let slow_cadence = interval_ms.is_some_and(|ms| ms >= SLOW_SCROLL_CADENCE_MS);
    let bounded_scroll_input = (!slow_cadence && !idle_after_scroll)
        .then(|| scroll_lag_ms.filter(|ms| *ms >= SLOW_RENDER_MS && *ms <= max_input_lag_ms))
        .flatten();
    if !slow_draw && !slow_cadence && bounded_scroll_input.is_none() {
        return (None, None);
    }

    let ctx_detail = detail();
    let draw_report = if slow_draw {
        record_sample_at(
            "Window",
            "draw",
            draw_ms,
            || {
                let mut out = String::new();
                counts.append_detail(&mut out, &ctx_detail);
                out
            },
            now,
        )
    } else {
        None
    };
    let cadence_report =
        if let Some(interval_ms) = interval_ms.filter(|ms| *ms >= SLOW_SCROLL_CADENCE_MS) {
            record_sample_at(
                "Window",
                "scroll_cadence",
                interval_ms,
                || {
                    let mut out = format!("draw_ms={draw_ms:.1} post_paint_ms={post_paint_ms:.1}");
                    if let Some(lag_ms) = scroll_lag_ms {
                        let _ = write!(out, " scroll_lag_ms={lag_ms:.1}");
                    }
                    counts.append_detail(&mut out, &ctx_detail);
                    out
                },
                now,
            )
        } else if let Some(lag_ms) = bounded_scroll_input {
            record_sample_at(
                "Window",
                "scroll_input",
                lag_ms,
                || {
                    let mut out = format!("draw_ms={draw_ms:.1} scroll_lag_ms={lag_ms:.1}");
                    counts.append_detail(&mut out, &ctx_detail);
                    out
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
            "draw_ms=4.0 post_paint_ms=56.0 scroll_lag_ms=0.0 rows=1 row_render_ms=1.2 channel=C0ENG"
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

        // 150ms scroll freeze (> ACTIVE_SCROLL_WINDOW 120ms, <= 2000ms) driven by a new scroll
        // event after the previous frame: must be reported!
        let t_stall = t0 + Duration::from_millis(155);
        record_scroll_activity_at(t0 + Duration::from_millis(20));
        begin_frame_prepaint_at(t_stall - Duration::from_millis(4));
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0STALL".to_owned(), t_stall);
        assert!(draw.is_none());
        let cadence = cadence.expect("150ms scroll stall must be reported by scroll_cadence");
        assert_eq!(cadence.view, "Window");
        assert_eq!(cadence.op, "scroll_cadence");
        assert!((cadence.elapsed_ms - 150.0).abs() < 0.1);
        assert_eq!(
            cadence.detail,
            "draw_ms=4.0 post_paint_ms=146.0 scroll_lag_ms=135.0 rows=0 row_render_ms=0.0 channel=C0STALL"
        );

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

    #[test]
    fn idle_to_fresh_scroll_never_false_alarms_scroll_cadence() {
        reset_for_test();
        let t0 = Instant::now();

        // Idle frame at t=0 sets prev_frame_scrolling = false.
        begin_frame_prepaint_at(t0);
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0IDLE".to_owned(), t0);
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Fresh scroll event at t=500ms, painted in 3ms (draw_ms=3ms, scroll_lag_ms=3ms):
        // must NOT measure the 500ms idle pause as a scroll_cadence stall.
        let t_scroll = t0 + Duration::from_millis(500);
        record_scroll_activity_at(t_scroll);
        begin_frame_prepaint_at(t_scroll);
        let mut called = false;
        let (draw, cadence) = finish_frame_paint_at(
            || {
                called = true;
                "channel=C0IDLE".to_owned()
            },
            t_scroll + Duration::from_millis(3),
        );
        assert!(draw.is_none());
        assert!(
            cadence.is_none(),
            "idle-to-scroll transition with 3ms lag must not emit scroll_cadence"
        );
        assert!(
            !called,
            "detail closure must stay lazy on fast fresh scroll"
        );

        // Scroll-stop settle frame (prev_frame_scrolling = true, NO new scroll event after prev):
        // must also NOT false-alarm scroll_cadence.
        let t_settle = t_scroll + Duration::from_millis(140);
        begin_frame_prepaint_at(t_settle - Duration::from_millis(3));
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0IDLE".to_owned(), t_settle);
        assert!(draw.is_none());
        assert!(
            cadence.is_none(),
            "non-scroll settle frame after scrolling stops must not emit scroll_cadence"
        );
    }

    #[test]
    fn continuous_scroll_cadence_reports_post_paint_and_paragraph_counts() {
        reset_for_test();
        let t0 = Instant::now();

        // Frame 1: actively scrolling at t=0.
        record_scroll_activity_at(t0);
        begin_frame_prepaint_at(t0);
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0PARA".to_owned(), t0);
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Frame 2: scroll event at t=5ms, prepaint at t=45ms, paint end at t=48ms
        // (elapsed_ms=48.0, draw_ms=3.0, post_paint_ms=45.0, scroll_lag_ms=43.0).
        // Below JANK_RENDER_MS (50ms), the first slow sample warms the bucket.
        record_scroll_activity_at(t0 + Duration::from_millis(5));
        begin_frame_prepaint_at(t0 + Duration::from_millis(45));
        for _ in 0..7 {
            record_paragraph_painted();
        }
        for _ in 0..19 {
            record_paragraph_culled();
        }
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0PARA".to_owned(),
            t0 + Duration::from_millis(48),
        );
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Frame 3: second 48ms continuous-scroll stall flushes immediately with exact breakdown.
        let t1 = t0 + Duration::from_millis(48);
        record_scroll_activity_at(t1 + Duration::from_millis(5));
        begin_frame_prepaint_at(t1 + Duration::from_millis(45));
        for _ in 0..5 {
            record_paragraph_painted();
        }
        for _ in 0..14 {
            record_paragraph_culled();
        }
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0PARA".to_owned(),
            t1 + Duration::from_millis(48),
        );
        assert!(draw.is_none());
        let cadence =
            cadence.expect("second 48ms continuous scroll stall must emit scroll_cadence");
        assert_eq!(cadence.view, "Window");
        assert_eq!(cadence.op, "scroll_cadence");
        assert_eq!(cadence.slow_count, 2);
        assert!((cadence.elapsed_ms - 48.0).abs() < 0.1);
        assert_eq!(
            cadence.detail,
            "draw_ms=3.0 post_paint_ms=45.0 scroll_lag_ms=43.0 rows=0 row_render_ms=0.0 para_painted=5 para_culled=14 channel=C0PARA"
        );
    }

    #[test]
    fn slow_first_frame_scroll_input_lag_is_still_caught() {
        reset_for_test();
        let t0 = Instant::now();

        // Idle frame at t=0.
        begin_frame_prepaint_at(t0);
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0LAG".to_owned(), t0);
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // First scroll after idle at t=500ms, painted at t=545ms (scroll_lag_ms=45ms, draw_ms=3ms):
        // buffered as sample #1 (< JANK_RENDER_MS).
        record_scroll_activity_at(t0 + Duration::from_millis(500));
        begin_frame_prepaint_at(t0 + Duration::from_millis(542));
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0LAG".to_owned(),
            t0 + Duration::from_millis(545),
        );
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Return to idle at t=1000ms (no new scroll event -> prev_frame_scrolling = false).
        begin_frame_prepaint_at(t0 + Duration::from_millis(997));
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0LAG".to_owned(),
            t0 + Duration::from_millis(1000),
        );
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Second slow first-frame scroll after idle (scroll_lag_ms=45ms, draw_ms=3ms) flushes!
        record_scroll_activity_at(t0 + Duration::from_millis(1500));
        begin_frame_prepaint_at(t0 + Duration::from_millis(1542));
        record_paragraph_painted();
        record_paragraph_culled();
        record_paragraph_culled();
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0LAG".to_owned(),
            t0 + Duration::from_millis(1545),
        );
        assert!(draw.is_none());
        let lag = cadence.expect("slow first-frame scroll input lag must be reported");
        assert_eq!(lag.view, "Window");
        assert_eq!(lag.op, "scroll_input");
        assert_eq!(lag.slow_count, 2);
        assert!((lag.elapsed_ms - 45.0).abs() < 0.1);
        assert_eq!(
            lag.detail,
            "draw_ms=3.0 scroll_lag_ms=45.0 rows=0 row_render_ms=0.0 para_painted=1 para_culled=2 channel=C0LAG"
        );

        // Severe (>= 50ms) first-frame input lag after cooldown reports immediately on sample #1.
        reset_for_test();
        let t_sev = Instant::now();
        begin_frame_prepaint_at(t_sev);
        let _ = finish_frame_paint_at(String::new, t_sev);
        record_scroll_activity_at(t_sev + Duration::from_millis(500));
        begin_frame_prepaint_at(t_sev + Duration::from_millis(552));
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0LAG".to_owned(),
            t_sev + Duration::from_millis(555),
        );
        assert!(draw.is_none());
        let lag = cadence.expect("severe 55ms first-frame scroll lag must report immediately");
        assert_eq!(lag.view, "Window");
        assert_eq!(lag.op, "scroll_input");
        assert_eq!(lag.slow_count, 1);
        assert!((lag.elapsed_ms - 55.0).abs() < 0.1);
        assert_eq!(
            lag.detail,
            "draw_ms=3.0 scroll_lag_ms=55.0 rows=0 row_render_ms=0.0 channel=C0LAG"
        );
    }

    #[test]
    fn frame_draw_includes_and_resets_paragraph_counts() {
        reset_for_test();
        let t0 = Instant::now();

        begin_frame_prepaint_at(t0);
        record_paragraph_painted();
        record_paragraph_painted();
        record_paragraph_culled();
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0DRAW".to_owned(),
            t0 + Duration::from_millis(60),
        );
        let draw = draw.expect("60ms draw must report immediately");
        assert_eq!(
            draw.detail,
            "rows=0 row_render_ms=0.0 para_painted=2 para_culled=1 channel=C0DRAW"
        );
        assert!(cadence.is_none());

        // Subsequent frame after cooldown with zero paragraph activity must not leak prior counts.
        let t1 = t0 + LOG_COOLDOWN + Duration::from_millis(100);
        begin_frame_prepaint_at(t1);
        let (draw, _) = finish_frame_paint_at(
            || "channel=C0DRAW".to_owned(),
            t1 + Duration::from_millis(60),
        );
        let draw = draw.expect("60ms draw after cooldown must report");
        assert_eq!(draw.detail, "rows=0 row_render_ms=0.0 channel=C0DRAW");
    }

    #[test]
    fn stale_scroll_event_from_idle_or_popout_never_fires_scroll_input() {
        reset_for_test();
        let t0 = Instant::now();

        // 1. Frame while idle, followed by a scroll event that does not repaint the main window
        //    (e.g. clamped top/bottom edge or popout scroll), then an unrelated repaint 5s later.
        begin_frame_prepaint_at(t0);
        assert_eq!(
            finish_frame_paint_at(String::new, t0 + Duration::from_millis(2)),
            (None, None)
        );
        record_scroll_activity_at(t0 + Duration::from_millis(10));
        let t_later = t0 + Duration::from_secs(5);
        begin_frame_prepaint_at(t_later);
        assert_eq!(
            finish_frame_paint_at(String::new, t_later + Duration::from_millis(3)),
            (None, None),
            "stale scroll timestamp (> MAX_SCROLL_INPUT_LAG) must not emit bogus scroll_input"
        );

        // 2. Actively scrolling frame followed by > MAX_SCROLL_CADENCE_GAP idle pause and a fresh
        //    scroll event must not bypass MAX_SCROLL_CADENCE_GAP via scroll_input fallback.
        let t_s1 = t_later + Duration::from_secs(1);
        record_scroll_activity_at(t_s1);
        begin_frame_prepaint_at(t_s1);
        assert_eq!(
            finish_frame_paint_at(String::new, t_s1 + Duration::from_millis(2)),
            (None, None)
        );
        let t_s2 = t_s1 + MAX_SCROLL_CADENCE_GAP + Duration::from_millis(200);
        record_scroll_activity_at(t_s2);
        begin_frame_prepaint_at(t_s2 + Duration::from_millis(60));
        assert_eq!(
            finish_frame_paint_at(String::new, t_s2 + Duration::from_millis(63)),
            (None, None),
            "post-idle gap > MAX_SCROLL_CADENCE_GAP must not fall through to scroll_input"
        );
    }

    #[test]
    fn frame_render_tracks_render_ms_and_excludes_it_from_post_paint_ms() {
        reset_for_test();
        let t0 = Instant::now();
        record_scroll_activity_at(t0);

        // Frame 1 establishes `last_frame_end` at t0 + 5ms.
        begin_frame_render_at(t0);
        begin_frame_prepaint_at(t0 + Duration::from_millis(2));
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0REND".to_owned(),
            t0 + Duration::from_millis(5),
        );
        assert!(draw.is_none());
        assert!(cadence.is_none());

        // Frame 2: 40ms post-paint gap, 12ms render+layout, 8ms prepaint+paint ->
        // interval_ms=60.0, draw_ms=20.0 (< SLOW_RENDER_MS), post_paint_ms=40.0, render_ms=12.0.
        let t_render = t0 + Duration::from_millis(45);
        let t_prepaint = t0 + Duration::from_millis(57);
        let t_end = t0 + Duration::from_millis(65);
        record_scroll_activity_at(t_end);
        begin_frame_render_at(t_render);
        begin_frame_prepaint_at(t_prepaint);
        record_list_row_render(1.5);
        let (draw, cadence) = finish_frame_paint_at(|| "channel=C0REND".to_owned(), t_end);
        assert!(draw.is_none(), "20ms draw must not fire Window/draw");
        let cadence = cadence.expect("60ms scroll cadence stall must report immediately");
        assert_eq!(cadence.view, "Window");
        assert_eq!(cadence.op, "scroll_cadence");
        assert!((cadence.elapsed_ms - 60.0).abs() < 0.1);
        assert_eq!(
            cadence.detail,
            "draw_ms=20.0 post_paint_ms=40.0 scroll_lag_ms=0.0 render_ms=12.0 rows=1 row_render_ms=1.5 channel=C0REND"
        );
    }

    #[test]
    fn slow_render_phase_triggers_window_draw_with_render_ms() {
        reset_for_test();
        let t0 = Instant::now();

        // 45ms render+layout + 10ms prepaint+paint = 55ms draw (>= JANK_RENDER_MS),
        // even though prepaint+paint alone is only 10ms.
        begin_frame_render_at(t0);
        begin_frame_prepaint_at(t0 + Duration::from_millis(45));
        record_list_row_render(2.5);
        record_list_row_render(3.5);
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0SLOWREND".to_owned(),
            t0 + Duration::from_millis(55),
        );
        let draw = draw.expect("55ms render+paint frame must fire Window/draw immediately");
        assert_eq!(draw.view, "Window");
        assert_eq!(draw.op, "draw");
        assert!((draw.elapsed_ms - 55.0).abs() < 0.1);
        assert_eq!(
            draw.detail,
            "render_ms=45.0 rows=2 row_render_ms=6.0 channel=C0SLOWREND"
        );
        assert!(cadence.is_none());
    }

    #[test]
    fn begin_frame_render_resets_stale_prepaint_and_counts() {
        reset_for_test();
        let t0 = Instant::now();

        // Aborted frame that never reached finish_frame_paint.
        begin_frame_render_at(t0);
        begin_frame_prepaint_at(t0 + Duration::from_millis(3));
        record_list_row_render(9.0);
        record_paragraph_painted();

        // Subsequent frame overwrites render_start, clears stale prepaint_start and counters.
        let t1 = t0 + Duration::from_millis(100);
        begin_frame_render_at(t1);
        begin_frame_prepaint_at(t1 + Duration::from_millis(20));
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0FRESH".to_owned(),
            t1 + Duration::from_millis(60),
        );
        let draw = draw.expect("60ms fresh frame must fire Window/draw immediately");
        assert!((draw.elapsed_ms - 60.0).abs() < 0.1);
        assert_eq!(
            draw.detail,
            "render_ms=20.0 rows=0 row_render_ms=0.0 channel=C0FRESH"
        );
        assert!(cadence.is_none());
    }

    #[test]
    fn render_without_prepaint_omits_render_ms() {
        reset_for_test();
        let t0 = Instant::now();

        begin_frame_render_at(t0);
        let (draw, cadence) = finish_frame_paint_at(
            || "channel=C0NOPREPAINT".to_owned(),
            t0 + Duration::from_millis(60),
        );
        let draw = draw.expect("60ms render-only frame must fire Window/draw immediately");
        assert!((draw.elapsed_ms - 60.0).abs() < 0.1);
        assert_eq!(draw.detail, "rows=0 row_render_ms=0.0 channel=C0NOPREPAINT");
        assert!(cadence.is_none());
    }

    #[gpui_kit::gpui::test]
    fn capture_scroll_activity_records_in_capture_phase_before_child_stops_propagation(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;
        use std::rc::Rc;

        use gpui::{
            Context, ParentElement as _, Render, ScrollDelta, Styled as _, TouchPhase, canvas, div,
            point, px,
        };

        struct PerfResetGuard;
        impl Drop for PerfResetGuard {
            fn drop(&mut self) {
                reset_for_test();
            }
        }

        struct ScrollCaptureHost {
            child_captured: Rc<Cell<bool>>,
        }

        impl Render for ScrollCaptureHost {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let child_captured = self.child_captured.clone();
                div().size_full().child(capture_scroll_activity(
                    div().w(px(200.)).h(px(200.)).child(
                        canvas(
                            |_, _, _| {},
                            move |_, _, window, _| {
                                window.on_mouse_event(move |_: &ScrollEvent, phase, _, cx| {
                                    if phase == DispatchPhase::Capture {
                                        child_captured.set(true);
                                        cx.stop_propagation();
                                    }
                                });
                            },
                        )
                        .size_full(),
                    ),
                ))
            }
        }

        reset_for_test();
        let _guard = PerfResetGuard;

        let child_captured = Rc::new(Cell::new(false));
        let (_view, vcx) = cx.add_window_view({
            let child_captured = child_captured.clone();
            move |_, _| ScrollCaptureHost { child_captured }
        });

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let inside = point(px(100.), px(100.));
        assert!(!is_actively_scrolling());

        // Non-zero scroll inside bounds records activity before child stops propagation, and
        // still forwards the event to the child.
        vcx.simulate_event(ScrollEvent {
            position: inside,
            delta: ScrollDelta::Pixels(point(px(0.), px(-40.))),
            touch_phase: TouchPhase::Moved,
            ..Default::default()
        });
        assert!(
            is_actively_scrolling(),
            "capture_scroll_activity must record activity before child stops propagation"
        );
        assert!(
            child_captured.get(),
            "capture_scroll_activity must not stop propagation to child"
        );

        // Zero-delta scroll inside bounds does not record scroll activity.
        reset_for_test();
        child_captured.set(false);
        vcx.simulate_event(ScrollEvent {
            position: inside,
            delta: ScrollDelta::Pixels(Point::default()),
            touch_phase: TouchPhase::Ended,
            ..Default::default()
        });
        assert!(
            !is_actively_scrolling(),
            "zero-delta scroll event must not record scroll activity"
        );
        assert!(child_captured.get());

        // Non-zero scroll outside wrapped bounds does not record scroll activity.
        reset_for_test();
        vcx.simulate_event(ScrollEvent {
            position: point(px(250.), px(250.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-40.))),
            touch_phase: TouchPhase::Moved,
            ..Default::default()
        });
        assert!(
            !is_actively_scrolling(),
            "scroll outside wrapped bounds must not record scroll activity"
        );
    }
}
