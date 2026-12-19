//! The pinned-messages panel (docs/research/api-reactions-saved.md: `pins.list`): the right
//! column the Pins tab and the bookmarks bar's "N Pinned" chip open (exclusive with the
//! thread and profile panels), listing the pinned messages with the shared
//! [`message_row_in_thread`].
//!
//! Live mode lists the conversation's `pins.list` messages, fetched each time the panel
//! opens; file pins are left to the Files & links tab. Fixture mode derives a conversation's
//! pins from the fixtures: its messages with files or at least two reactions (oldest first,
//! at most four, else its first message).

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, Div, Entity, FontWeight, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    px,
};
use slackless_core::types::{ChannelId, Message};

use crate::actions::{
    ActionHandler, ActionSet, HoverOverlay, MenuOrigin, MessageAction, actions_menu, hover_toolbar,
};
use crate::blockkit::BlockKitState;
use crate::fixtures::Fixtures;
use crate::messages::{
    BlockKitHooks, LinkHandler, LinkTarget, MessageSuggestHandler, message_row_in_thread_with_kit,
    message_suggest_handler,
};
use crate::tab_views::{Loaded, state_line};

/// At most this many fixture pins per conversation.
const MAX_PINS: usize = 4;

/// The fixture pins of `channel` (see the module docs).
pub fn pinned<'a>(fixtures: &'a Fixtures, channel: &ChannelId) -> Vec<&'a Message> {
    let Some(history) = fixtures.messages.get(channel) else {
        return Vec::new();
    };
    let pins: Vec<&Message> = history
        .iter()
        .filter(|message| {
            let reactions: u32 = message
                .reactions
                .iter()
                .map(|reaction| reaction.count)
                .sum();
            !message.hidden && (!message.files.is_empty() || reactions >= 2)
        })
        .take(MAX_PINS)
        .collect();
    if pins.is_empty() {
        history
            .iter()
            .find(|message| !message.hidden)
            .into_iter()
            .collect()
    } else {
        pins
    }
}

/// Callback invoked when the user clicks an interactive button, select, reaction, or image on a
/// pinned message row.
pub type PinActionHandler = Rc<dyn Fn(Message, MessageAction, &mut Window, &mut App)>;

/// Optional interactive [`BlockKitState`] and Block Kit callbacks for [`pins_panel_with_kit`].
#[derive(Clone, Default)]
pub struct PinsBlockKit<'a> {
    pub kit: Option<&'a Entity<BlockKitState>>,
    pub on_suggest: Option<MessageSuggestHandler>,
    pub on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    pub on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
}

/// Lazily prepare Block Kit input widgets for any pinned message that requires them
/// (`crate::blockkit::needs_prepare_inputs`), preserving O(1) skipping for plain messages.
pub fn prepare_pin_inputs(
    kit: &Entity<BlockKitState>,
    pins: Option<&Loaded<Message>>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(Ok(messages)) = pins else {
        return;
    };
    for message in messages {
        if crate::blockkit::needs_prepare_inputs(message) {
            crate::blockkit::prepare_inputs(kit, message, window, cx);
        }
    }
}

fn pin_jump_url(fixtures: &Fixtures, channel: &ChannelId, message: &Message) -> Option<String> {
    if let Some(url) = message
        .permalink
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return Some(url.to_owned());
    }
    let channel = if !channel.as_str().is_empty() {
        channel
    } else if let Some(ch) = message.channel.as_ref().filter(|c| !c.as_str().is_empty()) {
        ch
    } else {
        message.pinned_to.iter().find(|c| !c.as_str().is_empty())?
    };
    if message.is_thread_reply()
        && let Some(thread_ts) = message.thread_ts.as_ref()
    {
        if let Some(team) = fixtures.own_team() {
            return Some(crate::actions::thread_permalink(
                team,
                channel,
                thread_ts,
                &message.ts,
            ));
        }
        let base = crate::actions::permalink(fixtures, channel, &message.ts);
        return Some(format!("{base}?thread_ts={thread_ts}&cid={channel}"));
    }
    Some(crate::actions::permalink(fixtures, channel, &message.ts))
}

/// The pinned-messages panel for `channel` titled `label`: the pinned messages (oldest first) once
/// loaded, else a loading or error line; `on_close` closes it.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn pins_panel(
    fixtures: &Arc<Fixtures>,
    channel: &ChannelId,
    pins: Option<&Loaded<Message>>,
    label: &str,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    on_action: Option<PinActionHandler>,
    on_link: Option<LinkHandler>,
    cx: &App,
) -> Div {
    pins_panel_with_kit(
        fixtures,
        channel,
        pins,
        label,
        on_close,
        on_action,
        on_link,
        PinsBlockKit::default(),
        cx,
    )
}

/// [`pins_panel`] with interactive [`BlockKitState`] and Block Kit callbacks (`on_suggest`,
/// `on_workflow_details`, `on_call_refresh`).
#[allow(clippy::too_many_arguments)]
pub fn pins_panel_with_kit(
    fixtures: &Arc<Fixtures>,
    channel: &ChannelId,
    pins: Option<&Loaded<Message>>,
    label: &str,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    on_action: Option<PinActionHandler>,
    on_link: Option<LinkHandler>,
    block_kit: PinsBlockKit<'_>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let (border, muted, background) = (theme.border, theme.muted_foreground, theme.background);
    let count = pins.and_then(|pins| pins.as_ref().ok()).map(Vec::len);
    let row = |message: &Message| {
        let handler: Option<ActionHandler> = on_action.as_ref().map(|cb| {
            let cb = Rc::clone(cb);
            let msg = message.clone();
            Rc::new(
                move |action: MessageAction, window: &mut Window, cx: &mut App| {
                    cb(msg.clone(), action, window, cx);
                },
            ) as ActionHandler
        });
        let ts_str = message.ts.as_str();
        let jump_btn = on_link
            .as_ref()
            .zip(pin_jump_url(fixtures, channel, message))
            .map(|(link_cb, url)| {
                let link_cb = Rc::clone(link_cb);
                let jump_id = SharedString::from(format!("pins-jump-{ts_str}"));
                let jump_sel = jump_id.clone();
                Button::new(jump_id)
                    .debug_selector(move || jump_sel.to_string())
                    .ghost()
                    .with_size(Size::XSmall)
                    .label("Jump")
                    .tooltip("Jump to message")
                    .on_click(move |_, window, cx| {
                        link_cb(LinkTarget::Url(url.clone().into()), window, cx);
                    })
            });
        let unpin_btn = on_action.as_ref().map(|action_cb| {
            let action_cb = Rc::clone(action_cb);
            let mut unpin_msg = message.clone();
            if !channel.as_str().is_empty() && !unpin_msg.pinned_to.contains(channel) {
                unpin_msg.pinned_to.push(channel.clone());
            }
            let unpin_id = SharedString::from(format!("pins-unpin-{ts_str}"));
            let unpin_sel = unpin_id.clone();
            Button::new(unpin_id)
                .debug_selector(move || unpin_sel.to_string())
                .ghost()
                .with_size(Size::XSmall)
                .label("Unpin")
                .tooltip("Remove from pinned items")
                .on_click(move |_, window, cx| {
                    action_cb(unpin_msg.clone(), MessageAction::TogglePin, window, cx);
                })
        });
        let on_suggest = block_kit
            .on_suggest
            .as_ref()
            .map(|cb| message_suggest_handler(channel, message, cb));
        let hooks = BlockKitHooks {
            kit: block_kit.kit,
            on_suggest,
            on_workflow_details: block_kit.on_workflow_details.clone(),
            on_call_refresh: block_kit.on_call_refresh.clone(),
        };
        let row_body = message_row_in_thread_with_kit(
            fixtures,
            Some(channel),
            message,
            handler.as_ref(),
            on_link.as_ref(),
            None,
            hooks,
            cx,
        );
        let body_el: AnyElement = if let Some(handler) = handler {
            let row_key = format!("pin-row-{ts_str}");
            let overlay_key = row_key.clone();
            let set = ActionSet {
                own: message.user.as_ref() == Some(&fixtures.self_user),
                reply: !message.is_thread_reply(),
                saved: false,
                pinned: true,
                in_thread: message.is_thread_reply(),
            };
            let hover_fixtures = Arc::clone(fixtures);
            let quick = crate::preferences::active_quick_reactions(&fixtures.quick_reactions, cx);
            let menu_handler = handler.clone();
            HoverOverlay::new(SharedString::from(row_key), move |hover, _, cx| {
                let revealed = hover.revealed(cx);
                v_flex()
                    .id(SharedString::from(overlay_key.clone()))
                    .debug_selector(|| overlay_key.clone())
                    .relative()
                    .child(row_body)
                    .when(revealed, |el| {
                        el.child(
                            hover_toolbar(
                                &overlay_key,
                                &quick,
                                &hover_fixtures,
                                set,
                                &handler,
                                &hover,
                                cx,
                            )
                            .top(px(3.)),
                        )
                    })
                    .on_hover(hover.host_on_hover())
                    .context_menu(move |menu, window, cx| {
                        actions_menu(menu, set, &menu_handler, MenuOrigin::Context, window, cx)
                    })
                    .into_any_element()
            })
            .into_any_element()
        } else {
            row_body.into_any_element()
        };
        let card_selector = format!("pin-card-{ts_str}");
        v_flex()
            .debug_selector(move || card_selector.clone())
            .mx_3()
            .rounded_md()
            .border_1()
            .border_color(border)
            .py_1()
            .child(
                h_flex()
                    .px_3()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .text_xs()
                            .text_color(muted)
                            .child(Icon::new(IconName::Pin).text_color(muted).size(px(12.)))
                            .child("Pinned"),
                    )
                    .when(jump_btn.is_some() || unpin_btn.is_some(), |bar| {
                        bar.child(
                            h_flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .children(jump_btn)
                                .children(unpin_btn),
                        )
                    }),
            )
            .child(body_el)
    };
    let body = match pins {
        None => state_line("Loading pinned messages…", muted),
        Some(Err(error)) => state_line(&format!("Could not load pins: {error}"), muted),
        Some(Ok(pins)) if pins.is_empty() => state_line("No pinned messages yet.", muted),
        Some(Ok(pins)) => v_flex()
            .id("pins-list")
            .flex_1()
            .min_h_0()
            .py_3()
            .gap_2()
            .overflow_y_scroll()
            .children(pins.iter().map(row)),
    };
    v_flex()
        .size_full()
        .bg(background)
        .border_l_1()
        .border_color(border)
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .px_4()
                .h(px(46.))
                .border_b_1()
                .border_color(border)
                .child(
                    v_flex()
                        .child(div().font_weight(FontWeight::BOLD).child("Pinned messages"))
                        .child(div().text_xs().text_color(muted).child(match count {
                            Some(count) => format!("{label} \u{b7} {count}"),
                            None => label.to_owned(),
                        })),
                )
                .child(
                    Button::new("pins-close")
                        .ghost()
                        .with_size(Size::Small)
                        .icon(IconName::X)
                        .tooltip("Close")
                        .on_click(move |_, window, cx| on_close(window, cx)),
                ),
        )
        .child(body)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[gpui_kit::gpui::test]
    fn pins_panel_dispatches_legacy_attachment_button_clicks(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render};
        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        let msg: Message = serde_json::from_str(
            r#"{
              "ts": "1700000100.000100",
              "user": "U0ALICE",
              "bot_id": "B0OPS",
              "text": "Alert",
              "attachments": [{
                "id": 1,
                "callback_id": "alert_1",
                "actions": [
                  { "id": "1", "name": "ack", "text": "Acknowledge", "type": "button", "value": "1" }
                ]
              }]
            }"#,
        )
        .expect("parse pinned alert");
        let clicks: Rc<RefCell<Vec<MessageAction>>> = Rc::new(RefCell::new(Vec::new()));
        let clicks_in = Rc::clone(&clicks);
        let on_action: PinActionHandler = Rc::new(move |_, act, _, _| {
            clicks_in.borrow_mut().push(act);
        });

        struct Host {
            fixtures: Arc<Fixtures>,
            pins: Loaded<Message>,
            on_action: PinActionHandler,
        }
        impl Render for Host {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                pins_panel(
                    &self.fixtures,
                    &ChannelId::from("C0OPS"),
                    Some(&self.pins),
                    "#ops",
                    |_, _| {},
                    Some(Rc::clone(&self.on_action)),
                    None,
                    cx,
                )
            }
        }
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host {
                fixtures: fx_in,
                pins: Ok(vec![msg]),
                on_action,
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        vcx.run_until_parked();
        let bounds = vcx
            .debug_bounds("bk-att-btn-1700000100.000100-att-0-act-0")
            .expect("pinned attachment button rendered");
        vcx.simulate_click(bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert!(matches!(
            clicks.borrow().as_slice(),
            [MessageAction::AttachmentAction(c)]
                if c.callback_id == "alert_1" && c.action["name"] == "ack"
        ));
    }

    #[gpui_kit::gpui::test]
    fn pins_panel_routes_mentions_channels_and_urls_through_link_handler(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render, point};
        use slackless_core::types::UserId;

        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        let pins: Vec<Message> = serde_json::from_str(
            r#"[
              {
                "ts": "1700000200.000100",
                "user": "U0ALICE",
                "text": "<@U0ALICE>"
              },
              {
                "ts": "1700000200.000200",
                "user": "U0ALICE",
                "text": "<#C0ENG|engineering>"
              },
              {
                "ts": "1700000200.000300",
                "user": "U0ALICE",
                "text": "<https://example.com/runbook|https://example.com/runbook>"
              }
            ]"#,
        )
        .expect("parse pinned link messages");

        let routed: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let routed_in = Rc::clone(&routed);
        let on_link: LinkHandler = Rc::new(move |target, _, _| {
            routed_in.borrow_mut().push(target);
        });

        struct Host {
            fixtures: Arc<Fixtures>,
            pins: Loaded<Message>,
            on_link: LinkHandler,
        }
        impl Render for Host {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                pins_panel(
                    &self.fixtures,
                    &ChannelId::from("C0OPS"),
                    Some(&self.pins),
                    "#ops",
                    |_, _| {},
                    None,
                    Some(Rc::clone(&self.on_link)),
                    cx,
                )
            }
        }

        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host {
                fixtures: fx_in,
                pins: Ok(pins),
                on_link,
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        vcx.run_until_parked();

        let click_pin_body = |selector: &'static str, vcx: &mut gpui::VisualTestContext| {
            let bounds = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("pinned card {selector} rendered"));
            let before = routed.borrow().len();
            // Body line sits immediately above the card's 1px border + 4px bottom padding,
            // to the right of the 36px avatar gutter + 12px gap.
            for dy in [13., 10., 16., 20.] {
                let pt = point(bounds.origin.x + px(56.), bounds.bottom() - px(dy));
                vcx.simulate_click(pt, Modifiers::default());
                vcx.run_until_parked();
                if routed.borrow().len() > before {
                    return;
                }
            }
            panic!(
                "clicking pinned body for {selector} did not invoke on_link (bounds={bounds:?})"
            );
        };

        click_pin_body("pin-card-1700000200.000100", vcx);
        click_pin_body("pin-card-1700000200.000200", vcx);
        click_pin_body("pin-card-1700000200.000300", vcx);

        assert_eq!(
            routed.borrow().as_slice(),
            &[
                LinkTarget::Profile(UserId::from("U0ALICE")),
                LinkTarget::Channel(ChannelId::from("C0ENG")),
                LinkTarget::Url("https://example.com/runbook".into()),
            ]
        );
    }

    #[gpui_kit::gpui::test]
    fn pins_panel_unpin_and_jump_actions_fire_callbacks(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render};

        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        let ch = fixtures.channels[0].id.clone();
        let label = format!(
            "#{}",
            fixtures.channels[0].name.as_deref().unwrap_or("general")
        );
        let root_msg: Message = serde_json::from_str(
            r#"{
              "ts": "1700000300.000100",
              "user": "U0ALICE",
              "text": "Important release checklist"
            }"#,
        )
        .expect("parse pinned root message");
        let mut reply_msg: Message = serde_json::from_str(
            r#"{
              "ts": "1700000300.000200",
              "thread_ts": "1700000300.000100",
              "user": "U0ALICE",
              "text": "Follow-up note"
            }"#,
        )
        .expect("parse pinned reply message");
        reply_msg.channel = Some(ch.clone());

        let actions: Rc<RefCell<Vec<(Message, MessageAction)>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_in = Rc::clone(&actions);
        let on_action: PinActionHandler = Rc::new(move |msg, act, _, _| {
            actions_in.borrow_mut().push((msg, act));
        });

        let links: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let links_in = Rc::clone(&links);
        let on_link: LinkHandler = Rc::new(move |target, _, _| {
            links_in.borrow_mut().push(target);
        });

        struct Host {
            fixtures: Arc<Fixtures>,
            channel: ChannelId,
            pins: Loaded<Message>,
            label: String,
            on_action: PinActionHandler,
            on_link: LinkHandler,
        }
        impl Render for Host {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                pins_panel(
                    &self.fixtures,
                    &self.channel,
                    Some(&self.pins),
                    &self.label,
                    |_, _| {},
                    Some(Rc::clone(&self.on_action)),
                    Some(Rc::clone(&self.on_link)),
                    cx,
                )
            }
        }

        let fx_in = fixtures.clone();
        let ch_in = ch.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host {
                fixtures: fx_in,
                channel: ch_in,
                pins: Ok(vec![root_msg, reply_msg]),
                label,
                on_action,
                on_link,
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        vcx.run_until_parked();

        // Clicking Unpin dispatches MessageAction::TogglePin with the channel marked in pinned_to.
        let unpin_pt = vcx
            .debug_bounds("pins-unpin-1700000300.000100")
            .expect("Unpin button rendered")
            .center();
        vcx.simulate_click(unpin_pt, Modifiers::default());
        vcx.run_until_parked();
        {
            let fired = actions.borrow();
            assert_eq!(fired.len(), 1, "Unpin must dispatch exactly one action");
            assert_eq!(fired[0].0.ts.as_str(), "1700000300.000100");
            assert!(
                fired[0].0.pinned_to.contains(&ch),
                "Unpin must carry the pinned channel so TogglePin unpins instead of re-pinning"
            );
            assert!(matches!(fired[0].1, MessageAction::TogglePin));
        }

        // Clicking Jump dispatches LinkTarget::Url with the Slack permalink for both root & reply.
        let jump_root_pt = vcx
            .debug_bounds("pins-jump-1700000300.000100")
            .expect("Root Jump button rendered")
            .center();
        vcx.simulate_click(jump_root_pt, Modifiers::default());
        let jump_reply_pt = vcx
            .debug_bounds("pins-jump-1700000300.000200")
            .expect("Reply Jump button rendered")
            .center();
        vcx.simulate_click(jump_reply_pt, Modifiers::default());
        vcx.run_until_parked();

        let jumped = links.borrow();
        assert_eq!(
            jumped.len(),
            2,
            "Jump buttons must dispatch navigation links"
        );
        let expected_root_suffix = format!("/archives/{ch}/p1700000300000100");
        let expected_reply_suffix =
            format!("/archives/{ch}/p1700000300000200?thread_ts=1700000300.000100&cid={ch}");
        assert!(
            matches!(&jumped[0], LinkTarget::Url(url) if url.ends_with(&expected_root_suffix)),
            "expected root permalink ending with {expected_root_suffix:?}, got {:?}",
            jumped[0]
        );
        assert!(
            matches!(&jumped[1], LinkTarget::Url(url) if url.ends_with(&expected_reply_suffix)),
            "expected thread reply permalink ending with {expected_reply_suffix:?}, got {:?}",
            jumped[1]
        );
    }

    #[gpui_kit::gpui::test]
    fn pins_panel_scopes_jump_and_unpin_to_exact_channel_on_label_collision(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render};

        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        // Public channel exists with this name, while the open Pins panel belongs to a distinct DM
        // whose display label collides with that channel name.
        let colliding_public_ch = fixtures.channels[0].id.clone();
        let colliding_label = fixtures.channels[0]
            .name
            .clone()
            .unwrap_or_else(|| "general".to_owned());
        let dm_ch = ChannelId::from("D0COLLIDE");
        assert_ne!(dm_ch, colliding_public_ch);

        let pin_msg: Message = serde_json::from_str(
            r#"{
              "ts": "1700000400.000100",
              "user": "U0ALICE",
              "text": "DM pin without message.channel or pinned_to"
            }"#,
        )
        .expect("parse dm pin");
        assert!(pin_msg.channel.is_none());
        assert!(pin_msg.pinned_to.is_empty());

        let actions: Rc<RefCell<Vec<(Message, MessageAction)>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_in = Rc::clone(&actions);
        let on_action: PinActionHandler = Rc::new(move |msg, act, _, _| {
            actions_in.borrow_mut().push((msg, act));
        });

        let links: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let links_in = Rc::clone(&links);
        let on_link: LinkHandler = Rc::new(move |target, _, _| {
            links_in.borrow_mut().push(target);
        });

        struct Host {
            fixtures: Arc<Fixtures>,
            channel: ChannelId,
            pins: Loaded<Message>,
            label: String,
            on_action: PinActionHandler,
            on_link: LinkHandler,
        }
        impl Render for Host {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                pins_panel(
                    &self.fixtures,
                    &self.channel,
                    Some(&self.pins),
                    &self.label,
                    |_, _| {},
                    Some(Rc::clone(&self.on_action)),
                    Some(Rc::clone(&self.on_link)),
                    cx,
                )
            }
        }

        let fx_in = fixtures.clone();
        let dm_in = dm_ch.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host {
                fixtures: fx_in,
                channel: dm_in,
                pins: Ok(vec![pin_msg]),
                label: colliding_label,
                on_action,
                on_link,
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        vcx.run_until_parked();

        let jump_pt = vcx
            .debug_bounds("pins-jump-1700000400.000100")
            .expect("Jump button rendered")
            .center();
        vcx.simulate_click(jump_pt, Modifiers::default());
        let unpin_pt = vcx
            .debug_bounds("pins-unpin-1700000400.000100")
            .expect("Unpin button rendered")
            .center();
        vcx.simulate_click(unpin_pt, Modifiers::default());
        vcx.run_until_parked();

        let expected_suffix = format!("/archives/{dm_ch}/p1700000400000100");
        assert!(
            matches!(
                links.borrow().as_slice(),
                [LinkTarget::Url(url)] if url.ends_with(&expected_suffix)
            ),
            "Jump must target exact channel {dm_ch}, not colliding {colliding_public_ch}; got {:?}",
            links.borrow()
        );
        let fired = actions.borrow();
        assert_eq!(fired.len(), 1);
        assert!(matches!(fired[0].1, MessageAction::TogglePin));
        assert!(
            fired[0].0.pinned_to.contains(&dm_ch),
            "Unpin must carry exact channel {dm_ch}, got {:?}",
            fired[0].0.pinned_to
        );
        assert!(
            !fired[0].0.pinned_to.contains(&colliding_public_ch),
            "Unpin must not guess colliding public channel {colliding_public_ch}"
        );
    }

    #[gpui_kit::gpui::test]
    fn pins_panel_propagates_channel_to_edited_badge_and_shows_hover_toolbar(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let pin_ch = ChannelId::from("C0OPS");
        // Message with `channel: None` and an `edited` marker (standalone jumbomoji badge or inline badge).
        let msg: Message = serde_json::from_str(
            r#"{
              "ts": "1700000500.000100",
              "user": "U0ALICE",
              "text": ":rocket:",
              "edited": { "user": "U0ALICE", "ts": "1700000501.000100" }
            }"#,
        )
        .expect("parse edited pinned message");

        let links: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let links_in = Rc::clone(&links);
        let on_link: LinkHandler = Rc::new(move |target, _, _| {
            links_in.borrow_mut().push(target);
        });
        let actions: Rc<RefCell<Vec<MessageAction>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_in = Rc::clone(&actions);
        let on_action: PinActionHandler = Rc::new(move |_, act, _, _| {
            actions_in.borrow_mut().push(act);
        });

        struct Host {
            fixtures: Arc<Fixtures>,
            channel: ChannelId,
            pins: Loaded<Message>,
            on_action: PinActionHandler,
            on_link: LinkHandler,
        }
        impl Render for Host {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                pins_panel(
                    &self.fixtures,
                    &self.channel,
                    Some(&self.pins),
                    "#ops",
                    |_, _| {},
                    Some(Rc::clone(&self.on_action)),
                    Some(Rc::clone(&self.on_link)),
                    cx,
                )
            }
        }

        let fx_in = fixtures.clone();
        let ch_in = pin_ch.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host {
                fixtures: fx_in,
                channel: ch_in,
                pins: Ok(vec![msg]),
                on_action,
                on_link,
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        vcx.run_until_parked();

        // 1. Clicking `(edited)` badge must stamp `C0OPS`, never empty `ChannelId("")`.
        let edited_bounds = vcx
            .debug_bounds("msg-1700000500.000100-edited-jumbo")
            .expect("edited badge rendered on pinned jumbomoji message");
        vcx.simulate_click(edited_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            links.borrow().as_slice(),
            &[LinkTarget::EditHistory {
                channel: pin_ch,
                ts: slackless_core::types::Ts::from("1700000500.000100"),
            }],
            "Pins panel must propagate its ChannelId to (edited) LinkTarget::EditHistory"
        );

        // 2. Hovering the pinned message row reveals the HoverOverlay toolbar and dispatches quick reaction.
        let row_bounds = vcx
            .debug_bounds("pin-row-1700000500.000100")
            .expect("pin-row rendered");
        vcx.simulate_mouse_move(row_bounds.center(), None, Modifiers::default());
        vcx.run_until_parked();
        let quick_bounds = vcx
            .debug_bounds("pin-row-1700000500.000100-quick-white_check_mark")
            .expect("hover toolbar quick reaction button rendered on pin row hover");
        vcx.simulate_click(quick_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert!(
            matches!(
                actions.borrow().as_slice(),
                [MessageAction::React(name)] if name == "white_check_mark"
            ),
            "clicking hover toolbar quick reaction on pin row must emit MessageAction::React (count={})",
            actions.borrow().len()
        );
    }

    #[gpui_kit::gpui::test]
    fn pins_panel_with_kit_persists_block_kit_state_and_invokes_callbacks(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Context, IntoElement, Modifiers, Render, Subscription};
        use slackless_core::types::Ts;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let pin_ch = ChannelId::from("C0OPS");
        let ts = Ts::from("1700000600.000100");
        let msg: Message = serde_json::from_str(
            r#"{
              "ts": "1700000600.000100",
              "user": "U0ALICE",
              "text": "Interactive pinned runbook",
              "blocks": [
                {
                  "type": "actions",
                  "block_id": "act_blk",
                  "elements": [{
                    "type": "checkboxes",
                    "action_id": "chk1",
                    "options": [{
                      "text": { "type": "plain_text", "text": "Verified" },
                      "value": "verified"
                    }]
                  }]
                },
                {
                  "type": "input",
                  "block_id": "b_ext",
                  "label": { "type": "plain_text", "text": "Service" },
                  "element": {
                    "type": "external_select",
                    "action_id": "a_ext",
                    "placeholder": { "type": "plain_text", "text": "Pick service" }
                  }
                },
                {
                  "type": "context",
                  "elements": [{
                    "type": "workflow",
                    "title": "Rollback",
                    "trigger": {
                      "id": "Ft09PINS",
                      "url": "https://slack.com/shortcuts/Ft09PINS/xyz"
                    }
                  }]
                }
              ]
            }"#,
        )
        .expect("parse interactive pinned message");

        let block_actions: Rc<RefCell<Vec<serde_json::Value>>> = Rc::new(RefCell::new(Vec::new()));
        let block_actions_in = Rc::clone(&block_actions);
        let on_action: PinActionHandler = Rc::new(move |_, act, _, _| {
            if let MessageAction::BlockAction { action, .. } = act {
                block_actions_in.borrow_mut().push(action);
            }
        });
        let suggests: Rc<RefCell<Vec<(ChannelId, Ts, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let suggests_in = Rc::clone(&suggests);
        let on_suggest: MessageSuggestHandler = Rc::new(move |ev, _| {
            suggests_in
                .borrow_mut()
                .push((ev.channel, ev.message_ts, ev.request.action_id));
        });
        let wf_reqs: Rc<RefCell<Vec<crate::blockkit::WorkflowDetailsRequest>>> =
            Rc::new(RefCell::new(Vec::new()));
        let wf_in = Rc::clone(&wf_reqs);
        let on_wf: crate::blockkit::WorkflowDetailsHandler = Rc::new(move |req, _, _| {
            wf_in.borrow_mut().push(req);
        });

        struct Host {
            fixtures: Arc<Fixtures>,
            channel: ChannelId,
            pins: Loaded<Message>,
            kit: Entity<BlockKitState>,
            on_action: PinActionHandler,
            on_suggest: MessageSuggestHandler,
            on_wf: crate::blockkit::WorkflowDetailsHandler,
            _observe: Subscription,
        }
        impl Render for Host {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                prepare_pin_inputs(&self.kit, Some(&self.pins), window, cx);
                pins_panel_with_kit(
                    &self.fixtures,
                    &self.channel,
                    Some(&self.pins),
                    "#ops",
                    |_, _| {},
                    Some(Rc::clone(&self.on_action)),
                    None,
                    PinsBlockKit {
                        kit: Some(&self.kit),
                        on_suggest: Some(Rc::clone(&self.on_suggest)),
                        on_workflow_details: Some(Rc::clone(&self.on_wf)),
                        on_call_refresh: None,
                    },
                    cx,
                )
            }
        }

        let fx_in = fixtures.clone();
        let ch_in = pin_ch.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|cx| {
                let kit = cx.new(|_| BlockKitState::default());
                let observe = cx.observe(&kit, |_, _, cx| cx.notify());
                Host {
                    fixtures: fx_in,
                    channel: ch_in,
                    pins: Ok(vec![msg]),
                    kit,
                    on_action,
                    on_suggest,
                    on_wf,
                    _observe: observe,
                }
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        vcx.run_until_parked();

        // 1. Clicking checkbox twice toggles persisted BlockKitState: checked then unchecked.
        let chk_pt = vcx
            .debug_bounds("bk-1700000600.000100/act_blk/chk1-verified")
            .expect("checkbox rendered in pins panel")
            .center();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        {
            let fired = block_actions.borrow();
            assert_eq!(fired.len(), 2);
            assert_eq!(
                fired[0]["selected_options"].as_array().map(Vec::len),
                Some(1)
            );
            assert_eq!(
                fired[1]["selected_options"].as_array().map(Vec::len),
                Some(0)
            );
        }

        // 2. External select search button forwards suggestions with channel and ts.
        let ext_pt = vcx
            .debug_bounds("bk-ext-load-1700000600.000100/b_ext/a_ext")
            .expect("external_select button rendered in pins panel")
            .center();
        vcx.simulate_click(ext_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            suggests.borrow().as_slice(),
            &[(pin_ch, ts, "a_ext".to_owned())]
        );

        // 3. Workflow chip info button invokes on_workflow_details (block ix=2, element n=0 -> 38).
        let wf_pt = vcx
            .debug_bounds("bk-wf-info-1700000600.000100-38")
            .expect("workflow info button rendered in pins panel")
            .center();
        vcx.simulate_click(wf_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(wf_reqs.borrow().len(), 1);
        assert_eq!(wf_reqs.borrow()[0].trigger_id.as_deref(), Some("Ft09PINS"));
    }
}
