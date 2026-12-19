//! Selectable message paragraphs participating in the window text-selection layer.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::base::{
    GlobalState, TextSelection, TextSelectionHandle, TextSelectionRegistration, TextSelectionRun,
    TextSelectionScopeId,
};
use gpui_kit::gpui::{
    App, BorderStyle, Bounds, Corners, CursorStyle, DispatchPhase, Edges, Element, ElementId,
    EntityId, Global, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, LongPressEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollEvent, SharedString, StyledText,
    Subscription, TextLayout, TextRun, TouchPhase, TransformationMatrix, Window, WindowId, px,
    size, transparent_black,
};

use super::render::{RunTheme, UNRESOLVED_MENTION_PLACEHOLDER};
use super::{APP_ICON, APP_ICON_SLOT, LinkHandler, LinkTarget, route_link};
use crate::hover_card::{self, LinkTrigger, Trigger};
use unicode_segmentation::UnicodeSegmentation as _;

/// Stable identifier for a window pane whose text selection stays isolated from sibling panes
/// (e.g. the main chat column vs the right-hand thread panel).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct SelectionPaneId(u64);

impl SelectionPaneId {
    /// Allocates a process-unique pane identifier.
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

struct PendingRun {
    text: SharedString,
    layout: TextLayout,
    bounds: Bounds<Pixels>,
    document_order: u64,
}

struct PaneParagraphEntry {
    pane: SelectionPaneId,
    handle: TextSelectionHandle,
    hitbox: Hitbox,
    bounds: Bounds<Pixels>,
    document_order: u64,
    alive: Weak<()>,
    /// Deferred run geometry staged when painting with no active selection; flushed to
    /// `handle.update_runs` on left mouse-down / long-press before `TextSelectionLayer` reads runs.
    pending_run: Option<PendingRun>,
}

struct PaneHitboxEntry {
    depth: usize,
    hitbox: Hitbox,
    last_seen_gen: u64,
}

const INITIAL_PRUNE_THRESHOLD: usize = 256;

struct WindowPaneSelection {
    active_pane: SelectionPaneId,
    inactive_scope: TextSelectionScopeId,
    entries: HashMap<EntityId, PaneParagraphEntry>,
    /// Per-pane `(nesting_depth, hitbox, last_seen_gen)` recorded during prepaint so a nested
    /// [`with_selection_pane`] never lets its outer ancestor steal activation on capture, and
    /// closed ephemeral panes (e.g. `ImageViewer`) are pruned once they stop prepainting.
    pane_hitboxes: HashMap<SelectionPaneId, PaneHitboxEntry>,
    /// Panes that currently hold at least one staged [`PendingRun`] awaiting lazy flush.
    pending_panes: Vec<SelectionPaneId>,
    prepaint_gen: u64,
    in_prepaint: bool,
    cached_has_selection: Option<(u64, bool)>,
    next_prune_at: usize,
}

impl WindowPaneSelection {
    fn new() -> Self {
        Self {
            active_pane: SelectionPaneId::default(),
            inactive_scope: TextSelectionScopeId::new(),
            entries: HashMap::new(),
            pane_hitboxes: HashMap::new(),
            pending_panes: Vec::new(),
            prepaint_gen: 0,
            in_prepaint: false,
            cached_has_selection: None,
            next_prune_at: INITIAL_PRUNE_THRESHOLD,
        }
    }

    fn maybe_prune(&mut self) -> bool {
        if self.entries.len() >= self.next_prune_at {
            self.prune_now();
            return true;
        }
        false
    }

    fn prune_stale_pane_hitboxes(&mut self) {
        let current_gen = self.prepaint_gen;
        self.pane_hitboxes
            .retain(|_, entry| entry.last_seen_gen == current_gen);
    }

    fn prune_now(&mut self) {
        self.entries
            .retain(|_, entry| entry.alive.upgrade().is_some());
        if !self.pending_panes.is_empty() {
            self.pending_panes.retain(|&pane| {
                self.entries
                    .values()
                    .any(|entry| entry.pane == pane && entry.pending_run.is_some())
            });
        }
        if !self.in_prepaint {
            self.prune_stale_pane_hitboxes();
        }
        self.next_prune_at = (self.entries.len().saturating_mul(2)).max(INITIAL_PRUNE_THRESHOLD);
    }
}

/// Tracks which pane owns the window's active default selection scope.
///
/// `gpui-component`'s `RootPlugin::prepare` unconditionally activates `TextSelectionScopeId::default()`
/// on every draw whenever no modal dialog or sheet is open, so custom scopes cannot stay active
/// across frames. Instead, only the active pane's paragraphs register in `default()`; sibling panes
/// register in `inactive_scope`, and left-clicking in another pane swaps their registrations during
/// mouse-down capture (before `TextSelectionLayer` starts selecting on bubble).
#[derive(Default)]
struct PaneSelectionRegistry {
    stacks: HashMap<WindowId, Vec<SelectionPaneId>>,
    windows: HashMap<WindowId, WindowPaneSelection>,
}

impl Global for PaneSelectionRegistry {}

fn push_selection_pane(window_id: WindowId, pane: SelectionPaneId, cx: &mut App) {
    if !cx.has_global::<PaneSelectionRegistry>() {
        cx.set_global(PaneSelectionRegistry::default());
    }
    cx.global_mut::<PaneSelectionRegistry>()
        .stacks
        .entry(window_id)
        .or_default()
        .push(pane);
}

fn pop_selection_pane(window_id: WindowId, cx: &mut App) {
    let stacks = &mut cx.global_mut::<PaneSelectionRegistry>().stacks;
    if stacks.get_mut(&window_id).is_some_and(|stack| {
        stack.pop();
        stack.is_empty()
    }) {
        stacks.remove(&window_id);
    }
}

fn with_pane_stack<T>(
    window_id: WindowId,
    pane: SelectionPaneId,
    cx: &mut App,
    f: impl FnOnce(&mut App) -> T,
) -> T {
    push_selection_pane(window_id, pane, cx);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(cx)));
    pop_selection_pane(window_id, cx);
    match result {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn ensure_window_selection(window_id: WindowId, cx: &mut App) {
    if !cx.has_global::<PaneSelectionRegistry>() {
        cx.set_global(PaneSelectionRegistry::default());
    }
    let is_new = !cx
        .global::<PaneSelectionRegistry>()
        .windows
        .contains_key(&window_id);
    if is_new {
        let live: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
        let registry = cx.global_mut::<PaneSelectionRegistry>();
        registry
            .windows
            .retain(|id, _| *id == window_id || live.contains(id));
        registry
            .stacks
            .retain(|id, _| *id == window_id || live.contains(id));
        registry
            .windows
            .entry(window_id)
            .or_insert_with(WindowPaneSelection::new);
    }
}

fn record_pane_hitbox(window_id: WindowId, pane: SelectionPaneId, hitbox: Hitbox, cx: &mut App) {
    ensure_window_selection(window_id, cx);
    let registry = cx.global_mut::<PaneSelectionRegistry>();
    let depth = registry.stacks.get(&window_id).map_or(0, Vec::len);
    if let Some(win) = registry.windows.get_mut(&window_id) {
        if !win.in_prepaint {
            win.in_prepaint = true;
            win.prepaint_gen = win.prepaint_gen.wrapping_add(1);
            win.cached_has_selection = None;
        }
        let last_seen_gen = win.prepaint_gen;
        win.pane_hitboxes.insert(
            pane,
            PaneHitboxEntry {
                depth,
                hitbox,
                last_seen_gen,
            },
        );
    }
}

fn finish_pane_prepaint(window_id: WindowId, cx: &mut App) {
    if cx.has_global::<PaneSelectionRegistry>()
        && let Some(win) = cx
            .global_mut::<PaneSelectionRegistry>()
            .windows
            .get_mut(&window_id)
        && win.in_prepaint
    {
        win.in_prepaint = false;
        win.cached_has_selection = None;
        win.prune_stale_pane_hitboxes();
    }
}

/// Checks `TextSelection::has_selection` at most once per prepaint frame while inside a
/// [`with_selection_pane`] pass so culling `C` off-screen paragraphs stays `O(V + C)` instead of
/// `O(C * V)`.
fn window_has_selection_cached(window: &mut Window, cx: &mut App) -> bool {
    let window_id = window.window_handle().window_id();
    let active_gen = cx
        .try_global::<PaneSelectionRegistry>()
        .and_then(|reg| reg.windows.get(&window_id))
        .filter(|win| win.in_prepaint)
        .map(|win| (win.prepaint_gen, win.cached_has_selection));
    if let Some((cur_gen, Some((cached_gen, has)))) = active_gen
        && cached_gen == cur_gen
    {
        return has;
    }
    let has = TextSelection::has_selection(window, cx);
    if let Some((cur_gen, _)) = active_gen
        && let Some(win) = cx
            .global_mut::<PaneSelectionRegistry>()
            .windows
            .get_mut(&window_id)
    {
        win.cached_has_selection = Some((cur_gen, has));
    }
    has
}

#[allow(clippy::too_many_arguments)]
fn register_pane_paragraph(
    handle: &TextSelectionHandle,
    hitbox: &Hitbox,
    bounds: Bounds<Pixels>,
    document_order: u64,
    alive: &Rc<()>,
    pending_run: Option<PendingRun>,
    window: &Window,
    cx: &mut App,
) -> Option<TextSelectionScopeId> {
    if !cx.has_global::<PaneSelectionRegistry>() {
        return None;
    }
    let window_id = window.window_handle().window_id();
    let pane = cx
        .global::<PaneSelectionRegistry>()
        .stacks
        .get(&window_id)
        .and_then(|stack| stack.last().copied())?;
    ensure_window_selection(window_id, cx);
    let registry = cx.global_mut::<PaneSelectionRegistry>();
    let win = registry
        .windows
        .entry(window_id)
        .or_insert_with(WindowPaneSelection::new);
    win.maybe_prune();
    if pending_run.is_some() && !win.pending_panes.contains(&pane) {
        win.pending_panes.push(pane);
    }
    win.entries.insert(
        handle.entity_id(),
        PaneParagraphEntry {
            pane,
            handle: handle.clone(),
            hitbox: hitbox.clone(),
            bounds,
            document_order,
            alive: Rc::downgrade(alive),
            pending_run,
        },
    );
    Some(if pane == win.active_pane {
        TextSelectionScopeId::default()
    } else {
        win.inactive_scope
    })
}

#[cfg(test)]
thread_local! {
    static EAGER_UPDATE_RUNS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_eager_update_runs_for_test() {
    EAGER_UPDATE_RUNS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn eager_update_runs_for_test() -> usize {
    EAGER_UPDATE_RUNS.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn pending_pane_run_count_for_test(window: &Window, cx: &App) -> usize {
    let window_id = window.window_handle().window_id();
    cx.try_global::<PaneSelectionRegistry>()
        .and_then(|reg| reg.windows.get(&window_id))
        .map_or(0, |win| {
            win.entries
                .values()
                .filter(|entry| entry.pending_run.is_some() && entry.alive.upgrade().is_some())
                .count()
        })
}

fn pane_has_pending_runs(window_id: WindowId, pane: SelectionPaneId, cx: &App) -> bool {
    cx.try_global::<PaneSelectionRegistry>()
        .and_then(|reg| reg.windows.get(&window_id))
        .is_some_and(|win| win.pending_panes.contains(&pane))
}

/// Flushes any staged `PendingRun` geometry for `pane` into each live participant's
/// `TextSelectionHandle` before `TextSelectionLayer` handles a mouse-down or long-press.
fn flush_pending_pane_runs(pane: SelectionPaneId, window: &Window, cx: &mut App) {
    if !cx.has_global::<PaneSelectionRegistry>() {
        return;
    }
    let window_id = window.window_handle().window_id();
    let pending: Vec<(TextSelectionHandle, PendingRun)> = {
        let registry = cx.global_mut::<PaneSelectionRegistry>();
        let Some(win) = registry.windows.get_mut(&window_id) else {
            return;
        };
        if !win.pending_panes.contains(&pane) {
            return;
        }
        win.pending_panes.retain(|&p| p != pane);
        win.entries
            .values_mut()
            .filter(|entry| entry.pane == pane)
            .filter_map(|entry| {
                let run = entry.pending_run.take()?;
                entry.alive.upgrade().map(|_| (entry.handle.clone(), run))
            })
            .collect()
    };
    for (handle, run) in pending {
        let _ = handle.update_runs(
            &[TextSelectionRun::new(run.text, run.layout, run.bounds)
                .with_document_order(run.document_order)],
            cx,
        );
    }
}

fn activate_selection_pane(pane: SelectionPaneId, window: &mut Window, cx: &mut App) {
    let window_id = window.window_handle().window_id();
    ensure_window_selection(window_id, cx);
    let updates = {
        let registry = cx.global_mut::<PaneSelectionRegistry>();
        let win = registry
            .windows
            .entry(window_id)
            .or_insert_with(WindowPaneSelection::new);
        // When selection panes are nested, capture-phase fires outer-to-inner; let the innermost
        // hovered pane own activation so an outer ancestor never clears the inner pane's selection.
        if let Some(my_depth) = win.pane_hitboxes.get(&pane).map(|entry| entry.depth)
            && win.pane_hitboxes.iter().any(|(&other, other_entry)| {
                other != pane
                    && other_entry.depth > my_depth
                    && other_entry.hitbox.is_hovered(window)
            })
        {
            return;
        }
        if win.active_pane == pane {
            return;
        }
        let previous = win.active_pane;
        win.active_pane = pane;
        win.prune_now();
        let inactive = win.inactive_scope;
        win.entries
            .values()
            .filter(|entry| entry.pane == pane || entry.pane == previous)
            .map(|entry| {
                let scope = if entry.pane == pane {
                    TextSelectionScopeId::default()
                } else {
                    inactive
                };
                (
                    entry.handle.clone(),
                    entry.hitbox.clone(),
                    entry.bounds,
                    entry.document_order,
                    scope,
                )
            })
            .collect::<Vec<_>>()
    };
    TextSelection::clear(window, cx);
    for (handle, hitbox, bounds, document_order, scope) in updates {
        let registration = TextSelectionRegistration::new(hitbox, bounds)
            .with_document_order(document_order)
            .with_text_bounds(vec![bounds])
            .with_scope(scope);
        handle.register(registration, window, cx);
    }
    window.refresh();
}

struct SelectionPaneMarker<E> {
    pane: SelectionPaneId,
    element: E,
}

impl<E: Element> Element for SelectionPaneMarker<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.element.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.element.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let window_id = window.window_handle().window_id();
        with_pane_stack(window_id, self.pane, cx, |cx| {
            self.element.request_layout(id, inspector_id, window, cx)
        })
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
        let window_id = window.window_handle().window_id();
        let pane_hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        with_pane_stack(window_id, self.pane, cx, |cx| {
            record_pane_hitbox(window_id, self.pane, pane_hitbox, cx);
            self.element
                .prepaint(id, inspector_id, bounds, request_layout, window, cx)
        })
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
        let window_id = window.window_handle().window_id();
        finish_pane_prepaint(window_id, cx);
        with_pane_stack(window_id, self.pane, cx, |cx| {
            self.element.paint(
                id,
                inspector_id,
                bounds,
                request_layout,
                prepaint,
                window,
                cx,
            );
        });
        let pane = self.pane;
        if pane_has_pending_runs(window_id, pane, cx) {
            window.on_mouse_event(move |event: &LongPressEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture
                    && event.phase == TouchPhase::Started
                    && bounds.contains(&event.start_position)
                {
                    flush_pending_pane_runs(pane, window, cx);
                }
            });
        }
    }
}

/// Isolates window text selection inside `el` to `pane`, activating `pane` on left mouse-down
/// inside its bounds (capture phase, before `TextSelectionLayer` begins selection on bubble).
pub(crate) fn with_selection_pane<E>(pane: SelectionPaneId, el: E) -> impl IntoElement
where
    E: InteractiveElement + IntoElement,
{
    let element = el
        .capture_any_mouse_down(move |event, window, cx| {
            if event.button == MouseButton::Left {
                flush_pending_pane_runs(pane, window, cx);
                activate_selection_pane(pane, window, cx);
            }
        })
        .into_element();
    SelectionPaneMarker { pane, element }
}

/// One paragraph of message-body text that participates in the window text selection: a
/// [`StyledText`] with styled runs whose link ranges stay clickable (see
/// gpui-base's `SelectableText` for the plain-run original, and its `PlainSelectableText`
/// test element for this registration pattern).
pub(super) struct SelectableParagraph {
    pub(super) id: ElementId,
    pub(super) text: SharedString,
    pub(super) styled: StyledText,
    pub(super) links: Vec<(Range<usize>, LinkTarget)>,
    pub(super) handler: Option<LinkHandler>,
    pub(super) document_order: u64,
    pub(super) selection: Hsla,
    pub(super) link: Hsla,
    pub(super) muted: Hsla,
    /// Inline code spans and their fill color, rendered as a single rounded bordered pill
    /// matching Slack's `.c-mrkdwn__code` (kept out of `washes` so fill and border share exact
    /// geometry with no top/bottom overflow or side gap).
    pub(super) code: Vec<(Range<usize>, Hsla)>,
    /// True when this paragraph is the body of a fenced code block (```` ```...``` ````), so
    /// triple-clicking selects the entire code block across all lines.
    pub(super) is_code_block: bool,
    /// True when this paragraph is a multi-line code snippet chunk, so triple-clicking selects
    /// only the `\n`-delimited line under the pointer rather than the whole chunk.
    pub(super) triple_click_line: bool,
    /// Non-code run backgrounds (mentions, app chips), painted under the selection: as
    /// run backgrounds GPUI paints them with the text, over the highlight.
    pub(super) washes: Vec<(Range<usize>, Hsla)>,
    pub(super) code_border: Hsla,
    /// App chips' icon slots ([`APP_ICON_SLOT`]): text offsets the icons are painted at.
    pub(super) icons: Vec<usize>,
    /// Visual-only placeholder byte ranges (e.g. app-chip icon slots and unresolved-mention pills)
    /// omitted from copied text.
    pub(super) omitted: Vec<Range<usize>>,
}

/// Character index and window position recorded on link mouse-down so drags do not open links.
pub(super) type LinkMouseDown = Rc<Cell<Option<(usize, Point<Pixels>)>>>;

/// What one paragraph keeps between frames: its selection handle (and the subscription
/// that redraws the window when a drag moves its selection), any bounded local selection
/// (multi-click inside inline code or a fenced code block), the cached projected text for
/// window drags, the link it hovers, the link a press started in, and its key for
/// member-hover-card reports.
pub(super) struct ParagraphState {
    pub(super) handle: TextSelectionHandle,
    pub(super) local_range: Rc<RefCell<Option<Range<usize>>>>,
    pub(super) projected: Rc<RefCell<String>>,
    pub(super) hovered_link: Rc<Cell<Option<usize>>>,
    pub(super) mouse_down: LinkMouseDown,
    /// This paragraph's key in hover-card trigger reports (stable across frames).
    pub(super) hover_key: SharedString,
    /// Liveness token weakly observed by `PaneSelectionRegistry` so dropped paragraphs are pruned.
    pub(super) alive: Rc<()>,
    pub(super) _refresh: Subscription,
}

/// Per-frame state passed from [`SelectableParagraph::prepaint`] to [`SelectableParagraph::paint`]
/// when the paragraph is visible in the current content mask or participating in an active window
/// text selection.
pub(super) struct PreparedParagraph {
    handle: TextSelectionHandle,
    hitbox: Hitbox,
    layout: TextLayout,
    local_range: Rc<RefCell<Option<Range<usize>>>>,
    projected: Rc<RefCell<String>>,
    hovered_link: Rc<Cell<Option<usize>>>,
    mouse_down: LinkMouseDown,
    hover_key: SharedString,
    visible: bool,
    has_selection: bool,
    in_pane: bool,
}

impl SelectableParagraph {
    pub(super) fn new(
        id: ElementId,
        text: SharedString,
        mut runs: Vec<TextRun>,
        links: Vec<(Range<usize>, LinkTarget)>,
        document_order: u64,
        theme: &RunTheme,
    ) -> Self {
        // Inline code is the inline-code run with a wash; code blocks carry no run
        // background. An app chip's icon slot is its own run on the link wash.
        let mut code: Vec<(Range<usize>, Hsla)> = Vec::new();
        let mut washes = Vec::new();
        let mut icons = Vec::new();
        let mut omitted = Vec::new();
        let mut at = 0;
        for run in &mut runs {
            let span = at..at + run.len;
            at = span.end;
            let Some(wash) = run.background_color.take() else {
                continue;
            };
            if wash == theme.link_wash && text.get(span.clone()) == Some(APP_ICON_SLOT) {
                icons.push(span.start);
                omitted.push(span.clone());
            } else if wash == theme.unresolved_mention_wash
                && text.get(span.clone()) == Some(UNRESOLVED_MENTION_PLACEHOLDER)
            {
                omitted.push(span.clone());
            }
            if run.font.family == theme.code_font.family {
                merge_adjacent_wash(&mut code, span, wash);
                continue;
            }
            merge_adjacent_wash(&mut washes, span, wash);
        }
        Self {
            code,
            is_code_block: false,
            triple_click_line: false,
            washes,
            icons,
            omitted,
            code_border: theme.foreground.opacity(0.13),
            styled: StyledText::new(text.clone()).with_runs(runs),
            id,
            text,
            links,
            handler: theme.links.clone(),
            document_order,
            selection: theme.selection,
            link: theme.link,
            muted: theme.muted,
        }
    }

    pub(super) fn with_code_block(mut self) -> Self {
        self.is_code_block = true;
        self
    }

    pub(super) fn with_line_triple_click(mut self) -> Self {
        self.triple_click_line = true;
        self
    }

    /// The line-box quads a range covers: one per wrapped line between its ends (gpui-base's
    /// own selection painting, replicated because it is private there).
    fn span_quads(
        start: Point<Pixels>,
        end: Point<Pixels>,
        bounds: Bounds<Pixels>,
        line_height: Pixels,
    ) -> Vec<Bounds<Pixels>> {
        if start.y == end.y {
            return vec![Bounds::from_corners(
                start,
                Point::new(end.x, end.y + line_height),
            )];
        }
        let mut quads = vec![Bounds::from_corners(
            start,
            Point::new(bounds.right(), start.y + line_height),
        )];
        if end.y > start.y + line_height {
            quads.push(Bounds::from_corners(
                Point::new(bounds.left(), start.y + line_height),
                Point::new(bounds.right(), end.y),
            ));
        }
        quads.push(Bounds::from_corners(
            Point::new(bounds.left(), end.y),
            Point::new(end.x, end.y + line_height),
        ));
        quads
    }

    /// Slack's inline-code pill: a single rounded quad carrying both the fill and the 1px 13%
    /// foreground ring with 3px corners, slightly wider than the glyphs and inset 1px from the
    /// line box so the fill never pokes outside the border.
    fn paint_code_box(&self, pills: &[Bounds<Pixels>], wash: Hsla, window: &mut Window) {
        for &pill in pills {
            window.paint_quad(PaintQuad {
                bounds: pill,
                background: wash.into(),
                corner_radii: Corners::all(px(3.)),
                border_widths: Edges::all(px(1.)),
                border_color: self.code_border,
                border_style: BorderStyle::default(),
            });
        }
    }

    /// An app chip's icon in its slot at `ix`, centered on the line in the link color. Slack
    /// draws the app's own glyph (Jira's mark); the bundled link glyph stands in for it.
    fn paint_app_icon(
        &self,
        layout: &TextLayout,
        ix: usize,
        mask: Bounds<Pixels>,
        window: &mut Window,
        cx: &App,
    ) {
        let Some(at) = layout.position_for_index(ix) else {
            return;
        };
        let side = px(APP_ICON);
        let bounds = Bounds::new(
            Point::new(at.x + px(1.), at.y + (layout.line_height() - side) / 2.),
            gpui_kit::gpui::Size::new(side, side),
        );
        if !bounds.intersects(&mask) {
            return;
        }
        let icon = IconName::Link.path();
        if let Err(e) = window.paint_svg(
            bounds,
            icon.clone(),
            None,
            TransformationMatrix::unit(),
            self.link,
            cx,
        ) {
            tracing::warn!(icon = %icon, error = %e, "could not paint icon");
        }
    }

    /// A run wash under the text (mention pill or app chip), with Slack's 3px rounded corners
    /// and subtle horizontal padding (`.c-member_slug--link`, `.c-member_slug--mention`).
    fn paint_wash(
        &self,
        layout: &TextLayout,
        range: Range<usize>,
        wash: Hsla,
        mask: Bounds<Pixels>,
        window: &mut Window,
    ) {
        for bounds in self.range_quads(layout, range) {
            let pill = Bounds::new(
                Point::new(bounds.origin.x - px(1.5), bounds.origin.y + px(1.)),
                gpui_kit::gpui::Size::new(
                    bounds.size.width + px(3.),
                    (bounds.size.height - px(2.)).max(px(1.)),
                ),
            );
            if !pill.intersects(&mask) {
                continue;
            }
            window.paint_quad(PaintQuad {
                bounds: pill,
                background: wash.into(),
                corner_radii: Corners::all(px(3.)),
                border_widths: Edges::default(),
                border_color: transparent_black(),
                border_style: BorderStyle::default(),
            });
        }
    }

    /// The boxes a text range covers, one per wrapped line, each ending where that line's
    /// text ends (a selection instead runs on to the paragraph's edge).
    fn range_quads(&self, layout: &TextLayout, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        if range.start > range.end {
            return Vec::new();
        }
        let range_end = self
            .text
            .floor_char_boundary(range.end.min(self.text.len()));
        let mut cur_ix = range.start.min(range_end);
        while cur_ix < range_end && !self.text.is_char_boundary(cur_ix) {
            cur_ix += 1;
        }
        let (Some(start), Some(end)) = (
            layout.position_for_index(cur_ix),
            layout.position_for_index(range_end),
        ) else {
            return Vec::new();
        };
        let line_height = layout.line_height();
        let quad = |y: Pixels, left: Pixels, right: Pixels| {
            Bounds::from_corners(Point::new(left, y), Point::new(right, y + line_height))
        };
        if start.y == end.y {
            return vec![quad(start.y, start.x, end.x)];
        }
        if cur_ix >= range_end {
            return Vec::new();
        }
        // A wrapped span. `position_for_index(ix).y` is monotonically non-decreasing with `ix`,
        // and the layout places a wrap boundary at the end of the line it closes, so binary
        // searching for the largest char boundary still on `cur_y` finds each visual line's end
        // in O(log N) instead of scanning every character; a line the span only touches at such
        // a boundary gets no box.
        let left = layout.bounds().left();
        let mut cur_pos = start;
        let mut from = start.x;
        let mut quads = Vec::new();

        loop {
            let cur_y = cur_pos.y;
            if cur_y >= end.y {
                let to = cur_pos.x.max(end.x);
                if to - from > px(1.) {
                    quads.push(quad(cur_y, from, to));
                }
                break;
            }

            let mut lo = cur_ix;
            let mut lo_pos = cur_pos;
            let mut hi = range_end;
            let mut hi_pos = end;
            let mut fallback = false;

            while let Some(next_lo) = next_char_boundary(&self.text, lo)
                && next_lo < hi
            {
                let mut mid = self.text.floor_char_boundary(lo + (hi - lo) / 2);
                if mid <= lo {
                    mid = next_lo;
                }
                let Some(mid_pos) = layout.position_for_index(mid) else {
                    fallback = true;
                    break;
                };
                if mid_pos.y <= cur_y {
                    lo = mid;
                    lo_pos = mid_pos;
                } else {
                    hi = mid;
                    hi_pos = mid_pos;
                }
            }

            if fallback {
                let (mut y, mut seg_from, mut to) = (cur_y, from, cur_pos.x);
                for ix in (cur_ix..=range_end).filter(|ix| self.text.is_char_boundary(*ix)) {
                    let Some(at) = layout.position_for_index(ix) else {
                        continue;
                    };
                    if at.y == y {
                        to = to.max(at.x);
                        continue;
                    }
                    if to - seg_from > px(1.) {
                        quads.push(quad(y, seg_from, to));
                    }
                    (y, seg_from, to) = (at.y, left, at.x);
                }
                if to - seg_from > px(1.) {
                    quads.push(quad(y, seg_from, to));
                }
                break;
            }

            let to = cur_pos.x.max(lo_pos.x);
            if to - from > px(1.) {
                quads.push(quad(cur_y, from, to));
            }
            cur_ix = hi;
            cur_pos = hi_pos;
            from = left;
        }
        quads
    }

    /// The selection highlight behind the text.
    fn paint_selection(
        &self,
        layout: &TextLayout,
        range: Range<usize>,
        mask: Bounds<Pixels>,
        window: &mut Window,
    ) {
        let (Some(start), Some(end)) = (
            layout.position_for_index(range.start),
            layout.position_for_index(range.end),
        ) else {
            return;
        };
        for bounds in Self::span_quads(start, end, layout.bounds(), layout.line_height()) {
            if !bounds.intersects(&mask) {
                continue;
            }
            window.paint_quad(PaintQuad {
                bounds,
                background: self.selection.into(),
                corner_radii: Corners::default(),
                border_widths: Edges::default(),
                border_color: transparent_black(),
                border_style: BorderStyle::default(),
            });
        }
    }

    /// Slack's hover affordance on URL links and `(edited)` markers: the hovered range underlines
    /// in `color` (mentions keep their highlight). Painted over the text, so it needs no re-layout.
    fn paint_hover_underline(
        &self,
        layout: &TextLayout,
        range: Range<usize>,
        color: Hsla,
        mask: Bounds<Pixels>,
        window: &mut Window,
    ) {
        for bounds in self.range_quads(layout, range) {
            let underline = Bounds::new(
                Point::new(bounds.origin.x, bounds.bottom() - px(4.)),
                gpui_kit::gpui::Size::new(bounds.size.width, px(1.)),
            );
            if !underline.intersects(&mask) {
                continue;
            }
            window.paint_quad(PaintQuad {
                bounds: underline,
                background: color.into(),
                corner_radii: Corners::default(),
                border_widths: Edges::default(),
                border_color: transparent_black(),
                border_style: BorderStyle::default(),
            });
        }
    }

    /// The paragraph's link interactions: the pointing cursor over a link, the hover
    /// underline (with a redraw when the hovered link changes) and the click — a press and
    /// a release inside one link range, so a drag that selects never activates the link.
    fn paint_links(
        &self,
        prep: &PreparedParagraph,
        hovered_now: Option<usize>,
        layout: &TextLayout,
        mask: Bounds<Pixels>,
        window: &mut Window,
    ) {
        let hitbox = &prep.hitbox;
        let owner_view = window.current_view();
        if hovered_now.is_some() {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        }
        if let Some(ix) = hovered_now {
            match self.links.get(ix) {
                Some((range, LinkTarget::Url(_))) => {
                    self.paint_hover_underline(layout, range.clone(), self.link, mask, window);
                }
                Some((range, LinkTarget::EditHistory { .. })) => {
                    self.paint_hover_underline(layout, range.clone(), self.muted, mask, window);
                }
                _ => {}
            }
        }
        let mouse_down = prep.mouse_down.clone();
        let hovered_link = prep.hovered_link.clone();
        let hover_key = prep.hover_key.clone();
        let down = {
            let (layout, links, handler) =
                (layout.clone(), self.links.clone(), self.handler.clone());
            let (mouse_down, hovered_link, hover_key) =
                (mouse_down.clone(), hovered_link.clone(), hover_key.clone());
            let hitbox = hitbox.clone();
            move |event: &MouseDownEvent, phase, window: &mut Window, cx: &mut App| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                match event.button {
                    MouseButton::Left => {
                        hover_card::link_left(&hover_key, window, cx);
                        mouse_down.set(
                            layout
                                .index_for_position(event.position)
                                .ok()
                                .map(|ix| (ix, event.position)),
                        );
                    }
                    MouseButton::Right => {
                        hovered_link.set(None);
                        hover_card::link_dismiss(window, cx);
                        if let Ok(ix) = layout.index_for_position(event.position)
                            && let Some((_, LinkTarget::Url(url))) =
                                links.iter().find(|(range, _)| range.contains(&ix))
                        {
                            crate::actions::set_context_link(
                                url.clone(),
                                handler.clone(),
                                window,
                                cx,
                            );
                        }
                    }
                    _ => {}
                }
            }
        };
        window.on_mouse_event(down);
        let up = {
            let (layout, links, handler) =
                (layout.clone(), self.links.clone(), self.handler.clone());
            let hitbox = hitbox.clone();
            move |event: &MouseUpEvent, phase, window: &mut Window, cx: &mut App| {
                if phase != DispatchPhase::Bubble
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let Some((down, down_pos)) = mouse_down.take() else {
                    return;
                };
                if event.click_count > 1 {
                    return;
                }
                let dx = event.position.x - down_pos.x;
                let dy = event.position.y - down_pos.y;
                if dx.abs() > px(4.) || dy.abs() > px(4.) {
                    return;
                }
                let Ok(release) = layout.index_for_position(event.position) else {
                    return;
                };
                if let Some((_, target)) = links
                    .iter()
                    .find(|(range, _)| range.contains(&down) && range.contains(&release))
                {
                    cx.stop_propagation();
                    hover_card::link_dismiss(window, cx);
                    route_link(handler.as_ref(), target.clone(), window, cx);
                }
            }
        };
        window.on_mouse_event(up);
        // Only the paragraph currently holding a hovered link needs a wheel listener to dismiss
        // hover cards on scroll (at most one per window instead of every paragraph with links).
        let wheel_hover = hovered_link
            .get()
            .is_some()
            .then(|| (hover_key.clone(), hovered_link.clone()));
        let r#move = {
            let (layout, links, handler) =
                (layout.clone(), self.links.clone(), self.handler.clone());
            let (hitbox, hover_key) = (hitbox.clone(), hover_key.clone());
            move |event: &MouseMoveEvent, phase, window: &mut Window, cx: &mut App| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                // Off the paragraph counts as no link, so the cell (and any hover card trigger)
                // clears when the pointer leaves the hitbox too.
                let now = if hitbox.is_hovered(window) {
                    layout
                        .index_for_position(event.position)
                        .ok()
                        .and_then(|ix| links.iter().position(|(range, _)| range.contains(&ix)))
                } else {
                    None
                };
                let was = hovered_link.replace(now);
                if was == now {
                    return;
                }
                // Profile links (@mention pills) drive the member hover card; URL links drive
                // Slack's link hover card (Link header, Open & Copy actions, wrapped URL).
                let profile_trigger = |ix: usize| {
                    links.get(ix).and_then(|(range, target)| {
                        let LinkTarget::Profile(user) = target else {
                            return None;
                        };
                        let origin = layout.position_for_index(range.start)?;
                        Some((
                            user.clone(),
                            Bounds::new(origin, size(px(40.), layout.line_height())),
                        ))
                    })
                };
                let url_trigger = |ix: usize| {
                    links.get(ix).and_then(|(range, target)| {
                        let LinkTarget::Url(url) = target else {
                            return None;
                        };
                        let origin = layout.position_for_index(range.start)?;
                        Some((
                            url.clone(),
                            Bounds::new(origin, size(px(40.), layout.line_height())),
                        ))
                    })
                };
                if let Some((user, anchor)) = now.and_then(profile_trigger) {
                    hover_card::entered(
                        Trigger {
                            key: hover_key.clone(),
                            user,
                            anchor,
                        },
                        window,
                        cx,
                    );
                } else if was.and_then(profile_trigger).is_some() {
                    hover_card::left(&hover_key, window, cx);
                }
                if let Some((url, anchor)) = now.and_then(url_trigger) {
                    hover_card::link_entered(
                        LinkTrigger {
                            key: hover_key.clone(),
                            url,
                            anchor,
                            handler: handler.clone(),
                        },
                        window,
                        cx,
                    );
                } else if was.and_then(url_trigger).is_some() {
                    hover_card::link_left(&hover_key, window, cx);
                }
                cx.notify(owner_view);
            }
        };
        window.on_mouse_event(r#move);
        // A scroll can move a trigger out from under a still pointer: the card closes, as
        // Slack's does. Only the paragraph owning the trigger registers this listener.
        if let Some((hover_key, hovered_link)) = wheel_hover {
            window.on_mouse_event(
                move |_: &ScrollEvent, phase, window: &mut Window, cx: &mut App| {
                    if phase == DispatchPhase::Capture && hovered_link.replace(None).is_some() {
                        hover_card::left(&hover_key, window, cx);
                        hover_card::link_left(&hover_key, window, cx);
                    }
                },
            );
        }
    }

    /// Bounded multi-click selection inside inline code pills (`.c-mrkdwn__code`) and fenced
    /// code blocks (`.c-mrkdwn__pre`), matching Slack:
    /// - Double-click inside inline code selects the word strictly clamped inside that pill.
    /// - Triple-click (or 4+ clicks) inside inline code selects only that inline code span,
    ///   never the surrounding paragraph.
    /// - Triple-click (or 4+ clicks) inside a fenced code block selects the entire code block
    ///   across all lines.
    fn paint_code_clicks(
        &self,
        handle: &TextSelectionHandle,
        local_range: Rc<RefCell<Option<Range<usize>>>>,
        code_pills: Vec<(Range<usize>, Vec<Bounds<Pixels>>)>,
        layout: &TextLayout,
        hitbox: &Hitbox,
        window: &mut Window,
    ) {
        let owner_view = window.current_view();
        let is_code_block = self.is_code_block;
        let triple_click_line = self.triple_click_line;
        let text = self.text.clone();
        let layout = layout.clone();
        let hitbox = hitbox.clone();
        let handle = handle.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || event.click_count < 2
                || !hitbox.is_hovered(window)
            {
                return;
            }
            let selected = if is_code_block {
                if event.click_count >= 3 && !text.is_empty() {
                    Some(0..text.len())
                } else {
                    None
                }
            } else if triple_click_line {
                if event.click_count >= 3 && !text.is_empty() {
                    let ix = match layout.index_for_position(event.position) {
                        Ok(i) | Err(i) => i.min(text.len()),
                    };
                    let start = text[..ix].rfind('\n').map_or(0, |p| p + 1);
                    let end = text[ix..].find('\n').map_or(text.len(), |p| ix + p);
                    (start < end).then_some(start..end)
                } else {
                    None
                }
            } else {
                let hit = match layout.index_for_position(event.position) {
                    Ok(ix) => code_pills
                        .iter()
                        .find(|(span, _)| span.contains(&ix))
                        .map(|(span, _)| (span.clone(), ix))
                        .or_else(|| {
                            code_pills
                                .iter()
                                .find(|(_, quads)| {
                                    quads.iter().any(|q| q.contains(&event.position))
                                })
                                .map(|(span, _)| {
                                    let clamped = ix.clamp(
                                        span.start,
                                        span.end.saturating_sub(1).max(span.start),
                                    );
                                    (span.clone(), clamped)
                                })
                        }),
                    Err(nearest) => code_pills
                        .iter()
                        .find(|(_, quads)| quads.iter().any(|q| q.contains(&event.position)))
                        .map(|(span, _)| {
                            let clamped = nearest
                                .clamp(span.start, span.end.saturating_sub(1).max(span.start));
                            (span.clone(), clamped)
                        }),
                };
                hit.and_then(|(span, ix)| {
                    if event.click_count >= 3 {
                        (!span.is_empty()).then_some(span)
                    } else {
                        word_range_bounded(&text, span, ix)
                    }
                })
            };
            let Some(range) = selected else {
                return;
            };
            GlobalState::suppress_text_selection(cx);
            *local_range.borrow_mut() = Some(range);
            handle.set_local_selection(true, cx);
            cx.notify(owner_view);
        });
    }
}

/// Merge `span` into `washes`' last entry when it directly abuts it with the same colour so
/// multi-run chips (such as an app chip's icon slot + label) paint as one rounded pill instead
/// of two overlapping quads with a double-alpha seam.
pub(super) fn merge_adjacent_wash(
    washes: &mut Vec<(Range<usize>, Hsla)>,
    span: Range<usize>,
    wash: Hsla,
) {
    match washes.last_mut() {
        Some((last, last_wash)) if last.end == span.start && *last_wash == wash => {
            last.end = span.end;
        }
        _ => washes.push((span, wash)),
    }
}

/// Word range around `offset` (UAX #29 word boundaries, every script), strictly clamped to
/// `bounds` so double-clicking inside an inline code span never bleeds into adjacent prose.
fn word_range_bounded(text: &str, bounds: Range<usize>, offset: usize) -> Option<Range<usize>> {
    if bounds.is_empty() || bounds.end > text.len() {
        return None;
    }
    let slice = text.get(bounds.clone())?;
    let mut rel = offset.saturating_sub(bounds.start).min(slice.len());
    if rel == slice.len() {
        rel = slice.char_indices().next_back().map_or(0, |(ix, _)| ix);
    } else {
        while rel > 0 && !slice.is_char_boundary(rel) {
            rel -= 1;
        }
    }
    slice
        .split_word_bound_indices()
        .find(|(start, word)| *start <= rel && rel < start + word.len())
        .map(|(start, word)| bounds.start + start..bounds.start + start + word.len())
}

fn next_char_boundary(text: &str, ix: usize) -> Option<usize> {
    let ch = text.get(ix..)?.chars().next()?;
    Some(ix + ch.len_utf8())
}

impl Element for SelectableParagraph {
    type RequestLayoutState = ();
    type PrepaintState = Option<PreparedParagraph>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.styled
            .request_layout(global_id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mask = window.content_mask().bounds;
        let visible = bounds.intersects(&mask);
        let has_selection = window_has_selection_cached(window, cx);
        if !visible && !has_selection {
            crate::perf::record_paragraph_culled();
            return None;
        }
        self.styled
            .prepaint(global_id, inspector_id, bounds, &mut (), window, cx);
        let layout = self.styled.layout().clone();
        let (handle, alive, local_range, projected, hovered_link, mouse_down, hover_key) = window
            .with_element_state(
                global_id.expect("SelectableParagraph must have a stable element id"),
                |retained: Option<ParagraphState>, window| {
                    let retained = retained.unwrap_or_else(|| {
                        let handle = TextSelectionHandle::new(self.text.clone(), cx);
                        let local_range: Rc<RefCell<Option<Range<usize>>>> =
                            Rc::new(RefCell::new(None));
                        let projected: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
                        {
                            let local_for_copy = local_range.clone();
                            let projected_for_copy = projected.clone();
                            let text_for_copy = self.text.clone();
                            let omitted_for_copy = self.omitted.clone();
                            handle.copy_with(
                                move |_| {
                                    if let Some(range) = local_for_copy.borrow().as_ref() {
                                        return extract_copied_text(
                                            &text_for_copy,
                                            range.clone(),
                                            &omitted_for_copy,
                                        );
                                    }
                                    projected_for_copy.borrow().clone()
                                },
                                cx,
                            );
                        }
                        {
                            let local_for_clear = local_range.clone();
                            handle.clear_with(
                                move |_| {
                                    *local_for_clear.borrow_mut() = None;
                                },
                                cx,
                            );
                        }
                        let refresh = handle.refresh_window_on_change(window, cx);
                        ParagraphState {
                            handle,
                            local_range,
                            projected,
                            hovered_link: Rc::new(Cell::new(None)),
                            mouse_down: Rc::new(Cell::new(None)),
                            hover_key: format!("{:?}", self.id).into(),
                            alive: Rc::new(()),
                            _refresh: refresh,
                        }
                    });
                    (
                        (
                            retained.handle.clone(),
                            retained.alive.clone(),
                            retained.local_range.clone(),
                            retained.projected.clone(),
                            retained.hovered_link.clone(),
                            retained.mouse_down.clone(),
                            retained.hover_key.clone(),
                        ),
                        retained,
                    )
                },
            );
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let needs_projection =
            has_selection || handle.snapshot(cx).is_some() || local_range.borrow().is_some();
        let pending_run = (!needs_projection).then(|| PendingRun {
            text: self.text.clone(),
            layout: layout.clone(),
            bounds,
            document_order: self.document_order,
        });
        let pane_scope = register_pane_paragraph(
            &handle,
            &hitbox,
            bounds,
            self.document_order,
            &alive,
            pending_run,
            window,
            cx,
        );
        let mut registration = TextSelectionRegistration::new(hitbox.clone(), bounds)
            .with_document_order(self.document_order)
            .with_text_bounds(vec![bounds])
            .with_rendered_element(&handle, window, cx);
        if let Some(scope) = pane_scope {
            registration = registration.with_scope(scope);
        }
        handle.register(registration, window, cx);
        Some(PreparedParagraph {
            handle,
            hitbox,
            layout,
            local_range,
            projected,
            hovered_link,
            mouse_down,
            hover_key,
            visible,
            has_selection,
            in_pane: pane_scope.is_some(),
        })
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(prep) = prepaint.as_ref() else {
            return;
        };
        let layout = &prep.layout;
        let needs_projection = prep.has_selection
            || prep.handle.snapshot(cx).is_some()
            || prep.local_range.borrow().is_some();
        let projection = if needs_projection || !prep.in_pane {
            #[cfg(test)]
            EAGER_UPDATE_RUNS.with(|c| c.set(c.get() + 1));
            let projection = prep.handle.update_runs(
                &[
                    TextSelectionRun::new(self.text.clone(), layout.clone(), bounds)
                        .with_document_order(self.document_order),
                ],
                cx,
            );
            let mut out = prep.projected.borrow_mut();
            out.clear();
            for range in projection.ranges().iter().flatten() {
                out.push_str(&extract_copied_text(
                    &self.text,
                    range.clone(),
                    &self.omitted,
                ));
            }
            Some(projection)
        } else {
            // No active selection inside a selection pane: `PaneParagraphEntry::pending_run`
            // holds this frame's geometry and flushes lazily on mouse-down / long-press before
            // `TextSelectionLayer` reads runs, avoiding per-scroll-frame Vec/projection churn.
            if !prep.projected.borrow().is_empty() {
                prep.projected.borrow_mut().clear();
            }
            None
        };
        if !prep.visible {
            crate::perf::record_paragraph_culled();
            return;
        }
        crate::perf::record_paragraph_painted();
        #[cfg(test)]
        {
            super::tests::record_painted_paragraph(&self.text, layout);
            word_bounds_tests::record_local_layout(&self.text, layout);
        }
        let mask = window.content_mask().bounds;
        for (range, wash) in &self.washes {
            self.paint_wash(layout, range.clone(), *wash, mask, window);
        }
        let mut code_pills: Vec<(Range<usize>, Vec<Bounds<Pixels>>)> = Vec::new();
        for (range, wash) in &self.code {
            let pills: Vec<Bounds<Pixels>> = self
                .range_quads(layout, range.clone())
                .into_iter()
                .map(|b| {
                    Bounds::from_corners(
                        Point::new(b.left() - px(2.), b.top() + px(1.)),
                        Point::new(b.right() + px(2.), b.bottom() - px(1.)),
                    )
                })
                .filter(|pill| pill.intersects(&mask))
                .collect();
            if pills.is_empty() {
                continue;
            }
            self.paint_code_box(&pills, *wash, window);
            code_pills.push((range.clone(), pills));
        }
        if let Some(range) = prep.local_range.borrow().clone() {
            self.paint_selection(layout, range, mask, window);
        } else if let Some(projection) = projection {
            for range in projection.ranges().iter().flatten().cloned() {
                self.paint_selection(layout, range, mask, window);
            }
        }
        self.styled.paint(
            global_id,
            inspector_id,
            bounds,
            &mut (),
            &mut (),
            window,
            cx,
        );
        for &ix in &self.icons {
            self.paint_app_icon(layout, ix, mask, window, cx);
        }
        // Selectable text takes the text cursor, as in Slack; links switch it to a hand.
        // Guard `mouse_position` and `index_for_position` behind `!self.links.is_empty()` and a
        // fast `bounds.contains` check, computing the hovered link index once for both cursor
        // style and `paint_links`.
        let hovered_link = if !self.links.is_empty() {
            let mouse_pos = window.mouse_position();
            if bounds.contains(&mouse_pos) && prep.hitbox.is_hovered(window) {
                layout
                    .index_for_position(mouse_pos)
                    .ok()
                    .and_then(|ix| self.links.iter().position(|(range, _)| range.contains(&ix)))
            } else {
                None
            }
        } else {
            None
        };
        if hovered_link.is_none() {
            window.set_cursor_style(CursorStyle::IBeam, &prep.hitbox);
        }
        if self.is_code_block || self.triple_click_line || !code_pills.is_empty() {
            self.paint_code_clicks(
                &prep.handle,
                prep.local_range.clone(),
                code_pills,
                layout,
                &prep.hitbox,
                window,
            );
        }
        if !self.links.is_empty() {
            self.paint_links(prep, hovered_link, layout, mask, window);
        }
    }
}

/// Extract `range` from `text` while skipping any visual-only `omitted` byte spans (such as
/// unresolved-mention figure-space placeholders) so clipboard copies never leak placeholder spaces.
pub(super) fn extract_copied_text(
    text: &str,
    range: Range<usize>,
    omitted: &[Range<usize>],
) -> String {
    let start = range.start.min(text.len());
    let end = range.end.min(text.len());
    if start >= end {
        return String::new();
    }
    if omitted.is_empty() {
        return text.get(start..end).unwrap_or_default().to_owned();
    }
    let mut out = String::with_capacity(end - start);
    let mut cursor = start;
    for omit in omitted {
        if omit.end <= cursor {
            continue;
        }
        if omit.start >= end {
            break;
        }
        if omit.start > cursor
            && let Some(slice) = text.get(cursor..omit.start)
        {
            out.push_str(slice);
        }
        cursor = omit.end.min(end);
    }
    if cursor < end
        && let Some(slice) = text.get(cursor..end)
    {
        out.push_str(slice);
    }
    out
}

#[cfg(test)]
mod word_bounds_tests {
    use gpui_kit::gpui;

    use super::{extract_copied_text, word_range_bounded};

    thread_local! {
        static LOCAL_LAYOUTS: std::cell::RefCell<Vec<(gpui::SharedString, gpui::TextLayout)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(super) fn record_local_layout(text: &gpui::SharedString, layout: &gpui::TextLayout) {
        LOCAL_LAYOUTS.with(|layouts| layouts.borrow_mut().push((text.clone(), layout.clone())));
    }

    #[test]
    fn extract_copied_text_omits_unresolved_mention_placeholder() {
        let ph = super::UNRESOLVED_MENTION_PLACEHOLDER;
        let text = format!("hi {ph} there");
        let ph_range = 3..3 + ph.len();
        assert_eq!(
            extract_copied_text(&text, 0..text.len(), std::slice::from_ref(&ph_range)),
            "hi  there",
            "full paragraph copy omits the figure-space placeholder"
        );
        assert_eq!(
            extract_copied_text(&text, ph_range.clone(), std::slice::from_ref(&ph_range)),
            "",
            "selecting only the placeholder copies nothing"
        );
        assert_eq!(
            extract_copied_text(&text, 0..3 + 3, std::slice::from_ref(&ph_range)),
            "hi ",
            "partial selection into the placeholder omits its spaces"
        );
        // Literal figure spaces outside an omitted span stay intact.
        assert_eq!(extract_copied_text("a\u{2007}b", 0..5, &[]), "a\u{2007}b");
    }

    /// Double-clicking a word selects it whatever script it is written in, and stays inside
    /// the inline-code pill it was clamped to.
    #[test]
    fn word_range_selects_whole_words_in_every_script() {
        for (text, at, expected) in [
            ("έλα μού εδώ", 7, "μού"),
            ("שלום עולם", 9, "עולם"),
            ("مرحبا بالعالم", 11, "بالعالم"),
            ("hello_world x", 3, "hello_world"),
            ("x y.z w", 3, "y.z"),
            ("a  b", 2, "  "),
        ] {
            let range = word_range_bounded(text, 0..text.len(), at).expect("a word");
            assert_eq!(
                &text[range], expected,
                "double-click at byte {at} of {text:?}"
            );
        }
        let clamped = word_range_bounded("x μόρο y", 2..11, 6).expect("a word");
        assert_eq!(&"x μόρο y"[clamped], "μόρο");
    }

    #[test]
    fn adjacent_same_colour_washes_merge_while_distinct_or_gapped_stay_separate() {
        use gpui_kit::gpui::Hsla;
        let blue = Hsla::blue();
        let yellow = Hsla::red();

        type Wash = (std::ops::Range<usize>, Hsla);
        // (case, input (range, colour) sequence, expected merged washes)
        let cases: &[(&str, &[Wash], &[Wash])] = &[
            (
                "app chip icon slot + label merge into one continuous wash",
                &[(0..10, blue), (10..18, blue)],
                &[(0..18, blue)],
            ),
            (
                "mentions separated by a space stay two distinct pills",
                &[(0..6, blue), (7..14, blue)],
                &[(0..6, blue), (7..14, blue)],
            ),
            (
                "adjacent runs of different colours stay separate",
                &[(0..6, yellow), (6..12, blue)],
                &[(0..6, yellow), (6..12, blue)],
            ),
        ];

        for &(case, inputs, expected) in cases {
            let mut washes = Vec::new();
            for (range, colour) in inputs {
                super::merge_adjacent_wash(&mut washes, range.clone(), *colour);
            }
            assert_eq!(washes.as_slice(), expected, "{case}");
        }
    }

    #[gpui::test]
    fn pane_selection_adaptive_prune_threshold_avoids_quadratic_rescan(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            Bounds, Context, HitboxBehavior, IntoElement, Render, SharedString, Styled as _,
            Window, canvas, px,
        };
        use std::cell::Cell;
        use std::rc::Rc;

        cx.update(|cx| {
            gpui_kit::init(cx);
        });

        let ran = Rc::new(Cell::new(false));
        let ran_in_prepaint = ran.clone();

        struct Probe(Rc<Cell<bool>>);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let ran = self.0.clone();
                canvas(
                    move |bounds, window, cx| {
                        if ran.replace(true) {
                            return;
                        }
                        let pane = super::SelectionPaneId::new();
                        let mut win = super::WindowPaneSelection::new();
                        assert_eq!(win.next_prune_at, super::INITIAL_PRUNE_THRESHOLD);

                        let mut live_tokens: Vec<Rc<()>> = Vec::new();
                        let mut prune_runs = 0usize;

                        // Insert 400 live entries: must prune only ONCE (at 256 -> threshold 512),
                        // NOT on every registration past 256.
                        for order in 0..400u64 {
                            if win.maybe_prune() {
                                prune_runs += 1;
                            }
                            let handle =
                                super::TextSelectionHandle::new(SharedString::default(), cx);
                            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                            let alive = Rc::new(());
                            win.entries.insert(
                                handle.entity_id(),
                                super::PaneParagraphEntry {
                                    pane,
                                    handle,
                                    hitbox,
                                    bounds: Bounds::default(),
                                    document_order: order,
                                    alive: Rc::downgrade(&alive),
                                    pending_run: None,
                                },
                            );
                            live_tokens.push(alive);
                        }
                        assert_eq!(
                            prune_runs, 1,
                            "400 live entries must prune once at 256, not rescan every insert"
                        );
                        assert_eq!(win.entries.len(), 400);
                        assert_eq!(win.next_prune_at, 512);

                        // Drop 200 entries and insert 112 more to reach 512 -> prunes dead entries
                        // and sets threshold to max(live * 2, 256).
                        live_tokens.drain(..200);
                        for order in 400..512u64 {
                            if win.maybe_prune() {
                                prune_runs += 1;
                            }
                            let handle =
                                super::TextSelectionHandle::new(SharedString::default(), cx);
                            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                            let alive = Rc::new(());
                            win.entries.insert(
                                handle.entity_id(),
                                super::PaneParagraphEntry {
                                    pane,
                                    handle,
                                    hitbox,
                                    bounds: Bounds::default(),
                                    document_order: order,
                                    alive: Rc::downgrade(&alive),
                                    pending_run: None,
                                },
                            );
                            live_tokens.push(alive);
                        }
                        assert_eq!(prune_runs, 1);
                        assert!(win.maybe_prune(), "reaching 512 must trigger next prune");
                        assert_eq!(win.entries.len(), 312);
                        assert_eq!(win.next_prune_at, 624);

                        // Explicit prune (used by activate_selection_pane) drops dead entries and
                        // floors next_prune_at back at INITIAL_PRUNE_THRESHOLD (256).
                        live_tokens.truncate(10);
                        win.prune_now();
                        assert_eq!(win.entries.len(), 10);
                        assert_eq!(win.next_prune_at, super::INITIAL_PRUNE_THRESHOLD);
                    },
                    |_, _, _, _| {},
                )
                .w(px(10.))
                .h(px(10.))
            }
        }

        let (_view, vcx) = cx.add_window_view(move |_, _| Probe(ran_in_prepaint));
        vcx.run_until_parked();
        assert!(ran.get(), "prepaint probe must have executed");
    }

    #[gpui::test]
    fn extract_copied_text_omits_app_icon_slot_spaces(cx: &mut gpui::TestAppContext) {
        use gpui::{ElementId, SharedString, TextRun};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let slot = super::APP_ICON_SLOT;
        let prefix = "See ";
        let label = "PROJ-42";
        let full = format!("{prefix}{slot}{label}");

        let (omitted, icons) = cx.update(|cx| {
            let theme = super::RunTheme::body(cx, "app-chip-test".into(), 0, None);
            let run = |len: usize, bg| TextRun {
                len,
                font: theme.base_font.clone(),
                color: theme.foreground,
                background_color: bg,
                underline: None,
                strikethrough: None,
            };
            let runs = vec![
                run(prefix.len(), None),
                run(slot.len(), Some(theme.link_wash)),
                run(label.len(), Some(theme.link_wash)),
            ];
            let para = super::SelectableParagraph::new(
                ElementId::Name("app-chip-para".into()),
                SharedString::from(full.clone()),
                runs,
                Vec::new(),
                0,
                &theme,
            );
            (para.omitted, para.icons)
        });

        assert_eq!(icons, vec![prefix.len()]);
        assert_eq!(omitted, vec![prefix.len()..prefix.len() + slot.len()]);
        assert_eq!(
            extract_copied_text(&full, 0..full.len(), &omitted),
            "See PROJ-42",
            "copying an app link chip must omit the five invisible APP_ICON_SLOT spaces"
        );
        assert!(
            !extract_copied_text(&full, 0..full.len(), &omitted).contains('\u{a0}'),
            "copied text must not leak any non-breaking space from APP_ICON_SLOT"
        );
    }

    #[gpui::test]
    fn closed_windows_are_pruned_from_pane_selection_registry(cx: &mut gpui::TestAppContext) {
        use gpui::{Context, IntoElement, Render, Styled as _, Window, div, px};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct PaneWindow(super::SelectionPaneId);
        impl Render for PaneWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                super::with_selection_pane(self.0, div().w(px(80.)).h(px(40.)))
            }
        }

        let pane1 = super::SelectionPaneId::new();
        let (_v1, vcx1) = cx.add_window_view(move |_, _| PaneWindow(pane1));
        vcx1.run_until_parked();
        let (win1_id, has_win1) = vcx1.update(|window, cx| {
            let _ = window.draw(cx);
            let id = window.window_handle().window_id();
            let tracked = cx
                .global::<super::PaneSelectionRegistry>()
                .windows
                .contains_key(&id);
            (id, tracked)
        });
        assert!(has_win1, "window 1 must be tracked after prepaint");

        // Close window 1 (last use of `vcx1` releases the mutable borrow on `cx`).
        vcx1.update(|window, _| window.remove_window());
        cx.run_until_parked();

        // Opening and drawing window 2 triggers insertion of a new WindowId and prunes window 1.
        let pane2 = super::SelectionPaneId::new();
        let (_v2, vcx2) = cx.add_window_view(move |_, _| PaneWindow(pane2));
        vcx2.run_until_parked();
        let (still_has_win1, has_win2) = vcx2.update(|window, cx| {
            let _ = window.draw(cx);
            let win2_id = window.window_handle().window_id();
            let registry = cx.global::<super::PaneSelectionRegistry>();
            (
                registry.windows.contains_key(&win1_id),
                registry.windows.contains_key(&win2_id),
            )
        });
        assert!(
            !still_has_win1,
            "closed window entry must be pruned from PaneSelectionRegistry"
        );
        assert!(has_win2, "new live window must be present in registry");
    }

    #[gpui::test]
    fn nested_selection_pane_preserves_selection_and_shift_click_extension(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            AppContext as _, Context, IntoElement, Modifiers, MouseButton, MouseDownEvent,
            MouseMoveEvent, MouseUpEvent, ParentElement as _, Render, Styled as _, Window, div,
            point, px,
        };
        use gpui_kit::base::{Root, TextSelection};
        use gpui_kit::component::v_flex;

        const OUTER_TEXT: &str = "Outer pane feed line";
        const INNER_TEXT: &str = "Alpha beta gamma delta";

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct NestedHost {
            outer: super::SelectionPaneId,
            inner: super::SelectionPaneId,
        }

        impl Render for NestedHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                super::with_selection_pane(
                    self.outer,
                    v_flex()
                        .size_full()
                        .gap(px(16.))
                        .p(px(12.))
                        .child(super::super::selectable_text(
                            "nested-outer-line",
                            0,
                            OUTER_TEXT.to_owned(),
                            None,
                            100,
                            cx,
                        ))
                        .child(super::with_selection_pane(
                            self.inner,
                            div().w(px(300.)).h(px(120.)).p(px(8.)).child(
                                super::super::selectable_text(
                                    "nested-inner-line",
                                    1,
                                    INNER_TEXT.to_owned(),
                                    None,
                                    200,
                                    cx,
                                ),
                            ),
                        )),
                )
            }
        }

        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| NestedHost {
                outer: super::SelectionPaneId::default(),
                inner: super::SelectionPaneId::new(),
            });
            Root::new(host, window, cx)
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let char_pos = |needle: &str, byte_ix: usize| {
            LOCAL_LAYOUTS.with(|layouts| {
                let layout = layouts
                    .borrow()
                    .iter()
                    .rev()
                    .find(|(t, _)| t.as_ref() == needle)
                    .map(|(_, l)| l.clone())
                    .expect("paragraph layout recorded");
                let pos = layout
                    .position_for_index(byte_ix)
                    .expect("character position in layout");
                point(pos.x + px(1.), pos.y + layout.line_height() / 2.)
            })
        };

        // 1. Drag across "Alpha" inside the nested inner pane.
        let p_start = char_pos(INNER_TEXT, 0);
        let p_after_alpha = char_pos(INNER_TEXT, 5);
        vcx.simulate_event(MouseDownEvent {
            position: p_start,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: p_after_alpha,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        vcx.simulate_event(MouseUpEvent {
            position: p_after_alpha,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
        });
        let initial = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            TextSelection::selected_text(window, cx)
        });
        assert!(
            initial.contains("Alpha"),
            "drag in inner pane must select 'Alpha', got {initial:?}"
        );

        // 2. Shift+click further right in the inner pane: must extend selection instead of clearing!
        let gamma_end = INNER_TEXT.find(" delta").expect("delta offset");
        let p_gamma_end = char_pos(INNER_TEXT, gamma_end);
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        vcx.simulate_event(MouseDownEvent {
            position: p_gamma_end,
            modifiers: shift,
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            position: p_gamma_end,
            modifiers: shift,
            button: MouseButton::Left,
            click_count: 1,
        });
        let extended = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            TextSelection::selected_text(window, cx)
        });
        assert!(
            extended.contains("Alpha") && extended.contains("gamma"),
            "Shift+click in inner pane must extend selection from 'Alpha' through 'gamma', got {extended:?}"
        );
    }

    #[gpui::test]
    fn closed_pane_hitboxes_are_pruned_while_live_panes_remain(cx: &mut gpui::TestAppContext) {
        use gpui::prelude::FluentBuilder as _;
        use gpui::{
            Context, IntoElement, ParentElement as _, Render, Styled as _, Window, div, px,
        };

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct OverlayHost {
            main_pane: super::SelectionPaneId,
            overlay_pane: Option<super::SelectionPaneId>,
        }

        impl Render for OverlayHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                super::with_selection_pane(
                    self.main_pane,
                    div()
                        .w(px(200.))
                        .h(px(120.))
                        .when_some(self.overlay_pane, |el, overlay| {
                            el.child(super::with_selection_pane(
                                overlay,
                                div().w(px(100.)).h(px(60.)),
                            ))
                        }),
                )
            }
        }

        let main_pane = super::SelectionPaneId::default();
        let first_overlay = super::SelectionPaneId::new();
        let (view, vcx) = cx.add_window_view(move |_, _| OverlayHost {
            main_pane,
            overlay_pane: Some(first_overlay),
        });
        vcx.run_until_parked();

        // 1. While overlay is open, both main and overlay hitboxes are tracked.
        let (has_main, has_first, count) = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let win_id = window.window_handle().window_id();
            let win = cx
                .global::<super::PaneSelectionRegistry>()
                .windows
                .get(&win_id)
                .expect("window selection tracked");
            (
                win.pane_hitboxes.contains_key(&main_pane),
                win.pane_hitboxes.contains_key(&first_overlay),
                win.pane_hitboxes.len(),
            )
        });
        assert!(has_main, "main pane hitbox must be present");
        assert!(has_first, "open overlay pane hitbox must be present");
        assert_eq!(count, 2);

        // 2. Closing the overlay prunes its stale hitbox while retaining the live main pane.
        let (has_main, has_first, count) = vcx.update(|window, cx| {
            view.update(cx, |host, cx| {
                host.overlay_pane = None;
                cx.notify();
            });
            let _ = window.draw(cx);
            let win_id = window.window_handle().window_id();
            let win = cx
                .global::<super::PaneSelectionRegistry>()
                .windows
                .get(&win_id)
                .expect("window selection tracked");
            (
                win.pane_hitboxes.contains_key(&main_pane),
                win.pane_hitboxes.contains_key(&first_overlay),
                win.pane_hitboxes.len(),
            )
        });
        assert!(has_main, "live main pane hitbox must remain intact");
        assert!(
            !has_first,
            "closed ephemeral overlay hitbox must be pruned from pane_hitboxes"
        );
        assert_eq!(count, 1);

        // 3. Repeatedly opening and closing ephemeral overlays never grows pane_hitboxes.
        for _ in 0..5 {
            let ephemeral = super::SelectionPaneId::new();
            vcx.update(|window, cx| {
                view.update(cx, |host, cx| {
                    host.overlay_pane = Some(ephemeral);
                    cx.notify();
                });
                let _ = window.draw(cx);
                view.update(cx, |host, cx| {
                    host.overlay_pane = None;
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
        }
        let final_count = vcx.update(|window, cx| {
            let win_id = window.window_handle().window_id();
            cx.global::<super::PaneSelectionRegistry>()
                .windows
                .get(&win_id)
                .expect("window selection tracked")
                .pane_hitboxes
                .len()
        });
        assert_eq!(
            final_count, 1,
            "pane_hitboxes must stay bounded to live panes after closing ephemeral overlays"
        );
    }

    #[gpui::test]
    fn offscreen_paragraph_is_culled_until_selection_is_active(cx: &mut gpui::TestAppContext) {
        use gpui::{
            AppContext as _, Context, ElementId, IntoElement, Modifiers, MouseButton,
            MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Render, SharedString,
            Styled as _, TextRun, Window, div, point, px,
        };
        use gpui_kit::base::{Root, TextSelection};
        use std::cell::RefCell;
        use std::rc::Rc;

        const VISIBLE_TEXT: &str = "Visible alpha link";
        const OFFSCREEN_TEXT: &str = "Offscreen beta link";

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let clicked: Rc<RefCell<Vec<super::LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let clicked_for_handler = clicked.clone();
        let handler: super::LinkHandler = Rc::new(move |target, _, _| {
            clicked_for_handler.borrow_mut().push(target);
        });

        struct ClippedHost {
            pane: super::SelectionPaneId,
            handler: super::LinkHandler,
        }

        impl Render for ClippedHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let app: &gpui::App = cx;
                let handler = self.handler.clone();
                let make_para =
                    |id: &'static str, text: &'static str, order: u64, url: &'static str| {
                        let theme =
                            super::RunTheme::body(app, id.into(), order, Some(handler.clone()));
                        let run = TextRun {
                            len: text.len(),
                            font: theme.base_font.clone(),
                            color: theme.foreground,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        super::SelectableParagraph::new(
                            ElementId::Name(id.into()),
                            SharedString::from(text),
                            vec![run],
                            vec![(0..text.len(), super::LinkTarget::Url(url.into()))],
                            order,
                            &theme,
                        )
                    };

                super::with_selection_pane(
                    self.pane,
                    div().w(px(300.)).h(px(200.)).overflow_hidden().child(
                        div()
                            .w(px(300.))
                            .flex()
                            .flex_col()
                            .child(make_para(
                                "cull-visible",
                                VISIBLE_TEXT,
                                100,
                                "https://example.com/visible",
                            ))
                            .child(div().h(px(1000.)).flex_none())
                            .child(make_para(
                                "cull-offscreen",
                                OFFSCREEN_TEXT,
                                200,
                                "https://example.com/offscreen",
                            )),
                    ),
                )
            }
        }

        LOCAL_LAYOUTS.with(|layouts| layouts.borrow_mut().clear());
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| ClippedHost {
                pane: super::SelectionPaneId::default(),
                handler,
            });
            Root::new(host, window, cx)
        });
        vcx.run_until_parked();

        // 1. No active selection: visible paragraph A paints & registers; off-screen paragraph B
        //    is culled without allocating ParagraphState or registering hitboxes/links.
        let (has_sel, live_entries) = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let win_id = window.window_handle().window_id();
            let live = cx
                .global::<super::PaneSelectionRegistry>()
                .windows
                .get(&win_id)
                .expect("window selection tracked")
                .entries
                .values()
                .filter(|entry| entry.alive.upgrade().is_some())
                .count();
            (TextSelection::has_selection(window, cx), live)
        });
        assert!(!has_sel);
        assert_eq!(
            live_entries, 1,
            "only the visible paragraph may allocate ParagraphState and register when idle"
        );
        let (painted_visible, painted_offscreen) = LOCAL_LAYOUTS.with(|layouts| {
            let layouts = layouts.borrow();
            (
                layouts.iter().any(|(t, _)| t.as_ref() == VISIBLE_TEXT),
                layouts.iter().any(|(t, _)| t.as_ref() == OFFSCREEN_TEXT),
            )
        });
        assert!(painted_visible, "visible paragraph must be painted");
        assert!(
            !painted_offscreen,
            "off-screen paragraph must be culled from paint"
        );

        // Clicking at off-screen coordinates must not activate the culled paragraph's link.
        let offscreen_pt = point(px(20.), px(1020.));
        vcx.simulate_event(MouseDownEvent {
            position: offscreen_pt,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            position: offscreen_pt,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
        });
        assert!(
            clicked.borrow().is_empty(),
            "culled off-screen paragraph must not fire link clicks"
        );

        // 2. Start a selection on paragraph A: TextSelection::has_selection becomes true, so
        //    off-screen paragraph B participates in selection registration while still skipping
        //    off-screen painting.
        let char_pos = |byte_ix: usize| {
            LOCAL_LAYOUTS.with(|layouts| {
                let layout = layouts
                    .borrow()
                    .iter()
                    .rev()
                    .find(|(t, _)| t.as_ref() == VISIBLE_TEXT)
                    .map(|(_, l)| l.clone())
                    .expect("visible paragraph layout recorded");
                let pos = layout
                    .position_for_index(byte_ix)
                    .expect("character position in layout");
                point(pos.x + px(1.), pos.y + layout.line_height() / 2.)
            })
        };
        let p_start = char_pos(0);
        let p_end = char_pos("Visible".len());
        vcx.simulate_event(MouseDownEvent {
            position: p_start,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: p_end,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        vcx.simulate_event(MouseUpEvent {
            position: p_end,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
        });

        LOCAL_LAYOUTS.with(|layouts| layouts.borrow_mut().clear());
        let (has_sel, selected, live_entries) = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let win_id = window.window_handle().window_id();
            let live = cx
                .global::<super::PaneSelectionRegistry>()
                .windows
                .get(&win_id)
                .expect("window selection tracked")
                .entries
                .values()
                .filter(|entry| entry.alive.upgrade().is_some())
                .count();
            (
                TextSelection::has_selection(window, cx),
                TextSelection::selected_text(window, cx),
                live,
            )
        });
        assert!(has_sel, "selection must be active after dragging");
        assert!(
            selected.contains("Visible"),
            "drag must select 'Visible', got {selected:?}"
        );
        assert_eq!(
            live_entries, 2,
            "off-screen paragraph must register to participate while selection is active"
        );
        let (painted_visible, painted_offscreen) = LOCAL_LAYOUTS.with(|layouts| {
            let layouts = layouts.borrow();
            (
                layouts.iter().any(|(t, _)| t.as_ref() == VISIBLE_TEXT),
                layouts.iter().any(|(t, _)| t.as_ref() == OFFSCREEN_TEXT),
            )
        });
        assert!(painted_visible, "visible paragraph must still paint");
        assert!(
            !painted_offscreen,
            "off-screen paragraph must still skip painting quads/text during active selection"
        );

        // 3. Clearing the selection returns to culling the off-screen paragraph cleanly.
        let (has_sel, live_entries) = vcx.update(|window, cx| {
            TextSelection::clear(window, cx);
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let win_id = window.window_handle().window_id();
            let live = cx
                .global::<super::PaneSelectionRegistry>()
                .windows
                .get(&win_id)
                .expect("window selection tracked")
                .entries
                .values()
                .filter(|entry| entry.alive.upgrade().is_some())
                .count();
            (TextSelection::has_selection(window, cx), live)
        });
        assert!(!has_sel, "selection must be cleared");
        assert_eq!(
            live_entries, 1,
            "clearing selection must reclaim the off-screen paragraph's ParagraphState"
        );
    }

    #[gpui::test]
    fn range_quads_handles_single_line_and_wrapped_multiline_spans(cx: &mut gpui::TestAppContext) {
        use gpui::{
            Bounds, Context, ElementId, IntoElement, ParentElement as _, Pixels, Point, Render,
            SharedString, Styled as _, TextLayout, TextRun, Window, div, px,
        };
        use std::ops::Range;

        const WRAPPED_TEXT: &str = "prefix alpha_one_segment beta_two_segment gamma_three_segment delta_four_segment suffix";
        const UTF8_TEXT: &str =
            "pre café_αβγ_🚀_segment_one café_αβγ_🚀_segment_two café_αβγ_🚀_segment_three end";
        const NEWLINE_TEXT: &str = "first_line\n\nthird_line";

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct WrapHost;

        impl Render for WrapHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let app: &gpui::App = cx;
                let make_para = |id: &'static str, text: &'static str, order: u64| {
                    let theme = super::RunTheme::body(app, id.into(), order, None);
                    // GPUI requires TextRuns not to span across `\n`; emit one run per line piece.
                    let runs: Vec<TextRun> = text
                        .split_inclusive('\n')
                        .map(|piece| TextRun {
                            len: piece.len(),
                            font: theme.base_font.clone(),
                            color: theme.foreground,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        })
                        .collect();
                    super::SelectableParagraph::new(
                        ElementId::Name(id.into()),
                        SharedString::from(text),
                        runs,
                        Vec::new(),
                        order,
                        &theme,
                    )
                };

                div()
                    .w(px(140.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(make_para("rq-wrapped", WRAPPED_TEXT, 10))
                    .child(make_para("rq-utf8", UTF8_TEXT, 20))
                    .child(make_para("rq-newline", NEWLINE_TEXT, 30))
            }
        }

        // Reference linear-scan oracle matching the original per-char range_quads algorithm.
        fn reference_range_quads(
            text: &str,
            layout: &TextLayout,
            range: Range<usize>,
        ) -> Vec<Bounds<Pixels>> {
            let (Some(start), Some(end)) = (
                layout.position_for_index(range.start),
                layout.position_for_index(range.end),
            ) else {
                return Vec::new();
            };
            let line_height = layout.line_height();
            let quad = |y: Pixels, left: Pixels, right: Pixels| {
                Bounds::from_corners(Point::new(left, y), Point::new(right, y + line_height))
            };
            if start.y == end.y {
                return vec![quad(start.y, start.x, end.x)];
            }
            let left = layout.bounds().left();
            let mut quads = Vec::new();
            let (mut y, mut from, mut to) = (start.y, start.x, start.x);
            for ix in (range.start..=range.end).filter(|ix| text.is_char_boundary(*ix)) {
                let Some(at) = layout.position_for_index(ix) else {
                    continue;
                };
                if at.y == y {
                    to = to.max(at.x);
                    continue;
                }
                if to - from > px(1.) {
                    quads.push(quad(y, from, to));
                }
                (y, from, to) = (at.y, left, at.x);
            }
            if to - from > px(1.) {
                quads.push(quad(y, from, to));
            }
            quads
        }

        LOCAL_LAYOUTS.with(|layouts| layouts.borrow_mut().clear());
        let (_view, vcx) = cx.add_window_view(|_, _| WrapHost);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let layout_for = |needle: &str| {
            LOCAL_LAYOUTS.with(|layouts| {
                layouts
                    .borrow()
                    .iter()
                    .rev()
                    .find(|(t, _)| t.as_ref() == needle)
                    .map(|(_, l)| l.clone())
                    .expect("paragraph layout recorded")
            })
        };

        let make_probe = |text: &'static str, cx: &gpui::App| {
            let theme = super::RunTheme::body(cx, "rq-probe".into(), 0, None);
            let run = TextRun {
                len: text.len(),
                font: theme.base_font.clone(),
                color: theme.foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            super::SelectableParagraph::new(
                ElementId::Name("rq-probe".into()),
                SharedString::from(text),
                vec![run],
                Vec::new(),
                0,
                &theme,
            )
        };

        let wrapped_layout = layout_for(WRAPPED_TEXT);
        let utf8_layout = layout_for(UTF8_TEXT);
        let newline_layout = layout_for(NEWLINE_TEXT);

        vcx.update(|_, cx| {
            let wrapped_para = make_probe(WRAPPED_TEXT, cx);

            // 1. Single-line range (O(1) fast path).
            let single_range = 0.."prefix".len();
            let single = wrapped_para.range_quads(&wrapped_layout, single_range.clone());
            assert_eq!(
                single.len(),
                1,
                "single-line span produces exactly one quad"
            );
            assert_eq!(
                single,
                reference_range_quads(WRAPPED_TEXT, &wrapped_layout, single_range),
            );

            // 2. Multi-line (>= 3 lines) wrapped inline code / mention span.
            let span_start = "prefix ".len();
            let span_end = WRAPPED_TEXT.len() - " suffix".len();
            let multi_range = span_start..span_end;
            let multi = wrapped_para.range_quads(&wrapped_layout, multi_range.clone());
            assert!(
                multi.len() >= 3,
                "wrapped range in 140px column must span at least 3 lines, got {}",
                multi.len()
            );
            assert_eq!(
                multi,
                reference_range_quads(WRAPPED_TEXT, &wrapped_layout, multi_range),
                "binary-search range_quads must match linear scan for 3+ wrapped lines"
            );

            // 3. Range starting directly on a wrap boundary: closing line gets no box.
            let first_y = wrapped_layout.position_for_index(0).expect("start pos").y;
            let wrap_boundary = WRAPPED_TEXT
                .char_indices()
                .map(|(ix, _)| ix)
                .take_while(|&ix| {
                    wrapped_layout
                        .position_for_index(ix)
                        .is_some_and(|p| p.y == first_y)
                })
                .last()
                .expect("wrap boundary on line 0");
            let boundary_range = wrap_boundary..span_end;
            let boundary_quads = wrapped_para.range_quads(&wrapped_layout, boundary_range.clone());
            assert_eq!(
                boundary_quads,
                reference_range_quads(WRAPPED_TEXT, &wrapped_layout, boundary_range),
                "range starting at wrap boundary must match linear scan"
            );
            assert!(
                boundary_quads
                    .first()
                    .expect("wrapped range produces at least one quad")
                    .top()
                    > first_y,
                "line only touched at wrap boundary must not emit a quad"
            );

            // 4. Multi-byte UTF-8 wrapped span.
            let utf8_para = make_probe(UTF8_TEXT, cx);
            let utf8_range = "pre ".len()..UTF8_TEXT.len() - " end".len();
            let utf8_quads = utf8_para.range_quads(&utf8_layout, utf8_range.clone());
            assert!(
                utf8_quads.len() >= 3,
                "UTF-8 wrapped range must span at least 3 lines, got {}",
                utf8_quads.len()
            );
            assert_eq!(
                utf8_quads,
                reference_range_quads(UTF8_TEXT, &utf8_layout, utf8_range),
                "binary-search range_quads must match linear scan for multi-byte UTF-8"
            );

            // 5. Hard newlines with an empty middle line.
            let nl_para = make_probe(NEWLINE_TEXT, cx);
            let nl_range = 0..NEWLINE_TEXT.len();
            let nl_quads = nl_para.range_quads(&newline_layout, nl_range.clone());
            assert_eq!(
                nl_quads.len(),
                2,
                "empty middle line between hard newlines must not emit a quad"
            );
            assert_eq!(
                nl_quads,
                reference_range_quads(NEWLINE_TEXT, &newline_layout, nl_range),
                "binary-search range_quads must match linear scan across hard newlines"
            );
        });
    }

    #[gpui::test]
    fn drag_and_double_click_selection_work_immediately_after_scrolling(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            AppContext as _, Context, IntoElement, Modifiers, MouseButton, MouseDownEvent,
            MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Render, Styled as _, Window,
            point, px,
        };
        use gpui_kit::base::{Root, TextSelection};
        use gpui_kit::component::v_flex;
        use std::cell::RefCell;
        use std::rc::Rc;

        const FIRST_LINE: &str = "First scrollable alpha beta";
        const SECOND_LINE: &str = "Second scrollable gamma delta";

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct ScrollSelectHost {
            pane: super::SelectionPaneId,
            offset_y: Pixels,
        }

        impl Render for ScrollSelectHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                super::with_selection_pane(
                    self.pane,
                    v_flex()
                        .size_full()
                        .pt(self.offset_y)
                        .pl(px(12.))
                        .gap(px(16.))
                        .child(super::super::selectable_text(
                            "scroll-sel-1",
                            0,
                            FIRST_LINE.to_owned(),
                            None,
                            100,
                            cx,
                        ))
                        .child(super::super::selectable_text(
                            "scroll-sel-2",
                            1,
                            SECOND_LINE.to_owned(),
                            None,
                            200,
                            cx,
                        )),
                )
            }
        }

        let pane = super::SelectionPaneId::default();
        let host_slot: Rc<RefCell<Option<gpui::Entity<ScrollSelectHost>>>> =
            Rc::new(RefCell::new(None));
        LOCAL_LAYOUTS.with(|layouts| layouts.borrow_mut().clear());
        let (_root, vcx) = cx.add_window_view({
            let host_slot = host_slot.clone();
            move |window, cx| {
                let host = cx.new(|_| ScrollSelectHost {
                    pane,
                    offset_y: px(12.),
                });
                *host_slot.borrow_mut() = Some(host.clone());
                Root::new(host, window, cx)
            }
        });
        let host = host_slot
            .borrow()
            .clone()
            .expect("ScrollSelectHost mounted");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let pending_count = |vcx: &mut gpui::VisualTestContext| {
            vcx.update(|window, cx| {
                let win_id = window.window_handle().window_id();
                cx.global::<super::PaneSelectionRegistry>()
                    .windows
                    .get(&win_id)
                    .expect("window tracked")
                    .entries
                    .values()
                    .filter(|e| e.alive.upgrade().is_some() && e.pending_run.is_some())
                    .count()
            })
        };

        let char_pos = |needle: &str, byte_ix: usize| {
            LOCAL_LAYOUTS.with(|layouts| {
                let layout = layouts
                    .borrow()
                    .iter()
                    .rev()
                    .find(|(t, _)| t.as_ref() == needle)
                    .map(|(_, l)| l.clone())
                    .expect("paragraph layout recorded");
                let pos = layout
                    .position_for_index(byte_ix)
                    .expect("character position in layout");
                point(pos.x + px(1.), pos.y + layout.line_height() / 2.)
            })
        };

        // 1. Simulate active scroll moving both paragraphs down by 80px while no selection is
        //    active: both paragraphs stage `pending_run` instead of calling `update_runs`.
        crate::perf::reset_for_test();
        crate::perf::record_scroll_activity();
        vcx.update(|window, cx| {
            host.update(cx, |host, cx| {
                host.offset_y = px(92.);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert_eq!(
            pending_count(vcx),
            2,
            "visible paragraphs must defer update_runs while scrolling with no active selection"
        );

        // 2. Immediately drag-select "alpha" on the moved first line (while still in active scroll).
        let alpha_start = FIRST_LINE.find("alpha").expect("alpha offset");
        let alpha_end = alpha_start + "alpha".len();
        let p_start = char_pos(FIRST_LINE, alpha_start);
        let p_end = char_pos(FIRST_LINE, alpha_end);
        vcx.simulate_event(MouseDownEvent {
            position: p_start,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: p_end,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        vcx.simulate_event(MouseUpEvent {
            position: p_end,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
        });
        let dragged = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            TextSelection::selected_text(window, cx)
        });
        assert_eq!(
            dragged.trim(),
            "alpha",
            "drag-selection immediately after scroll must select exact text"
        );

        // 3. Clear selection, scroll again to a new vertical offset, and immediately double-click
        //    "gamma" on the second line (exercises synchronous `runs` lookup in `select_at`).
        crate::perf::record_scroll_activity();
        vcx.update(|window, cx| {
            TextSelection::clear(window, cx);
            host.update(cx, |host, cx| {
                host.offset_y = px(160.);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert_eq!(
            pending_count(vcx),
            2,
            "scrolling again after clearing selection must resume deferring update_runs"
        );
        let gamma_mid = SECOND_LINE.find("gamma").expect("gamma offset") + 2;
        let p_gamma = char_pos(SECOND_LINE, gamma_mid);
        vcx.simulate_event(MouseDownEvent {
            position: p_gamma,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            position: p_gamma,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 2,
        });
        let word = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            TextSelection::selected_text(window, cx)
        });
        assert_eq!(
            word.trim(),
            "gamma",
            "double-click immediately after scroll must flush pending runs and select 'gamma'"
        );

        crate::perf::reset_for_test();
    }

    #[gpui::test]
    fn prune_now_reclaims_pending_panes_without_live_pending_runs(cx: &mut gpui::TestAppContext) {
        use gpui::{
            Bounds, Context, HitboxBehavior, IntoElement, Render, SharedString, Styled as _,
            TextLayout, Window, canvas, px,
        };
        use std::cell::Cell;
        use std::rc::Rc;

        cx.update(|cx| {
            gpui_kit::init(cx);
        });

        let ran = Rc::new(Cell::new(false));
        let ran_in_prepaint = ran.clone();

        struct Probe(Rc<Cell<bool>>);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let ran = self.0.clone();
                canvas(
                    move |bounds, window, cx| {
                        if ran.replace(true) {
                            return;
                        }
                        let pane_live_pending = super::SelectionPaneId::new();
                        let pane_closed = super::SelectionPaneId::new();
                        let pane_live_flushed = super::SelectionPaneId::new();
                        let mut win = super::WindowPaneSelection::new();

                        let make_pending = |order| {
                            Some(super::PendingRun {
                                text: SharedString::from("row"),
                                layout: TextLayout::default(),
                                bounds: Bounds::default(),
                                document_order: order,
                            })
                        };

                        let alive_pending = Rc::new(());
                        let handle_pending =
                            super::TextSelectionHandle::new(SharedString::default(), cx);
                        win.entries.insert(
                            handle_pending.entity_id(),
                            super::PaneParagraphEntry {
                                pane: pane_live_pending,
                                handle: handle_pending,
                                hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
                                bounds: Bounds::default(),
                                document_order: 1,
                                alive: Rc::downgrade(&alive_pending),
                                pending_run: make_pending(1),
                            },
                        );

                        let alive_closed = Rc::new(());
                        let handle_closed =
                            super::TextSelectionHandle::new(SharedString::default(), cx);
                        win.entries.insert(
                            handle_closed.entity_id(),
                            super::PaneParagraphEntry {
                                pane: pane_closed,
                                handle: handle_closed,
                                hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
                                bounds: Bounds::default(),
                                document_order: 2,
                                alive: Rc::downgrade(&alive_closed),
                                pending_run: make_pending(2),
                            },
                        );

                        let alive_flushed = Rc::new(());
                        let handle_flushed =
                            super::TextSelectionHandle::new(SharedString::default(), cx);
                        win.entries.insert(
                            handle_flushed.entity_id(),
                            super::PaneParagraphEntry {
                                pane: pane_live_flushed,
                                handle: handle_flushed,
                                hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
                                bounds: Bounds::default(),
                                document_order: 3,
                                alive: Rc::downgrade(&alive_flushed),
                                pending_run: None,
                            },
                        );

                        win.pending_panes
                            .extend([pane_live_pending, pane_closed, pane_live_flushed]);
                        drop(alive_closed);

                        win.prune_now();

                        assert_eq!(
                            win.pending_panes,
                            vec![pane_live_pending],
                            "prune_now must drop closed and flushed panes from pending_panes while preserving live pending panes"
                        );
                        drop(alive_pending);
                        drop(alive_flushed);
                    },
                    |_, _, _, _| {},
                )
                .w(px(10.))
                .h(px(10.))
            }
        }

        let (_view, vcx) = cx.add_window_view(move |_, _| Probe(ran_in_prepaint));
        vcx.run_until_parked();
        assert!(ran.get(), "prepaint probe must have executed");
    }
}
