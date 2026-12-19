//! The "New message" view (the workspace header's pen): Slack's compose - a "To:" field with
//! a suggestion dropdown over recent conversations and every person (Up/Down move, Enter or
//! a click picks), the message composer below, and a send that posts into the picked
//! conversation and navigates there. The recipient model and dropdown rows live in
//! [`crate::compose_targets`].
//!
//! A picked person with no existing DM is routed through the root, which opens one first
//! (`conversations.open`) and delivers the text after.
//!
//! `NewMessageView::new(Arc<Fixtures>, &mut Window, &mut App) -> Entity<NewMessageView>`
//! `NewMessageView::open / set_fixtures / set_enter_sends / insert_emoji`
//! emits `NewMessageEvent::Send { channel, text }` / `OpenDm { user, text }` /
//! `PickEmoji(point)` / `SlashCommand(Invocation)` / `Close`

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, Styled as _,
    Subscription, Window, div, px,
};
use slackless_core::api::MessageContent;
use slackless_core::types::{ChannelId, UserId};

use crate::compose_targets::{Picked, suggestion_rows, suggestions};
use crate::composer::{Composer, ComposerEvent, PendingAttachment};
use crate::fixtures::Fixtures;
use crate::slash::{Invocation, SlashKind};

pub enum NewMessageEvent {
    Send {
        channel: ChannelId,
        content: MessageContent,
    },
    /// Send attached files (with optional message text) into an existing conversation.
    SendWithFiles {
        channel: ChannelId,
        content: Option<MessageContent>,
        files: Vec<PendingAttachment>,
    },
    /// Open (or reuse) a 1:1 DM, self-DM, or group DM with `users` and deliver `content`
    /// and/or `files` there.
    OpenDm {
        users: Vec<UserId>,
        content: Option<MessageContent>,
        files: Vec<PendingAttachment>,
    },
    /// The composer's emoji button asked for the picker.
    PickEmoji(Point<Pixels>),
    PickGif(Point<Pixels>),
    /// A slash command; `target` is the resolved conversation when a channel or existing DM
    /// is picked, or `None` for global commands (`/status`, `/away`, `/dnd`).
    SlashCommand {
        target: Option<ChannelId>,
        invocation: Invocation,
    },
    Close,
}

/// Whether `invocation` is a global status/presence/DND built-in that does not depend on a
/// target conversation.
fn is_global_slash_command(invocation: &Invocation) -> bool {
    invocation.app_id.is_none()
        && invocation.app_name.is_none()
        && invocation.command.is_some_and(|command| {
            matches!(
                command.kind,
                SlashKind::Status | SlashKind::Away | SlashKind::Dnd
            )
        })
}

pub struct NewMessageView {
    pub(super) fixtures: Arc<Fixtures>,
    pub(super) to: Entity<InputState>,
    pub(super) query: String,
    pub(super) selected: usize,
    pub(super) picked: Vec<Picked>,
    pub(super) composer: Entity<Composer>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NewMessageEvent> for NewMessageView {}

impl NewMessageView {
    pub fn new(
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<NewMessageView> {
        cx.new(|cx| {
            let to = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("#a-channel, @somebody, or somebody@example.com")
            });
            let composer =
                Composer::new("Start a new message".into(), fixtures.clone(), window, cx);
            composer.update(cx, |composer, cx| composer.set_scheduling(false, cx));
            let subscriptions = vec![
                    cx.subscribe_in(
                        &to,
                        window,
                        |this: &mut NewMessageView, to, event: &InputEvent, window, cx| match event
                        {
                            InputEvent::Change => this.on_query_change(to, cx),
                            InputEvent::PressEnter { .. } => this.confirm(window, cx),
                            _ => {}
                        },
                    ),
                    cx.subscribe_in(
                        &composer,
                        window,
                        |this: &mut NewMessageView, _, event: &ComposerEvent, window, cx| {
                            match event {
                                ComposerEvent::Submit(content) => {
                                    this.send(content.clone(), window, cx)
                                }
                                ComposerEvent::SubmitWithFiles { content, files } => {
                                    if this.picked.is_empty() {
                                        this.composer.update(cx, |composer, cx| {
                                            if let Some(msg) = content {
                                                composer.load_draft(&msg.text, cx);
                                            }
                                            composer.restore_attachments(files.clone(), cx);
                                        });
                                        this.to.read(cx).focus_handle(cx).focus(window, cx);
                                        cx.notify();
                                    } else if let Some(channel) = this.resolved_channel() {
                                        cx.emit(NewMessageEvent::SendWithFiles {
                                            channel,
                                            content: content.clone(),
                                            files: files.clone(),
                                        });
                                    } else {
                                        let users: Vec<UserId> = this
                                            .picked
                                            .iter()
                                            .filter_map(|p| match &p.recipient {
                                                crate::compose_targets::Recipient::User(user) => {
                                                    Some(user.clone())
                                                }
                                                crate::compose_targets::Recipient::Conversation(_) => {
                                                    None
                                                }
                                            })
                                            .collect();
                                        if !users.is_empty() {
                                            cx.emit(NewMessageEvent::OpenDm {
                                                users,
                                                content: content.clone(),
                                                files: files.clone(),
                                            });
                                        }
                                    }
                                }
                                ComposerEvent::OpenEmojiPicker(position) => {
                                    cx.emit(NewMessageEvent::PickEmoji(*position));
                                }
                                ComposerEvent::OpenGifPicker(position) => {
                                    cx.emit(NewMessageEvent::PickGif(*position));
                                }
                                ComposerEvent::SlashCommand(invocation) => {
                                    // /shrug posts right away, like Slack's.
                                    match invocation.command.map(|command| command.kind) {
                                        Some(SlashKind::Shrug) => {
                                            let text =
                                                crate::composer::format_shrug(&invocation.args);
                                            this.send(MessageContent::plain(text), window, cx);
                                        }
                                        _ => {
                                            if let Some(target) = this.resolved_channel() {
                                                cx.emit(NewMessageEvent::SlashCommand {
                                                    target: Some(target),
                                                    invocation: invocation.clone(),
                                                });
                                            } else if is_global_slash_command(invocation) {
                                                cx.emit(NewMessageEvent::SlashCommand {
                                                    target: None,
                                                    invocation: invocation.clone(),
                                                });
                                            } else {
                                                let draft = if invocation.args.is_empty() {
                                                    format!("/{}", invocation.name)
                                                } else {
                                                    format!(
                                                        "/{} {}",
                                                        invocation.name, invocation.args
                                                    )
                                                };
                                                this.composer.update(cx, |composer, cx| {
                                                    composer.load_draft(&draft, cx);
                                                });
                                                this.to
                                                    .read(cx)
                                                    .focus_handle(cx)
                                                    .focus(window, cx);
                                                crate::actions::notify(
                                                    "Choose a recipient first",
                                                    format!(
                                                        "Pick a channel or conversation before running /{}.",
                                                        invocation.name
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                                cx.notify();
                                            }
                                        }
                                    }
                                }
                                // Scheduling is turned off here, and a new message has nothing to edit.
                                ComposerEvent::Schedule { .. }
                                | ComposerEvent::ScheduleCustom(_)
                                | ComposerEvent::EditLast
                                | ComposerEvent::Typing
                                | ComposerEvent::Cancel => {}
                            }
                        },
                    ),
                ];
            NewMessageView {
                fixtures,
                to,
                query: String::new(),
                selected: 0,
                picked: Vec::new(),
                composer,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Reset and focus the To field; call when the view opens.
    /// Show the view empty, or with `draft` in the composer (a forwarded message's link).
    pub fn open(&mut self, draft: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.query.clear();
        self.selected = 0;
        self.picked.clear();
        self.to.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus_handle(cx).focus(window, cx);
        });
        self.composer
            .update(cx, |composer, cx| composer.load_draft(draft, cx));
        cx.notify();
    }

    /// Clear workspace-scoped recipients, `To:` query, and draft text/attachments on a workspace
    /// switch without stealing window focus.
    pub fn clear_for_workspace(
        &mut self,
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fixtures = fixtures.clone();
        self.query.clear();
        self.selected = 0;
        self.picked.clear();
        self.to
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.composer.update(cx, |composer, cx| {
            composer.set_fixtures(fixtures, cx);
            composer.load_draft("", cx);
        });
        cx.notify();
    }

    /// Live refresh: match the query against the conversations and people in `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures.clone();
        let count = suggestions(&self.fixtures, &self.picked, &self.query).len();
        self.selected = self.selected.min(count.saturating_sub(1));
        self.composer
            .update(cx, |composer, cx| composer.set_fixtures(fixtures, cx));
        cx.notify();
    }

    /// Forward the Enter-to-send preference to the composer.
    pub fn set_enter_sends(&mut self, enter_sends: bool, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.set_enter_sends(enter_sends, cx));
    }

    /// Insert an emoji pick (or /shrug) into the composer.
    pub fn insert_emoji(
        &mut self,
        choice: &crate::emoji::EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |composer, cx| composer.insert_emoji(choice, window, cx));
    }

    /// Stage a GIF pick inside the composer.
    pub fn stage_gif(
        &mut self,
        gif: slackless_core::api::GifItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |composer, cx| composer.stage_gif(gif, window, cx));
    }

    /// Resolve a concrete target channel from `self.picked` (a picked conversation or an
    /// existing 1:1 IM for a single picked user).
    fn resolved_channel(&self) -> Option<ChannelId> {
        match self.picked.as_slice() {
            [
                Picked {
                    recipient: crate::compose_targets::Recipient::Conversation(channel),
                    ..
                },
            ] => Some(channel.clone()),
            [
                Picked {
                    recipient: crate::compose_targets::Recipient::User(user),
                    ..
                },
            ] => self
                .fixtures
                .dms
                .iter()
                .find(|dm| {
                    dm.kind() == slackless_core::types::ConversationKind::Im
                        && dm.user.as_ref() == Some(user)
                })
                .map(|dm| dm.id.clone()),
            _ => None,
        }
    }
}

impl Render for NewMessageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, foreground, popover, secondary) = (
            theme.border,
            theme.muted_foreground,
            theme.foreground,
            theme.popover,
            theme.secondary,
        );
        let suggestions = suggestions(&self.fixtures, &self.picked, &self.query);
        let selected = self.selected.min(suggestions.len().saturating_sub(1));
        let picking = self.picked.is_empty()
            || (!self.query.is_empty() && !suggestions.is_empty())
            || (!crate::compose_targets::recipient_is_terminal(&self.fixtures, &self.picked)
                && self.to.read(cx).focus_handle(cx).is_focused(_window));
        let rows = suggestion_rows(&self.fixtures, &suggestions, selected, picking, cx);
        let chips: Vec<_> = self
            .picked
            .iter()
            .enumerate()
            .map(|(ix, picked)| {
                h_flex()
                    .id(("compose-chip", ix))
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .bg(secondary)
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(foreground)
                    .child(picked.label.clone())
                    .child(
                        Button::new(("compose-chip-rm", ix))
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_picked(ix, cx);
                            })),
                    )
            })
            .collect();

        v_flex()
            .id("new-message")
            .size_full()
            .capture_key_down(cx.listener(Self::on_key))
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .h(px(46.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .font_weight(FontWeight::BOLD)
                            .child(
                                Icon::new(IconName::SquarePen)
                                    .text_color(foreground)
                                    .size(px(16.)),
                            )
                            .child("New message"),
                    )
                    .child(
                        Button::new("compose-close")
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::X)
                            .tooltip("Close")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(NewMessageEvent::Close))),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .pt_2()
                    .child({
                        let m = crate::preferences::control_metrics(cx);
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .min_h(m.height)
                            .px_2()
                            .py(px(if m.compact { 1. } else { 2. }))
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().input)
                            .child(div().flex_none().text_sm().text_color(muted).child("To:"))
                            .children(chips)
                            .child(
                                div().flex_1().min_w(px(140.)).child(
                                    Input::new(&self.to)
                                        .with_size(m.input_size)
                                        .appearance(false)
                                        .bordered(false),
                                ),
                            )
                    })
                    .when(picking && !suggestions.is_empty(), |column| {
                        column.child(
                            v_flex()
                                .mx_2()
                                .my_1()
                                .p_1()
                                .gap_0p5()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .bg(popover)
                                .children(rows),
                        )
                    })
                    .when(
                        picking && suggestions.is_empty() && !self.query.is_empty(),
                        |column| {
                            column.child(
                                div()
                                    .mx_2()
                                    .my_1()
                                    .px_3()
                                    .py_2()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("No matches. Pick a suggestion to send."),
                            )
                        },
                    ),
            )
            .child(self.composer.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose_targets::Recipient;
    use gpui_kit::gpui::{self, KeyDownEvent, Keystroke, TestAppContext};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[gpui::test]
    fn new_message_routes_send_open_dm_preserves_empty_draft_and_guards_on_key_focus(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let peer = fx
            .people()
            .find(|u| u.id != fx.self_user && !u.deleted)
            .unwrap()
            .id
            .clone();
        let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let seen_in = seen.clone();

        let slot: Rc<RefCell<Option<Entity<NewMessageView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view({
            let fx = fx.clone();
            move |window, cx| {
                let entity = NewMessageView::new(fx, window, cx);
                cx.subscribe(&entity, move |_, _, ev: &NewMessageEvent, _| {
                    let tag = match ev {
                        NewMessageEvent::Send { channel, content } => {
                            format!("send:{}:{}", channel, content.text)
                        }
                        NewMessageEvent::OpenDm {
                            users,
                            content,
                            files,
                        } => {
                            format!(
                                "dm:{}:{}:{}",
                                users.len(),
                                content.as_ref().map(|c| c.text.as_str()).unwrap_or(""),
                                files.len()
                            )
                        }
                        NewMessageEvent::SendWithFiles { channel, files, .. } => {
                            format!("files:{}:{}", channel, files.len())
                        }
                        NewMessageEvent::Close => "close".into(),
                        _ => "other".into(),
                    };
                    seen_in.borrow_mut().push(tag);
                })
                .detach();
                *slot_in.borrow_mut() = Some(entity.clone());
                gpui_kit::base::Root::new(entity, window, cx)
            }
        });
        let view = slot.borrow_mut().take().unwrap();

        // 1. Submitting with no recipient picked emits nothing and keeps draft.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.open("", window, cx);
                v.send(MessageContent::plain("draft text"), window, cx);
            });
        });
        assert!(seen.borrow().is_empty());

        // 2. Picking a channel routes `Send`.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.picked = vec![Picked {
                    recipient: Recipient::Conversation(ch.clone()),
                    label: "general".into(),
                }];
                v.send(MessageContent::plain("hello channel"), window, cx);
            });
        });
        assert_eq!(
            seen.borrow().last().unwrap(),
            &format!("send:{ch}:hello channel")
        );

        // 3. Picking a user routes `OpenDm`.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.picked = vec![Picked {
                    recipient: Recipient::User(peer.clone()),
                    label: "Peer".into(),
                }];
                v.send(MessageContent::plain("hi peer"), window, cx);
            });
        });
        assert_eq!(seen.borrow().last().unwrap(), "dm:1:hi peer:0");

        // 4. `on_key` does NOT pop picked chips when `to` is unfocused (e.g. composer focused).
        vcx.update(|window, cx| {
            let bs = KeyDownEvent {
                keystroke: Keystroke::parse("backspace").unwrap(),
                is_held: false,
                prefer_character_input: false,
            };
            window.blur(cx);
            view.update(cx, |v, cx| {
                v.on_key(&bs, window, cx);
                assert_eq!(
                    v.picked.len(),
                    1,
                    "unfocused To: must not steal Backspace from composer"
                );
                // Focusing `to` with empty input pops the chip.
                v.to.read(cx).focus_handle(cx).focus(window, cx);
                v.on_key(&bs, window, cx);
                assert!(
                    v.picked.is_empty(),
                    "focused empty To: pops chip on Backspace"
                );
            });

            view.update(cx, |v, cx| {
                v.selected = 99;
                v.confirm(window, cx);
                assert_eq!(v.picked.len(), 1);
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn new_message_composer_events_files_slash_and_gif_routing_work(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui_kit::{Point, px};
        use slackless_core::domain::slash::parse as parse_slash;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let ch = fixtures.channels[0].id.clone();
        let dm_peer = fixtures
            .dms
            .iter()
            .find(|d| d.kind() == slackless_core::types::ConversationKind::Im && d.user.is_some())
            .and_then(|d| d.user.clone())
            .expect("sample IM peer");
        let dm_id = fixtures
            .dms
            .iter()
            .find(|d| {
                d.kind() == slackless_core::types::ConversationKind::Im
                    && d.user.as_ref() == Some(&dm_peer)
            })
            .map(|d| d.id.clone())
            .expect("sample IM id");
        let un_dm_peer = UserId::from("U0NODM");

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let slot: Rc<RefCell<Option<Entity<NewMessageView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let entity = NewMessageView::new(fx_in, window, cx);
            cx.subscribe(&entity, move |_, _, event: &NewMessageEvent, _| {
                let tag = match event {
                    NewMessageEvent::Send { channel, content } => {
                        format!("send:{}:{}", channel.as_str(), content.text)
                    }
                    NewMessageEvent::SendWithFiles {
                        channel,
                        content,
                        files,
                    } => format!(
                        "files:{}:{}:{}",
                        channel.as_str(),
                        content.as_ref().map(|c| c.text.as_str()).unwrap_or(""),
                        files.len()
                    ),
                    NewMessageEvent::OpenDm {
                        users,
                        content,
                        files,
                    } => format!(
                        "dm:{}:{}:{}",
                        users.len(),
                        content.as_ref().map(|c| c.text.as_str()).unwrap_or(""),
                        files.len()
                    ),
                    NewMessageEvent::PickEmoji(_) => "pick_emoji".into(),
                    NewMessageEvent::PickGif(_) => "pick_gif".into(),
                    NewMessageEvent::SlashCommand { target, invocation } => format!(
                        "slash:{}:{}",
                        target.as_ref().map(ChannelId::as_str).unwrap_or("-"),
                        invocation.name
                    ),
                    NewMessageEvent::Close => "close".into(),
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(entity.clone());
            gpui_kit::base::Root::new(entity, window, cx)
        });
        let view = slot.borrow_mut().take().expect("NewMessageView");
        let composer = vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_fixtures(fixtures.clone(), cx);
                v.set_enter_sends(true, cx);
                v.stage_gif(
                    slackless_core::api::GifItem {
                        id: "g1".into(),
                        title: "Hi".into(),
                        still_url: "https://ex/s.gif".into(),
                        preview_url: "https://ex/p.gif".into(),
                        url: "https://ex/f.gif".into(),
                    },
                    window,
                    cx,
                );
            });
            view.read(cx).composer.clone()
        });

        let sample_file = vec![crate::composer::PendingAttachment {
            id: 1,
            filename: "a.txt".into(),
            bytes: b"ok".to_vec(),
            preview: None,
        }];
        let pt = Point::new(px(10.), px(10.));

        // Empty picked -> restores BOTH draft text and staged files without emitting.
        vcx.update(|_, cx| {
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("keep me")),
                    files: sample_file.clone(),
                });
            });
        });
        vcx.run_until_parked();
        assert!(events.borrow().is_empty());
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).text().to_owned()),
            "keep me"
        );
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).attachments().len()),
            1,
            "empty picked must restore staged files into composer"
        );

        // File-only submit with empty picked also restores staged files without emitting.
        vcx.update(|_, cx| {
            composer.update(cx, |c, cx| {
                c.load_draft("", cx);
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: None,
                    files: sample_file.clone(),
                });
            });
        });
        vcx.run_until_parked();
        assert!(events.borrow().is_empty());
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).attachments().len()),
            1,
            "file-only submit with empty picked must restore staged files"
        );

        // Channel-scoped slash command with no picked recipient must NOT emit against any
        // background channel: it restores the command into composer, focuses To:, and toasts.
        let notifs_before = vcx.update(|window, cx| {
            use gpui_kit::component::WindowExt as _;
            window.notifications(cx).len()
        });
        vcx.update(|_, cx| {
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/deploy prod").expect("deploy"),
                ));
            });
        });
        vcx.run_until_parked();
        assert!(
            events.borrow().is_empty(),
            "channel-scoped slash without a recipient must not emit"
        );
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).text().to_owned()),
            "/deploy prod"
        );
        assert!(vcx.update(|window, cx| {
            view.read(cx)
                .to
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        }));
        assert_eq!(
            vcx.update(|window, cx| {
                use gpui_kit::component::WindowExt as _;
                window.notifications(cx).len()
            }),
            notifs_before + 1,
            "blocked channel-scoped slash must toast 'Choose a recipient first'"
        );

        // Global slash command with no picked recipient still emits with target: None.
        vcx.update(|_, cx| {
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/away").expect("away"),
                ));
            });
        });
        vcx.run_until_parked();

        // Conversation picked -> SendWithFiles to channel & SlashCommand with target: Some(ch).
        vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.picked = vec![Picked {
                    recipient: Recipient::Conversation(ch.clone()),
                    label: "ch".into(),
                }];
            });
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("ch file")),
                    files: sample_file.clone(),
                });
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/deploy prod").expect("deploy"),
                ));
            });
        });
        vcx.run_until_parked();

        // Single user with existing IM -> SendWithFiles directly to dm_id.
        vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.picked = vec![Picked {
                    recipient: Recipient::User(dm_peer.clone()),
                    label: "dm".into(),
                }];
            });
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("dm file")),
                    files: sample_file.clone(),
                });
            });
        });
        vcx.run_until_parked();

        // Single user without existing IM -> OpenDm with files intact (both with text and file-only).
        vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.picked = vec![Picked {
                    recipient: Recipient::User(un_dm_peer.clone()),
                    label: "nodm".into(),
                }];
            });
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("new dm")),
                    files: sample_file.clone(),
                });
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: None,
                    files: sample_file.clone(),
                });
            });
        });
        vcx.run_until_parked();

        // Multi-user group DM -> OpenDm with files intact (both with text and file-only).
        vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.picked = vec![
                    Picked {
                        recipient: Recipient::User(dm_peer.clone()),
                        label: "a".into(),
                    },
                    Picked {
                        recipient: Recipient::User(un_dm_peer.clone()),
                        label: "b".into(),
                    },
                ];
            });
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("group")),
                    files: sample_file.clone(),
                });
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: None,
                    files: sample_file,
                });
                cx.emit(ComposerEvent::OpenEmojiPicker(pt));
                cx.emit(ComposerEvent::OpenGifPicker(pt));
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/shrug ok").expect("shrug"),
                ));
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/status away").expect("status"),
                ));
            });
        });
        vcx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[
                "slash:-:away".to_owned(),
                format!("files:{}:ch file:1", ch.as_str()),
                format!("slash:{}:deploy", ch.as_str()),
                format!("files:{}:dm file:1", dm_id.as_str()),
                "dm:1:new dm:1".to_owned(),
                "dm:1::1".to_owned(),
                "dm:2:group:1".to_owned(),
                "dm:2::1".to_owned(),
                "pick_emoji".to_owned(),
                "pick_gif".to_owned(),
                "dm:2:ok ¯\\_(ツ)_/¯:0".to_owned(),
                "slash:-:status".to_owned(),
            ]
        );
    }

    #[gpui::test]
    fn confirm_moves_focus_to_composer_after_terminal_recipient_but_keeps_to_for_group_dm(
        cx: &mut TestAppContext,
    ) {
        use slackless_core::types::{Conversation, Profile, User};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.dms.clear();
        let me = UserId::from("U_ME");
        let alice = UserId::from("U_ALICE");
        let eng = ChannelId::from("C_ENG");
        fx.self_user = me.clone();
        fx.users_mut().clear();
        fx.users_mut().extend([
            User {
                id: me.clone(),
                name: "me".into(),
                profile: Profile {
                    display_name: Some("Self Person".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: alice.clone(),
                name: "alice".into(),
                profile: Profile {
                    display_name: Some("Alice Ada".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        ]);
        for ix in 0..crate::compose_targets::MAX_GROUP_USERS {
            fx.users_mut().push(User {
                id: UserId::from(format!("U_PEER_{ix}")),
                name: format!("peer{ix}"),
                profile: Profile {
                    display_name: Some(format!("Peer {ix}")),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        fx.channels.push(Conversation {
            id: eng.clone(),
            name: Some("engineering".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let slot: Rc<RefCell<Option<Entity<NewMessageView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view({
            let fx = fx.clone();
            move |window, cx| {
                let entity = NewMessageView::new(fx, window, cx);
                *slot_in.borrow_mut() = Some(entity.clone());
                gpui_kit::base::Root::new(entity, window, cx)
            }
        });
        let view = slot.borrow_mut().take().expect("NewMessageView");
        let composer = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            view.read(cx).composer.clone()
        });

        // 1. Picking a channel (Conversation) moves focus out of To: and into the composer.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.open("", window, cx);
                assert!(v.to.read(cx).focus_handle(cx).is_focused(window));
                v.query = "engineering".into();
                let list = suggestions(&v.fixtures, &v.picked, &v.query);
                v.selected = list
                    .iter()
                    .position(|s| s.recipient == Recipient::Conversation(eng.clone()))
                    .expect("channel suggestion");
                v.confirm(window, cx);
                assert!(
                    !v.to.read(cx).focus_handle(cx).is_focused(window),
                    "picking a channel must move focus out of To:"
                );
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("h i");
        vcx.run_until_parked();
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).text()),
            "hi",
            "typing immediately after picking a channel must land in composer"
        );

        // 2. Picking self-DM moves focus out of To: and into the composer.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.open("", window, cx);
                assert!(v.to.read(cx).focus_handle(cx).is_focused(window));
                v.query = "self person".into();
                let list = suggestions(&v.fixtures, &v.picked, &v.query);
                v.selected = list
                    .iter()
                    .position(|s| s.recipient == Recipient::User(me.clone()))
                    .expect("self-DM suggestion");
                v.confirm(window, cx);
                assert!(
                    !v.to.read(cx).focus_handle(cx).is_focused(window),
                    "picking self-DM must move focus out of To:"
                );
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("o k");
        vcx.run_until_parked();
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).text()),
            "ok",
            "typing immediately after picking self-DM must land in composer"
        );

        // 3. Picking a non-self user keeps focus in To: until MAX_GROUP_USERS is reached.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.open("", window, cx);
                v.query = "alice".into();
                let list = suggestions(&v.fixtures, &v.picked, &v.query);
                v.selected = list
                    .iter()
                    .position(|s| s.recipient == Recipient::User(alice.clone()))
                    .expect("alice suggestion");
                v.confirm(window, cx);
                assert!(
                    v.to.read(cx).focus_handle(cx).is_focused(window),
                    "picking 1st non-self user must keep focus in To: for group DM composition"
                );
                // Fill up to MAX_GROUP_USERS - 1, then confirm one more peer to hit the cap.
                for ix in 0..(crate::compose_targets::MAX_GROUP_USERS - 2) {
                    v.picked.push(Picked {
                        recipient: Recipient::User(UserId::from(format!("U_PEER_{ix}"))),
                        label: format!("Peer {ix}"),
                    });
                }
                let final_ix = crate::compose_targets::MAX_GROUP_USERS - 2;
                let final_peer = UserId::from(format!("U_PEER_{final_ix}"));
                v.query = format!("peer {final_ix}");
                let list = suggestions(&v.fixtures, &v.picked, &v.query);
                v.selected = list
                    .iter()
                    .position(|s| s.recipient == Recipient::User(final_peer.clone()))
                    .expect("final group peer suggestion");
                v.confirm(window, cx);
                assert_eq!(v.picked.len(), crate::compose_targets::MAX_GROUP_USERS);
                assert!(
                    !v.to.read(cx).focus_handle(cx).is_focused(window),
                    "reaching MAX_GROUP_USERS must move focus out of To:"
                );
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("g o");
        vcx.run_until_parked();
        assert_eq!(
            vcx.update(|_, cx| composer.read(cx).text()),
            "go",
            "typing immediately after hitting MAX_GROUP_USERS must land in composer"
        );
    }
}
