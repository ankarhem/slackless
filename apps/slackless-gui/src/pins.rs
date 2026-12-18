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
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::{
    App, Div, FontWeight, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use slackless_core::types::{ChannelId, Message};

use crate::actions::{ActionHandler, MessageAction};
use crate::fixtures::Fixtures;
use crate::messages::{LinkHandler, message_row_in_thread};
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

/// The pinned-messages panel titled `label`: the pinned messages (oldest first) once
/// loaded, else a loading or error line; `on_close` closes it.
pub fn pins_panel(
    fixtures: &Arc<Fixtures>,
    pins: Option<&Loaded<Message>>,
    label: &str,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    on_action: Option<PinActionHandler>,
    on_link: Option<LinkHandler>,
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
        let card_selector = format!("pin-card-{}", message.ts.as_str());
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
                    .gap_1()
                    .items_center()
                    .text_xs()
                    .text_color(muted)
                    .child(Icon::new(IconName::Pin).text_color(muted).size(px(12.)))
                    .child("Pinned"),
            )
            .child(message_row_in_thread(
                fixtures,
                message,
                handler.as_ref(),
                on_link.as_ref(),
                None,
                cx,
            ))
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

        use crate::messages::LinkTarget;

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
}
