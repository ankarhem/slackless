//! Draft serialization, submission, and scheduled-send logic for [`Composer`].

use gpui_kit::gpui::{Context, Window};
use slackless_core::api::{GifItem, MessageContent};

use super::{Composer, ComposerEvent};
use crate::drafts::SendLater;
use crate::editor::{Atom, Doc, from_mrkdwn};
use crate::fixtures::Fixtures;
use crate::slash;

/// Serialize a slash-command [`Doc`] for [`slash::parse`] without mrkdwn HTML-entity escaping
/// (`&`, `<`, `>`), replacing only semantic [`Atom`] ranges with their Slack wire tokens.
pub(super) fn serialize_slash_command_text(doc: &Doc) -> String {
    let text = doc.text();
    let atoms = doc.atoms();
    if atoms.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + atoms.len() * 8);
    let mut cursor = 0usize;
    for placed in atoms {
        if placed.range.start < cursor
            || placed.range.end > text.len()
            || !text.is_char_boundary(placed.range.start)
            || !text.is_char_boundary(placed.range.end)
        {
            continue;
        }
        out.push_str(&text[cursor..placed.range.start]);
        let (before, name, after) = match &placed.atom {
            Atom::User(id) => ("<@", id.as_str(), ">"),
            Atom::Channel(id) => ("<#", id.as_str(), ">"),
            Atom::Usergroup(id) => ("<!subteam^", id.as_str(), ">"),
            Atom::Broadcast(range) => ("<!", range.as_str(), ">"),
            Atom::Emoji(name) => (":", name.as_ref(), ":"),
        };
        out.extend([before, name, after]);
        cursor = placed.range.end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// The message `doc` posts as: its `rich_text` block, with mrkdwn as the text fallback.
pub(super) fn content(doc: &Doc) -> MessageContent {
    MessageContent {
        text: doc.to_mrkdwn(),
        blocks: vec![doc.to_rich_text().into()],
        attachments: Vec::new(),
    }
}

/// The message a mrkdwn draft posts as (a scheduled message is kept as its draft text).
pub fn content_of(draft: &str, fixtures: &Fixtures) -> MessageContent {
    content(&from_mrkdwn(draft, fixtures))
}

/// Combine an optional draft document and optional staged GIF into a [`MessageContent`] payload.
pub(super) fn compose_payload(doc: Option<&Doc>, gif: Option<GifItem>) -> Option<MessageContent> {
    match (doc, gif) {
        (Some(doc), Some(gif)) => {
            let mut msg = content(doc);
            msg.attachments.push(gif.to_attachment());
            Some(msg)
        }
        (Some(doc), None) => Some(content(doc)),
        (None, Some(gif)) => Some(MessageContent {
            text: String::new(),
            blocks: Vec::new(),
            attachments: vec![gif.to_attachment()],
        }),
        (None, None) => None,
    }
}

fn gif_share_url(gif: &GifItem) -> &str {
    let url = gif.url.trim();
    if !url.is_empty() {
        url
    } else {
        let preview = gif.preview_url.trim();
        if !preview.is_empty() {
            preview
        } else {
            gif.still_url.trim()
        }
    }
}

/// Combine an optional draft document and optional staged GIF into a [`MessageContent`] payload
/// for `files.completeUploadExternal`, which sends `blocks` / `initial_comment` but does not
/// serialize `attachments`. Embeds the GIF URL into `text` and `rich_text` blocks instead of
/// silently dropping it.
pub(super) fn compose_payload_for_files(
    doc: Option<&Doc>,
    gif: Option<GifItem>,
) -> Option<MessageContent> {
    use slackless_core::types::rich_text::{LinkElement, RichTextSection, TextElement};
    use slackless_core::types::{Block, RichTextBlock, RichTextContainer, RichTextElement};

    let Some(gif) = gif else {
        return doc.map(content);
    };
    let url = gif_share_url(&gif);
    if url.is_empty() {
        return doc.map(content);
    }
    let mrkdwn_url = url
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let gif_link = RichTextElement::Link(LinkElement {
        url: url.to_owned(),
        text: None,
        style: None,
    });
    match doc {
        None => Some(MessageContent {
            text: mrkdwn_url,
            blocks: vec![
                RichTextBlock {
                    block_id: None,
                    elements: vec![RichTextContainer::Section(RichTextSection {
                        elements: vec![gif_link],
                    })],
                }
                .into(),
            ],
            attachments: Vec::new(),
        }),
        Some(doc) => {
            let mut msg = content(doc);
            if !msg.text.is_empty() {
                msg.text.push('\n');
            }
            msg.text.push_str(&mrkdwn_url);
            if let Some(Block::RichText(rich)) = msg.blocks.last_mut() {
                if let Some(RichTextContainer::Section(section)) = rich.elements.last_mut() {
                    if !section.elements.is_empty() {
                        section.elements.push(RichTextElement::Text(TextElement {
                            text: "\n".to_owned(),
                            style: None,
                        }));
                    }
                    section.elements.push(gif_link);
                } else {
                    rich.elements
                        .push(RichTextContainer::Section(RichTextSection {
                            elements: vec![gif_link],
                        }));
                }
            } else {
                msg.blocks.push(
                    RichTextBlock {
                        block_id: None,
                        elements: vec![RichTextContainer::Section(RichTextSection {
                            elements: vec![gif_link],
                        })],
                    }
                    .into(),
                );
            }
            Some(msg)
        }
    }
}

/// Return the draft text if non-blank for scheduling via the Custom Schedule Send dialog.
pub(super) fn custom_schedule_text(doc: &Doc) -> Option<String> {
    let trimmed = doc.trimmed();
    (!trimmed.is_blank()).then(|| trimmed.to_draft())
}

impl Composer {
    fn clear_upload_warning(&mut self) {
        if self.upload_warning.take().is_some() {
            self.invalidate_layout_measure();
        }
    }

    /// Take the draft for sending: trimmed, and cleared from the composer. `None` when there
    /// is nothing to send.
    pub(super) fn take(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Doc> {
        let doc = self.editor.doc().trimmed();
        if doc.is_blank() {
            return None;
        }
        self.clear_upload_warning();
        self.editor.load(Doc::default());
        self.reset(window, cx);
        self.changed(cx);
        Some(doc)
    }

    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.edit_mode && !self.attachments.is_empty() {
            let files = std::mem::take(&mut self.attachments);
            let gif = self.pending_gif.take();
            let doc = self.take(window, cx);
            self.clear_upload_warning();
            self.selected_slash_target = None;
            self.invalidate_layout_measure();
            let msg = compose_payload_for_files(doc.as_ref(), gif);
            cx.emit(ComposerEvent::SubmitWithFiles {
                content: msg,
                files,
            });
            cx.notify();
            return;
        }
        if !self.edit_mode
            && let Some(gif) = self.pending_gif.take()
        {
            let doc = self.take(window, cx);
            self.clear_upload_warning();
            self.selected_slash_target = None;
            self.invalidate_layout_measure();
            let msg = compose_payload(doc.as_ref(), Some(gif)).unwrap_or_default();
            cx.emit(ComposerEvent::Submit(msg));
            cx.notify();
            return;
        }
        let Some(doc) = self.take(window, cx) else {
            return;
        };
        if self.edit_mode {
            self.selected_slash_target = None;
            cx.emit(ComposerEvent::Submit(content(&doc)));
            return;
        }
        let selected_slash = self.selected_slash_target.take();
        let invocation = doc
            .text()
            .starts_with('/')
            .then(|| slash::parse(&serialize_slash_command_text(&doc)))
            .flatten();
        match invocation {
            Some(mut invocation) => {
                if let Some(target) = selected_slash
                    && target.name.eq_ignore_ascii_case(&invocation.name)
                {
                    if target.is_builtin {
                        invocation = invocation.with_builtin();
                    } else {
                        invocation = invocation.with_app(target.app_id, target.app_name);
                    }
                }
                cx.emit(ComposerEvent::SlashCommand(invocation));
            }
            None => cx.emit(ComposerEvent::Submit(content(&doc))),
        }
    }

    /// Clear the draft and emit it as a scheduled message.
    pub(super) fn schedule(
        &mut self,
        when: SendLater,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(doc) = self.take(window, cx) {
            self.selected_slash_target = None;
            let text = doc.to_draft();
            cx.emit(ComposerEvent::Schedule { text, when });
        }
    }

    /// Ask the root to open the Custom Schedule Send dialog for the current draft (does not
    /// clear the draft yet — root clears it once confirmed).
    pub(super) fn schedule_custom(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = custom_schedule_text(self.editor.doc()) {
            cx.emit(ComposerEvent::ScheduleCustom(text));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use slackless_core::api::GifItem;

    use super::super::{Composer, PendingAttachment, SelectedSlashTarget};

    fn dummy_slash_target() -> SelectedSlashTarget {
        SelectedSlashTarget {
            name: "deploy".into(),
            app_id: Some("A1".into()),
            app_name: Some("DeployBot".into()),
            is_builtin: false,
        }
    }

    #[::gpui::test]
    fn submit_clears_upload_warning_and_selected_slash_target_across_all_paths(
        cx: &mut ::gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        // 1. Plain draft send clears upload_warning (invalidating layout measure) and selected_slash_target.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor.replace_all("hello team");
                c.upload_warning = Some("Skipped huge.mov".into());
                c.selected_slash_target = Some(dummy_slash_target());
                c.needs_measure.set(false);
                c.submit(window, cx);
            });
            let c = composer.read(cx);
            assert!(c.upload_warning.is_none());
            assert!(c.selected_slash_target.is_none());
            assert!(c.needs_measure.get());
        });

        // 2. Attachment-only send (blank draft) clears upload_warning and selected_slash_target.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.attachments.push(PendingAttachment::new(
                    "note.txt".into(),
                    b"hi".to_vec(),
                    None,
                ));
                c.upload_warning = Some("Skipped huge.mov".into());
                c.selected_slash_target = Some(dummy_slash_target());
                c.needs_measure.set(false);
                c.submit(window, cx);
            });
            let c = composer.read(cx);
            assert!(c.upload_warning.is_none());
            assert!(c.selected_slash_target.is_none());
            assert!(c.needs_measure.get());
        });

        // 3. GIF-only send (blank draft) clears upload_warning and selected_slash_target.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.pending_gif = Some(GifItem {
                    id: "g1".into(),
                    title: "Party".into(),
                    still_url: "https://media.example/g1_s.gif".into(),
                    preview_url: "https://media.example/g1_p.gif".into(),
                    url: "https://media.example/g1.gif".into(),
                });
                c.upload_warning = Some("Skipped huge.mov".into());
                c.selected_slash_target = Some(dummy_slash_target());
                c.needs_measure.set(false);
                c.submit(window, cx);
            });
            let c = composer.read(cx);
            assert!(c.upload_warning.is_none());
            assert!(c.selected_slash_target.is_none());
            assert!(c.needs_measure.get());
        });
    }

    #[::gpui::test]
    fn slash_command_submit_preserves_atoms_and_shrug_emits_rich_text_mention(
        cx: &mut ::gpui::TestAppContext,
    ) {
        use slackless_core::types::{Block, ChannelId, RichTextContainer, RichTextElement, UserId};

        use super::super::{ComposerEvent, format_shrug};
        use super::content_of;
        use crate::editor::{Atom, Doc};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let fx_check = fx.clone();
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        let slashes: Rc<RefCell<Vec<crate::slash::Invocation>>> = Rc::new(RefCell::new(Vec::new()));
        let submits: Rc<RefCell<Vec<slackless_core::api::MessageContent>>> =
            Rc::new(RefCell::new(Vec::new()));
        let slashes_in = slashes.clone();
        let submits_in = submits.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event, _| match event {
                ComposerEvent::SlashCommand(inv) => slashes_in.borrow_mut().push(inv.clone()),
                ComposerEvent::Submit(msg) => submits_in.borrow_mut().push(msg.clone()),
                _ => {}
            })
        });

        // 1. `/invite @Alice #eng` preserves User + Channel atom IDs inside `invocation.args`.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                let mut doc = Doc::from("/invite ");
                doc.append_atom(Atom::User(UserId::from("U01ALICE")), "@Alice");
                doc.append(" ");
                doc.append_atom(Atom::Channel(ChannelId::from("C01ENG")), "#eng");
                c.editor.load(doc);
                c.submit(window, cx);
            });
        });
        let inv = slashes.borrow_mut().pop().expect("emitted /invite");
        assert_eq!(inv.name, "invite");
        assert_eq!(inv.args, "<@U01ALICE> <#C01ENG>");

        // 2. `/shrug @Alice :rocket:` preserves User + Emoji atoms and `content_of` builds a real
        //    User mention + Emoji rich_text element.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                let mut doc = Doc::from("/shrug ");
                doc.append_atom(Atom::User(UserId::from("U01ALICE")), "@Alice");
                doc.append(" ");
                doc.append_atom(Atom::Emoji("rocket".into()), "🚀");
                c.editor.load(doc);
                c.submit(window, cx);
            });
        });
        let shrug_inv = slashes.borrow_mut().pop().expect("emitted /shrug");
        assert_eq!(shrug_inv.name, "shrug");
        assert_eq!(shrug_inv.args, "<@U01ALICE> :rocket:");
        let shrug_content = content_of(&format_shrug(&shrug_inv.args), &fx_check);
        assert!(shrug_content.text.contains("<@U01ALICE>"));
        assert!(shrug_content.text.contains(":rocket:"));
        assert!(shrug_content.text.contains(crate::slash::SHRUG));
        let has_user_mention = shrug_content.blocks.iter().any(|block| {
            let Block::RichText(rt) = block else {
                return false;
            };
            rt.elements.iter().any(|container| {
                let RichTextContainer::Section(sec) = container else {
                    return false;
                };
                sec.elements.iter().any(
                    |el| matches!(el, RichTextElement::User(u) if u.user_id.as_str() == "U01ALICE"),
                )
            })
        });
        assert!(
            has_user_mention,
            "shrug content must include rich_text User mention for U01ALICE: {:?}",
            shrug_content.blocks
        );

        // 3. Regular `/dnd 30m` without atoms behaves identically.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor.replace_all("/dnd 30m");
                c.submit(window, cx);
            });
        });
        let dnd_inv = slashes.borrow_mut().pop().expect("emitted /dnd");
        assert_eq!(dnd_inv.name, "dnd");
        assert_eq!(dnd_inv.args, "30m");

        // 4. Styled `<u>/shrug</u>` does not start with `/` in source text and submits as a message.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor.replace_all("<u>/shrug</u>");
                c.submit(window, cx);
            });
        });
        assert!(slashes.borrow().is_empty());
        assert_eq!(submits.borrow().len(), 1);
    }

    #[::gpui::test]
    fn scheduled_text_preserves_underline_and_trims_empty_block_prefixes(
        cx: &mut ::gpui::TestAppContext,
    ) {
        use super::super::ComposerEvent;
        use super::custom_schedule_text;
        use crate::drafts::SendLater;
        use crate::editor::Doc;

        assert_eq!(
            custom_schedule_text(&Doc::from("hello <u>world</u>\n- ")),
            Some("hello <u>world</u>".to_owned())
        );
        assert_eq!(custom_schedule_text(&Doc::from("- \n> ")), None);

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        let scheduled: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let scheduled_in = scheduled.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event, _| {
                if let ComposerEvent::Schedule { text, .. } = event {
                    scheduled_in.borrow_mut().push(text.clone());
                }
            })
        });

        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor.replace_all("hello <u>underline</u>\n- ");
                c.schedule(SendLater::InOneHour, window, cx);
            });
        });
        assert_eq!(scheduled.borrow().as_slice(), ["hello <u>underline</u>"]);
    }

    #[test]
    fn serialize_slash_command_text_keeps_raw_entities_and_formats_all_atoms() {
        use slackless_core::types::rich_text::BroadcastRange;
        use slackless_core::types::{ChannelId, UserId, UsergroupId};

        use super::serialize_slash_command_text;
        use crate::editor::{Atom, Doc};

        let mut doc = Doc::from("/deploy https://ci.example.com/build?env=prod&sha=abc ");
        doc.append_atom(Atom::User(UserId::from("U01ALICE")), "@alice");
        doc.append(" ");
        doc.append_atom(Atom::Channel(ChannelId::from("C01ENG")), "#eng");
        doc.append(" ");
        doc.append_atom(Atom::Usergroup(UsergroupId::from("S01OPS")), "@ops");
        doc.append(" ");
        doc.append_atom(Atom::Broadcast(BroadcastRange::Here), "@here");
        doc.append(" ");
        doc.append_atom(Atom::Emoji("rocket".into()), "🚀");
        doc.append(" a < b & c > d");

        assert_eq!(
            serialize_slash_command_text(&doc),
            "/deploy https://ci.example.com/build?env=prod&sha=abc <@U01ALICE> <#C01ENG> <!subteam^S01OPS> <!here> :rocket: a < b & c > d"
        );
    }

    #[::gpui::test]
    fn slash_command_submit_preserves_unescaped_entities_and_mention_atoms(
        cx: &mut ::gpui::TestAppContext,
    ) {
        use slackless_core::types::UserId;

        use super::super::{ComposerEvent, format_shrug};
        use super::content_of;
        use crate::editor::{Atom, Doc};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let fx_check = fx.clone();
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        let slashes: Rc<RefCell<Vec<crate::slash::Invocation>>> = Rc::new(RefCell::new(Vec::new()));
        let slashes_in = slashes.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event, _| {
                if let ComposerEvent::SlashCommand(inv) = event {
                    slashes_in.borrow_mut().push(inv.clone());
                }
            })
        });

        // 1. URL query `&` must NOT be HTML-escaped to `&amp;` in slash args.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor
                    .replace_all("/deploy https://ci.example.com/build?env=prod&sha=abc");
                c.submit(window, cx);
            });
        });
        let deploy = slashes.borrow_mut().pop().expect("emitted /deploy");
        assert_eq!(deploy.name, "deploy");
        assert_eq!(deploy.args, "https://ci.example.com/build?env=prod&sha=abc");

        // 2. `&`, `<`, and `>` in plain slash args stay literal.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor.replace_all("/topic Q&A > roadmap (< v2)");
                c.submit(window, cx);
            });
        });
        let topic = slashes.borrow_mut().pop().expect("emitted /topic");
        assert_eq!(topic.name, "topic");
        assert_eq!(topic.args, "Q&A > roadmap (< v2)");

        // 3. Mention atom still serializes to `<@U...>` alongside unescaped `&` / `>`.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                let mut doc = Doc::from("/invite ");
                doc.append_atom(Atom::User(UserId::from("U01ALICE")), "@alice");
                doc.append(" Q&A > roadmap");
                c.editor.load(doc);
                c.submit(window, cx);
            });
        });
        let invite = slashes.borrow_mut().pop().expect("emitted /invite");
        assert_eq!(invite.name, "invite");
        assert_eq!(invite.args, "<@U01ALICE> Q&A > roadmap");

        // 4. `/shrug` routed through `content_of` still produces properly escaped mrkdwn.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                let mut doc = Doc::from("/shrug ");
                doc.append_atom(Atom::User(UserId::from("U01ALICE")), "@alice");
                doc.append(" Q&A > roadmap");
                c.editor.load(doc);
                c.submit(window, cx);
            });
        });
        let shrug = slashes.borrow_mut().pop().expect("emitted /shrug");
        assert_eq!(shrug.name, "shrug");
        let shrug_content = content_of(&format_shrug(&shrug.args), &fx_check);
        assert_eq!(
            shrug_content.text,
            format!("<@U01ALICE> Q&amp;A &gt; roadmap {}", crate::slash::SHRUG)
        );
    }

    #[::gpui::test]
    fn submit_with_files_and_staged_gif_preserves_gif_url_in_content(
        cx: &mut ::gpui::TestAppContext,
    ) {
        use slackless_core::types::{Block, RichTextContainer, RichTextElement};

        use super::super::ComposerEvent;
        use super::compose_payload_for_files;
        use crate::editor::Doc;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        type UploadRecord = (Option<slackless_core::api::MessageContent>, usize);
        let uploaded: Rc<RefCell<Vec<UploadRecord>>> = Rc::new(RefCell::new(Vec::new()));
        let uploaded_in = uploaded.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event, _| {
                if let ComposerEvent::SubmitWithFiles { content, files } = event {
                    uploaded_in
                        .borrow_mut()
                        .push((content.clone(), files.len()));
                }
            })
        });

        let sample_gif = || GifItem {
            id: "g1".into(),
            title: "Ship it".into(),
            still_url: "https://media.example/g1_s.gif".into(),
            preview_url: "https://media.example/g1_p.gif".into(),
            url: "https://media.example/g1.gif".into(),
        };

        let has_link = |msg: &slackless_core::api::MessageContent, expected_url: &str| {
            msg.blocks.iter().any(|block| {
                let Block::RichText(rt) = block else {
                    return false;
                };
                rt.elements.iter().any(|container| {
                    let RichTextContainer::Section(sec) = container else {
                        return false;
                    };
                    sec.elements
                        .iter()
                        .any(|el| matches!(el, RichTextElement::Link(l) if l.url == expected_url))
                })
            })
        };

        // 1. Staged file + staged GIF without caption preserves GIF URL in text and rich_text blocks.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.attachments.push(PendingAttachment::new(
                    "report.pdf".into(),
                    b"%PDF".to_vec(),
                    None,
                ));
                c.pending_gif = Some(sample_gif());
                c.submit(window, cx);
            });
        });
        let (msg, count) = uploaded
            .borrow_mut()
            .pop()
            .expect("emitted SubmitWithFiles");
        assert_eq!(count, 1);
        let msg = msg.expect("GIF URL must produce non-empty content");
        assert_eq!(msg.text, "https://media.example/g1.gif");
        assert!(msg.attachments.is_empty());
        assert!(has_link(&msg, "https://media.example/g1.gif"));

        // 2. Staged file + caption + staged GIF preserves both caption and GIF URL.
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.editor.replace_all("Release notes attached");
                c.attachments.push(PendingAttachment::new(
                    "notes.md".into(),
                    b"# v1".to_vec(),
                    None,
                ));
                c.pending_gif = Some(sample_gif());
                c.submit(window, cx);
            });
        });
        let (msg, count) = uploaded
            .borrow_mut()
            .pop()
            .expect("emitted SubmitWithFiles with caption");
        assert_eq!(count, 1);
        let msg = msg.expect("caption + GIF URL must produce content");
        assert_eq!(
            msg.text,
            "Release notes attached\nhttps://media.example/g1.gif"
        );
        assert!(msg.attachments.is_empty());
        assert!(has_link(&msg, "https://media.example/g1.gif"));

        // 3. Caption ending in a code block places the GIF URL in its own trailing section.
        let code_doc = Doc::from("```\nlet ok = true;\n```");
        let with_code = compose_payload_for_files(Some(&code_doc), Some(sample_gif()))
            .expect("code caption + GIF");
        assert!(with_code.text.ends_with("\nhttps://media.example/g1.gif"));
        assert!(has_link(&with_code, "https://media.example/g1.gif"));
    }
}
