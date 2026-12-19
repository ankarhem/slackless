//! Channel browser: every workspace channel (joined and not) with its name, topic and member
//! count, a filter field, and a Join affordance. The root mounts it inside a gpui-kit dialog
//! (`window.open_dialog`, gpui-kit-guide section 7).
//!
//! `ChannelBrowser::new(Arc<Fixtures>, &mut Window, &mut App) -> Entity<ChannelBrowser>`
//! emits `ChannelBrowserEvent::Join(ChannelId)` (already marked joined here) and
//! `ChannelBrowserEvent::Open(ChannelId)` (a row was clicked).

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Enter, Escape, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size, WindowExt as _, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollStrategy,
    SharedString, Styled as _, Subscription, UniformListScrollHandle, Window, div, px,
    uniform_list,
};
use slackless_core::types::{ChannelId, Conversation, TeamId};

use crate::directory_rows::{ChannelRowSpec, filter_channels, render_channel_row};
use crate::fixtures::Fixtures;

/// Uniform height of one channel row in the virtualized browser list.
const ROW_HEIGHT: f32 = 60.;
/// Maximum viewport height of the channel list before scrolling.
const MAX_LIST_HEIGHT: f32 = 420.;

/// Filtered channels cached for `(query, fixtures)` so keyboard navigation and scroll ticks
/// do O(1) slice lookups instead of re-filtering the workspace channel directory.
struct BrowserMemo {
    query: String,
    fixtures: Arc<Fixtures>,
    channels: Vec<Conversation>,
}

pub enum ChannelBrowserEvent {
    Join(ChannelId),
    Open(ChannelId),
}

pub struct ChannelBrowser {
    fixtures: Arc<Fixtures>,
    team_id: TeamId,
    /// Channels joined from this browser during the session.
    joined: HashSet<ChannelId>,
    filter: Entity<InputState>,
    /// Keyboard-highlighted row index in [`Self::ensure_memo`], clamped on render/navigation.
    selected: usize,
    /// Tracks virtualized `browse-list` so keyboard navigation scrolls the selected row into view.
    scroll_handle: UniformListScrollHandle,
    /// Memoized filtered channels invalidated when `fixtures` or the search query changes.
    memo: Option<BrowserMemo>,
    #[cfg(test)]
    memo_rebuilds: usize,
    /// Set on workspace switch or row open so the next render clears any stale query.
    pending_clear: bool,
    /// Focus the search input on first render and after reopen.
    needs_focus: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChannelBrowserEvent> for ChannelBrowser {}

impl ChannelBrowser {
    pub fn new(
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut gpui_kit::gpui::App,
    ) -> Entity<ChannelBrowser> {
        cx.new(|cx| {
            let filter =
                cx.new(|cx| InputState::new(window, cx).placeholder("Search for channels"));
            let subscriptions = vec![cx.subscribe_in(
                &filter,
                window,
                |this: &mut ChannelBrowser, _, event: &InputEvent, _, cx| {
                    if let InputEvent::Change = event {
                        this.selected = 0;
                        this.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }
                },
            )];
            let team_id = fixtures
                .own_team()
                .map(|t| t.id.clone())
                .unwrap_or_default();
            ChannelBrowser {
                fixtures,
                team_id,
                joined: HashSet::new(),
                filter,
                selected: 0,
                scroll_handle: UniformListScrollHandle::new(),
                memo: None,
                #[cfg(test)]
                memo_rebuilds: 0,
                pending_clear: false,
                needs_focus: true,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Live refresh: list the channels in `fixtures`, keeping the typed filter and selection
    /// within the same workspace and clearing stale state when switching workspaces.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let next_team = fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        let workspace_changed =
            next_team != self.team_id || self.fixtures.sample != fixtures.sample;
        if !self.fixtures.shares_data(&fixtures) || workspace_changed {
            self.joined.clear();
            self.memo = None;
        }
        if workspace_changed {
            self.team_id = next_team;
            self.selected = 0;
            self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
            self.pending_clear = true;
            self.needs_focus = true;
        }
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Clear any stale filter query and focus the search input for a fresh dialog open.
    pub fn reset_for_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_clear = false;
        self.needs_focus = true;
        self.selected = 0;
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.filter.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    /// Clear the active filter query while keeping the browser open and focused.
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_clear = false;
        self.selected = 0;
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.filter.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.ensure_memo(cx).len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(count - 1);
        self.selected = if delta >= 0 {
            (cur + 1) % count
        } else {
            (cur + count - 1) % count
        };
        self.scroll_handle
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn confirm_selected(&mut self, cx: &mut Context<Self>) {
        let selected = self.selected;
        let id = {
            let channels = self.ensure_memo(cx);
            if channels.is_empty() {
                return;
            }
            let idx = selected.min(channels.len() - 1);
            channels[idx].id.clone()
        };
        self.pending_clear = true;
        self.needs_focus = true;
        cx.emit(ChannelBrowserEvent::Open(id));
    }

    fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.filter.read(cx).value().is_empty() {
            self.clear_filter(window, cx);
        } else if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
    }

    fn on_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-1, cx);
        cx.stop_propagation();
    }

    fn on_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(1, cx);
        cx.stop_propagation();
    }

    fn on_enter(&mut self, action: &Enter, _: &mut Window, cx: &mut Context<Self>) {
        if action.secondary || action.shift {
            cx.stop_propagation();
            return;
        }
        self.confirm_selected(cx);
        cx.stop_propagation();
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        self.handle_escape(window, cx);
        cx.stop_propagation();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => self.step(1, cx),
            "up" => self.step(-1, cx),
            "enter" => self.confirm_selected(cx),
            "escape" => self.handle_escape(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn is_member(&self, conversation: &Conversation) -> bool {
        conversation.is_member || self.joined.contains(&conversation.id)
    }

    /// Every channel matching the filter (name or topic, case-insensitive), by name, memoized
    /// across renders and keyboard steps until the query or underlying workspace snapshot changes.
    fn ensure_memo(&mut self, cx: &Context<Self>) -> &[Conversation] {
        let query = self.filter.read(cx).value().trim().to_lowercase();
        let up_to_date = self
            .memo
            .as_ref()
            .is_some_and(|memo| memo.query == query && memo.fixtures.shares_data(&self.fixtures));
        if !up_to_date {
            let channels = filter_channels(&self.fixtures, &query);
            self.memo = Some(BrowserMemo {
                query,
                fixtures: self.fixtures.clone(),
                channels,
            });
            #[cfg(test)]
            {
                self.memo_rebuilds += 1;
            }
        }
        self.memo
            .as_ref()
            .map(|memo| memo.channels.as_slice())
            .unwrap_or(&[])
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        selected: usize,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(memo) = self.memo.as_ref() else {
            return Vec::new();
        };
        let end = range.end.min(memo.channels.len());
        let start = range.start.min(end);
        (start..end)
            .map(|ix| self.row(ix == selected, &memo.channels[ix], cx))
            .collect()
    }

    fn row(
        &self,
        is_selected: bool,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = conversation.id.clone();
        let join_id = id.clone();
        let open_id = id.clone();
        let selected_id = id.clone();
        let accent = cx.theme().accent;
        let inner = render_channel_row(
            conversation,
            ChannelRowSpec {
                row_id: SharedString::from(format!("browse-{id}")).into(),
                join_id: SharedString::from(format!("join-{id}")),
                is_member: self.is_member(conversation),
                inline_icon: true,
                compact_join: false,
            },
            cx.listener(move |this, _, _, cx| {
                this.joined.insert(join_id.clone());
                this.pending_clear = true;
                this.needs_focus = true;
                cx.emit(ChannelBrowserEvent::Join(join_id.clone()));
                cx.notify();
            }),
            cx.listener(move |this, _, _, cx| {
                this.pending_clear = true;
                this.needs_focus = true;
                cx.emit(ChannelBrowserEvent::Open(open_id.clone()));
            }),
            cx,
        );
        div()
            .w_full()
            .h(px(ROW_HEIGHT))
            .when(is_selected, move |el| {
                el.bg(accent)
                    .debug_selector(move || format!("browse-selected-{selected_id}"))
            })
            .child(inner)
            .into_any_element()
    }
}

impl Render for ChannelBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_clear {
            self.pending_clear = false;
            self.selected = 0;
            self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
            self.filter.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if self.needs_focus {
            self.needs_focus = false;
            self.filter.read(cx).focus_handle(cx).focus(window, cx);
        }
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let raw_query = self.filter.read(cx).value();
        let has_query = !raw_query.is_empty();
        let filtering = !raw_query.trim().is_empty();
        let count = self.ensure_memo(cx).len();
        let total = self.fixtures.channels.len() + self.fixtures.directory.len();
        let selected = if count == 0 {
            0
        } else {
            self.selected.min(count - 1)
        };
        if selected != self.selected {
            self.selected = selected;
            if count > 0 {
                self.scroll_handle
                    .scroll_to_item(selected, ScrollStrategy::Nearest);
            }
        }
        let count_label = if filtering {
            let noun = if total == 1 { "channel" } else { "channels" };
            format!("{count} of {total} {noun}")
        } else if count == 1 {
            "1 channel".to_owned()
        } else {
            format!("{count} channels")
        };

        let list_body = if count == 0 {
            if filtering {
                v_flex()
                    .debug_selector(|| "browse-empty-search".to_owned())
                    .items_start()
                    .gap_2()
                    .p_6()
                    .text_color(muted)
                    .child("No matching channels.")
                    .child(
                        Button::new("browse-empty-clear")
                            .debug_selector(|| "browse-empty-clear".to_owned())
                            .outline()
                            .with_size(Size::Small)
                            .label("Clear search")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_filter(window, cx);
                            })),
                    )
                    .into_any_element()
            } else {
                div()
                    .debug_selector(|| "browse-empty-workspace".to_owned())
                    .p_6()
                    .text_color(muted)
                    .child("No channels in this workspace yet.")
                    .into_any_element()
            }
        } else {
            let list_height = ((count as f32) * ROW_HEIGHT).min(MAX_LIST_HEIGHT);
            uniform_list(
                "browse-list",
                count,
                cx.processor(move |this, range: Range<usize>, _, cx| {
                    this.render_rows(range, selected, cx)
                }),
            )
            .w_full()
            .h(px(list_height))
            .track_scroll(&self.scroll_handle)
            .into_any_element()
        };

        v_flex()
            .w_full()
            .gap_2()
            .text_sm()
            // Capture focused input navigation/dismiss actions ahead of InputState.
            .capture_action(cx.listener(Self::on_up))
            .capture_action(cx.listener(Self::on_down))
            .capture_action(cx.listener(Self::on_enter))
            .capture_action(cx.listener(Self::on_escape))
            .capture_key_down(cx.listener(Self::on_key))
            .child(
                crate::ui::forms::single_line_search_box(&self.filter, cx)
                    .mx_4()
                    .when(has_query, |box_el| {
                        box_el.child(
                            Button::new("browser-filter-clear")
                                .debug_selector(|| "browser-filter-clear".to_owned())
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::X)
                                .tooltip("Clear search (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_filter(window, cx);
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .px_4()
                    .text_xs()
                    .text_color(muted)
                    .child(count_label),
            )
            .child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(border)
                    .child(list_body),
            )
            .child(
                h_flex()
                    .px_4()
                    .pb_1()
                    .items_center()
                    .text_xs()
                    .text_color(muted)
                    .child(
                        "\u{2191}\u{2193} to navigate \u{b7} \u{21B5} to open \u{b7} esc to clear or close",
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::component::Root;
    use gpui_kit::gpui::Modifiers;

    use super::*;

    #[gpui_kit::gpui::test]
    fn channel_browser_join_stops_propagation_hides_archived_and_clears_joined_on_new_fixtures(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let c_pub = ChannelId::from("C_PUB_UNJOINED");
        let c_arch = ChannelId::from("C_ARCH_UNJOINED");
        let c_priv = ChannelId::from("C_PRIV_UNJOINED");

        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.directory = vec![
            Conversation {
                id: c_pub.clone(),
                name: Some("aaa-public".into()),
                is_channel: true,
                is_member: false,
                is_archived: false,
                ..Default::default()
            },
            Conversation {
                id: c_arch.clone(),
                name: Some("bbb-archived".into()),
                is_channel: true,
                is_member: false,
                is_archived: true,
                ..Default::default()
            },
            Conversation {
                id: c_priv.clone(),
                name: Some("ccc-private".into()),
                is_channel: true,
                is_private: true,
                is_member: false,
                is_archived: false,
                ..Default::default()
            },
        ];

        let fx_arc = Arc::new(fx);
        let mounted: Rc<RefCell<Option<Entity<ChannelBrowser>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let browser = ChannelBrowser::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(browser.clone());
            Root::new(browser, window, cx)
        });
        let browser = mounted.borrow_mut().take().expect("ChannelBrowser");

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&browser, move |_, ev: &ChannelBrowserEvent, _| match ev {
                ChannelBrowserEvent::Join(id) => {
                    ev_sub.borrow_mut().push(format!("join:{}", id.as_str()));
                }
                ChannelBrowserEvent::Open(id) => {
                    ev_sub.borrow_mut().push(format!("open:{}", id.as_str()));
                }
            })
            .detach();
            let _ = window.draw(cx);
        });

        // Archived and private unjoined channels must render no Join button; archived shows badge.
        assert!(
            vcx.debug_bounds("join-C_ARCH_UNJOINED").is_none(),
            "archived unjoined channel must not render a Join button"
        );
        assert!(
            vcx.debug_bounds("join-C_ARCH_UNJOINED-archived").is_some(),
            "archived channel must render an Archived badge"
        );
        assert!(
            vcx.debug_bounds("join-C_PRIV_UNJOINED").is_none(),
            "private unjoined channel must not render a Join button"
        );

        // Clicking Join on the public unjoined channel must emit ONLY Join (not Open) and mark joined.
        let join_pt = vcx
            .debug_bounds("join-C_PUB_UNJOINED")
            .expect("public unjoined channel must render Join button")
            .center();
        vcx.simulate_click(join_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            &["join:C_PUB_UNJOINED"],
            "clicking Join must not bubble to row Open"
        );

        // `set_fixtures` preserves `joined` when sharing data and clears `joined` on fresh data.
        browser.update(vcx, |b, cx| {
            assert!(b.joined.contains(&c_pub));
            let same = b.fixtures.clone();
            b.set_fixtures(same, cx);
            assert!(
                b.joined.contains(&c_pub),
                "counts-only/same-data refresh must keep session-local joined overrides"
            );

            let fresh = Arc::new(crate::fixtures::load());
            b.set_fixtures(fresh, cx);
            assert!(
                b.joined.is_empty(),
                "fresh snapshot data must clear stale joined overrides"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn channel_browser_focuses_clears_stale_query_on_workspace_switch_and_ignores_enter(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let mounted: Rc<RefCell<Option<Entity<ChannelBrowser>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let browser = ChannelBrowser::new(fx.clone(), window, cx);
            *slot.borrow_mut() = Some(browser.clone());
            Root::new(browser, window, cx)
        });
        let browser = mounted.borrow_mut().take().expect("ChannelBrowser");

        // Initial render focuses the filter input.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let focus = browser.read(cx).filter.read(cx).focus_handle(cx);
            assert!(
                focus.is_focused(window),
                "ChannelBrowser must focus its filter input on open"
            );
        });

        // Typing a non-matching query + pressing Enter in single-line InputState must NOT
        // insert '\n' or clear the query.
        vcx.simulate_input("zzz-nomatch");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let val = browser.read(cx).filter.read(cx).value();
            assert_eq!(val, "zzz-nomatch");
            assert!(!val.contains('\n'));
        });

        // Switching to a different workspace schedules clearing the stale query on next render.
        vcx.update(|window, cx| {
            let mut other = crate::fixtures::load();
            other.teams = vec![slackless_core::types::Team {
                id: TeamId::from("T_OTHER_WS"),
                name: "Other".into(),
                domain: "other".into(),
                ..Default::default()
            }];
            browser.update(cx, |b, cx| b.set_fixtures(Arc::new(other), cx));
            let _ = window.draw(cx);
            assert_eq!(
                browser.read(cx).filter.read(cx).value(),
                "",
                "workspace switch must clear stale ChannelBrowser filter query"
            );
        });

        // `reset_for_open` immediately clears a stale query and focuses the filter input.
        vcx.simulate_input("design");
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert_eq!(browser.read(cx).filter.read(cx).value(), "design");
        });
        vcx.update(|window, cx| {
            browser.update(cx, |b, cx| b.reset_for_open(window, cx));
            assert_eq!(
                browser.read(cx).filter.read(cx).value(),
                "",
                "reset_for_open must clear stale filter query"
            );
            assert!(
                browser
                    .read(cx)
                    .filter
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "reset_for_open must focus the filter input"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn channel_browser_inside_dialog_ignores_enter_without_dismissing_or_inserting_newline(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct EmptyHost;
        impl Render for EmptyHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }

        let fx = Arc::new(crate::fixtures::load());
        let mounted: Rc<RefCell<Option<Entity<ChannelBrowser>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let browser = ChannelBrowser::new(fx.clone(), window, cx);
            *slot.borrow_mut() = Some(browser);
            let host = cx.new(|_| EmptyHost);
            Root::new(host, window, cx)
        });
        let browser = mounted.borrow_mut().take().expect("ChannelBrowser");

        vcx.update(|window, cx| {
            let b = browser.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog.title("Browse channels").w(px(640.)).child(b.clone())
            });
            browser.update(cx, |b, cx| b.reset_for_open(window, cx));
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });

        vcx.simulate_input("zzz-nomatch");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "pressing Enter in ChannelBrowser filter inside open_dialog must NOT dismiss the dialog"
            );
            let val = browser.read(cx).filter.read(cx).value();
            assert_eq!(val, "zzz-nomatch");
            assert!(!val.contains('\n'));
        });

        // With a matching query, pressing Enter emits Open with pending_clear/needs_focus parity,
        // still does not insert '\n' or let the Dialog default-submit handler dismiss it.
        vcx.update(|window, cx| {
            browser.update(cx, |b, cx| b.reset_for_open(window, cx));
            let _ = window.draw(cx);
        });
        vcx.simulate_input("eng");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                window.has_active_dialog(cx),
                "pressing Enter on a matching channel must not rely on Dialog default-submit"
            );
            assert!(browser.read(cx).pending_clear);
            assert!(browser.read(cx).needs_focus);
            let _ = window.draw(cx);
            let val = browser.read(cx).filter.read(cx).value();
            assert_eq!(val, "");
            assert!(!val.contains('\n'));
        });
    }

    #[gpui_kit::gpui::test]
    fn channel_browser_keyboard_nav_clear_button_escape_and_empty_states(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct EmptyHost;
        impl Render for EmptyHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }

        let c_alpha = ChannelId::from("C_NAV_ALPHA");
        let c_beta = ChannelId::from("C_NAV_BETA");
        let c_gamma = ChannelId::from("C_NAV_GAMMA");
        let mut fx = crate::fixtures::load();
        fx.channels = vec![
            Conversation {
                id: c_alpha.clone(),
                name: Some("alpha".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: c_beta.clone(),
                name: Some("beta".into()),
                is_channel: true,
                is_member: false,
                ..Default::default()
            },
            Conversation {
                id: c_gamma.clone(),
                name: Some("gamma".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
        ];
        fx.directory.clear();
        let fx_arc = Arc::new(fx);

        let mounted: Rc<RefCell<Option<Entity<ChannelBrowser>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let fx_in = fx_arc.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let browser = ChannelBrowser::new(fx_in, window, cx);
            *slot.borrow_mut() = Some(browser);
            let host = cx.new(|_| EmptyHost);
            Root::new(host, window, cx)
        });
        let browser = mounted.borrow_mut().take().expect("ChannelBrowser");

        let opened: Rc<RefCell<Vec<ChannelId>>> = Rc::new(RefCell::new(Vec::new()));
        let opened_sub = opened.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&browser, move |_, ev: &ChannelBrowserEvent, _| {
                if let ChannelBrowserEvent::Open(id) = ev {
                    opened_sub.borrow_mut().push(id.clone());
                }
            })
            .detach();
            let b = browser.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog.title("Browse channels").w(px(640.)).child(b.clone())
            });
            browser.update(cx, |b, cx| b.reset_for_open(window, cx));
            let _ = window.draw(cx);
        });

        // Clear button is hidden when query is empty; row 0 (#alpha) is highlighted initially.
        assert!(vcx.debug_bounds("browser-filter-clear").is_none());
        assert!(vcx.debug_bounds("browse-selected-C_NAV_ALPHA").is_some());

        // Down -> #beta, Down -> #gamma, Down wraps -> #alpha, Up wraps -> #gamma.
        vcx.simulate_keystrokes("down down down up");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(browser.read(cx).selected, 2);
        });
        assert!(vcx.debug_bounds("browse-selected-C_NAV_GAMMA").is_some());

        // Same-workspace fresh snapshot update (not sharing Arc data) must preserve `selected`.
        vcx.update(|window, cx| {
            let mut same_ws = crate::fixtures::load();
            same_ws.channels = fx_arc.channels.clone();
            same_ws.channels[0].num_members = Some(42);
            same_ws.directory.clear();
            let fresh_same_ws = Arc::new(same_ws);
            assert!(
                !browser.read(cx).fixtures.shares_data(&fresh_same_ws),
                "fresh same-workspace snapshot must not share data Arc"
            );
            browser.update(cx, |b, cx| b.set_fixtures(fresh_same_ws, cx));
            let _ = window.draw(cx);
            assert_eq!(
                browser.read(cx).selected,
                2,
                "same-workspace set_fixtures refresh must preserve keyboard selection"
            );
        });
        assert!(vcx.debug_bounds("browse-selected-C_NAV_GAMMA").is_some());

        // Enter opens #gamma and arms `pending_clear` + `needs_focus` to match row-click parity.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(opened.borrow().as_slice(), std::slice::from_ref(&c_gamma));
        vcx.update(|window, cx| {
            assert!(
                browser.read(cx).pending_clear,
                "confirm_selected must set pending_clear like row-click"
            );
            assert!(
                browser.read(cx).needs_focus,
                "confirm_selected must set needs_focus like row-click"
            );
            let _ = window.draw(cx);
        });

        // Typing a non-matching query reveals the clear `×` button and search empty state
        // (distinct from empty workspace), and clicking `×` clears query and restores rows.
        vcx.simulate_input("zzz-none");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("browser-filter-clear").is_some());
        assert!(vcx.debug_bounds("browse-empty-search").is_some());
        assert!(vcx.debug_bounds("browse-empty-workspace").is_none());

        let clear_pt = vcx
            .debug_bounds("browser-filter-clear")
            .expect("filter clear button")
            .center();
        vcx.simulate_click(clear_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(browser.read(cx).filter.read(cx).value(), "");
            assert_eq!(browser.read(cx).selected, 0);
        });
        assert!(vcx.debug_bounds("browser-filter-clear").is_none());

        // First Escape clears non-empty filter while keeping the dialog open;
        // second Escape (when filter is empty) closes the dialog.
        vcx.simulate_input("beta");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                browser.read(cx).filter.read(cx).value(),
                "",
                "first Escape must clear the non-empty filter"
            );
            assert!(
                window.has_active_dialog(cx),
                "first Escape clearing filter must keep dialog open"
            );
        });

        // Empty workspace (no channels, empty filter) renders workspace empty state, not search empty.
        vcx.update(|window, cx| {
            let mut empty_fx = crate::fixtures::load();
            empty_fx.channels.clear();
            empty_fx.directory.clear();
            browser.update(cx, |b, cx| b.set_fixtures(Arc::new(empty_fx), cx));
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("browse-empty-workspace").is_some());
        assert!(vcx.debug_bounds("browse-empty-search").is_none());

        // Second Escape with empty filter closes the active dialog.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "Escape on empty filter must close the ChannelBrowser dialog"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn channel_browser_memoizes_filter_and_virtualizes_250_channels(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.directory = (0..250)
            .map(|i| Conversation {
                id: ChannelId::from(format!("C_VIRT_{i:03}")),
                name: Some(format!("ch-{i:03}")),
                is_channel: true,
                is_member: false,
                is_archived: false,
                ..Default::default()
            })
            .collect();
        let fx_arc = Arc::new(fx);

        let mounted: Rc<RefCell<Option<Entity<ChannelBrowser>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let fx_in = fx_arc.clone();
        let win = cx.open_window(gpui::size(px(720.), px(640.)), move |window, cx| {
            let browser = ChannelBrowser::new(fx_in, window, cx);
            *slot.borrow_mut() = Some(browser.clone());
            Root::new(browser, window, cx)
        });
        let browser = mounted.borrow_mut().take().expect("ChannelBrowser");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // Initial render populates the memo once and virtualizes off-screen rows.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let b = browser.read(cx);
            assert_eq!(b.memo_rebuilds, 1);
            assert_eq!(b.memo.as_ref().map(|m| m.channels.len()), Some(250));
        });
        assert!(
            vcx.debug_bounds("join-C_VIRT_000").is_some(),
            "first visible row must render"
        );
        assert!(
            vcx.debug_bounds("join-C_VIRT_240").is_none(),
            "off-screen row 240 must be virtualized out of the initial render"
        );

        // Keyboard Up/Down navigation hits the memo cache (no rebuilds) and scrolls row into view.
        for _ in 0..15 {
            vcx.simulate_keystrokes("down");
        }
        vcx.simulate_keystrokes("up");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let b = browser.read(cx);
            assert_eq!(b.selected, 14);
            assert_eq!(
                b.memo_rebuilds, 1,
                "Up/Down navigation must reuse memoized channel list without re-filtering"
            );
        });
        assert!(
            vcx.debug_bounds("browse-selected-C_VIRT_014").is_some(),
            "keyboard-selected row 14 must scroll into view"
        );
        assert!(
            vcx.debug_bounds("join-C_VIRT_000").is_none(),
            "scrolling down to row 14 must virtualize row 0 out of the viewport"
        );

        // Same-data refresh keeps memo intact; typing a query invalidates & rebuilds memo once.
        vcx.update(|window, cx| {
            let same = browser.read(cx).fixtures.clone();
            browser.update(cx, |b, cx| b.set_fixtures(same, cx));
            let _ = window.draw(cx);
            assert_eq!(
                browser.read(cx).memo_rebuilds,
                1,
                "same-data refresh must keep memoized channel list"
            );
        });

        vcx.simulate_input("ch-19");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let b = browser.read(cx);
            assert_eq!(b.selected, 0);
            assert_eq!(b.memo.as_ref().map(|m| m.channels.len()), Some(10));
            assert!(
                b.memo_rebuilds >= 2,
                "typing a query must invalidate and rebuild the memo"
            );
        });
        assert!(
            vcx.debug_bounds("browse-selected-C_VIRT_190").is_some(),
            "query change must reset scroll to top and show first matching row"
        );

        // Fresh snapshot with distinct WorkspaceData Arc invalidates the memo.
        let rebuilds_before_fresh = vcx.read(|cx| browser.read(cx).memo_rebuilds);
        vcx.update(|window, cx| {
            let mut fresh = crate::fixtures::load();
            fresh.channels.clear();
            fresh.directory = fx_arc.directory.clone();
            browser.update(cx, |b, cx| b.set_fixtures(Arc::new(fresh), cx));
            let _ = window.draw(cx);
            assert_eq!(
                browser.read(cx).memo_rebuilds,
                rebuilds_before_fresh + 1,
                "fresh fixtures snapshot must invalidate and rebuild the memo"
            );
        });
    }
}
