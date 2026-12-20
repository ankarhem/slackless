//! Message actions, inline editing, emoji picker, image viewer, and message/file sending for
//! popped-out secondary windows.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::gpui::{
    App, AppContext as _, ClipboardItem, Context, Focusable as _, Pixels, Point, Window,
};
use slackless_core::api::{GifItem, MessageContent};
use slackless_core::types::{Attachment, Block, ChannelId, Message, MessageSubtype, Team, Ts};
use slackless_core::{CollabCommand, MessagingCommand};

use crate::actions::{self, MessageAction, MessageChange};
use crate::composer;
use crate::drafts::SendLater;
use crate::emoji::{EmojiChoice, PickerTab};
use crate::image_viewer::{self, ImageOrigin, ImageViewer, ViewerEvent};
use crate::later::SaveRequest;
use crate::slash::{Invocation, SlashKind};

use super::{JumpHandler, PopoutKind, PopoutPickerTarget, PopoutWindow};

/// A popped-out window's send on its way through the main window's checks.
struct Outgoing {
    content: MessageContent,
    /// Staged files the message uploads with (empty for a plain message).
    files: Vec<slackless_core::api::UploadFile>,
    /// A thread reply posted to its channel too ("Send to channel"), not the composer's text.
    broadcast: bool,
}

/// Reconstruct a staged [`GifItem`] from the Block Kit `image` attachment created by
/// [`GifItem::to_attachment`], preserving full metadata from `cached` when its `preview_url`
/// matches.
fn extract_staged_gif(attachments: &[Attachment], cached: Option<&GifItem>) -> Option<GifItem> {
    for att in attachments {
        if att.fallback.as_deref() != Some("shared a GIF") {
            continue;
        }
        for block in &att.blocks {
            if let Block::Unknown { r#type, raw } = block
                && r#type == "image"
                && let Some(image_url) = raw.get("image_url").and_then(|v| v.as_str())
                && !image_url.is_empty()
            {
                if let Some(prev) = cached.filter(|g| g.preview_url == image_url) {
                    return Some(prev.clone());
                }
                let title = raw
                    .get("alt_text")
                    .and_then(|v| v.as_str())
                    .filter(|s| *s != "GIF")
                    .unwrap_or_default()
                    .to_owned();
                return Some(GifItem {
                    id: String::new(),
                    title,
                    still_url: image_url.to_owned(),
                    preview_url: image_url.to_owned(),
                    url: image_url.to_owned(),
                });
            }
        }
    }
    None
}

/// Preserve structured `blocks` and `attachments` when broadcasting an existing thread reply
/// back to the parent channel, falling back to `composer::content_of` for plain/mrkdwn replies.
fn broadcast_content_for_reply(
    message: &Message,
    fixtures: &crate::fixtures::Fixtures,
) -> MessageContent {
    if !message.blocks.is_empty() {
        MessageContent {
            text: message.text.clone(),
            blocks: message.blocks.clone(),
            attachments: message.attachments.clone(),
        }
    } else if !message.attachments.is_empty() {
        let mut content = if message.text.is_empty() {
            MessageContent::default()
        } else {
            composer::content_of(&message.text, fixtures)
        };
        content.attachments = message.attachments.clone();
        content
    } else {
        composer::content_of(&message.text, fixtures)
    }
}

/// Deterministic offline suggestions for `external_select` controls in sample/fixture mode.
fn sample_external_suggestions(query: &str) -> Vec<(String, String)> {
    const CATALOG: [(&str, &str); 4] = [
        ("ENG-101 · Fix OAuth redirect", "ENG-101"),
        ("ENG-204 · Upgrade GPUI renderer", "ENG-204"),
        ("OPS-42 · Rotate staging certs", "OPS-42"),
        ("DES-19 · Modal validation polish", "DES-19"),
    ];
    let q = query.trim().to_ascii_lowercase();
    let mut out: Vec<(String, String)> = CATALOG
        .iter()
        .filter(|(label, val)| {
            q.is_empty()
                || label.to_ascii_lowercase().contains(&q)
                || val.to_ascii_lowercase().contains(&q)
        })
        .map(|(l, v)| ((*l).to_owned(), (*v).to_owned()))
        .collect();
    if out.is_empty() && !q.is_empty() {
        out.push((
            format!("Match for \u{201C}{}\u{201D}", query.trim()),
            query.trim().to_owned(),
        ));
    }
    out
}

impl PopoutWindow {
    /// Build interactive [`crate::messages::BlockKitHooks`] for message rows rendered inside this
    /// popout window.
    ///
    /// - `on_suggest`: hydrates `self.kit` directly with deterministic sample options in fixture
    ///   mode. In live mode, `Event::BlockSuggestions` is not yet broadcast from `App` into popout
    ///   windows, so leaving `on_suggest` as `None` prevents `external_select` from remaining
    ///   stuck in a loading state.
    /// - `on_workflow_details`: `None` because `PopoutWindow` does not hold an `Entity<App>` to
    ///   open the main window's workflow details modal.
    /// - `on_call_refresh`: in live mode, forwards `CollabCommand::FetchCallInfo` through
    ///   `self.send`.
    pub(super) fn block_kit_hooks(&self) -> crate::messages::BlockKitHooks<'_> {
        let on_suggest: Option<crate::blockkit::SuggestHandler> = self.fixtures.sample.then(|| {
            let kit = self.kit.clone();
            Rc::new(move |req: crate::blockkit::SuggestRequest, cx: &mut App| {
                let options = sample_external_suggestions(&req.value);
                kit.update(cx, |state, cx| {
                    state.set_suggestions(req.key, options);
                    cx.notify();
                });
            }) as crate::blockkit::SuggestHandler
        });
        let on_call_refresh: Option<crate::blockkit::CallRefreshHandler> = (!self.fixtures.sample)
            .then(|| {
                let send = Arc::clone(&self.send);
                Rc::new(move |call_id: String, _cx: &mut App| {
                    (send)(CollabCommand::FetchCallInfo { call_id }.into());
                }) as crate::blockkit::CallRefreshHandler
            });
        crate::messages::BlockKitHooks {
            kit: Some(&self.kit),
            on_suggest,
            on_workflow_details: None,
            on_call_refresh,
        }
    }

    pub(super) fn open_picker(
        &mut self,
        target: PopoutPickerTarget,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_picker_tab(target, position, PickerTab::Emoji, window, cx);
    }

    pub(super) fn open_picker_tab(
        &mut self,
        target: PopoutPickerTarget,
        position: Point<Pixels>,
        tab: PickerTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(emoji_picker) = &self.emoji_picker else {
            return;
        };
        let show_gifs = matches!(target, PopoutPickerTarget::Composer);
        emoji_picker.update(cx, |picker, cx| {
            picker.open_tab(tab, show_gifs, window, cx);
        });
        self.picker = Some((target, position));
        cx.notify();
    }

    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.picker.take().is_none() {
            return false;
        }
        if let Some(emoji_picker) = &self.emoji_picker {
            emoji_picker.update(cx, |picker, cx| picker.release_gifs(window, cx));
        }
        self.focus.focus(window, cx);
        cx.notify();
        true
    }

    pub(super) fn toggle_deleted(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        if !self.toggled_deleted.remove(ts) {
            self.toggled_deleted.insert(ts.clone());
        }
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_rows(show_deleted, false);
        cx.notify();
    }

    fn find_message_mut(&mut self, ts: &Ts) -> Option<&mut Message> {
        self.messages
            .iter_mut()
            .find(|m| m.ts == *ts)
            .or_else(|| {
                self.huddle_thread_store_msgs
                    .iter_mut()
                    .find(|m| m.ts == *ts)
            })
            .or_else(|| self.huddle_thread_local.iter_mut().find(|m| m.ts == *ts))
    }

    pub(super) fn pick_emoji(
        &mut self,
        choice: &EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, _)) = self.picker.take() else {
            return;
        };
        match target {
            PopoutPickerTarget::Composer => {
                if let Some(composer) = &self.composer {
                    composer.update(cx, |c, cx| c.insert_emoji(choice, window, cx));
                }
            }
            PopoutPickerTarget::Message { channel, ts } => {
                let self_user = self.fixtures.self_user.clone();
                if let Some(msg) = self.find_message_mut(&ts)
                    && actions::add_reaction(msg, &self_user, &choice.name)
                {
                    self.invalidate_row_for_ts(&ts);
                    (self.send)(
                        MessagingCommand::AddReaction {
                            channel,
                            ts,
                            name: choice.name.clone(),
                        }
                        .into(),
                    );
                }
            }
        }
        cx.notify();
    }

    pub(super) fn pick_gif(&mut self, gif: &GifItem, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, _)) = self.picker.take() else {
            return;
        };
        if let Some(emoji_picker) = &self.emoji_picker {
            emoji_picker.update(cx, |picker, cx| picker.release_gifs(window, cx));
        }
        if matches!(target, PopoutPickerTarget::Composer)
            && let Some(composer) = &self.composer
        {
            self.last_staged_gif = Some(gif.clone());
            composer.update(cx, |c, cx| c.stage_gif(gif.clone(), window, cx));
        }
        cx.notify();
    }

    pub(super) fn run_giphy(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, _)) = self.picker.take() else {
            return;
        };
        if let Some(emoji_picker) = &self.emoji_picker {
            emoji_picker.update(cx, |picker, cx| picker.release_gifs(window, cx));
        }
        let trimmed = query.trim();
        if matches!(target, PopoutPickerTarget::Composer)
            && !trimmed.is_empty()
            && let Some(invocation) = crate::slash::parse(&format!("/giphy {trimmed}"))
        {
            self.handle_slash_command(&invocation, window, cx);
        }
        cx.notify();
    }

    pub(super) fn send_typing(&self, cx: &App) {
        if !self.fixtures.sample
            && let Some((channel, thread_ts)) = self.send_target(cx)
        {
            (self.send)(MessagingCommand::Typing { channel, thread_ts }.into());
        }
    }

    pub(super) fn handle_schedule(
        &mut self,
        text: &str,
        when: SendLater,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.fixtures.sample
            && !matches!(self.kind, PopoutKind::Huddle { .. })
            && let Some((channel, thread_ts)) = self.send_target(cx)
        {
            let post_at = when.at(crate::drafts::now_secs());
            self.schedule_message_at(
                channel,
                thread_ts,
                text,
                post_at,
                when.label().to_lowercase(),
                window,
                cx,
            );
            return;
        }
        if let Some(composer) = &self.composer {
            composer.update(cx, |c, cx| c.load_draft(text, cx));
        }
        actions::notify(
            "Schedule unavailable",
            "Scheduled send requires a live conversation or thread window. Your draft was restored.",
            window,
            cx,
        );
    }

    pub(super) fn handle_schedule_custom(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.fixtures.sample
            && !matches!(self.kind, PopoutKind::Huddle { .. })
            && let Some((channel, thread_ts)) = self.send_target(cx)
        {
            let this = cx.entity().downgrade();
            let text_owned = text.to_owned();
            crate::later::open_custom_datetime_dialog(
                "Schedule message",
                "Choose a local date and 24-hour time to send your message.",
                "Schedule message",
                window,
                cx,
                move |post_at, ds, ts, window, cx| {
                    let _ = this.update(cx, |win, cx| {
                        if let Some(composer) = &win.composer {
                            composer.update(cx, |c, cx| c.load_draft("", cx));
                        }
                        win.schedule_message_at(
                            channel.clone(),
                            thread_ts.clone(),
                            &text_owned,
                            post_at,
                            format!("on {ds} at {ts}"),
                            window,
                            cx,
                        );
                    });
                },
            );
            return;
        }
        if let Some(composer) = &self.composer
            && composer.read(cx).text().trim().is_empty()
        {
            composer.update(cx, |c, cx| c.load_draft(text, cx));
        }
        actions::notify(
            "Schedule unavailable",
            "Scheduled send requires a live conversation or thread window.",
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_message_at(
        &mut self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        text: &str,
        post_at: u64,
        when_label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut content = composer::content_of(text, &self.fixtures);
        composer::apply_outgoing_transforms(&mut content, &self.fixtures, cx);
        (self.send)(
            MessagingCommand::ScheduleMessage {
                channel,
                post_at,
                content,
                thread_ts,
            }
            .into(),
        );
        actions::notify(
            "Message scheduled",
            format!("Sends {when_label}."),
            window,
            cx,
        );
        cx.notify();
    }

    pub(super) fn handle_slash_command(
        &mut self,
        invocation: &Invocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_builtin_shrug = invocation
            .command
            .is_some_and(|cmd| cmd.kind == SlashKind::Shrug)
            && invocation.app_id.is_none()
            && invocation.app_name.is_none();
        if is_builtin_shrug {
            let text = composer::format_shrug(&invocation.args);
            let content = composer::content_of(&text, &self.fixtures);
            self.send_content_guarded(content, Some(window), cx);
            return;
        }
        let is_main_window_only = invocation.command.is_some_and(|cmd| {
            matches!(
                cmd.kind,
                SlashKind::Away | SlashKind::Status | SlashKind::Dnd
            )
        }) && invocation.app_id.is_none()
            && invocation.app_name.is_none();
        if !self.fixtures.sample
            && !is_main_window_only
            && let Some((channel, thread_ts)) = self.send_target(cx)
        {
            (self.send)(
                MessagingCommand::RunCommand {
                    channel,
                    command: format!("/{}", invocation.name),
                    args: invocation.args.clone(),
                    thread_ts,
                    app_id: if invocation.force_builtin {
                        None
                    } else {
                        invocation.app_id.clone()
                    },
                }
                .into(),
            );
            return;
        }
        let raw = if invocation.args.is_empty() {
            format!("/{}", invocation.name)
        } else {
            format!("/{} {}", invocation.name, invocation.args)
        };
        if let Some(composer) = &self.composer {
            composer.update(cx, |c, cx| c.load_draft(&raw, cx));
        }
        actions::notify(
            &format!("/{}", invocation.name),
            "This slash command is only available in the main window. Your draft was restored.",
            window,
            cx,
        );
    }

    pub(super) fn edit_last_own(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_editable_own = |m: &Message| {
            m.user.as_ref() == Some(&self.fixtures.self_user)
                && !m.is_ephemeral
                && !crate::messages::is_deleted_ghost(m)
                && m.subtype != Some(MessageSubtype::HuddleThread)
        };
        let target = match &self.kind {
            PopoutKind::Conversation { channel, .. } | PopoutKind::Thread { channel, .. } => self
                .messages
                .iter()
                .rev()
                .find(|m| is_editable_own(m))
                .cloned()
                .map(|msg| (channel.clone(), msg)),
            PopoutKind::Huddle { .. } => self.huddle_thread_target(cx).and_then(|(ch, _)| {
                self.huddle_thread_local
                    .iter()
                    .rev()
                    .chain(self.huddle_thread_store_msgs.iter().rev())
                    .find(|m| is_editable_own(m))
                    .cloned()
                    .or_else(|| {
                        self.huddle_state_entity().and_then(|st| {
                            self.huddle_thread_messages(st.read(cx).session())
                                .into_iter()
                                .rev()
                                .find(|m| is_editable_own(m))
                        })
                    })
                    .map(|msg| (ch, msg))
            }),
            _ => None,
        };
        if let Some((ch, last_own)) = target {
            self.start_edit(ch, &last_own, window, cx);
        }
    }

    pub(super) fn start_edit(
        &mut self,
        channel: ChannelId,
        message: &Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Seed with draft mrkdwn from rich_text rather than `to_mrkdwn()` or `plain_text` so
        // formatting, underlines (`<u>...</u>`), and mentions round-trip cleanly during inline
        // editing.
        let initial = crate::editor::from_rich_text(&message.blocks, &*self.fixtures)
            .map(|doc| doc.to_draft())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| message.text.clone());
        let enter_sends = crate::preferences::enter_sends_pref(cx);
        let input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .placeholder("Edit message…")
                .auto_grow(1, 6)
                .submit_on_enter(enter_sends);
            state.set_value(initial, window, cx);
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event {
                    let enter_sends = crate::preferences::enter_sends_pref(cx);
                    if *secondary || (enter_sends && !*shift) {
                        this.save_edit(Some(window), cx);
                        if this.editing.is_none() {
                            this.focus.focus(window, cx);
                        }
                    }
                }
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        let edit_ts = message.ts.clone();
        self.editing = Some((channel, edit_ts.clone(), input, sub));
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_rows(show_deleted, false);
        self.reveal_ts(&edit_ts);
        cx.notify();
    }

    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.editing.take().is_none() {
            return false;
        }
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_rows(show_deleted, false);
        cx.notify();
        true
    }

    pub(super) fn save_edit(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some((channel, ts, input)) = self
            .editing
            .as_ref()
            .map(|(ch, ts, input, _)| (ch.clone(), ts.clone(), input.clone()))
        else {
            return;
        };
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        let text = input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            self.editing = None;
            self.sync_rows(show_deleted, false);
            cx.notify();
            return;
        }
        let mut content = composer::content_of(&text, &self.fixtures);
        composer::apply_outgoing_transforms(&mut content, &self.fixtures, cx);
        if let Some(window) = window.as_deref_mut()
            && composer::outgoing_guard_prefs(cx).warn_before_sending_secrets
        {
            let matches = slackless_core::detect_secrets(&content.text);
            if !matches.is_empty() {
                let this_confirm = cx.entity().downgrade();
                let pending = Rc::new(Cell::new(Some((channel, ts, content))));
                let pending_confirm = Rc::clone(&pending);
                composer::confirm_secret_send_dialog(
                    matches,
                    window,
                    cx,
                    move |window, cx| {
                        if let Some((channel, ts, content)) = pending_confirm.take() {
                            let _ = this_confirm.update(cx, |win, cx| {
                                win.commit_edit(channel, ts, content, Some(window), cx);
                            });
                        }
                    },
                    move |_, _| {
                        // Canceled: drop the pending payload and keep the inline edit open intact.
                        let _ = pending.take();
                    },
                );
                return;
            }
        }
        self.commit_edit(channel, ts, content, window, cx);
    }

    fn commit_edit(
        &mut self,
        channel: ChannelId,
        ts: Ts,
        content: MessageContent,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self
            .editing
            .as_ref()
            .is_some_and(|(ch, edit_ts, _, _)| *ch == channel && *edit_ts == ts)
        {
            self.editing = None;
        }
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        let self_user = self.fixtures.self_user.clone();
        if let Some(msg) = self.find_message_mut(&ts) {
            actions::apply_edit(msg, &self_user, content.clone());
        }
        self.sync_rows(show_deleted, false);
        self.invalidate_row_for_ts(&ts);
        (self.send)(
            MessagingCommand::EditMessage {
                channel,
                ts,
                content,
            }
            .into(),
        );
        if let Some(window) = window {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn sync_later_item(
        &self,
        channel: &ChannelId,
        message: &Message,
        saved: bool,
        due: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some((weak_later, workspace)) = &self.later_sync else {
            return;
        };
        let Some(later) = weak_later.upgrade() else {
            return;
        };
        let author = message
            .user
            .as_ref()
            .map(|u| self.fixtures.user_name(u).to_owned())
            .or_else(|| message.username.clone())
            .unwrap_or_else(|| "Message".to_owned());
        let text = self.fixtures.preview(message);
        let request = SaveRequest {
            channel: channel.clone(),
            ts: message.ts.clone(),
            author,
            text,
            saved,
            due,
        };
        let label = self.title.clone();
        let workspace = *workspace;
        let thread_root = saved
            .then(|| {
                match &self.kind {
                    PopoutKind::Thread { thread_ts, .. } => Some(thread_ts.clone()),
                    PopoutKind::Huddle { .. } => self
                        .huddle_thread_target(cx)
                        .and_then(|(_, root)| root)
                        .or_else(|| message.thread_ts.clone()),
                    _ => message.thread_ts.clone(),
                }
                .filter(|root| !root.as_str().is_empty() && *root != message.ts)
            })
            .flatten();
        let ch = channel.clone();
        let msg_ts = message.ts.clone();
        later.update(cx, |later, cx| {
            later.save(request, workspace, label, cx);
            later.set_thread_root(workspace, ch, msg_ts, thread_root);
        });
    }

    pub(super) fn jump_handler(&self) -> JumpHandler {
        match &self.kind {
            PopoutKind::Conversation { on_jump, .. }
            | PopoutKind::Thread { on_jump, .. }
            | PopoutKind::Activity { on_jump, .. }
            | PopoutKind::Later { on_jump, .. }
            | PopoutKind::Canvas { on_jump, .. }
            | PopoutKind::Files { on_jump, .. }
            | PopoutKind::Huddle { on_jump, .. } => on_jump.clone(),
        }
    }

    fn open_image_viewer(
        &mut self,
        ts: &Ts,
        origin: ImageOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let huddle_msgs: Vec<Message>;
        let slice: &[Message] = if matches!(self.kind, PopoutKind::Huddle { .. }) {
            huddle_msgs = self
                .huddle_state_entity()
                .map(|st| self.huddle_thread_messages(st.read(cx).session()))
                .unwrap_or_default();
            &huddle_msgs
        } else {
            &self.messages
        };
        let Some((images, index)) =
            image_viewer::collect_viewer_images(&self.fixtures, slice, ts, &origin)
        else {
            return;
        };
        self.close_image_viewer(window, cx);
        let viewer = ImageViewer::new(
            self.fixtures.clone(),
            self.title.clone(),
            images,
            index,
            window,
            cx,
        );
        self._viewer_sub = Some(cx.subscribe_in(
            &viewer,
            window,
            |this: &mut Self, _, event: &ViewerEvent, window, cx| {
                if matches!(event, ViewerEvent::Close) {
                    this.close_image_viewer(window, cx);
                }
            },
        ));
        self.image_viewer = Some(viewer);
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Capture-phase key interceptor for the mounted [`ImageViewer`] so `Escape`, arrow keys,
    /// zoom (`+`/`-`/`0`), `Space`, `m`, etc. are handled before any hidden composer textarea
    /// can consume them.
    pub(super) fn capture_image_viewer_key_down(
        &mut self,
        event: &gpui_kit::gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(viewer) = self.image_viewer.clone() {
            match viewer.update(cx, |v, cx| v.handle_keystroke(&event.keystroke, window, cx)) {
                crate::image_viewer::ViewerKeyOutcome::Close => {
                    self.close_image_viewer(window, cx);
                    cx.stop_propagation();
                }
                crate::image_viewer::ViewerKeyOutcome::Handled => {
                    cx.stop_propagation();
                }
                crate::image_viewer::ViewerKeyOutcome::Ignored => {}
            }
        }
    }

    pub(super) fn close_image_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.image_viewer.take() {
            viewer.update(cx, |v, cx| v.evict_assets(window, cx));
            self._viewer_sub = None;
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Resolve the Slack permalink for `message` in `channel`, preserving
    /// `?thread_ts=...&cid=...` whenever the message is a reply inside a thread
    /// (pop-out Thread, Huddle thread drawer, or a threaded reply with `thread_ts != ts`).
    fn message_permalink(&self, channel: &ChannelId, message: &Message, cx: &App) -> String {
        let thread_root = match &self.kind {
            PopoutKind::Thread { thread_ts, .. } => Some(thread_ts.clone()),
            PopoutKind::Huddle { .. } => self
                .huddle_thread_target(cx)
                .and_then(|(_, root)| root)
                .or_else(|| message.thread_ts.clone()),
            _ => message.thread_ts.clone(),
        };
        if let Some(root) = thread_root.filter(|root| *root != message.ts) {
            if let Some(team) = self.fixtures.own_team() {
                actions::thread_permalink(team, channel, &root, &message.ts)
            } else {
                let fallback = Team::default();
                actions::thread_permalink(&fallback, channel, &root, &message.ts)
            }
        } else {
            actions::permalink(&self.fixtures, channel, &message.ts)
        }
    }

    pub(super) fn handle_message_action(
        &mut self,
        channel: ChannelId,
        message: Message,
        action: MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ts = message.ts.clone();
        match action {
            MessageAction::React(name) => {
                let self_user = self.fixtures.self_user.clone();
                if let Some(msg) = self.find_message_mut(&ts)
                    && actions::add_reaction(msg, &self_user, &name)
                {
                    self.invalidate_row_for_ts(&ts);
                    (self.send)(MessagingCommand::AddReaction { channel, ts, name }.into());
                    cx.notify();
                }
            }
            MessageAction::ToggleReaction(name) => {
                let self_user = self.fixtures.self_user.clone();
                if let Some(msg) = self.find_message_mut(&ts) {
                    let add = actions::toggle_reaction(msg, &self_user, &name);
                    self.invalidate_row_for_ts(&ts);
                    if add {
                        (self.send)(MessagingCommand::AddReaction { channel, ts, name }.into());
                    } else {
                        (self.send)(MessagingCommand::RemoveReaction { channel, ts, name }.into());
                    }
                    cx.notify();
                }
            }
            MessageAction::PickReaction(position) => {
                self.open_picker(
                    PopoutPickerTarget::Message { channel, ts },
                    position,
                    window,
                    cx,
                );
            }
            MessageAction::ReplyInThread => {
                let thread_ts = message.thread_ts.clone().unwrap_or(ts);
                let jump = self.jump_handler();
                jump(channel, Some(thread_ts), true, cx);
            }
            MessageAction::CopyLink => {
                let link = self.message_permalink(&channel, &message, cx);
                actions::copy_url(&link, window, cx);
            }
            MessageAction::CopyText => {
                actions::copy_message_text(&self.fixtures, &message, window, cx);
            }
            MessageAction::Forward => {
                let link = self.message_permalink(&channel, &message, cx);
                cx.write_to_clipboard(ClipboardItem::new_string(link));
                actions::notify(
                    "Link copied",
                    "Paste in any channel to forward this message.",
                    window,
                    cx,
                );
            }
            MessageAction::SaveForLater => {
                let saved = self.saved.insert(ts.clone());
                if saved {
                    (self.send)(
                        MessagingCommand::SaveItem {
                            channel: channel.clone(),
                            ts: ts.clone(),
                            date_due: None,
                        }
                        .into(),
                    );
                } else {
                    self.saved.remove(&ts);
                    (self.send)(
                        MessagingCommand::DeleteSavedItem {
                            channel: channel.clone(),
                            ts: ts.clone(),
                        }
                        .into(),
                    );
                }
                self.invalidate_row_for_ts(&ts);
                self.sync_later_item(&channel, &message, saved, None, cx);
                actions::notify_saved_toggled(saved, String::new(), window, cx);
                cx.notify();
            }
            MessageAction::RemindMe(remind) => {
                let due = remind.at(crate::drafts::now_secs());
                self.saved.insert(ts.clone());
                self.invalidate_row_for_ts(&ts);
                (self.send)(
                    MessagingCommand::SaveItem {
                        channel: channel.clone(),
                        ts,
                        date_due: Some(due),
                    }
                    .into(),
                );
                self.sync_later_item(&channel, &message, true, Some(due), cx);
                actions::notify("Reminder set", remind.label().to_lowercase(), window, cx);
                cx.notify();
            }
            MessageAction::RemindCustom => {
                let this = cx.entity().downgrade();
                let fixtures = self.fixtures.clone();
                let msg_clone = message.clone();
                actions::open_custom_remind_for_message(
                    &fixtures,
                    channel.clone(),
                    &message,
                    window,
                    cx,
                    move |request, when, window, cx| {
                        let _ = this.update(cx, |win, cx| {
                            let due = request.due;
                            win.saved.insert(request.ts.clone());
                            win.invalidate_row_for_ts(&request.ts);
                            (win.send)(
                                MessagingCommand::SaveItem {
                                    channel: request.channel.clone(),
                                    ts: request.ts,
                                    date_due: due,
                                }
                                .into(),
                            );
                            win.sync_later_item(&request.channel, &msg_clone, true, due, cx);
                            actions::notify("Reminder set", when, window, cx);
                            cx.notify();
                        });
                    },
                );
            }
            MessageAction::TogglePin => {
                if let Some(msg) = self.find_message_mut(&ts) {
                    let pinned = actions::toggle_pin(msg, &channel);
                    self.invalidate_row_for_ts(&ts);
                    (self.send)(
                        MessagingCommand::SetPinned {
                            channel,
                            ts,
                            pinned,
                        }
                        .into(),
                    );
                    actions::notify_pin_toggled(pinned, String::new(), window, cx);
                    cx.notify();
                }
            }
            MessageAction::MarkUnread => {
                let cursor = if matches!(self.kind, PopoutKind::Huddle { .. }) {
                    self.huddle_thread_store_msgs
                        .iter()
                        .chain(&self.huddle_thread_local)
                        .filter(|m| m.ts < ts)
                        .map(|m| &m.ts)
                        .max()
                        .cloned()
                } else {
                    self.messages
                        .iter()
                        .take_while(|m| m.ts < ts)
                        .last()
                        .map(|m| m.ts.clone())
                }
                .unwrap_or_else(|| crate::threads_cards::ts_just_before(&ts));
                match &self.kind {
                    PopoutKind::Thread { thread_ts, .. } => {
                        (self.send)(
                            MessagingCommand::MarkThreadRead {
                                channel,
                                thread_ts: thread_ts.clone(),
                                ts: cursor,
                            }
                            .into(),
                        );
                    }
                    PopoutKind::Huddle { .. } => {
                        let Some((ch, Some(thread_ts))) = self.huddle_thread_target(cx) else {
                            return;
                        };
                        (self.send)(
                            MessagingCommand::MarkThreadRead {
                                channel: ch,
                                thread_ts,
                                ts: cursor,
                            }
                            .into(),
                        );
                    }
                    _ => {
                        (self.send)(
                            MessagingCommand::MarkUnread {
                                channel,
                                ts: cursor,
                            }
                            .into(),
                        );
                    }
                }
                actions::notify("Marked unread", String::new(), window, cx);
            }
            MessageAction::Edit => {
                self.start_edit(channel, &message, window, cx);
            }
            MessageAction::ViewHistory => {
                let jump = self.jump_handler();
                jump(channel, Some(ts), false, cx);
            }
            MessageAction::Delete => {
                let this = cx.entity().downgrade();
                let fixtures = self.fixtures.clone();
                actions::confirm_delete(message, fixtures, window, cx, move |cx| {
                    let _ = this.update(cx, |win, cx| {
                        win.messages.retain(|m| m.ts != ts);
                        win.huddle_thread_store_msgs.retain(|m| m.ts != ts);
                        win.huddle_thread_local.retain(|m| m.ts != ts);
                        let show_deleted =
                            crate::preferences::display_prefs(cx).show_deleted_messages;
                        win.sync_rows(show_deleted, false);
                        (win.send)(
                            MessagingCommand::DeleteMessage {
                                channel: channel.clone(),
                                ts: ts.clone(),
                            }
                            .into(),
                        );
                        cx.notify();
                    });
                });
            }
            MessageAction::OpenProfile(uid) => {
                if let Some((target_ch, target_ts)) = super::resolve_profile_jump_target(
                    &self.fixtures,
                    &uid,
                    Some(channel),
                    Some(ts),
                ) {
                    let jump = self.jump_handler();
                    jump(target_ch, target_ts, false, cx);
                }
            }
            MessageAction::OpenImage(origin) => {
                self.open_image_viewer(&ts, origin, window, cx);
            }
            MessageAction::BlockAction { action, attachment } => {
                if let Some(MessageChange::BlockAction(dispatch)) = actions::dispatch_block_action(
                    !self.fixtures.sample,
                    &message,
                    &channel,
                    action,
                    attachment,
                    window,
                    cx,
                ) {
                    (self.send)(
                        CollabCommand::BlockAction {
                            bot: dispatch.bot,
                            app_id: dispatch.app_id,
                            team: dispatch.team,
                            action: dispatch.action,
                            container: dispatch.container,
                        }
                        .into(),
                    );
                }
            }
            MessageAction::AttachmentAction(click) => {
                if let Some(MessageChange::AttachmentAction(dispatch)) =
                    actions::dispatch_attachment_action(
                        !self.fixtures.sample,
                        &message,
                        &channel,
                        click,
                        window,
                        cx,
                    )
                {
                    (self.send)(
                        CollabCommand::AttachmentAction {
                            service_id: dispatch.service_id,
                            payload: dispatch.payload,
                        }
                        .into(),
                    );
                }
            }
            MessageAction::DismissEphemeral => {
                self.messages.retain(|m| m.ts != ts);
                self.huddle_thread_store_msgs.retain(|m| m.ts != ts);
                self.huddle_thread_local.retain(|m| m.ts != ts);
                let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
                self.sync_rows(show_deleted, false);
                cx.notify();
            }
            MessageAction::AddToList => {}
            MessageAction::JoinHuddle => {}
            MessageAction::SendToChannel => {
                let can_broadcast = matches!(self.kind, PopoutKind::Thread { .. })
                    || (matches!(self.kind, PopoutKind::Huddle { .. })
                        && self
                            .huddle_thread_target(cx)
                            .is_some_and(|(_, root)| root.is_some()));
                if can_broadcast {
                    let outgoing = Outgoing {
                        content: broadcast_content_for_reply(&message, &self.fixtures),
                        files: Vec::new(),
                        broadcast: true,
                    };
                    self.send_guarded(outgoing, Some(window), cx);
                }
            }
        }
    }

    pub(super) fn send_content_guarded(
        &mut self,
        content: MessageContent,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let outgoing = Outgoing {
            content,
            files: Vec::new(),
            broadcast: false,
        };
        self.send_guarded(outgoing, window, cx);
    }

    /// Send `outgoing` after the main window's checks: the outgoing transforms, the secret
    /// warning and the `@channel` confirmation (`F-CORE-083`).
    fn send_guarded(
        &mut self,
        mut outgoing: Outgoing,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        composer::apply_outgoing_transforms(&mut outgoing.content, &self.fixtures, cx);
        let Some(window) = window else {
            self.deliver(outgoing, None, cx);
            return;
        };
        if composer::outgoing_guard_prefs(cx).warn_before_sending_secrets {
            let matches = slackless_core::detect_secrets(&outgoing.content.text);
            if !matches.is_empty() {
                let (this_send, this_cancel) = (cx.entity().downgrade(), cx.entity().downgrade());
                let pending = Rc::new(Cell::new(Some(outgoing)));
                let pending_send = Rc::clone(&pending);
                composer::confirm_secret_send_dialog(
                    matches,
                    window,
                    cx,
                    move |window, cx| {
                        if let Some(outgoing) = pending_send.take() {
                            let _ = this_send
                                .update(cx, |win, cx| win.guard_broadcast(outgoing, window, cx));
                        }
                    },
                    move |window, cx| {
                        if let Some(outgoing) = pending.take() {
                            let _ = this_cancel.update(cx, |win, cx| {
                                win.restore_outgoing_draft(outgoing, Some(window), cx)
                            });
                        }
                    },
                );
                return;
            }
        }
        self.guard_broadcast(outgoing, window, cx);
    }

    /// Put a canceled pop-out send's text, staged files, and staged GIF back into the composer
    /// (unless it was a broadcast repost of an existing reply, which was never typed in the
    /// composer).
    fn restore_outgoing_draft(
        &mut self,
        outgoing: Outgoing,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if outgoing.broadcast {
            return;
        }
        let staged_gif =
            extract_staged_gif(&outgoing.content.attachments, self.last_staged_gif.as_ref());
        if let Some(composer) = &self.composer {
            let files: Vec<composer::PendingAttachment> = outgoing
                .files
                .into_iter()
                .map(|f| composer::PendingAttachment::new(f.filename, f.bytes.to_vec(), None))
                .collect();
            composer.update(cx, |composer, cx| {
                composer.load_draft(&outgoing.content.text, cx);
                if !files.is_empty() {
                    composer.restore_attachments(files, cx);
                }
                if let (Some(gif), Some(window)) = (staged_gif, window) {
                    composer.stage_gif(gif, window, cx);
                }
            });
        }
    }

    /// Restore an unsent huddle-thread draft when the huddle's `thread_root_ts` has not arrived
    /// yet, refresh the thread root asynchronously, and inform the user instead of posting to the
    /// parent channel.
    fn defer_huddle_send_until_thread(
        &mut self,
        outgoing: Outgoing,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(window) = window {
            self.restore_outgoing_draft(outgoing, Some(window), cx);
            actions::notify(
                "Waiting for huddle thread…",
                "Try again in a moment once Slack creates the huddle thread.",
                window,
                cx,
            );
        } else {
            self.restore_outgoing_draft(outgoing, None, cx);
        }
        self.refresh_huddle_thread_async(cx);
        cx.notify();
    }

    /// [`Self::send_guarded`] once the text holds no secret: ask before a broadcast goes out, as
    /// the main window does; canceling puts the text, staged files, and staged GIF back in the
    /// composer.
    fn guard_broadcast(&mut self, outgoing: Outgoing, window: &mut Window, cx: &mut Context<Self>) {
        let guard = self.send_target(cx).and_then(|(channel, _)| {
            crate::app::broadcast_guard(
                &outgoing.content,
                &self.fixtures,
                &channel,
                None,
                false,
                None,
            )
        });
        let Some(guard) = guard else {
            self.deliver(outgoing, Some(window), cx);
            return;
        };
        let (this_send, this_cancel) = (cx.entity().downgrade(), cx.entity().downgrade());
        // Taken once on Send or Cancel, so staged files are neither copied nor dropped.
        let pending = Rc::new(Cell::new(Some(outgoing)));
        let pending_send = Rc::clone(&pending);
        crate::app::confirm_broadcast(
            guard,
            move |window, cx| {
                if let Some(outgoing) = pending_send.take() {
                    let _ = this_send.update(cx, |win, cx| win.deliver(outgoing, Some(window), cx));
                }
            },
            move |window, cx| {
                if let Some(outgoing) = pending.take() {
                    let _ = this_cancel.update(cx, |win, cx| {
                        win.restore_outgoing_draft(outgoing, Some(window), cx)
                    });
                }
            },
            window,
            cx,
        );
    }

    fn deliver(&mut self, outgoing: Outgoing, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if outgoing.files.is_empty() {
            self.deliver_content(outgoing.content, outgoing.broadcast, window, cx);
        } else {
            self.upload(outgoing, window, cx);
        }
    }

    #[cfg(test)]
    pub(super) fn send_content(&mut self, mut content: MessageContent, cx: &mut Context<Self>) {
        composer::apply_outgoing_transforms(&mut content, &self.fixtures, cx);
        self.deliver_content(content, false, None, cx);
    }

    /// Post `content` where this window sends; `broadcast` posts a thread reply to its channel too.
    fn deliver_content(
        &mut self,
        content: MessageContent,
        broadcast: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if matches!(&self.kind, PopoutKind::Huddle { .. }) {
            let Some((channel, thread_ts)) = self.huddle_thread_target(cx) else {
                return;
            };
            let Some(thread_ts) = thread_ts else {
                self.defer_huddle_send_until_thread(
                    Outgoing {
                        content,
                        files: Vec::new(),
                        broadcast,
                    },
                    window,
                    cx,
                );
                return;
            };
            self.last_staged_gif = None;
            let broadcast = broadcast
                || (self.composer.as_ref())
                    .is_some_and(|c| c.update(cx, |composer, cx| composer.take_also_send(cx)));
            let mut local = self.fixtures.local_message(
                &channel,
                content.text.clone(),
                Some(thread_ts.clone()),
            );
            local.blocks = content.blocks.clone();
            local.attachments = content.attachments.clone();
            self.huddle_thread_local.push(local);
            self.huddle_thread_scroll.scroll_to_bottom();
            (self.send)(
                MessagingCommand::SendMessage {
                    channel,
                    content,
                    thread_ts: Some(thread_ts),
                    broadcast,
                }
                .into(),
            );
            cx.notify();
            return;
        }
        self.last_staged_gif = None;
        let (channel, thread_ts) = match &self.kind {
            PopoutKind::Conversation { channel, .. } => (channel.clone(), None),
            PopoutKind::Thread {
                channel, thread_ts, ..
            } => (channel.clone(), Some(thread_ts.clone())),
            PopoutKind::Activity { .. }
            | PopoutKind::Later { .. }
            | PopoutKind::Canvas { .. }
            | PopoutKind::Files { .. }
            | PopoutKind::Huddle { .. } => return,
        };
        let broadcast = broadcast
            || (thread_ts.is_some()
                && self
                    .composer
                    .as_ref()
                    .is_some_and(|c| c.update(cx, |composer, cx| composer.take_also_send(cx))));
        let mut local =
            self.fixtures
                .local_message(&channel, content.text.clone(), thread_ts.clone());
        local.blocks = content.blocks.clone();
        local.attachments = content.attachments.clone();
        self.messages.push(local);
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_rows(show_deleted, false);
        if !self.rows.is_empty() {
            self.list_state.scroll_to_end();
        }
        (self.send)(
            MessagingCommand::SendMessage {
                channel,
                content,
                thread_ts,
                broadcast,
            }
            .into(),
        );
        cx.notify();
    }

    /// Upload staged `files` with the composer's text (if any), through the same checks as a
    /// message.
    pub(super) fn send_files(
        &mut self,
        content: Option<MessageContent>,
        files: Vec<crate::composer::PendingAttachment>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if files.is_empty() && content.is_none() {
            return;
        }
        let files = files
            .into_iter()
            .map(|attachment| slackless_core::api::UploadFile {
                filename: attachment.filename,
                bytes: attachment.bytes.into(),
            })
            .collect();
        let outgoing = Outgoing {
            content: content.unwrap_or_default(),
            files,
            broadcast: false,
        };
        self.send_guarded(outgoing, window, cx);
    }

    /// Upload `outgoing`'s files with its text (if any).
    fn upload(&mut self, outgoing: Outgoing, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some((channel, thread_ts)) = self.send_target(cx) else {
            return;
        };
        if matches!(self.kind, PopoutKind::Huddle { .. }) && thread_ts.is_none() {
            self.defer_huddle_send_until_thread(outgoing, window, cx);
            return;
        }
        self.last_staged_gif = None;
        let Outgoing {
            content,
            files,
            broadcast,
        } = outgoing;
        let broadcast = broadcast
            || (thread_ts.is_some()
                && self
                    .composer
                    .as_ref()
                    .is_some_and(|c| c.update(cx, |composer, cx| composer.take_also_send(cx))));
        (self.send)(
            CollabCommand::UploadFiles {
                channel,
                thread_ts,
                content: (content != MessageContent::default()).then_some(content),
                files,
                broadcast,
            }
            .into(),
        );
        cx.notify();
    }

    /// Where the composer sends: its conversation, its thread, or the huddle's thread.
    fn send_target(&self, cx: &App) -> Option<(ChannelId, Option<Ts>)> {
        match &self.kind {
            PopoutKind::Conversation { channel, .. } => Some((channel.clone(), None)),
            PopoutKind::Thread {
                channel, thread_ts, ..
            } => Some((channel.clone(), Some(thread_ts.clone()))),
            PopoutKind::Huddle { .. } => self.huddle_thread_target(cx),
            PopoutKind::Activity { .. }
            | PopoutKind::Later { .. }
            | PopoutKind::Canvas { .. }
            | PopoutKind::Files { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Mutex;

    use gpui_kit::gpui::{self, Entity, Modifiers, TestAppContext, px};
    use slackless_core::Command;
    use slackless_core::types::{RichTextContainer, RichTextElement};

    use super::super::PopoutRequest;
    use super::*;
    use crate::composer::PendingAttachment;

    #[gpui::test]
    fn start_save_edit_preserves_underline_and_applies_outgoing_transforms_and_upload_broadcasts(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            let settings = crate::preferences::Settings {
                convert_emoticons: true,
                ..Default::default()
            };
            crate::preferences::set_display_prefs(&settings, cx);
            composer::set_outgoing_guard_prefs(true, true, cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let channel = ChannelId::from("C0GENERAL");
        let root_ts = Ts::from("1700010000.000100");
        let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_cb = sent.clone();
        let slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let ch_in = channel.clone();
        let root_in = root_ts.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(760.), px(640.)), move |window, cx| {
            let pop = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Thread {
                            channel: ch_in,
                            thread_ts: root_in,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "Thread in #general".into(),
                        fixtures: fx_in,
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| sent_cb.lock().expect("lock").push(cmd)),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *slot_in.borrow_mut() = Some(pop.clone());
            gpui_kit::component::Root::new(pop, window, cx)
        });
        let pop = slot.borrow_mut().take().expect("thread popout");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // 1. start_edit seeds `<u>...</u>` via `to_draft()`, and save_edit preserves underline
        //    in rich_text blocks while applying emoticon + tracking-param outgoing transforms.
        let edit_ts = Ts::from("1700010001.000100");
        let initial_content = composer::content_of("Keep <u>underlined</u> text", &fixtures);
        let original = Message {
            ts: edit_ts.clone(),
            text: initial_content.text.clone(),
            blocks: initial_content.blocks.clone(),
            ..Default::default()
        };
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.start_edit(channel.clone(), &original, window, cx);
                let input = w.editing.as_ref().expect("editing state").2.clone();
                assert_eq!(
                    input.read(cx).value().to_string(),
                    "Keep <u>underlined</u> text",
                    "start_edit must seed underline markup via to_draft()"
                );
                input.update(cx, |ta, cx| {
                    ta.set_value(
                        "Keep <u>underlined</u> :) https://example.com/?utm_source=test&keep=1"
                            .to_owned(),
                        window,
                        cx,
                    );
                });
                w.save_edit(Some(window), cx);
            });
        });
        let edited = sent
            .lock()
            .expect("lock")
            .iter()
            .rev()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::EditMessage { ts, content, .. })
                    if *ts == edit_ts =>
                {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("save_edit must emit EditMessage");
        assert!(
            edited.text.contains(":slightly_smiling_face:"),
            "save_edit must apply convert_emoticons: {:?}",
            edited.text
        );
        assert!(
            !edited.text.contains("utm_source") && edited.text.contains("keep=1"),
            "save_edit must strip tracking params: {:?}",
            edited.text
        );
        let has_underline = edited.blocks.iter().any(|block| {
            let Block::RichText(rt) = block else {
                return false;
            };
            rt.elements.iter().any(|container| {
                let RichTextContainer::Section(sec) = container else {
                    return false;
                };
                sec.elements.iter().any(|el| {
                    matches!(
                        el,
                        RichTextElement::Text(t)
                            if t.text.contains("underlined")
                                && t.style.is_some_and(|s| s.underline)
                    )
                })
            })
        });
        assert!(
            has_underline,
            "save_edit must preserve rich_text underline style: {:?}",
            edited.blocks
        );

        // 2. SendToChannel in PopoutWindow preserves reply.blocks and reply.attachments.
        sent.lock().expect("lock").clear();
        let reply_blocks = vec![Block::from_value(serde_json::json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": "Structured *summary*" }
        }))];
        let reply_attachments = vec![Attachment {
            title: Some("Build artifact".to_owned()),
            text: Some("Passed".to_owned()),
            ..Default::default()
        }];
        let rich_reply = Message {
            ts: Ts::from("1700010002.000100"),
            text: "Fallback summary".to_owned(),
            blocks: reply_blocks.clone(),
            attachments: reply_attachments.clone(),
            ..Default::default()
        };
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.handle_message_action(
                    channel.clone(),
                    rich_reply,
                    MessageAction::SendToChannel,
                    window,
                    cx,
                );
            });
        });
        let broadcast_content = sent
            .lock()
            .expect("lock")
            .iter()
            .rev()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::SendMessage {
                    content,
                    broadcast: true,
                    ..
                }) => Some(content.clone()),
                _ => None,
            })
            .expect("SendToChannel must emit broadcast SendMessage");
        assert_eq!(broadcast_content.blocks, reply_blocks);
        assert_eq!(broadcast_content.attachments, reply_attachments);

        // 3. send_files in a Thread popout propagates composer's `also_send` as `broadcast`
        //    and resets the checkbox for subsequent uploads.
        sent.lock().expect("lock").clear();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let also_send_pt = vcx
            .debug_bounds("also-send")
            .expect("Thread popout must render Also send checkbox")
            .center();
        vcx.simulate_click(also_send_pt, Modifiers::default());
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.send_files(
                    Some(MessageContent::plain("with broadcast")),
                    vec![PendingAttachment::new(
                        "a.txt".into(),
                        b"alpha".to_vec(),
                        None,
                    )],
                    Some(window),
                    cx,
                );
            });
        });
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.send_files(
                    Some(MessageContent::plain("thread only")),
                    vec![PendingAttachment::new(
                        "b.txt".into(),
                        b"beta".to_vec(),
                        None,
                    )],
                    Some(window),
                    cx,
                );
            });
        });
        let uploads: Vec<bool> = sent
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|c| match c {
                Command::Collab(CollabCommand::UploadFiles { broadcast, .. }) => Some(*broadcast),
                _ => None,
            })
            .collect();
        assert_eq!(
            uploads,
            vec![true, false],
            "first upload with Also send checked must broadcast=true and reset to false"
        );
    }
}
