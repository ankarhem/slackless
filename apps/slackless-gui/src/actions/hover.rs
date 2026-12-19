//! Floating message hover toolbar and unified [`HoverOverlay`] / [`HoverHandle`] lifecycle.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size, h_flex};
use gpui_kit::gpui::{
    Anchor, AnyElement, App, Div, ElementId, Entity, EntityId, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, WindowId, div, px,
};

use super::menu::{MenuOrigin, actions_menu};
use super::{ActionHandler, ActionSet, MessageAction};
use crate::emoji;
use crate::fixtures::Fixtures;

/// Slack's hover-bar buttons: 32px squares.
const BAR_BUTTON: Size = Size::Medium;

fn toolbar_button(id: String, handler: &ActionHandler, action: MessageAction) -> Button {
    let handler = handler.clone();
    Button::new(SharedString::from(id))
        .ghost()
        .with_size(BAR_BUTTON)
        .on_click(move |_, window, cx| handler(action.clone(), window, cx))
}

/// Shared hover/open state linking a host row (e.g. a message or staged GIF card) with its
/// overhanging floating interaction overlay (e.g. `hover_toolbar` at `top: -16px`).
#[derive(Clone, Copy, Default)]
struct HoverOverlayState {
    host: bool,
    overlay: bool,
    menu: bool,
    pending_host: bool,
    settle_gen: u64,
}

impl HoverOverlayState {
    fn revealed(self) -> bool {
        self.host || self.overlay || self.menu
    }
}

#[derive(Clone, Copy)]
enum HoverTarget {
    Host,
    Overlay,
    Menu,
}

/// Callback invoked whenever a [`HoverOverlay`]'s unified revealed state transitions.
type RevealCallback = Rc<dyn Fn(bool, &mut Window, &mut App)>;

/// Builder closure for a [`HoverOverlay`] element tree.
type HoverOverlayBuilder = Box<dyn FnOnce(HoverHandle, &mut Window, &mut App) -> AnyElement>;

/// Single coalesced deferred-reveal target per window while active scrolling suppresses
/// transient row hover churn.
struct PendingScrollHover {
    state: WeakEntity<HoverOverlayState>,
    settle_gen: u64,
    owner_view: EntityId,
    on_revealed: Option<RevealCallback>,
}

#[derive(Default)]
struct WindowScrollSettle {
    pending: Option<PendingScrollHover>,
    timer_running: bool,
}

#[derive(Default)]
struct ScrollSettleHover {
    windows: HashMap<WindowId, WindowScrollSettle>,
    #[cfg(test)]
    spawned_tasks: usize,
}

impl Global for ScrollSettleHover {}

fn clear_pending_state(state: &WeakEntity<HoverOverlayState>, cx: &mut App) {
    let _ = state.update(cx, |s, _| {
        s.pending_host = false;
        s.settle_gen = s.settle_gen.wrapping_add(1);
    });
}

fn schedule_scroll_settle_hover(
    state: &Entity<HoverOverlayState>,
    owner_view: EntityId,
    on_revealed: &Option<RevealCallback>,
    window: &mut Window,
    cx: &mut App,
) {
    let settle_gen = state.update(cx, |s, _| {
        if s.host {
            return None;
        }
        s.pending_host = true;
        s.settle_gen = s.settle_gen.wrapping_add(1);
        Some(s.settle_gen)
    });
    let Some(settle_gen) = settle_gen else {
        return;
    };

    let window_id = window.window_handle().window_id();
    if cx
        .try_global::<ScrollSettleHover>()
        .is_some_and(|g| !g.windows.is_empty() && !g.windows.contains_key(&window_id))
    {
        let live: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
        cx.default_global::<ScrollSettleHover>()
            .windows
            .retain(|id, _| live.contains(id));
    }

    let (prev_state, should_spawn) = {
        let global = cx.default_global::<ScrollSettleHover>();
        let entry = global.windows.entry(window_id).or_default();
        let prev = entry.pending.replace(PendingScrollHover {
            state: state.downgrade(),
            settle_gen,
            owner_view,
            on_revealed: on_revealed.clone(),
        });
        let should_spawn = !entry.timer_running;
        if should_spawn {
            entry.timer_running = true;
            #[cfg(test)]
            {
                global.spawned_tasks += 1;
            }
        }
        (prev.map(|p| p.state), should_spawn)
    };

    if let Some(prev) = prev_state
        && prev.entity_id() != state.entity_id()
    {
        clear_pending_state(&prev, cx);
    }

    if !should_spawn {
        return;
    }

    window
        .spawn(cx, async move |cx| {
            loop {
                if let Some(rem) = crate::perf::scroll_settle_remaining() {
                    cx.background_executor()
                        .timer(rem + std::time::Duration::from_millis(20))
                        .await;
                    if crate::perf::scroll_settle_remaining().is_some() {
                        let keep_running = cx
                            .update(|_, cx| {
                                let still_pending = cx
                                    .try_global::<ScrollSettleHover>()
                                    .and_then(|g| g.windows.get(&window_id))
                                    .and_then(|w| w.pending.as_ref())
                                    .is_some_and(|p| {
                                        p.state.upgrade().is_some_and(|e| {
                                            let s = e.read(cx);
                                            s.pending_host && s.settle_gen == p.settle_gen
                                        })
                                    });
                                if !still_pending && cx.has_global::<ScrollSettleHover>() {
                                    cx.global_mut::<ScrollSettleHover>()
                                        .windows
                                        .remove(&window_id);
                                }
                                still_pending
                            })
                            .unwrap_or(false);
                        if !keep_running {
                            return;
                        }
                        continue;
                    }
                }
                let _ = cx.update(|window, cx| {
                    let pending = if cx.has_global::<ScrollSettleHover>() {
                        cx.global_mut::<ScrollSettleHover>()
                            .windows
                            .remove(&window_id)
                            .and_then(|w| w.pending)
                    } else {
                        None
                    };
                    let Some(pending) = pending else {
                        return;
                    };
                    let Ok((was, now)) = pending.state.update(cx, |s, _| {
                        if !s.pending_host || s.settle_gen != pending.settle_gen {
                            return (false, false);
                        }
                        let was = s.revealed();
                        s.pending_host = false;
                        s.host = true;
                        (was, s.revealed())
                    }) else {
                        return;
                    };
                    if was != now {
                        if let Some(cb) = &pending.on_revealed {
                            cb(now, window, cx);
                        }
                        cx.notify(pending.owner_view);
                    }
                });
                return;
            }
        })
        .detach();
}

fn clear_scroll_settle_slot(
    window_id: WindowId,
    state_id: EntityId,
    clear_any: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ScrollSettleHover>() {
        return;
    }
    let stale = {
        let global = cx.global_mut::<ScrollSettleHover>();
        global.windows.get_mut(&window_id).and_then(|entry| {
            let matches = entry
                .pending
                .as_ref()
                .is_some_and(|p| clear_any || p.state.entity_id() == state_id);
            if matches { entry.pending.take() } else { None }
        })
    };
    if let Some(prev) = stale
        && prev.state.entity_id() != state_id
    {
        clear_pending_state(&prev.state, cx);
    }
}

/// Handle passed to [`HoverOverlay`]'s builder so the host element, its overhanging floating
/// overlay, and any dropdown menus inside the overlay share a single hover lifecycle.
#[derive(Clone)]
pub struct HoverHandle {
    state: Entity<HoverOverlayState>,
    owner_view: EntityId,
    on_revealed: Option<RevealCallback>,
}

impl HoverHandle {
    /// Whether the host, its overhanging overlay, or an open menu inside the overlay is active.
    pub fn revealed(&self, cx: &App) -> bool {
        self.state.read(cx).revealed()
    }

    /// Attach to the host element (`Stateful<Div>::on_hover`).
    pub fn host_on_hover(&self) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        self.transition(HoverTarget::Host)
    }

    /// Attach to the overhanging interactive overlay (`Stateful<Div>::on_hover`).
    pub fn overlay_on_hover(&self) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        self.transition(HoverTarget::Overlay)
    }

    /// Attach to a dropdown menu (`DropdownMenuPopover::on_open_change`) inside the overlay so
    /// moving the pointer into the popup menu keeps the overlay mounted until dismissal.
    pub fn menu_on_open_change(&self) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        self.transition(HoverTarget::Menu)
    }

    fn transition(&self, target: HoverTarget) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        let state = self.state.clone();
        let owner_view = self.owner_view;
        let on_revealed = self.on_revealed.clone();
        move |next: &bool, window: &mut Window, cx: &mut App| {
            let next = *next;
            if matches!(target, HoverTarget::Host) && next && crate::perf::is_actively_scrolling() {
                schedule_scroll_settle_hover(&state, owner_view, &on_revealed, window, cx);
                return;
            }
            if matches!(target, HoverTarget::Host) {
                clear_scroll_settle_slot(
                    window.window_handle().window_id(),
                    state.entity_id(),
                    next,
                    cx,
                );
            }
            let (was, now) = state.update(cx, |s, _| {
                let was = s.revealed();
                match target {
                    HoverTarget::Host => {
                        s.pending_host = false;
                        s.settle_gen = s.settle_gen.wrapping_add(1);
                        s.host = next;
                    }
                    HoverTarget::Overlay => s.overlay = next,
                    HoverTarget::Menu => s.menu = next,
                }
                (was, s.revealed())
            });
            if was != now {
                if let Some(cb) = &on_revealed {
                    cb(now, window, cx);
                }
                cx.notify(owner_view);
            }
        }
    }
}

/// Wraps a host element and its overhanging floating interaction panel so moving the pointer
/// off the host onto the overhanging portion of the overlay keeps the panel open, keeps the
/// host highlighted, and blocks non-scroll mouse events (`.block_mouse_except_scroll()`) on
/// whatever sits beneath the overlay; while hidden, the overlay is omitted completely so it
/// never steals hover or clicks from neighboring rows.
#[derive(IntoElement)]
pub struct HoverOverlay {
    id: ElementId,
    on_revealed: Option<RevealCallback>,
    render: HoverOverlayBuilder,
}

impl HoverOverlay {
    pub fn new(
        id: impl Into<ElementId>,
        render: impl FnOnce(HoverHandle, &mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            on_revealed: None,
            render: Box::new(render),
        }
    }

    pub fn on_revealed(mut self, f: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_revealed = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for HoverOverlay {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let owner_view = window.current_view();
        let state = window.use_keyed_state(
            SharedString::from(format!("hover-overlay:{}", self.id)),
            cx,
            |_, _| HoverOverlayState::default(),
        );
        let handle = HoverHandle {
            state,
            owner_view,
            on_revealed: self.on_revealed,
        };
        (self.render)(handle, window, cx)
    }
}

/// The floating hover bar of one message row; mounted while `hover.revealed(cx)` is true and
/// kept open while the pointer is anywhere inside the bar (including the overhanging top half
/// above the row's bounds) or inside its "More actions" menu.
pub fn hover_toolbar(
    key: &str,
    quick: &[String],
    fixtures: &Fixtures,
    set: ActionSet,
    handler: &ActionHandler,
    hover: &HoverHandle,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    // Like Slack's, the bar straddles the row's top edge. Blocking non-scroll mouse events
    // prevents the row or divider underneath the top half from stealing hover/clicks while
    // keeping wheel/trackpad scrolling over the toolbar smooth and uninterrupted.
    let mut bar = h_flex()
        .id(SharedString::from(format!("{key}-toolbar")))
        .gap_0p5()
        .p_0p5()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .shadow_sm()
        .absolute()
        .top(px(-16.))
        .right_2()
        .block_mouse_except_scroll()
        .on_hover(hover.overlay_on_hover());
    for name in quick {
        let code = name.trim().trim_matches(':').trim();
        let art = match emoji::resolve(code, fixtures) {
            emoji::ResolvedEmoji::Glyph(glyph) => emoji::EmojiArt::Glyph(glyph),
            emoji::ResolvedEmoji::Image(image) => emoji::EmojiArt::Image(image.source()),
            emoji::ResolvedEmoji::Unknown => continue,
        };
        let btn_id = format!("{key}-quick-{code}");
        let selector = btn_id.clone();
        let button = toolbar_button(btn_id, handler, MessageAction::React(code.to_owned()))
            .debug_selector(move || selector.clone())
            .tooltip(format!(":{code}:"));
        let button = match art {
            emoji::EmojiArt::Glyph(glyph) => button.label(glyph),
            emoji::EmojiArt::Image(_) => {
                let image_selector = format!("{key}-quick-{code}-image");
                button.size(px(32.)).p_0().child(
                    div()
                        .debug_selector(move || image_selector.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(art.element(px(18.))),
                )
            }
            emoji::EmojiArt::Text(_) => continue,
        };
        bar = bar.child(button);
    }
    let pick = handler.clone();
    bar = bar.child(
        Button::new(SharedString::from(format!("{key}-react")))
            .ghost()
            .with_size(BAR_BUTTON)
            .icon(IconName::FaceSlightlySmilingPlus)
            .tooltip("Add reaction")
            .on_click(move |event, window, cx| {
                pick(MessageAction::PickReaction(event.position()), window, cx);
            }),
    );
    if set.reply {
        bar = bar.child(
            toolbar_button(
                format!("{key}-reply"),
                handler,
                MessageAction::ReplyInThread,
            )
            .icon(IconName::MessageSquareReply)
            .tooltip("Reply in thread"),
        );
    }
    let menu_handler = handler.clone();
    bar.child(
        toolbar_button(format!("{key}-forward"), handler, MessageAction::Forward)
            .icon(IconName::Forward)
            .tooltip("Forward message"),
    )
    .child(
        toolbar_button(format!("{key}-save"), handler, MessageAction::SaveForLater)
            .icon(IconName::Bookmark)
            .tooltip(if set.saved {
                "Remove from saved"
            } else {
                "Save for later"
            }),
    )
    .child(
        Button::new(SharedString::from(format!("{key}-more")))
            .ghost()
            .with_size(BAR_BUTTON)
            .icon(IconName::EllipsisVertical)
            .tooltip("More actions")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                actions_menu(menu, set, &menu_handler, MenuOrigin::More, window, cx)
            })
            .on_open_change(hover.menu_on_open_change()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::v_flex;
    use gpui_kit::gpui::prelude::FluentBuilder as _;
    use gpui_kit::gpui::{
        self, Bounds, Context, Modifiers, MouseButton, Pixels, Render, canvas, point,
    };
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

    #[gpui::test]
    fn hover_toolbar_stays_open_and_clickable_in_overhanging_top_half(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct Harness {
            fixtures: Arc<Fixtures>,
            above_clicks: Rc<Cell<u32>>,
            picked: Rc<Cell<u32>>,
            scroll_events: Rc<Cell<u32>>,
            revealed_now: Rc<Cell<bool>>,
            row_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
            bar_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
        }

        impl Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let fixtures = self.fixtures.clone();
                let above_clicks = self.above_clicks.clone();
                let picked = self.picked.clone();
                let scroll_events = self.scroll_events.clone();
                let revealed_now = self.revealed_now.clone();
                let row_bounds = self.row_bounds.clone();
                let bar_bounds = self.bar_bounds.clone();
                let handler: ActionHandler = Rc::new(move |action, _, _| {
                    if matches!(action, MessageAction::PickReaction(_)) {
                        picked.set(picked.get() + 1);
                    }
                });
                let set = ActionSet {
                    own: false,
                    reply: true,
                    saved: false,
                    pinned: false,
                    in_thread: false,
                };
                v_flex()
                    .id("scroll-host")
                    .w(px(500.))
                    .h(px(200.))
                    .overflow_y_scroll()
                    .on_scroll(move |_, _, _| {
                        scroll_events.set(scroll_events.get() + 1);
                    })
                    .child(
                        // Upper row / divider right above the target message.
                        div()
                            .id("upper-row")
                            .w_full()
                            .h(px(60.))
                            .on_click(move |_, _, _| above_clicks.set(above_clicks.get() + 1)),
                    )
                    .child(HoverOverlay::new("msg-b", move |hover, _, cx| {
                        let revealed = hover.revealed(cx);
                        revealed_now.set(revealed);
                        let rb = row_bounds.clone();
                        let bb = bar_bounds.clone();
                        div()
                            .id("msg-b")
                            .relative()
                            .w_full()
                            .h(px(60.))
                            .child(
                                canvas(
                                    move |bounds, _, _| *rb.borrow_mut() = Some(bounds),
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .when(revealed, |row| {
                                row.child(
                                    hover_toolbar(
                                        "msg-b",
                                        &[],
                                        &fixtures,
                                        set,
                                        &handler,
                                        &hover,
                                        cx,
                                    )
                                    .child(
                                        canvas(
                                            move |bounds, _, _| {
                                                *bb.borrow_mut() = Some(bounds);
                                            },
                                            |_, _, _, _| {},
                                        )
                                        .absolute()
                                        .inset_0(),
                                    ),
                                )
                            })
                            .on_hover(hover.host_on_hover())
                            .into_any_element()
                    }))
            }
        }

        let fixtures = Arc::new(crate::fixtures::load());
        let above_clicks = Rc::new(Cell::new(0));
        let picked = Rc::new(Cell::new(0));
        let scroll_events = Rc::new(Cell::new(0));
        let revealed_now = Rc::new(Cell::new(false));
        let row_bounds = Rc::new(RefCell::new(None));
        let bar_bounds = Rc::new(RefCell::new(None));

        let (_view, cx) = cx.add_window_view({
            let (above_clicks, picked, scroll_events, revealed_now, row_bounds, bar_bounds) = (
                above_clicks.clone(),
                picked.clone(),
                scroll_events.clone(),
                revealed_now.clone(),
                row_bounds.clone(),
                bar_bounds.clone(),
            );
            move |_, _| Harness {
                fixtures,
                above_clicks,
                picked,
                scroll_events,
                revealed_now,
                row_bounds,
                bar_bounds,
            }
        });
        cx.run_until_parked();

        // 1. Before hovering msg-b, clicking in the upper row (where msg-b's top half will hang)
        //    hits the upper row and does NOT reveal msg-b's toolbar.
        let rb = row_bounds.borrow().expect("row bounds recorded");
        let overhang_y = rb.origin.y - px(6.);
        let probe_x = rb.right() - px(160.);
        cx.simulate_mouse_move(point(probe_x, overhang_y), None, Modifiers::none());
        cx.run_until_parked();
        assert!(
            !revealed_now.get(),
            "hovering above msg-b must not reveal hidden toolbar"
        );
        cx.simulate_click(point(probe_x, overhang_y), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(above_clicks.get(), 1);
        assert_eq!(picked.get(), 0);

        // 2. Hover inside msg-b -> toolbar appears and overhangs above msg-b.
        cx.simulate_mouse_move(
            point(rb.origin.x + px(40.), rb.origin.y + px(30.)),
            None,
            Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(revealed_now.get(), "hovering msg-b must reveal toolbar");
        let bb = bar_bounds.borrow().expect("toolbar bounds recorded");
        assert!(
            bb.origin.y < rb.origin.y,
            "toolbar top ({:?}) must overhang above row top ({:?})",
            bb.origin.y,
            rb.origin.y
        );

        // 3. Move pointer into the TOP HALF of the first button (Add reaction smile icon),
        //    strictly ABOVE msg-b's top edge -> toolbar must STAY open and clicking it must
        //    trigger PickReaction WITHOUT clicking the upper row underneath.
        let smile_top_half = point(bb.origin.x + px(16.), bb.origin.y + px(6.));
        assert!(smile_top_half.y < rb.origin.y);
        cx.simulate_mouse_move(smile_top_half, None, Modifiers::none());
        cx.run_until_parked();
        assert!(
            revealed_now.get(),
            "hovering the overhanging top half of the toolbar must keep it open"
        );
        cx.simulate_mouse_down(smile_top_half, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(smile_top_half, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            picked.get(),
            1,
            "clicking top half of smile button must trigger PickReaction"
        );
        assert_eq!(
            above_clicks.get(),
            1,
            "occluded upper row must not receive clicks through toolbar"
        );

        // 3b. Scrolling while the pointer intersects the hover toolbar must still reach the
        //     underlying scroll container instead of aborting scroll.
        cx.simulate_event(gpui::ScrollEvent {
            position: smile_top_half,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-40.))),
            touch_phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        cx.run_until_parked();
        assert_eq!(
            scroll_events.get(),
            1,
            "scroll wheel over hover toolbar must pass through to the scrollable list"
        );

        // 4. Move pointer completely outside both msg-b and its toolbar -> toolbar closes.
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.run_until_parked();
        assert!(
            !revealed_now.get(),
            "leaving both row and toolbar must close toolbar"
        );
    }

    #[gpui::test]
    fn hover_toolbar_renders_custom_and_aliased_quick_reactions_and_emits_name(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::fixtures::EmojiImage;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fixtures = crate::fixtures::load();
        fixtures.custom_emoji.insert(
            "shipit".into(),
            EmojiImage::Url("https://cdn.example/shipit.png".into()),
        );
        fixtures
            .custom_emoji_aliases
            .insert("ship_rocket".into(), "rocket".into());
        let fixtures = Arc::new(fixtures);
        let quick = vec![
            "white_check_mark".to_owned(),
            "ship_rocket".to_owned(),
            "shipit".to_owned(),
            "deleted_custom".to_owned(),
        ];

        struct QuickHarness {
            fixtures: Arc<Fixtures>,
            quick: Vec<String>,
            reacted: Rc<RefCell<Vec<String>>>,
            row_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
        }

        impl Render for QuickHarness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let fixtures = self.fixtures.clone();
                let quick = self.quick.clone();
                let reacted = self.reacted.clone();
                let row_bounds = self.row_bounds.clone();
                let handler: ActionHandler = Rc::new(move |action, _, _| {
                    if let MessageAction::React(name) = action {
                        reacted.borrow_mut().push(name);
                    }
                });
                let set = ActionSet {
                    own: false,
                    reply: true,
                    saved: false,
                    pinned: false,
                    in_thread: false,
                };
                v_flex()
                    .w(px(600.))
                    .h(px(200.))
                    .pt(px(40.))
                    .child(HoverOverlay::new("msg-q", move |hover, _, cx| {
                        let revealed = hover.revealed(cx);
                        let rb = row_bounds.clone();
                        div()
                            .id("msg-q")
                            .relative()
                            .w_full()
                            .h(px(60.))
                            .child(
                                canvas(
                                    move |bounds, _, _| *rb.borrow_mut() = Some(bounds),
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .when(revealed, |row| {
                                row.child(hover_toolbar(
                                    "msg-q", &quick, &fixtures, set, &handler, &hover, cx,
                                ))
                            })
                            .on_hover(hover.host_on_hover())
                            .into_any_element()
                    }))
            }
        }

        let reacted = Rc::new(RefCell::new(Vec::new()));
        let row_bounds = Rc::new(RefCell::new(None));
        let (_view, vcx) = cx.add_window_view({
            let (reacted, row_bounds) = (reacted.clone(), row_bounds.clone());
            move |_, _| QuickHarness {
                fixtures,
                quick,
                reacted,
                row_bounds,
            }
        });
        vcx.run_until_parked();

        // Hover the message row so the toolbar mounts.
        let rb = row_bounds.borrow().expect("row bounds recorded");
        vcx.simulate_mouse_move(
            point(rb.origin.x + px(40.), rb.origin.y + px(30.)),
            None,
            Modifiers::none(),
        );
        vcx.run_until_parked();

        for (name, btn_sel, img_sel, expect_button, expect_image) in [
            (
                "white_check_mark",
                "msg-q-quick-white_check_mark",
                "msg-q-quick-white_check_mark-image",
                true,
                false,
            ),
            (
                "ship_rocket",
                "msg-q-quick-ship_rocket",
                "msg-q-quick-ship_rocket-image",
                true,
                false,
            ),
            (
                "shipit",
                "msg-q-quick-shipit",
                "msg-q-quick-shipit-image",
                true,
                true,
            ),
            (
                "deleted_custom",
                "msg-q-quick-deleted_custom",
                "msg-q-quick-deleted_custom-image",
                false,
                false,
            ),
        ] {
            let btn = vcx.debug_bounds(btn_sel);
            assert_eq!(
                btn.is_some(),
                expect_button,
                "quick reaction {name:?} button presence mismatch"
            );
            assert_eq!(
                vcx.debug_bounds(img_sel).is_some(),
                expect_image,
                "quick reaction {name:?} custom image presence mismatch"
            );
            if let Some(bounds) = btn {
                reacted.borrow_mut().clear();
                vcx.simulate_click(bounds.center(), Modifiers::none());
                vcx.run_until_parked();
                assert_eq!(
                    *reacted.borrow(),
                    vec![name.to_owned()],
                    "clicking quick reaction {name:?} must emit MessageAction::React({name:?})"
                );
            }
        }
    }

    #[gpui::test]
    fn hover_overlay_notifies_owner_view_without_rebuilding_cached_sibling_pane(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, StyleRefinement};

        struct SiblingPane(Rc<Cell<u32>>);
        impl Render for SiblingPane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div().size_full()
            }
        }

        struct OwnerPane {
            renders: Rc<Cell<u32>>,
            revealed_now: Rc<Cell<bool>>,
            row_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
        }
        impl Render for OwnerPane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let revealed_now = self.revealed_now.clone();
                let row_bounds = self.row_bounds.clone();
                div().size_full().child(HoverOverlay::new(
                    "cached-test-row",
                    move |hover, _, cx| {
                        revealed_now.set(hover.revealed(cx));
                        let rb = row_bounds.clone();
                        div()
                            .id("cached-test-row")
                            .w(px(200.))
                            .h(px(60.))
                            .child(
                                canvas(
                                    move |bounds, _, _| *rb.borrow_mut() = Some(bounds),
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .on_hover(hover.host_on_hover())
                            .into_any_element()
                    },
                ))
            }
        }

        struct Root {
            sibling: Entity<SiblingPane>,
            owner: Entity<OwnerPane>,
        }
        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                h_flex()
                    .w(px(300.))
                    .h(px(100.))
                    .child(
                        self.sibling
                            .clone()
                            .cached(StyleRefinement::default().w(px(100.)).h(px(100.))),
                    )
                    .child(
                        self.owner
                            .clone()
                            .cached(StyleRefinement::default().w(px(200.)).h(px(100.))),
                    )
            }
        }

        let sibling_renders = Rc::new(Cell::new(0));
        let owner_renders = Rc::new(Cell::new(0));
        let revealed_now = Rc::new(Cell::new(false));
        let row_bounds = Rc::new(RefCell::new(None));

        let (_root, vcx) = cx.add_window_view({
            let (sibling_renders, owner_renders, revealed_now, row_bounds) = (
                sibling_renders.clone(),
                owner_renders.clone(),
                revealed_now.clone(),
                row_bounds.clone(),
            );
            move |_, cx| Root {
                sibling: cx.new(|_| SiblingPane(sibling_renders)),
                owner: cx.new(|_| OwnerPane {
                    renders: owner_renders,
                    revealed_now,
                    row_bounds,
                }),
            }
        });
        vcx.run_until_parked();
        assert_eq!(sibling_renders.get(), 1);
        assert_eq!(owner_renders.get(), 1);

        let rb = row_bounds.borrow().expect("row bounds recorded");
        vcx.simulate_mouse_move(rb.center(), None, Modifiers::none());
        vcx.run_until_parked();
        assert!(revealed_now.get(), "hovering row must reveal overlay");
        assert!(
            owner_renders.get() > 1,
            "owner view must re-render on hover transition"
        );
        assert_eq!(
            sibling_renders.get(),
            1,
            "hover transition must not rebuild unrelated cached sibling panes"
        );

        vcx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        vcx.run_until_parked();
        assert!(!revealed_now.get(), "leaving row must hide overlay");
        assert_eq!(
            sibling_renders.get(),
            1,
            "leaving row must not rebuild unrelated cached sibling panes"
        );
    }

    #[gpui::test]
    fn host_hover_during_active_scroll_defers_reveal_and_cancels_on_leave(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::perf::reset_for_test();

        struct ScrollHoverHarness {
            renders: Rc<Cell<u32>>,
            revealed_now: Rc<Cell<bool>>,
            callbacks: Rc<RefCell<Vec<bool>>>,
            row_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
        }

        impl Render for ScrollHoverHarness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let revealed_now = self.revealed_now.clone();
                let callbacks = self.callbacks.clone();
                let row_bounds = self.row_bounds.clone();
                div().w(px(300.)).h(px(200.)).pt(px(40.)).pl(px(40.)).child(
                    HoverOverlay::new("scroll-hover-row", move |hover, _, cx| {
                        revealed_now.set(hover.revealed(cx));
                        let rb = row_bounds.clone();
                        div()
                            .id("scroll-hover-row")
                            .w(px(200.))
                            .h(px(60.))
                            .child(
                                canvas(
                                    move |bounds, _, _| *rb.borrow_mut() = Some(bounds),
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .on_hover(hover.host_on_hover())
                            .into_any_element()
                    })
                    .on_revealed(move |revealed, _, _| callbacks.borrow_mut().push(revealed)),
                )
            }
        }

        let renders = Rc::new(Cell::new(0));
        let revealed_now = Rc::new(Cell::new(false));
        let callbacks = Rc::new(RefCell::new(Vec::new()));
        let row_bounds = Rc::new(RefCell::new(None));

        let (_view, vcx) = cx.add_window_view({
            let (renders, revealed_now, callbacks, row_bounds) = (
                renders.clone(),
                revealed_now.clone(),
                callbacks.clone(),
                row_bounds.clone(),
            );
            move |_, _| ScrollHoverHarness {
                renders,
                revealed_now,
                callbacks,
                row_bounds,
            }
        });
        vcx.run_until_parked();
        assert!(!revealed_now.get(), "row must start unhovered");
        let base_renders = renders.get();
        let rb = row_bounds.borrow().expect("row bounds recorded");

        // 1. Entering while actively scrolling must NOT immediately reveal or re-render.
        crate::perf::record_scroll_activity();
        vcx.simulate_mouse_move(rb.center(), None, Modifiers::none());
        vcx.run_until_parked();
        assert!(
            !revealed_now.get(),
            "hover enter during active scroll must not reveal immediately"
        );
        assert_eq!(
            renders.get(),
            base_renders,
            "hover enter during active scroll must not notify/re-render owner view"
        );
        assert!(callbacks.borrow().is_empty());

        // 2. Leaving the row before settle cancels the pending reveal cleanly.
        vcx.simulate_mouse_move(point(px(250.), px(150.)), None, Modifiers::none());
        vcx.run_until_parked();
        crate::perf::reset_for_test();
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(160));
        vcx.run_until_parked();
        assert!(
            !revealed_now.get(),
            "leaving before settle must cancel pending deferred reveal"
        );
        assert_eq!(renders.get(), base_renders);
        assert!(callbacks.borrow().is_empty());

        // 3. Entering while scrolling through a long continuous scroll (>140ms) keeps the
        //    overlay hidden while scrolling continues, then reveals once scrolling stops.
        crate::perf::record_scroll_activity();
        vcx.simulate_mouse_move(rb.center(), None, Modifiers::none());
        vcx.run_until_parked();
        assert!(!revealed_now.get());
        assert_eq!(renders.get(), base_renders);

        // Two consecutive 160ms ticks while scroll activity stays fresh (>300ms continuous scroll).
        for _ in 0..2 {
            crate::perf::record_scroll_activity();
            vcx.executor()
                .advance_clock(std::time::Duration::from_millis(160));
            vcx.run_until_parked();
            assert!(
                !revealed_now.get(),
                "continuous scroll must keep deferred hover hidden until scrolling stops"
            );
            assert_eq!(renders.get(), base_renders);
        }

        // Once scrolling finally settles, the settle loop reveals the hovered row.
        crate::perf::reset_for_test();
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(160));
        vcx.run_until_parked();
        assert!(
            revealed_now.get(),
            "staying on row after long continuous scroll settles must reveal overlay"
        );
        assert!(renders.get() > base_renders);
        assert_eq!(*callbacks.borrow(), vec![true]);

        // 4. Leaving while revealed hides immediately.
        vcx.simulate_mouse_move(point(px(250.), px(150.)), None, Modifiers::none());
        vcx.run_until_parked();
        assert!(!revealed_now.get());
        assert_eq!(*callbacks.borrow(), vec![true, false]);

        crate::perf::reset_for_test();
    }

    #[gpui::test]
    fn scroll_hover_across_five_rows_coalesces_to_single_task_and_reveals_only_final_row(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::perf::reset_for_test();

        struct FiveRowHarness {
            renders: Rc<Cell<u32>>,
            revealed_rows: Rc<RefCell<[bool; 5]>>,
            reveal_events: Rc<RefCell<Vec<(usize, bool)>>>,
            row_bounds: Rc<RefCell<[Option<Bounds<Pixels>>; 5]>>,
        }

        impl Render for FiveRowHarness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                // Offset from (0, 0) so GPUI's default test pointer does not pre-hover row 0.
                let mut list = v_flex().p(px(20.)).w(px(300.)).h(px(240.));
                for idx in 0..5 {
                    let revealed_rows = self.revealed_rows.clone();
                    let reveal_events = self.reveal_events.clone();
                    let row_bounds = self.row_bounds.clone();
                    let row_id = SharedString::from(format!("scroll-row-{idx}"));
                    list = list.child(
                        HoverOverlay::new(row_id.clone(), move |hover, _, cx| {
                            revealed_rows.borrow_mut()[idx] = hover.revealed(cx);
                            let rb = row_bounds.clone();
                            div()
                                .id(row_id)
                                .w(px(200.))
                                .h(px(36.))
                                .child(
                                    canvas(
                                        move |bounds, _, _| rb.borrow_mut()[idx] = Some(bounds),
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .inset_0(),
                                )
                                .on_hover(hover.host_on_hover())
                                .into_any_element()
                        })
                        .on_revealed(move |revealed, _, _| {
                            reveal_events.borrow_mut().push((idx, revealed));
                        }),
                    );
                }
                list
            }
        }

        let renders = Rc::new(Cell::new(0));
        let revealed_rows = Rc::new(RefCell::new([false; 5]));
        let reveal_events = Rc::new(RefCell::new(Vec::new()));
        let row_bounds = Rc::new(RefCell::new([None; 5]));

        let (_view, vcx) = cx.add_window_view({
            let (renders, revealed_rows, reveal_events, row_bounds) = (
                renders.clone(),
                revealed_rows.clone(),
                reveal_events.clone(),
                row_bounds.clone(),
            );
            move |_, _| FiveRowHarness {
                renders,
                revealed_rows,
                reveal_events,
                row_bounds,
            }
        });
        vcx.run_until_parked();
        assert_eq!(*revealed_rows.borrow(), [false; 5]);
        assert!(reveal_events.borrow().is_empty());
        let base_renders = renders.get();
        let bounds = *row_bounds.borrow();

        // Hover all 5 rows in sequence while actively scrolling.
        for (idx, maybe_bounds) in bounds.into_iter().enumerate() {
            crate::perf::record_scroll_activity();
            assert!(crate::perf::is_actively_scrolling());
            let rb = maybe_bounds.expect("row bounds recorded");
            vcx.simulate_mouse_move(rb.center(), None, Modifiers::none());
            vcx.run_until_parked();
            assert_eq!(
                *revealed_rows.borrow(),
                [false; 5],
                "row {idx} must stay hidden while actively scrolling"
            );
            assert_eq!(
                renders.get(),
                base_renders,
                "hovering row {idx} during active scroll must not re-render owner view"
            );
            assert!(
                reveal_events.borrow().is_empty(),
                "no on_revealed callbacks may fire while scrolling past row {idx}"
            );
        }

        let spawned = vcx.read(|cx| {
            cx.try_global::<ScrollSettleHover>()
                .map_or(0, |g| g.spawned_tasks)
        });
        assert_eq!(
            spawned, 1,
            "hovering 5 rows during active scroll must coalesce to a single settle task"
        );

        // Once scrolling settles, ONLY the final row (index 4) may reveal.
        crate::perf::reset_for_test();
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(160));
        vcx.run_until_parked();

        assert_eq!(
            *revealed_rows.borrow(),
            [false, false, false, false, true],
            "only the final row under the cursor may reveal after scroll settles"
        );
        assert_eq!(
            *reveal_events.borrow(),
            vec![(4, true)],
            "scrolled-past rows 0..=3 must never fire on_revealed"
        );
        assert!(renders.get() > base_renders);

        let active_windows = vcx.read(|cx| {
            cx.try_global::<ScrollSettleHover>()
                .map_or(0, |g| g.windows.len())
        });
        assert_eq!(
            active_windows, 0,
            "window settle entry must be cleaned up after reveal"
        );

        // Leaving the final row hides it immediately.
        vcx.simulate_mouse_move(point(px(250.), px(190.)), None, Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(*revealed_rows.borrow(), [false; 5]);
        assert_eq!(*reveal_events.borrow(), vec![(4, true), (4, false)]);

        crate::perf::reset_for_test();
    }
}
