use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::v_flex;
use gpui_kit::gpui::{
    self, App, AppContext as _, ClipboardItem, Context, Entity, Image, ImageFormat, IntoElement,
    Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, TestAppContext, VisualTestContext, Window, div,
};
use slackless_core::api::{GifItem, MessageContent};
use slackless_core::types::Message;

use super::attachments::{
    clipboard_image_ext, format_upload_rejection, image_format_for_ext, load_attachment_paths,
};
use super::snippet::{apply_snippet_extension, normalize_snippet_filename};
use super::submit::{compose_payload, custom_schedule_text};
use super::{AlsoSendTarget, Composer, ComposerEvent, TypingNames, emoji_display_text};
use crate::drafts::SendLater;
use crate::editor::from_mrkdwn;
use crate::emoji::EmojiChoice;

struct ComposerHarness {
    composer: Entity<Composer>,
}

impl Render for ComposerHarness {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.composer.clone())
    }
}

fn click_offset(
    composer: &Entity<Composer>,
    offset: usize,
    click_count: usize,
    cx: &mut VisualTestContext,
) {
    let pos = composer.read_with(cx, |composer, cx| {
        let b = composer
            .input
            .read(cx)
            .range_to_bounds(&(offset..offset + 1))
            .unwrap_or_else(|| panic!("no bounds for offset {offset}"));
        b.center()
    });
    cx.simulate_event(MouseDownEvent {
        position: pos,
        modifiers: Modifiers::default(),
        button: MouseButton::Left,
        click_count,
        first_mouse: false,
    });
    cx.simulate_event(MouseUpEvent {
        position: pos,
        modifiers: Modifiers::default(),
        button: MouseButton::Left,
        click_count,
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
}

fn selected_slice(composer: &Entity<Composer>, cx: &mut VisualTestContext) -> String {
    composer.read_with(cx, |composer, cx| {
        let state = composer.input.read(cx);
        let range = state.selected_range();
        state.text().slice(range).to_string()
    })
}

fn key_event(key: &str, shift: bool, alt: bool, cx: &App) -> gpui_kit::gpui::KeyDownEvent {
    let mut modifiers = Modifiers::secondary_key(cx);
    modifiers.shift = shift;
    modifiers.alt = alt;
    gpui_kit::gpui::KeyDownEvent {
        keystroke: gpui_kit::gpui::Keystroke {
            modifiers,
            key: key.to_owned(),
            key_char: None,
        },
        is_held: false,
        prefer_character_input: false,
    }
}

fn sample_gif(id: &str) -> GifItem {
    GifItem {
        id: id.to_owned(),
        title: format!("GIF {id}"),
        still_url: format!("https://media.example/{id}-still.gif"),
        preview_url: format!("https://media.example/{id}-preview.gif"),
        url: format!("https://media.example/{id}.gif"),
    }
}

#[test]
fn typing_names_of_and_bold_ranges_handle_counts_and_utf8() {
    assert_eq!(TypingNames::of(&[]), None);

    let one = TypingNames::of(&[SharedString::from("Åsa")]).unwrap();
    assert_eq!(one, TypingNames::One("Åsa".into()));
    let (line, ranges) = one.line();
    assert_eq!(line, "Åsa is typing");
    assert_eq!(ranges.len(), 1);
    assert_eq!(&line[ranges[0].clone()], "Åsa");

    let two = TypingNames::of(&[SharedString::from("Åsa"), SharedString::from("Bö")]).unwrap();
    assert_eq!(two, TypingNames::Two("Åsa".into(), "Bö".into()));
    let (line, ranges) = two.line();
    assert_eq!(line, "Åsa and Bö are typing");
    assert_eq!(ranges.len(), 2);
    assert_eq!(&line[ranges[0].clone()], "Åsa");
    assert_eq!(&line[ranges[1].clone()], "Bö");

    let several = TypingNames::of(&[
        SharedString::from("A"),
        SharedString::from("B"),
        SharedString::from("C"),
    ])
    .unwrap();
    assert_eq!(several, TypingNames::Several);
    let (line, ranges) = several.line();
    assert_eq!(line, "Several people are typing");
    assert!(ranges.is_empty());
}

#[test]
fn attachment_ext_detection_limits_and_disk_loading() {
    assert_eq!(
        image_format_for_ext(Path::new("shot.PNG")),
        Some(ImageFormat::Png)
    );
    assert_eq!(
        image_format_for_ext(Path::new("photo.jpeg")),
        Some(ImageFormat::Jpeg)
    );
    assert_eq!(
        image_format_for_ext(Path::new("anim.webp")),
        Some(ImageFormat::Webp)
    );
    assert_eq!(
        image_format_for_ext(Path::new("scan.TIF")),
        Some(ImageFormat::Tiff)
    );
    assert_eq!(image_format_for_ext(Path::new("notes.txt")), None);
    assert_eq!(image_format_for_ext(Path::new("no_extension")), None);

    assert_eq!(clipboard_image_ext(ImageFormat::Png), "png");
    assert_eq!(clipboard_image_ext(ImageFormat::Jpeg), "jpg");
    assert_eq!(clipboard_image_ext(ImageFormat::Svg), "svg");

    assert_eq!(format_upload_rejection(&[]), None);
    assert_eq!(
        format_upload_rejection(&["big.mov".into(), "dump.bin".into()]),
        Some("Skipped big.mov, dump.bin (exceeds Slack's 1 GB per-file upload limit).".into())
    );

    // Isolated temp directory exercising real file loading, size limits, empty & directory skips.
    let dir = std::env::temp_dir().join(format!(
        "slackless-composer-attach-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let small_txt = dir.join("note.txt");
    let small_png = dir.join("shot.png");
    let empty_file = dir.join("empty.txt");
    let oversized = dir.join("huge.bin");
    let subdir = dir.join("nested");
    let missing = dir.join("does-not-exist.txt");

    std::fs::write(&small_txt, b"hello").unwrap();
    std::fs::write(&small_png, b"\x89PNG\r\n").unwrap();
    std::fs::write(&empty_file, b"").unwrap();
    std::fs::write(&oversized, vec![0u8; 64]).unwrap();
    std::fs::create_dir(&subdir).unwrap();

    let (staged, rejected) = load_attachment_paths(
        vec![small_txt, small_png, empty_file, oversized, subdir, missing],
        16,
    );
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(rejected, vec!["huge.bin"]);
    assert_eq!(staged.len(), 2);
    assert_eq!(staged[0].filename, "note.txt");
    assert_eq!(staged[0].bytes, b"hello");
    assert!(staged[0].preview.is_none());
    assert_eq!(staged[1].filename, "shot.png");
    assert!(staged[1].preview.is_some());
}

#[test]
fn snippet_filename_normalization_and_extension_switching() {
    assert_eq!(normalize_snippet_filename(""), "snippet.txt");
    assert_eq!(normalize_snippet_filename("   "), "snippet.txt");
    assert_eq!(normalize_snippet_filename("query"), "query.txt");
    assert_eq!(normalize_snippet_filename("  query.sql  "), "query.sql");

    assert_eq!(apply_snippet_extension("", "rs"), "snippet.rs");
    assert_eq!(apply_snippet_extension("   ", "py"), "snippet.py");
    assert_eq!(apply_snippet_extension("main", "ts"), "main.ts");
    assert_eq!(apply_snippet_extension("main.txt", "rs"), "main.rs");
    assert_eq!(
        apply_snippet_extension("archive.tar.gz", "sh"),
        "archive.tar.sh"
    );
    assert_eq!(apply_snippet_extension(".hidden", "md"), "snippet.md");
}

#[test]
fn submit_payload_schedule_validation_and_emoji_display_seams() {
    let fixtures = crate::fixtures::load();
    let doc = from_mrkdwn("hello *world*", &fixtures);
    let blank = from_mrkdwn("   \n\t ", &fixtures);

    assert_eq!(custom_schedule_text(&doc), Some("hello *world*".into()));
    assert_eq!(custom_schedule_text(&blank), None);

    assert!(compose_payload(None, None).is_none());

    let text_only = compose_payload(Some(&doc), None).unwrap();
    assert_eq!(text_only.text, "hello *world*");
    assert!(text_only.attachments.is_empty());

    let gif_only = compose_payload(None, Some(sample_gif("g1"))).unwrap();
    assert!(gif_only.text.is_empty());
    assert!(gif_only.blocks.is_empty());
    assert_eq!(gif_only.attachments.len(), 1);

    let both = compose_payload(Some(&doc), Some(sample_gif("g2"))).unwrap();
    assert_eq!(both.text, "hello *world*");
    assert_eq!(both.blocks.len(), 1);
    assert_eq!(both.attachments.len(), 1);

    let unicode = EmojiChoice {
        name: "rocket".into(),
        glyph: Some("🚀".into()),
    };
    let custom = EmojiChoice {
        name: "shipit".into(),
        glyph: None,
    };
    assert_eq!(emoji_display_text(&unicode), "🚀");
    assert_eq!(emoji_display_text(&custom), ":shipit:");
}

#[gpui::test]
fn composer_multi_click_is_bounded_in_inline_code_and_code_blocks(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mrkdwn = "see `order.customerType: \"Org\"` ok\n```line 1\nline 2```";
    let expected_text = "see `order.customerType: \"Org\"` ok\n```\nline 1\nline 2\n```";
    let slot = Rc::new(RefCell::new(None));
    let (root, cx) = cx.add_window_view(|window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures, window, cx);
        composer.update(cx, |composer, cx| {
            composer.load_draft(mrkdwn, cx);
        });
        *slot.borrow_mut() = Some(composer.clone());
        let view = cx.new(|_| ComposerHarness { composer });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });

    let text = composer.read_with(cx, |c, _| c.editor.doc().text().to_owned());
    assert_eq!(text, expected_text);

    // Single, double, and triple click inside inline code (`customerType`).
    let word_ix = text.find("customerType").unwrap() + 2;
    click_offset(&composer, word_ix, 1, cx);
    click_offset(&composer, word_ix, 2, cx);
    assert_eq!(selected_slice(&composer, cx), "customerType");
    click_offset(&composer, word_ix, 3, cx);
    assert_eq!(selected_slice(&composer, cx), "order.customerType: \"Org\"");

    // Triple click on prose on the same line still selects the entire line.
    let prose_ix = text.find("see").unwrap() + 1;
    click_offset(&composer, prose_ix, 1, cx);
    click_offset(&composer, prose_ix, 2, cx);
    click_offset(&composer, prose_ix, 3, cx);
    assert_eq!(
        selected_slice(&composer, cx),
        "see `order.customerType: \"Org\"` ok"
    );

    // Double and triple click inside a multi-line fenced code block.
    let l2_ix = text.find("line 2").unwrap() + 1;
    click_offset(&composer, l2_ix, 1, cx);
    click_offset(&composer, l2_ix, 2, cx);
    assert_eq!(selected_slice(&composer, cx), "line");
    click_offset(&composer, l2_ix, 3, cx);
    assert_eq!(selected_slice(&composer, cx), "line 1\nline 2");

    // Scoped SelectAll: first Cmd+A inside a fenced code block selects just the block,
    // second Cmd+A selects the entire draft.
    click_offset(&composer, l2_ix, 1, cx);
    cx.dispatch_action(gpui_kit::component::input::SelectAll);
    cx.run_until_parked();
    assert_eq!(selected_slice(&composer, cx), "line 1\nline 2");
    cx.dispatch_action(gpui_kit::component::input::SelectAll);
    cx.run_until_parked();
    assert_eq!(selected_slice(&composer, cx), expected_text);

    // Scoped SelectAll inside inline code: first selects inner text, second selects all.
    click_offset(&composer, word_ix, 1, cx);
    cx.dispatch_action(gpui_kit::component::input::SelectAll);
    cx.run_until_parked();
    assert_eq!(selected_slice(&composer, cx), "order.customerType: \"Org\"");
    cx.dispatch_action(gpui_kit::component::input::SelectAll);
    cx.run_until_parked();
    assert_eq!(selected_slice(&composer, cx), expected_text);
    drop(root);
}

#[gpui::test]
fn composer_keys_paste_escape_up_auto_fence_and_typed_emoji_state_machines(
    cx: &mut TestAppContext,
) {
    use gpui_kit::component::input::{Enter, Escape, MoveUp};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let submitted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let slash_cmds: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let edit_last_count: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let cancel_count: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));

    struct SpyHost {
        composer: Entity<Composer>,
        _sub: Subscription,
    }
    impl Render for SpyHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.composer.clone())
        }
    }

    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let sub_c = submitted.clone();
    let slash_c = slash_cmds.clone();
    let edit_c = edit_last_count.clone();
    let cancel_c = cancel_count.clone();

    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures, window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|cx| {
            let sub = cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| match ev {
                ComposerEvent::Submit(c) => sub_c.borrow_mut().push(c.text.clone()),
                ComposerEvent::SlashCommand(inv) => slash_c.borrow_mut().push(inv.name.clone()),
                ComposerEvent::EditLast => *edit_c.borrow_mut() += 1,
                ComposerEvent::Cancel => *cancel_c.borrow_mut() += 1,
                _ => {}
            });
            SpyHost {
                composer,
                _sub: sub,
            }
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // 1. on_up on empty composer emits EditLast; non-empty draft does not.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| c.on_up(&MoveUp, window, cx));
    });
    assert_eq!(*edit_last_count.borrow(), 1);
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("draft text");
            c.on_up(&MoveUp, window, cx);
        });
    });
    assert_eq!(*edit_last_count.borrow(), 1);

    // 2. on_enter: enter_sends = true submits; Shift+Enter does not; enter_sends = false does not; Cmd+Enter submits.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("hello");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: true,
                },
                window,
                cx,
            );
        });
    });
    assert!(submitted.borrow().is_empty(), "Shift+Enter must not submit");

    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.set_enter_sends(false, cx);
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
        });
    });
    assert!(
        submitted.borrow().is_empty(),
        "Enter must not submit when enter_sends = false"
    );

    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.on_enter(
                &Enter {
                    secondary: true,
                    shift: false,
                },
                window,
                cx,
            );
        });
    });
    assert_eq!(submitted.borrow().as_slice(), ["hello"]);

    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.set_enter_sends(true, cx);
            c.editor.replace_all("second");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
        });
    });
    assert_eq!(submitted.borrow().as_slice(), ["hello", "second"]);

    // 3. Menu pick on partial slash command vs submitting a full typed slash command.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("/sh");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert_eq!(c.editor.doc().text(), "/shrug ");
        });
    });
    assert!(slash_cmds.borrow().is_empty());

    // Full typed command submits SlashCommand instead of re-completing.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("/away");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
        });
    });
    assert_eq!(slash_cmds.borrow().as_slice(), ["away"]);

    // 4. on_escape sticky menu dismiss: stays dismissed while typing same trigger.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("hi @");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_escape(&Escape, window, cx);
            assert!(c.menu.is_none());
            assert_eq!(c.dismissed, Some(3));

            // Continuing the same `@` trigger keeps menu dismissed.
            c.editor.insert_text("a");
            c.changed(cx);
            assert!(c.menu.is_none());

            // Moving past space clears dismissal.
            c.editor.insert_text(" ");
            c.changed(cx);
            assert_eq!(c.dismissed, None);
        });
    });

    // 5. on_paste: URL over selection wraps as [text](url); empty selection or non-URL returns false.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("read docs now");
            c.editor.select(5..9);
            let url_clip = ClipboardItem::new_string("https://example.com".into());
            assert!(c.on_paste(&url_clip, window, cx));
            assert_eq!(
                c.editor.doc().text(),
                "read [docs](https://example.com) now"
            );

            // Empty selection -> false
            assert!(!c.on_paste(&url_clip, window, cx));

            // Non-URL over selection -> false
            c.editor.select(0..4);
            let plain_clip = ClipboardItem::new_string("not a url".into());
            assert!(!c.on_paste(&plain_clip, window, cx));
        });
    });

    // 6. auto_open_code_block opens on opening fence and does NOT open on closing fence.
    cx.update(|_, cx| {
        composer.update(cx, |c, _| {
            c.editor.replace_all("```");
            assert!(c.auto_open_code_block());
            assert_eq!(c.editor.doc().text(), "```\n\n```");
            assert_eq!(c.editor.selection(), 4..4);

            // Closing an already-opened fence must not auto-open again.
            c.editor.replace_all("```\ncode\n```");
            assert!(!c.auto_open_code_block());
            assert_eq!(c.editor.doc().text(), "```\ncode\n```");
        });
    });

    // 7. convert_typed_emoji converts `:smile:` in prose, skips inline code, fenced code, and link URLs.
    cx.update(|_, cx| {
        composer.update(cx, |c, _| {
            c.editor.replace_all("hi :smile:");
            assert!(c.convert_typed_emoji());
            assert_eq!(c.editor.doc().atoms().len(), 1);
            assert_eq!(c.editor.doc().to_mrkdwn(), "hi :smile:");

            // Skipped inside inline code
            c.editor.replace_all("`:smile:`");
            c.editor.select(8..8);
            assert!(!c.convert_typed_emoji());
            assert!(c.editor.doc().atoms().is_empty());

            // Skipped inside fenced code block
            c.editor.replace_all("```\n:smile:\n```");
            c.editor.select(11..11);
            assert!(!c.convert_typed_emoji());
            assert!(c.editor.doc().atoms().is_empty());

            // Skipped inside link URL
            c.editor.replace_all("[lbl](https://x.dev/:smile:)");
            c.editor.select(27..27);
            assert!(!c.convert_typed_emoji());
            assert!(c.editor.doc().atoms().is_empty());

            // Adjacent custom emoji atom `:party:` followed by `smile:` must not eat `:party:`'s
            // closing colon.
            c.editor.replace_all("");
            c.editor.place_atom(
                0..0,
                slackless_core::domain::mrkdwn::Atom::Emoji("party".into()),
                ":party:",
            );
            let after_atom = c.editor.doc().text().len();
            c.editor.select(after_atom..after_atom);
            c.editor.insert_text("smile:");
            assert!(!c.convert_typed_emoji());
            assert_eq!(c.editor.doc().atoms().len(), 1);
            assert_eq!(c.editor.doc().text(), ":party:smile:");
        });
    });

    // 8. Edit mode Escape emits Cancel.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.edit_mode = true;
            c.on_escape(&Escape, window, cx);
        });
    });
    assert_eq!(*cancel_count.borrow(), 1);

    drop(root);
}

#[gpui::test]
fn composer_formatting_shortcuts_link_prompt_and_undo_redo(cx: &mut TestAppContext) {
    use gpui_kit::component::input::{Enter, Escape, Redo, Undo};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures, window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|_| ComposerHarness { composer });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // Inline styles: Cmd+B, Cmd+I, Cmd+U, Cmd+Shift+X, Cmd+Shift+C, Cmd+\
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("hello world");
            c.editor.select(0..5);
            let ev = key_event("b", false, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "*hello* world");
            assert_eq!(c.editor.selection(), 1..6);

            let ev = key_event("i", false, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "*_hello_* world");

            let ev = key_event("u", false, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "*_<u>hello</u>_* world");

            let ev = key_event("x", true, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "*_<u>~hello~</u>_* world");

            // Cmd+\ clears all inline styles
            let ev = key_event("\\", false, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "hello world");

            // Cmd+Shift+C wraps in inline code
            c.editor.select(6..11);
            let ev = key_event("c", true, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "hello `world`");

            // Undo restores before inline code, redo reapplies it
            c.on_undo(&Undo, window, cx);
            assert_eq!(c.editor.doc().text(), "hello world");
            c.on_redo(&Redo, window, cx);
            assert_eq!(c.editor.doc().text(), "hello `world`");
        });
    });

    // Link prompt (Cmd+Shift+U): open -> confirm bare domain -> unlink -> open -> Esc cancel
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("read docs");
            c.editor.select(5..9);
            let ev = key_event("u", true, false, cx);
            c.on_key(&ev, window, cx);
            assert!(c.link_open, "Cmd+Shift+U opens link prompt");

            c.link_input
                .update(cx, |st, cx| st.set_value("slack.com/guide", window, cx));
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(!c.link_open);
            assert_eq!(
                c.editor.doc().text(),
                "read [docs](https://slack.com/guide)"
            );

            // Cmd+Shift+U on an existing link unlinks it
            c.editor.select(7..9);
            let ev = key_event("u", true, false, cx);
            c.on_key(&ev, window, cx);
            assert!(!c.link_open);
            assert_eq!(c.editor.doc().text(), "read docs");

            // Open link prompt again and cancel with Esc
            c.editor.select(5..9);
            let ev = key_event("u", true, false, cx);
            c.on_key(&ev, window, cx);
            assert!(c.link_open);
            assert_eq!(
                c.link_text_input.read(cx).value(),
                "docs",
                "opening link prompt with selection must pre-fill Text field"
            );
            c.link_input
                .update(cx, |st, cx| st.set_value("ignored.dev", window, cx));
            c.on_escape(&Escape, window, cx);
            assert!(!c.link_open);
            assert_eq!(c.editor.doc().text(), "read docs");

            // Editing Text field replaces the selected label with custom text
            c.editor.select(5..9);
            let ev = key_event("u", true, false, cx);
            c.on_key(&ev, window, cx);
            c.link_text_input
                .update(cx, |st, cx| st.set_value("the guide", window, cx));
            c.link_input
                .update(cx, |st, cx| st.set_value("example.com/guide", window, cx));
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(!c.link_open);
            assert_eq!(
                c.editor.doc().text(),
                "read [the guide](https://example.com/guide)"
            );

            // Opening link prompt with empty selection allows inserting [text](url) at caret
            c.editor.replace_all("see ");
            c.editor.select(4..4);
            let ev = key_event("u", true, false, cx);
            c.on_key(&ev, window, cx);
            assert!(c.link_open);
            assert_eq!(c.link_text_input.read(cx).value(), "");
            c.link_text_input
                .update(cx, |st, cx| st.set_value("onboarding doc", window, cx));
            // Enter in Text field while Link is still empty moves focus to Link instead of closing
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(
                c.link_open,
                "Enter in Text field with empty Link should keep prompt open and focus Link"
            );
            c.link_input
                .update(cx, |st, cx| st.set_value("docs.example.com", window, cx));
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(!c.link_open);
            assert_eq!(
                c.editor.doc().text(),
                "see [onboarding doc](https://docs.example.com)"
            );
        });
    });

    // Block shortcuts: Cmd+Shift+7 (ordered), Cmd+Shift+8 (bullet), Cmd+Shift+9 (quote), Cmd+Alt+Shift+C (code block)
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("item one");
            c.editor.select(0..8);
            let ev = key_event("7", true, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "1. item one");

            let ev = key_event("8", true, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "- item one");

            let ev = key_event("9", true, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "> item one");

            // Toggle quote off, then wrap in a fenced code block
            let ev = key_event("9", true, false, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "item one");

            let ev = key_event("c", true, true, cx);
            c.on_key(&ev, window, cx);
            assert_eq!(c.editor.doc().text(), "```\nitem one\n```");

            // Undo steps back through block transformations
            c.on_undo(&Undo, window, cx);
            assert_eq!(c.editor.doc().text(), "item one");
        });
    });

    drop(root);
}

#[gpui::test]
fn composer_multiline_list_editing_and_paste_workflows(cx: &mut TestAppContext) {
    use gpui_kit::component::input::Enter;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures, window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|_| ComposerHarness { composer });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            // Start a bullet list item, Shift+Enter inserts a soft break inside the item
            c.editor.replace_all("- first line");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: true,
                },
                window,
                cx,
            );
            assert_eq!(c.editor.doc().text(), "- first line\n    ");

            // Type continuation text, then Enter continues with a new bullet
            c.editor.insert_text("continued");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert_eq!(c.editor.doc().text(), "- first line\n    continued\n- ");

            // Enter on the empty bullet item exits the list cleanly
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert_eq!(c.editor.doc().text(), "- first line\n    continued\n");

            // Multi-line plain text paste returns false (delegates to textarea)
            let multiline = ClipboardItem::new_string("alpha\nbeta\ngamma".into());
            assert!(!c.on_paste(&multiline, window, cx));
            c.editor.replace_all("alpha\nbeta\ngamma");
            assert_eq!(c.editor.doc().text(), "alpha\nbeta\ngamma");

            // URL pasted over selection inside fenced code block must NOT linkify (returns false)
            let url_clip = ClipboardItem::new_string("https://docs.rs".into());
            c.editor.replace_all("```\nlet url = foo;\n```");
            let foo_at = c.editor.doc().text().find("foo").unwrap();
            c.editor.select(foo_at..foo_at + 3);
            assert!(!c.on_paste(&url_clip, window, cx));
            assert_eq!(c.editor.doc().text(), "```\nlet url = foo;\n```");

            // URL pasted over selection inside inline code must NOT linkify
            c.editor.replace_all("see `token` ok");
            let tok_at = c.editor.doc().text().find("token").unwrap();
            c.editor.select(tok_at..tok_at + 5);
            assert!(!c.on_paste(&url_clip, window, cx));
            assert_eq!(c.editor.doc().text(), "see `token` ok");

            // URL pasted at empty caret returns false
            c.editor.replace_all("plain text");
            c.editor.select(5..5);
            assert!(!c.on_paste(&url_clip, window, cx));
        });
    });

    drop(root);
}

#[gpui::test]
fn composer_autocomplete_menu_navigation_pick_escape_and_suppression(cx: &mut TestAppContext) {
    use gpui_kit::component::input::{Enter, Escape, IndentInline, MoveDown, MoveUp};
    use slackless_core::types::{Usergroup, UsergroupId};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let mut fixtures = crate::fixtures::load();
        fixtures.usergroups.push(Usergroup {
            id: UsergroupId::from("S0BACKEND"),
            handle: "backend-team".into(),
            name: "Backend Team".into(),
            ..Default::default()
        });
        let composer = Composer::new("Message".into(), Arc::new(fixtures), window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|_| ComposerHarness { composer });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            // @user with Down/Up wrap navigation and Tab pick preserving surrounding text & caret
            c.editor.replace_all("hello @ world");
            c.editor.select(7..7);
            c.changed(cx);
            let count = c.menu.as_ref().expect("@ menu should open").entries.len();
            assert!(count >= 2);
            assert_eq!(c.menu.as_ref().unwrap().selected, 0);
            c.on_up(&MoveUp, window, cx);
            assert_eq!(c.menu.as_ref().unwrap().selected, count - 1);
            c.on_down(&MoveDown, window, cx);
            assert_eq!(c.menu.as_ref().unwrap().selected, 0);
            c.on_tab(&IndentInline, window, cx);
            assert!(c.menu.is_none());
            assert!(c.editor.doc().text().starts_with("hello @"));
            assert!(c.editor.doc().text().ends_with(" world"));
            assert_eq!(c.editor.doc().atoms().len(), 1);
            let caret = c.editor.selection().start;
            assert_eq!(&c.editor.doc().text()[caret..], "world");

            // @usergroup trigger & Enter pick
            c.editor.replace_all("ping @back");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(c.editor.doc().to_mrkdwn().contains("<!subteam^S0BACKEND>"));

            // @here broadcast trigger & Tab pick
            c.editor.replace_all("attn @her");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_tab(&IndentInline, window, cx);
            assert_eq!(c.editor.doc().to_mrkdwn().trim(), "attn <!here>");

            // #channel trigger & Enter pick
            c.editor.replace_all("see #gen");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(c.editor.doc().to_mrkdwn().contains("<#C0GENERAL>"));

            // :emoji: trigger & Tab pick
            c.editor.replace_all("nice :rocke");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_tab(&IndentInline, window, cx);
            assert!(c.editor.doc().to_mrkdwn().contains(":rocket:"));

            // Esc sticky dismissal stays closed on same trigger, reopens on new trigger
            c.editor.replace_all("hi @");
            c.changed(cx);
            assert!(c.menu.is_some());
            c.on_escape(&Escape, window, cx);
            assert!(c.menu.is_none());
            c.editor.insert_text("a");
            c.changed(cx);
            assert!(c.menu.is_none(), "dismissed trigger stays closed");
            c.editor.insert_text(" #gen");
            c.changed(cx);
            assert!(c.menu.is_some(), "new trigger reopens menu");

            // Non-triggering inside inline code, fenced code blocks, and link URLs
            c.editor.replace_all("`@al`");
            c.editor.select(4..4);
            c.changed(cx);
            assert!(c.menu.is_none(), "no menu inside inline code");

            c.editor.replace_all("```\n#gen\n```");
            c.editor.select(8..8);
            c.changed(cx);
            assert!(c.menu.is_none(), "no menu inside fenced code block");

            c.editor.replace_all("[docs](https://example.com/@al)");
            c.editor.select(30..30);
            c.changed(cx);
            assert!(c.menu.is_none(), "no menu inside link URL");
        });
    });

    drop(root);
}

#[gpui::test]
fn composer_edit_mode_blank_rejection_attachments_and_draft_roundtrip(cx: &mut TestAppContext) {
    use gpui_kit::component::input::{Enter, Escape};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    type FileSubmitLog = Rc<RefCell<Vec<(Option<String>, Vec<String>)>>>;
    let submits: Rc<RefCell<Vec<MessageContent>>> = Rc::new(RefCell::new(Vec::new()));
    let file_submits: FileSubmitLog = Rc::new(RefCell::new(Vec::new()));
    let cancels: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));

    struct Host {
        composer: Entity<Composer>,
        edit_composer: Entity<Composer>,
        _subs: Vec<Subscription>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .size_full()
                .child(self.composer.clone())
                .child(self.edit_composer.clone())
        }
    }

    let comp_slot = Rc::new(RefCell::new(None));
    let edit_slot = Rc::new(RefCell::new(None));
    let (comp_s, edit_s) = (comp_slot.clone(), edit_slot.clone());
    let (sub_c, file_c, cancel_c) = (submits.clone(), file_submits.clone(), cancels.clone());

    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures.clone(), window, cx);
        let edit_composer = Composer::new_edit(fixtures, window, cx);
        *comp_s.borrow_mut() = Some(composer.clone());
        *edit_s.borrow_mut() = Some(edit_composer.clone());
        let view = cx.new(|cx| {
            let sub_c2 = sub_c.clone();
            let cancel_c2 = cancel_c.clone();
            let s1 = cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| match ev {
                ComposerEvent::Submit(c) => sub_c.borrow_mut().push(c.clone()),
                ComposerEvent::SubmitWithFiles { content, files } => {
                    file_c.borrow_mut().push((
                        content.as_ref().map(|c| c.text.clone()),
                        files.iter().map(|f| f.filename.clone()).collect(),
                    ));
                }
                _ => {}
            });
            let s2 = cx.subscribe(
                &edit_composer,
                move |_, _, ev: &ComposerEvent, _| match ev {
                    ComposerEvent::Submit(c) => sub_c2.borrow_mut().push(c.clone()),
                    ComposerEvent::Cancel => *cancel_c2.borrow_mut() += 1,
                    _ => {}
                },
            );
            Host {
                composer,
                edit_composer,
                _subs: vec![s1, s2],
            }
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = comp_slot.borrow_mut().take().unwrap();
    let edit_composer = edit_slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // 1. Empty & whitespace-only send rejection
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            c.editor.replace_all("   \n\t  ");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
        });
    });
    assert!(submits.borrow().is_empty());

    // 2. Attachment chips add / remove / submit with files
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            let img1 = Image::from_bytes(ImageFormat::Png, vec![1, 2, 3, 4]);
            let img2 = Image::from_bytes(ImageFormat::Jpeg, vec![5, 6, 7]);
            c.attach_clipboard_image(img1, cx);
            c.attach_clipboard_image(img2, cx);
            assert_eq!(c.attachments.len(), 2);
            assert_eq!(c.attachments[0].filename, "image-1.png");
            assert_eq!(c.attachments[1].filename, "image-2.jpg");

            let first_id = c.attachments[0].id;
            c.remove_attachment(first_id, cx);
            assert_eq!(c.attachments.len(), 1);
            assert_eq!(c.attachments[0].filename, "image-2.jpg");

            c.editor.replace_all("caption");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            assert!(c.attachments.is_empty());
        });
    });
    assert_eq!(
        file_submits.borrow().as_slice(),
        [(Some("caption".to_owned()), vec!["image-2.jpg".to_owned()])]
    );

    // 3. Draft save/restore round-trip preserving rich formatting & atoms
    cx.update(|_, cx| {
        composer.update(cx, |c, cx| {
            let draft = "Hi <@U0ALICE> in <#C0GENERAL> <!here> :rocket:\n\
                         *bold* _italic_ <u>under</u> ~strike~ `code` <https://example.com|docs>\n\
                         - bullet one\n\
                         > quoted note";
            c.load_draft(draft, cx);
            let saved = c.text();
            assert!(saved.contains("<@U0ALICE>"));
            assert!(saved.contains("<#C0GENERAL>"));
            assert!(saved.contains("<!here>"));
            assert!(saved.contains(":rocket:"));
            assert!(saved.contains("*bold*"));
            assert!(saved.contains("_italic_"));
            assert!(saved.contains("<u>under</u>"));
            assert!(saved.contains("~strike~"));
            assert!(saved.contains("`code`"));
            assert!(saved.contains("<https://example.com|docs>"));
            assert!(saved.contains("bullet one"));
            assert!(saved.contains("&gt; quoted note"));

            // Reloading saved draft yields the exact same serialized form & atom count
            let atom_count = c.editor.doc().atoms().len();
            assert_eq!(atom_count, 4);
            c.load_draft(&saved, cx);
            assert_eq!(c.text(), saved);
            assert_eq!(c.editor.doc().atoms().len(), atom_count);
        });
    });

    // 4. Edit-message mode: load_message, Enter submits edit, Esc cancels
    cx.update(|window, cx| {
        edit_composer.update(cx, |c, cx| {
            let msg = Message {
                text: "Original *bold* message".into(),
                ..Default::default()
            };
            c.load_message(&msg, window, cx);
            assert_eq!(c.text(), "Original *bold* message");
            c.editor.insert_text(" edited");
            c.on_enter(
                &Enter {
                    secondary: false,
                    shift: false,
                },
                window,
                cx,
            );
            // Re-load and cancel with Esc
            c.load_message(&msg, window, cx);
            c.on_escape(&Escape, window, cx);
        });
    });
    assert_eq!(submits.borrow().len(), 1);
    assert_eq!(submits.borrow()[0].text, "Original *bold* message edited");
    assert_eq!(*cancels.borrow(), 1);

    drop(root);
}

/// Like Slack's client, the composer tells Slack you're typing at most once per
/// [`super::TYPING_EVERY`], however fast you type.
#[gpui::test]
fn typing_is_announced_at_most_once_per_interval(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    struct Host {
        composer: Entity<Composer>,
        _sub: Subscription,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.composer.clone())
        }
    }
    let announced = Rc::new(RefCell::new(0));
    let slot = Rc::new(RefCell::new(None));
    let (slot_c, announced_c) = (slot.clone(), announced.clone());
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures, window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|cx| {
            let sub = cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| {
                if matches!(ev, ComposerEvent::Typing) {
                    *announced_c.borrow_mut() += 1;
                }
            });
            Host {
                composer,
                _sub: sub,
            }
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    for _ in 0..3 {
        cx.update(|_, cx| composer.update(cx, |c, cx| c.note_typing(cx)));
    }
    cx.run_until_parked();
    assert_eq!(
        *announced.borrow(),
        1,
        "one announcement within the interval"
    );
    cx.executor().advance_clock(super::TYPING_EVERY);
    cx.update(|_, cx| composer.update(cx, |c, cx| c.note_typing(cx)));
    cx.run_until_parked();
    assert_eq!(
        *announced.borrow(),
        2,
        "the next keystroke after it announces again"
    );
}

#[gpui::test]
fn composer_schedule_gif_staging_also_send_and_emoji_insertion(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let scheduled: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let custom_scheduled: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let submits: Rc<RefCell<Vec<MessageContent>>> = Rc::new(RefCell::new(Vec::new()));

    struct Host {
        composer: Entity<Composer>,
        _sub: Subscription,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.composer.clone())
        }
    }

    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let sched_c = scheduled.clone();
    let custom_c = custom_scheduled.clone();
    let sub_c = submits.clone();

    let (root, cx) = cx.add_window_view(move |window, cx| {
        let fixtures = Arc::new(crate::fixtures::load());
        let composer = Composer::new("Message".into(), fixtures, window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|cx| {
            let sub = cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| match ev {
                ComposerEvent::Schedule { text, .. } => sched_c.borrow_mut().push(text.clone()),
                ComposerEvent::ScheduleCustom(text) => custom_c.borrow_mut().push(text.clone()),
                ComposerEvent::Submit(msg) => sub_c.borrow_mut().push(msg.clone()),
                _ => {}
            });
            Host {
                composer,
                _sub: sub,
            }
        });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();
    cx.run_until_parked();

    // Blank draft must not emit Schedule or ScheduleCustom.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.schedule(SendLater::TomorrowMorning, window, cx);
            c.schedule_custom(cx);
        });
    });
    assert!(scheduled.borrow().is_empty());
    assert!(custom_scheduled.borrow().is_empty());

    // schedule_custom emits without clearing the draft.
    cx.update(|_, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("ship tomorrow");
            c.schedule_custom(cx);
            assert_eq!(c.text(), "ship tomorrow");
        });
    });
    assert_eq!(custom_scheduled.borrow().as_slice(), ["ship tomorrow"]);

    // schedule emits and clears the draft.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.schedule(SendLater::TomorrowMorning, window, cx);
            assert!(c.text().is_empty());
        });
    });
    assert_eq!(scheduled.borrow().as_slice(), ["ship tomorrow"]);

    // GIF staging replaces previous GIF, tracks stale URL, and submits standalone.
    let g1 = sample_gif("one");
    let g2 = sample_gif("two");
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.stage_gif(g1.clone(), window, cx);
            c.stage_gif(g2.clone(), window, cx);
            assert_eq!(c.stale_gif_urls, vec![g1.preview_url.clone()]);
            c.submit(window, cx);
            assert!(c.pending_gif.is_none());
        });
    });
    assert_eq!(submits.borrow().len(), 1);
    assert_eq!(submits.borrow()[0].attachments.len(), 1);

    // remove_gif, insert_emoji, and AlsoSendTarget state transitions.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            // remove_gif clears pending GIF and marks its preview URL stale.
            c.stage_gif(g2.clone(), window, cx);
            c.remove_gif(cx);
            assert!(c.pending_gif.is_none());
            assert!(c.stale_gif_urls.contains(&g2.preview_url));

            // insert_emoji inserts both unicode and custom emoji atoms (with trailing space).
            c.insert_emoji(
                &EmojiChoice {
                    name: "rocket".into(),
                    glyph: Some("🚀".into()),
                },
                window,
                cx,
            );
            c.insert_emoji(
                &EmojiChoice {
                    name: "shipit".into(),
                    glyph: None,
                },
                window,
                cx,
            );
            assert_eq!(c.text(), ":rocket: :shipit: ");

            // AlsoSendTarget ticks & resets on take_also_send.
            assert!(!c.take_also_send(cx));
            c.set_also_send(
                Some(AlsoSendTarget::Channel {
                    name: "general".into(),
                    private: false,
                }),
                cx,
            );
            if let Some((_, ticked)) = &mut c.also_send {
                *ticked = true;
            }
            assert!(c.take_also_send(cx));
            assert!(!c.take_also_send(cx));
        });
    });

    drop(root);
}

#[gpui::test]
fn outgoing_transforms_emoticons_preserve_underline_fences_header_tracking_and_edit_slash(
    cx: &mut TestAppContext,
) {
    use super::{Menu, apply_outgoing_transforms, convert_emoticons, set_outgoing_guard_prefs};
    use slackless_core::types::rich_text::{
        LinkElement, RichTextHeader, RichTextSection, TextElement,
    };
    use slackless_core::types::{
        Block, RichTextBlock, RichTextContainer, RichTextElement, TextStyle,
    };

    // 1. HTML-escaped `<3` (`&lt;3`), raw `<3`, triple-backtick fences with single backticks
    //    inside, and multi-backtick inline spans.
    assert_eq!(convert_emoticons("I <3 Rust"), "I :heart: Rust");
    assert_eq!(convert_emoticons("I &lt;3 Rust"), "I :heart: Rust");
    assert_eq!(
        convert_emoticons("```\n` :) `\n``` and :)"),
        "```\n` :) `\n``` and :slightly_smiling_face:"
    );
    assert_eq!(
        convert_emoticons("`` ` :) `` and &lt;3"),
        "`` ` :) `` and :heart:"
    );

    // 2. apply_outgoing_transforms preserves rich-text underline while converting emoticons
    //    and strips tracking query params inside RichTextContainer::Header links.
    let fixtures = crate::fixtures::load();
    cx.update(|cx| {
        let settings = crate::preferences::Settings {
            convert_emoticons: true,
            ..Default::default()
        };
        crate::preferences::set_display_prefs(&settings, cx);
        set_outgoing_guard_prefs(true, true, cx);

        let underline = Some(TextStyle {
            underline: true,
            ..Default::default()
        });
        let mut content = MessageContent {
            text: "Hello :) https://example.com/p?utm_source=slack&keep=1".to_owned(),
            blocks: vec![Block::RichText(RichTextBlock {
                block_id: None,
                elements: vec![
                    RichTextContainer::Section(RichTextSection {
                        elements: vec![RichTextElement::Text(TextElement {
                            text: "Hello :)".to_owned(),
                            style: underline,
                        })],
                    }),
                    RichTextContainer::Header(RichTextHeader {
                        level: Some(1),
                        elements: vec![RichTextElement::Link(LinkElement {
                            url: "https://example.com/p?utm_source=slack&keep=1".to_owned(),
                            text: Some("doc".to_owned()),
                            style: None,
                        })],
                    }),
                ],
            })],
            attachments: Vec::new(),
        };

        apply_outgoing_transforms(&mut content, &fixtures, cx);

        assert_eq!(
            content.text,
            "Hello :slightly_smiling_face: https://example.com/p?keep=1"
        );
        let [Block::RichText(rich)] = content.blocks.as_slice() else {
            panic!("expected one RichText block");
        };
        let RichTextContainer::Section(sec) = &rich.elements[0] else {
            panic!("expected section");
        };
        assert_eq!(sec.elements.len(), 2);
        match &sec.elements[0] {
            RichTextElement::Text(t) => {
                assert_eq!(t.text, "Hello ");
                assert_eq!(
                    t.style, underline,
                    "underline style must survive emoticon conversion"
                );
            }
            other => panic!("expected Text element, got {other:?}"),
        }
        match &sec.elements[1] {
            RichTextElement::Emoji(e) => {
                assert_eq!(e.name, "slightly_smiling_face");
                assert_eq!(e.style, underline);
            }
            other => panic!("expected Emoji element, got {other:?}"),
        }
        let RichTextContainer::Header(hdr) = &rich.elements[1] else {
            panic!("expected header");
        };
        let [RichTextElement::Link(link)] = hdr.elements.as_slice() else {
            panic!("expected link inside header");
        };
        assert_eq!(link.url, "https://example.com/p?keep=1");
    });

    // 3. Edit-mode slash suppression: `/topic` opens slash menu when allow_slash=true,
    //    is suppressed when allow_slash=false, while `@` mentions inside `/topic @...` still work.
    let mut editor = crate::editor::Editor::default();
    editor.replace_all("/topic");
    assert!(
        Menu::at_caret(&editor, &fixtures).is_some(),
        "normal composer opens slash menu"
    );
    assert!(
        Menu::at_caret_with_slash(&editor, &fixtures, false).is_none(),
        "edit composer suppresses slash menu"
    );
    editor.replace_all("/topic @he");
    assert!(
        Menu::at_caret_with_slash(&editor, &fixtures, false).is_some(),
        "edit composer still completes @mentions inside messages starting with `/`"
    );
}

#[gpui::test]
fn slash_menu_lists_all_commands_and_scrolls_with_arrow_keys(cx: &mut TestAppContext) {
    use gpui::px;
    use gpui_kit::component::input::{MoveDown, MoveUp};
    use slackless_core::api::AppCommand;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let mut fixtures = crate::fixtures::load();
        fixtures.app_commands = (0..15)
            .map(|i| AppCommand {
                name: format!("zcmd{i:02}"),
                usage: "[arg]".into(),
                description: format!("Workspace command {i}"),
                app_name: Some("DemoApp".into()),
                app_id: Some("A0DEMO".into()),
            })
            .collect();
        let composer = Composer::new("Message".into(), Arc::new(fixtures), window, cx);
        *slot_c.borrow_mut() = Some(composer.clone());
        let view = cx.new(|_| ComposerHarness { composer });
        gpui_kit::base::Root::new(view, window, cx)
    });
    let composer = slot.borrow_mut().take().unwrap();

    // Open `/` with all built-ins + 15 workspace commands and lay out the popup.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.editor.replace_all("/");
            c.changed(cx);
            let count = c.menu.as_ref().expect("slash menu").entries.len();
            assert_eq!(count, crate::slash::BUILTINS.len() + 15);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();

    // Press Up from 0 -> wraps to last command and scrolls down into view.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.on_up(&MoveUp, window, cx);
            let menu = c.menu.as_ref().unwrap();
            assert_eq!(menu.selected, menu.entries.len() - 1);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        composer.read_with(cx, |c, _| {
            assert!(
                c.menu_scroll.offset().y < px(0.),
                "wrapping to the bottom of a long slash menu must scroll the list down, got {:?}",
                c.menu_scroll.offset()
            );
        });
    });

    // Press Down from last -> wraps back to 0 and scrolls back to top.
    cx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.on_down(&MoveDown, window, cx);
            assert_eq!(c.menu.as_ref().unwrap().selected, 0);
        });
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        composer.read_with(cx, |c, _| {
            assert_eq!(
                c.menu_scroll.offset().y,
                px(0.),
                "wrapping back to index 0 must scroll back to the top"
            );
        });
    });

    drop(root);
}

#[gpui::test]
fn composer_link_panel_clip_review_attachments_and_narrow_overflow_update_state(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(380.), gpui::px(420.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| {
                let tag = match ev {
                    ComposerEvent::Submit(_) => "send",
                    ComposerEvent::SubmitWithFiles { .. } => "send_files",
                    ComposerEvent::Schedule { .. } => "schedule",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| ComposerHarness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // 1. Link panel: fill text & URL, apply -> inserts markdown link & closes panel.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.set_also_send(
                Some(AlsoSendTarget::Channel {
                    name: "engineering".into(),
                    private: false,
                }),
                cx,
            );
            c.link_open = true;
            c.link_text_input
                .update(cx, |s, cx| s.set_value("Docs", window, cx));
            c.link_input
                .update(cx, |s, cx| s.set_value("https://example.com", window, cx));
            cx.notify();
        });
        let _ = window.draw(cx);
        composer.update(cx, |c, cx| c.apply_link(window, cx));
        let _ = window.draw(cx);
        assert!(
            !composer.read(cx).link_open,
            "apply_link must close link panel"
        );
        assert!(
            composer.read(cx).text().contains("Docs"),
            "apply_link must insert link text into draft: {}",
            composer.read(cx).text()
        );
    });

    // 2. Clip review confirm attaches the encoded clip into attachments; discard clears review.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.clip_stopping = true;
            cx.notify();
        });
        let _ = window.draw(cx);
        composer.update(cx, |c, cx| {
            c.clip_stopping = false;
            c.clip_review = Some(super::ClipReview {
                filename: "clip.mp4".into(),
                bytes: vec![0u8; 2048],
                duration_ms: 5_000,
                thumbs: Vec::new(),
                selected_thumb: 0,
            });
            cx.notify();
        });
        let _ = window.draw(cx);
        composer.update(cx, |c, cx| c.confirm_clip_review(cx));
        let _ = window.draw(cx);
        assert!(composer.read(cx).clip_review.is_none());
        assert_eq!(
            composer.read(cx).attachments.len(),
            1,
            "confirm_clip_review must stage the clip as a pending attachment"
        );
        composer.update(cx, |c, cx| {
            c.clip_review = Some(super::ClipReview {
                filename: "discard.mp4".into(),
                bytes: vec![1u8; 1024],
                duration_ms: 2_000,
                thumbs: Vec::new(),
                selected_thumb: 0,
            });
            c.discard_clip_review(cx);
        });
        assert!(composer.read(cx).clip_review.is_none());
        assert_eq!(composer.read(cx).attachments.len(), 1);
    });

    // 3. Narrow width renders formatting_more & action_more overflow; submitting emits SendFiles.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.submit(window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"send_files"),
        "submitting composer with attached clip must emit ComposerEvent::SendFiles, got {:?}",
        events.borrow()
    );
}

#[gpui::test]
fn composer_toolbar_buttons_overflow_and_edit_mode_mutate_draft_and_emit_events(
    cx: &mut TestAppContext,
) {
    use gpui::Modifiers;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(760.), gpui::px(320.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| {
                let tag = match ev {
                    ComposerEvent::Submit(_) => "submit",
                    ComposerEvent::Cancel => "cancel",
                    ComposerEvent::OpenEmojiPicker(_) => "emoji",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| ComposerHarness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Wide layout hides overflow buttons and renders no "MD" badge; the setting still toggles.
    assert!(vcx.debug_bounds("fmt-more").is_none());
    assert!(vcx.debug_bounds("act-more").is_none());
    assert!(
        vcx.debug_bounds("fmt-markup-mode").is_none(),
        "formatting toolbar must not render an MD badge"
    );
    assert!(vcx.debug_bounds("fmt-styles").is_some());
    assert!(vcx.read(|cx| composer.read(cx).format_markup));
    vcx.update(|_, cx| {
        composer.update(cx, |c, cx| c.set_format_markup(false, cx));
    });
    assert!(!vcx.read(|cx| composer.read(cx).format_markup));

    // 2. Clicking Aa (`act-format`) hides formatting toolbar and clicking again restores it.
    let aa_pt = vcx
        .debug_bounds("act-format")
        .expect("Aa format toggle")
        .center();
    vcx.simulate_click(aa_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("fmt-styles").is_none());
    let aa_pt2 = vcx
        .debug_bounds("act-format")
        .expect("Aa format toggle after hide")
        .center();
    vcx.simulate_click(aa_pt2, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("fmt-styles").is_some());
    assert!(vcx.debug_bounds("fmt-markup-mode").is_none());

    // 3. Clicking emoji button emits OpenEmojiPicker; clicking mention inserts `@` and opens mention menu.
    let em_pt = vcx
        .debug_bounds("act-emoji")
        .expect("emoji button")
        .center();
    vcx.simulate_click(em_pt, Modifiers::default());
    let at_pt = vcx
        .debug_bounds("act-mention")
        .expect("mention button")
        .center();
    vcx.simulate_click(at_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"emoji"));
    vcx.read(|cx| {
        assert!(composer.read(cx).text().contains('@'));
        assert!(composer.read(cx).menu.is_some());
    });

    // 4. Staged attachment chip renders with remove button; clicking remove drops it.
    let tmp_pdf =
        std::env::temp_dir().join(format!("slackless-composer-att-{}.pdf", std::process::id()));
    std::fs::write(&tmp_pdf, b"%PDF-1.4\n").expect("write temp pdf");
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.attach_paths(vec![tmp_pdf.clone()], cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let _ = std::fs::remove_file(&tmp_pdf);
    let file_id = vcx.read(|cx| composer.read(cx).attachments()[0].id);
    assert_eq!(vcx.read(|cx| composer.read(cx).attachments().len()), 1);
    let rm_sel: &'static str = Box::leak(format!("attach-rm-{file_id}").into_boxed_str());
    let rm_pt = vcx
        .debug_bounds(rm_sel)
        .expect("remove attachment btn")
        .center();
    vcx.simulate_click(rm_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.read(|cx| composer.read(cx).attachments().is_empty()));

    // 5. Edit mode renders Save & Cancel buttons; Cancel emits Cancel and Save emits Submit.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.edit_mode = true;
            c.load_draft("Updated text", cx);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let cancel_pt = vcx
        .debug_bounds("edit-cancel")
        .expect("edit Cancel button")
        .center();
    vcx.simulate_click(cancel_pt, Modifiers::default());
    let save_pt = vcx
        .debug_bounds("edit-save")
        .expect("edit Save button")
        .center();
    vcx.simulate_click(save_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"cancel"));
    assert!(events.borrow().contains(&"submit"));

    // 6. Narrow box width collapses formatting & action tail into overflow buttons (`fmt-more`, `act-more`).
    vcx.simulate_window_resize(win.into(), gpui::size(gpui::px(280.), gpui::px(260.)));
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.edit_mode = false;
            cx.notify();
        });
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("fmt-more").is_some(),
        "narrow width must render fmt-more"
    );
    assert!(
        vcx.debug_bounds("act-more").is_some(),
        "narrow width must render act-more"
    );

    // 7. Clicking narrow overflow menus opens their dropdowns without panicking.
    let fmt_more_pt = vcx.debug_bounds("fmt-more").expect("fmt-more").center();
    vcx.simulate_click(fmt_more_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let act_more_pt = vcx.debug_bounds("act-more").expect("act-more").center();
    vcx.simulate_click(act_more_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("act-more").is_some());
}

#[gpui::test]
fn composer_dropdowns_snippet_dialog_overlays_and_code_backdrop_work_end_to_end(
    cx: &mut TestAppContext,
) {
    use gpui::{AppContext as _, Modifiers};
    use gpui_kit::VisualTestContext;
    use gpui_kit::component::WindowExt as _;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    struct PaddedComposerHarness {
        composer: Entity<Composer>,
    }
    impl Render for PaddedComposerHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .pt(gpui::px(120.))
                .child(self.composer.clone())
        }
    }
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(760.), gpui::px(560.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| PaddedComposerHarness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // 1. Wrapped inline code, fenced code block, typing indicator, external file notice,
    //    upload warning dismiss, and also-send checkbox all render and respond to clicks.
    let long_code = format!(
        "See `{}`\n```\nfn main() {{}}\n```",
        "very_long_identifier_name_".repeat(6)
    );
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.load_draft(&long_code, cx);
            c.set_scheduling(true, cx);
            c.set_typing(super::TypingNames::of(&["Alice".into()]), cx);
            c.set_external_file_notice(Some("Shared with external org".into()), cx);
            c.set_also_send(
                Some(super::AlsoSendTarget::Channel {
                    name: "eng".into(),
                    private: true,
                }),
                cx,
            );
            c.upload_warning = Some("File exceeds 1 GB limit".into());
            c.attachments.push(super::PendingAttachment::new(
                "log.txt".into(),
                b"hi".to_vec(),
                None,
            ));
            c.focus_input(window, cx);
            cx.notify();
        });
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    let warn_close = vcx
        .debug_bounds("composer-upload-warn-close")
        .expect("upload warning close button")
        .center();
    vcx.simulate_click(warn_close, Modifiers::default());
    let also_pt = vcx
        .debug_bounds("also-send")
        .expect("also-send checkbox")
        .center();
    vcx.simulate_click(also_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(composer.read(cx).upload_warning.is_none());
        assert_eq!(
            composer.read(cx).also_send.as_ref().map(|(_, t)| *t),
            Some(true)
        );
    });
    assert!(
        vcx.debug_bounds("composer-upload-warn-close").is_none(),
        "upload warning close button must disappear after dismissal"
    );

    // 2. Spelling popover: clicking a guess replaces the misspelled word; Learn removes overlay.
    vcx.update(|window, cx| {
        window.activate_window();
        composer.update(cx, |c, cx| {
            c.load_draft("teh quick", cx);
            c.focus_input(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        window.activate_window();
        composer.update(cx, |c, cx| {
            c.focus_input(window, cx);
            c.spell_guesses = Some((0..3, "teh".into(), vec!["the".into(), "tea".into()]));
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let fix_pt = vcx
        .debug_bounds("spell-fix-0")
        .expect("spelling fix chip")
        .center();
    vcx.simulate_click(fix_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(composer.read(cx).text(), "the quick");
        assert!(composer.read(cx).spell_guesses.is_none());
        composer.update(cx, |c, cx| {
            c.spell_guesses = Some((0..3, "qux".into(), vec!["quux".into()]));
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let learn_pt = vcx
        .debug_bounds("spell-learn")
        .expect("spelling learn chip")
        .center();
    vcx.simulate_click(learn_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(composer.read(cx).spell_guesses.is_none());
    });

    // 3. Clip review thumbnail picker: selecting thumb 1 and clicking Attach stages the clip.
    let make_thumb = || {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 128, 255, 255]));
        Arc::new(gpui::RenderImage::new(vec![image::Frame::new(img)]))
    };
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.attachments.clear();
            c.clip_review = Some(super::ClipReview {
                filename: "demo.mp4".into(),
                bytes: vec![0u8; 4096],
                duration_ms: 12_000,
                thumbs: vec![make_thumb(), make_thumb()],
                selected_thumb: 0,
            });
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let thumb1_pt = vcx
        .debug_bounds("clip-thumb-1")
        .expect("clip thumb 1")
        .center();
    vcx.simulate_click(thumb1_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| composer
            .read(cx)
            .clip_review
            .as_ref()
            .map(|r| r.selected_thumb)),
        Some(1)
    );
    let attach_pt = vcx
        .debug_bounds("clip-review-attach")
        .expect("clip attach button")
        .center();
    vcx.simulate_click(attach_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(composer.read(cx).clip_review.is_none());
        assert_eq!(composer.read(cx).attachments.len(), 1);
        assert_eq!(composer.read(cx).attachments[0].filename, "demo.mp4");
    });

    // 4. Toolbar dropdowns: Styles, Plus (+), Schedule, and Slash shortcut button.
    for sel in ["fmt-styles", "schedule", "act-plus"] {
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("toolbar button {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }
    assert!(
        vcx.read(|cx| composer.read(cx).plus_open),
        "clicking act-plus must open the plus menu"
    );
    let slash_pt = vcx.debug_bounds("act-slash").expect("act-slash").center();
    vcx.simulate_click(slash_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| composer.read(cx).text().contains('/')),
        "clicking act-slash must insert slash trigger"
    );

    // 5. Text snippet dialog: Cancel closes without staging; Create with Rust pill stages .rs file.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.attachments.clear();
            c.open_text_snippet(window, cx);
        });
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "text snippet dialog must open"
        );
    });
    let cancel_pt = vcx
        .debug_bounds("snippet-cancel")
        .expect("Cancel snippet button")
        .center();
    vcx.simulate_click(cancel_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "snippet dialog must close on cancel"
        );
        assert!(composer.read(cx).attachments().is_empty());
        composer.update(cx, |c, cx| c.open_text_snippet(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let body_pt = vcx
        .debug_bounds("snippet-body")
        .expect("snippet body textarea")
        .center();
    vcx.simulate_click(body_pt, Modifiers::default());
    vcx.simulate_input("fn deploy() {}");
    let rust_pill = vcx
        .debug_bounds("snippet-lang-1")
        .expect("Rust language pill")
        .center();
    vcx.simulate_click(rust_pill, Modifiers::default());
    let create_pt = vcx
        .debug_bounds("snippet-create")
        .expect("Create snippet button")
        .center();
    vcx.simulate_click(create_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !window.has_active_dialog(cx),
            "snippet dialog must close on create"
        );
        let atts = composer.read(cx).attachments();
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].filename, "snippet.rs");
        assert_eq!(atts[0].bytes, b"fn deploy() {}");
    });
}

#[gpui::test]
fn composer_overflow_menus_and_dropdown_items_execute_actions(cx: &mut TestAppContext) {
    use gpui::{AppContext as _, Modifiers};
    use gpui_kit::VisualTestContext;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(600.), gpui::px(520.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            cx.subscribe(&composer, move |_, _, ev, _| match ev {
                ComposerEvent::OpenGifPicker(_) => ev_sub.borrow_mut().push("gif"),
                ComposerEvent::Schedule { .. } => ev_sub.borrow_mut().push("schedule"),
                ComposerEvent::ScheduleCustom { .. } => ev_sub.borrow_mut().push("schedule_custom"),
                _ => {}
            })
            .detach();
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| ComposerHarness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // 1. At very narrow width (150px), even Slot::Styles moves into `fmt-more` AND `act-more`
    //    replaces the inline clip/slash buttons. Dismiss each menu with Escape before opening the next.
    vcx.simulate_window_resize(win.into(), gpui::size(gpui::px(150.), gpui::px(420.)));
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.load_draft("hello world", cx);
            c.set_scheduling(true, cx);
        });
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    let fmt_more_pt = vcx
        .debug_bounds("fmt-more")
        .expect("narrow fmt-more")
        .center();
    vcx.simulate_click(fmt_more_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // Select the first hidden Styles entry via keyboard (Down + Enter) and dismiss cleanly.
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Now open `act-more` (its menu builder was previously blocked by the open `fmt-more` menu!).
    let act_more_pt = vcx
        .debug_bounds("act-more")
        .expect("narrow act-more")
        .center();
    vcx.simulate_click(act_more_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // Close `act-more` without triggering hardware clip capture; verify no clip started.
    vcx.simulate_keystrokes("escape");
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(composer.read(cx).clip_recorder.is_none());
    });

    // 2. Widen back and test `schedule` dropdown -> activating `Custom time...` (down+enter)
    //    and a SendLater preset (up+enter) emit ScheduleCustom and Schedule respectively.
    vcx.simulate_window_resize(win.into(), gpui::size(gpui::px(600.), gpui::px(520.)));
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.load_draft("Schedule me", cx));
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    let sched_pt = vcx
        .debug_bounds("schedule")
        .expect("schedule button")
        .center();
    vcx.simulate_click(sched_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"schedule_custom"),
        "activating Custom time from schedule menu must emit ScheduleCustom, got {:?}",
        events.borrow()
    );
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.load_draft("Schedule preset", cx));
        let _ = window.draw(cx);
    });
    let sched_pt2 = vcx
        .debug_bounds("schedule")
        .expect("schedule button 2")
        .center();
    vcx.simulate_click(sched_pt2, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("up enter");
    vcx.run_until_parked();
    assert!(
        events.borrow().contains(&"schedule"),
        "activating a SendLater preset from schedule menu must emit Schedule, got {:?}",
        events.borrow()
    );
}

#[gpui::test]
fn composer_autocomplete_renders_and_inserts_mentions_broadcast_channels_emoji_and_slash(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, IntoElement, Render};
    use gpui_kit::VisualTestContext;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    struct Harness {
        composer: Entity<Composer>,
    }
    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            gpui::div()
                .size_full()
                .flex()
                .flex_col()
                .justify_end()
                .child(self.composer.clone())
        }
    }

    let fx = Arc::new(crate::fixtures::load());

    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(760.), gpui::px(420.)),
        move |window, cx| {
            let composer = Composer::new("Message #eng".into(), fx, window, cx);
            composer.update(cx, |c, cx| {
                c.set_broadcast_hint(Some("12 online".into()), cx);
            });
            *slot_in.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| Harness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    let triggers = [
        ("@", "<@"),
        ("@here", "<!here> "),
        ("#", "<#"),
        (":rock", ":"),
        ("/st", "/"),
    ];
    for (draft, expected_prefix) in triggers {
        vcx.update(|window, cx| {
            composer.update(cx, |c, cx| {
                c.focus_input(window, cx);
                c.load_draft(draft, cx);
            });
            let _ = window.draw(cx);
            assert!(
                composer.read(cx).menu.is_some(),
                "draft `{draft}` must open autocomplete menu"
            );
        });
        vcx.simulate_keystrokes("tab");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let value = composer.read(cx).text().to_owned();
            assert!(
                composer.read(cx).menu.is_none(),
                "accepting `{draft}` must close autocomplete menu"
            );
            assert_ne!(value, draft);
            assert!(
                value.starts_with(expected_prefix) && value.ends_with(' '),
                "accepted `{draft}` must start with `{expected_prefix}` and end with space; got {value:?}"
            );
        });
    }
}

#[gpui::test]
fn composer_plus_schedule_narrow_overflow_and_staged_media_controls_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, IntoElement, Modifiers, Render};
    use gpui_kit::VisualTestContext;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    struct Harness {
        composer: Entity<Composer>,
    }
    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            gpui::div()
                .size_full()
                .flex()
                .flex_col()
                .justify_end()
                .child(self.composer.clone())
        }
    }

    let fx = Arc::new(crate::fixtures::load());
    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(290.), gpui::px(420.)),
        move |window, cx| {
            let composer = Composer::new("Message #eng".into(), fx, window, cx);
            composer.update(cx, |c, cx| {
                c.set_scheduling(true, cx);
            });
            cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| {
                let tag = match ev {
                    ComposerEvent::OpenGifPicker(_) => "gif",
                    ComposerEvent::Schedule { .. } => "schedule",
                    ComposerEvent::ScheduleCustom(_) => "schedule_custom",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| Harness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.load_draft("Scheduled update", cx);
            c.stage_gif(
                slackless_core::api::GifItem {
                    id: "g1".into(),
                    title: "Party".into(),
                    still_url: "https://media.tenor.com/g1_still.gif".into(),
                    preview_url: "https://media.tenor.com/g1_prev.gif".into(),
                    url: "https://media.tenor.com/g1.gif".into(),
                },
                window,
                cx,
            );
            c.attachments.push(super::PendingAttachment {
                id: 101,
                filename: "voice.m4a".into(),
                bytes: vec![1, 2, 3],
                preview: None,
            });
            c.attachments.push(super::PendingAttachment {
                id: 102,
                filename: "demo.mp4".into(),
                bytes: vec![4, 5, 6],
                preview: None,
            });
            c.attachments.push(super::PendingAttachment {
                id: 103,
                filename: "spec.pdf".into(),
                bytes: vec![7, 8, 9],
                preview: None,
            });
            c.clip_stopping = true;
            cx.notify();
        });
        let _ = window.draw(cx);
        let _ = window.draw(cx);
        assert!(composer.read(cx).pending_gif.is_some());
        assert_eq!(composer.read(cx).attachments.len(), 3);
    });

    // Narrow width mounts `act-more` overflow menu; selecting "Run shortcut" opens `/` menu.
    let more_pt = vcx
        .debug_bounds("act-more")
        .expect("narrow composer must render act-more overflow button")
        .center();
    vcx.simulate_click(more_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down down down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(composer.read(cx).text().contains('/'));
        composer.update(cx, |c, cx| {
            c.clip_stopping = false;
            c.load_draft("Scheduled update", cx);
        });
        let _ = window.draw(cx);
    });

    // Schedule menu: item 0 schedules preset, item 4 opens custom time.
    let sched_pt = vcx
        .debug_bounds("schedule")
        .expect("schedule dropdown trigger")
        .center();
    vcx.simulate_click(sched_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"schedule"));

    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.load_draft("Custom time update", cx));
        let _ = window.draw(cx);
    });
    let sched_pt = vcx.debug_bounds("schedule").expect("schedule").center();
    vcx.simulate_click(sched_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down down down down enter");
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"schedule_custom"));

    // Plus menu: item 1 (GIF) emits OpenGifPicker; item 2 (Text snippet) wraps/inserts code fence.
    let plus_pt = vcx
        .debug_bounds("act-plus")
        .expect("act-plus button")
        .center();
    vcx.simulate_click(plus_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down enter");
    vcx.run_until_parked();
    assert!(events.borrow().contains(&"gif"));

    vcx.simulate_click(plus_pt, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        use gpui_kit::component::WindowExt as _;
        let _ = window.draw(cx);
        assert!(
            window.has_active_dialog(cx),
            "Text snippet plus-menu item must open the snippet dialog"
        );
        window.close_dialog(cx);
    });
}

#[gpui::test]
fn spellcheck_popover_clicks_inside_focusable_parent_keep_focus_and_apply(cx: &mut TestAppContext) {
    use gpui::{FocusHandle, Focusable as _, InteractiveElement as _};

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    struct FocusableParentHarness {
        focus: FocusHandle,
        composer: Entity<Composer>,
    }

    impl Render for FocusableParentHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .pt(gpui::px(120.))
                .track_focus(&self.focus)
                .child(self.composer.clone())
        }
    }

    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(760.), gpui::px(560.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|cx| FocusableParentHarness {
                focus: cx.focus_handle(),
                composer,
            });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // Seed draft + spelling guesses with composer focused.
    vcx.update(|window, cx| {
        window.activate_window();
        composer.update(cx, |c, cx| {
            c.load_draft("teh quick", cx);
            c.focus_input(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        window.activate_window();
        composer.update(cx, |c, cx| {
            c.focus_input(window, cx);
            c.spell_guesses = Some((0..3, "teh".into(), vec!["the".into(), "tea".into()]));
            cx.notify();
        });
        let _ = window.draw(cx);
    });

    // 1. Mouse-down -> draw -> mouse-up on `spell-fix-0` must not let the focusable parent steal
    //    focus or unmount the popover before `on_click` fires.
    let fix_pt = vcx
        .debug_bounds("spell-fix-0")
        .expect("spell-fix-0 chip")
        .center();
    vcx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: fix_pt,
        modifiers: Modifiers::default(),
        click_count: 1,
        first_mouse: false,
    });
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            composer.read(cx).input.focus_handle(cx).is_focused(window),
            "mouse-down on spell-fix-0 must keep focus on composer input"
        );
    });
    assert!(
        vcx.debug_bounds("spell-fix-0").is_some(),
        "spell-fix-0 must stay mounted across draw between mouse-down and mouse-up"
    );
    vcx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: fix_pt,
        modifiers: Modifiers::default(),
        click_count: 1,
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(composer.read(cx).text(), "the quick");
        assert!(composer.read(cx).spell_guesses.is_none());
        assert!(
            composer.read(cx).input.focus_handle(cx).is_focused(window),
            "apply_spelling_fix must keep focus on composer input"
        );
        composer.update(cx, |c, cx| {
            c.spell_guesses = Some((0..3, "qux".into(), vec!["quux".into()]));
            cx.notify();
        });
        let _ = window.draw(cx);
    });

    // 2. Mouse-down -> draw -> mouse-up on `spell-learn` also keeps focus and learns the word.
    let learn_pt = vcx
        .debug_bounds("spell-learn")
        .expect("spell-learn chip")
        .center();
    vcx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: learn_pt,
        modifiers: Modifiers::default(),
        click_count: 1,
        first_mouse: false,
    });
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            composer.read(cx).input.focus_handle(cx).is_focused(window),
            "mouse-down on spell-learn must keep focus on composer input"
        );
    });
    assert!(
        vcx.debug_bounds("spell-learn").is_some(),
        "spell-learn must stay mounted across draw between mouse-down and mouse-up"
    );
    vcx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: learn_pt,
        modifiers: Modifiers::default(),
        click_count: 1,
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(composer.read(cx).spell_guesses.is_none());
        assert!(
            composer.read(cx).input.focus_handle(cx).is_focused(window),
            "learn_spelling_word must keep focus on composer input"
        );
    });
}

#[gpui::test]
fn schedule_chevron_disabled_when_empty_or_media_and_edit_mode_omits_plus(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let ev_sub = events.clone();
    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(600.), gpui::px(420.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            composer.update(cx, |c, cx| c.set_scheduling(true, cx));
            cx.subscribe(&composer, move |_, _, ev: &ComposerEvent, _| match ev {
                ComposerEvent::Schedule { .. } => ev_sub.borrow_mut().push("schedule"),
                ComposerEvent::ScheduleCustom(_) => ev_sub.borrow_mut().push("schedule_custom"),
                _ => {}
            })
            .detach();
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| ComposerHarness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    let try_schedule = |vcx: &mut VisualTestContext| {
        let pt = vcx
            .debug_bounds("schedule")
            .expect("schedule button")
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
    };

    // 1. Blank draft: schedule chevron is disabled and does not open or emit events.
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    try_schedule(&mut vcx);
    assert!(
        events.borrow().is_empty(),
        "empty draft must not schedule, got {:?}",
        events.borrow()
    );

    // 2. Attachment-only (or text + attachment): schedule chevron stays disabled.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.load_draft("with file", cx);
            c.attachments.push(super::PendingAttachment::new(
                "note.txt".into(),
                b"hi".to_vec(),
                None,
            ));
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    try_schedule(&mut vcx);
    assert!(
        events.borrow().is_empty(),
        "draft with attachment must not schedule, got {:?}",
        events.borrow()
    );

    // 3. Staged GIF: schedule chevron stays disabled.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.load_draft("with gif", cx);
            c.stage_gif(
                GifItem {
                    id: "g1".into(),
                    title: "Wave".into(),
                    still_url: "https://media.tenor.com/g1_still.gif".into(),
                    preview_url: "https://media.tenor.com/g1_prev.gif".into(),
                    url: "https://media.tenor.com/g1.gif".into(),
                },
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    try_schedule(&mut vcx);
    assert!(
        events.borrow().is_empty(),
        "draft with staged GIF must not schedule, got {:?}",
        events.borrow()
    );

    // 4. Plain text without attachments/GIF: schedule chevron is enabled and schedules.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.load_draft("Ready to schedule", cx));
        let _ = window.draw(cx);
    });
    try_schedule(&mut vcx);
    assert!(
        !events.borrow().is_empty(),
        "plain text draft must open schedule menu and emit event"
    );

    // 5. Edit mode omits the dead `act-plus` button while keeping format and emoji controls.
    assert!(
        vcx.debug_bounds("act-plus").is_some(),
        "normal composer renders act-plus"
    );
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.edit_mode = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("act-plus").is_none(),
        "edit mode must omit the dead act-plus button"
    );
    assert!(vcx.debug_bounds("act-format").is_some());
    assert!(vcx.debug_bounds("act-emoji").is_some());
}

#[gpui::test]
fn load_draft_resets_ephemeral_state_and_snippet_dialog_guards_draft_gen_and_edit_mode(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let slot = Rc::new(RefCell::new(None));
    let slot_c = slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(600.), gpui::px(480.)),
        move |window, cx| {
            let composer = Composer::new(
                "Message #eng".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            *slot_c.borrow_mut() = Some(composer.clone());
            let view = cx.new(|_| ComposerHarness { composer });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let composer = slot.borrow_mut().take().expect("mounted Composer");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // 1. `load_draft` must clear dismissed menu offset, typing throttle, and spellcheck state.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.dismissed = Some(0);
            c.typing_sent = Some(std::time::Instant::now());
            c.misspellings.clear();
            c.misspellings.push(0..4);
            c.spell_guesses = Some((0..4, "helo".into(), vec!["hello".into()]));
            c.spell_typing_end = Some(4);

            c.load_draft("@", cx);

            assert!(c.dismissed.is_none(), "load_draft must clear dismissed");
            assert!(c.typing_sent.is_none(), "load_draft must clear typing_sent");
            assert!(
                c.misspellings.is_empty(),
                "load_draft must clear misspellings"
            );
            assert!(
                c.spell_guesses.is_none(),
                "load_draft must clear spell_guesses"
            );
            assert!(
                c.spell_typing_end.is_none(),
                "load_draft must clear spell_typing_end"
            );
            assert!(
                c.menu.is_some(),
                "clearing stale dismissed=Some(0) must allow `@` menu on the newly loaded draft"
            );
        });
        let _ = window.draw(cx);
    });

    // 2. Stale text snippet dialog after `load_draft` bumps `draft_gen` must NOT attach.
    use gpui_kit::component::WindowExt as _;
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.load_draft("", cx);
            c.open_text_snippet(window, cx);
        });
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let body_pt = vcx
        .debug_bounds("snippet-body")
        .expect("snippet-body")
        .center();
    vcx.simulate_click(body_pt, Modifiers::default());
    vcx.simulate_input("fn stale_channel() {}");
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.load_draft("switched channel", cx));
        let _ = window.draw(cx);
    });
    let create_pt = vcx
        .debug_bounds("snippet-create")
        .expect("snippet-create")
        .center();
    vcx.simulate_click(create_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!window.has_active_dialog(cx));
        assert!(
            composer.read(cx).attachments().is_empty(),
            "stale snippet dialog must not attach after draft_gen advanced"
        );
    });

    // 3. Stale text snippet dialog after composer enters `edit_mode` must NOT attach.
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| c.open_text_snippet(window, cx));
        let _ = window.draw(cx);
        assert!(window.has_active_dialog(cx));
    });
    let body_pt = vcx
        .debug_bounds("snippet-body")
        .expect("snippet-body")
        .center();
    vcx.simulate_click(body_pt, Modifiers::default());
    vcx.simulate_input("fn edit_mode_guard() {}");
    vcx.update(|window, cx| {
        composer.update(cx, |c, cx| {
            c.edit_mode = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let create_pt = vcx
        .debug_bounds("snippet-create")
        .expect("snippet-create")
        .center();
    vcx.simulate_click(create_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!window.has_active_dialog(cx));
        assert!(
            composer.read(cx).attachments().is_empty(),
            "snippet dialog must not attach when composer entered edit_mode"
        );
    });
}
