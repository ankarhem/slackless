//! Unit and GPUI render tests for the modularized Canvas subsystem (`F-COLLAB-125..145`).

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::gpui::{self, IntoElement, Render, Window};
use slackless_core::api::{
    CanvasAccessLevel, CanvasCommentReply, CanvasCommentThread, CanvasEditOp, CanvasMeta,
};
use slackless_core::domain::canvas_doc::{
    classify_media_mime, parse_canvas_markdown, parse_slack_doc_url, parse_slack_profile_url,
};
use slackless_core::types::{ChannelId, Ts, UserId};

use crate::canvas::format::{
    BlockFormat, InlineFormat, SlashCommand, add_table_column_at, add_table_row_at,
    apply_block_format, apply_inline_format, apply_slash_command, canvas_file_markdown,
    detect_slash_query, filter_slash_commands, insert_markdown_table, insert_text_at,
    is_image_filename, move_last_line,
};
use crate::canvas::parse::{classify_media_url, media_format_pill, resolve_canvas_emoji};
use crate::canvas::{
    CanvasAccessDeleteFn, CanvasAccessSetFn, CanvasActions, CanvasActivation, CanvasBlock,
    CanvasChannelLookupFn, CanvasCommentFilter, CanvasCommentPostFn, CanvasCommentResolveAllFn,
    CanvasCommentResolveFn, CanvasCommentsLoadFn, CanvasDeleteFn, CanvasDoc, CanvasEditFn,
    CanvasEmbedKind, CanvasExportFn, CanvasFocusRegion, CanvasInlineSegment, CanvasKeyboardState,
    CanvasOpenChannelFn, CanvasOpenEmbedFn, CanvasOpenMediaFn, CanvasOpenProfileFn,
    CanvasUploadCompleteFn, CanvasUploadFileFn, CanvasUserLookupFn, CanvasUserProfile, MediaKind,
    OpenBrowserFn, ShareAccessRequest, UploadedCanvasFile, activate_focused_block,
    build_share_access_request, canvas_export_stem, canvas_print_allowed, canvas_to_printable_html,
    canvas_view, comment_thread_counts, cycle_canvas_focus_region, cycle_region,
    filter_comment_threads, general_access_summary, live_canvas_view, parse_inline_canvas_segments,
    parse_share_targets, resolve_profile_card, section_delete_op, section_insert_after_op,
    section_replace_op, step_block, toggle_section_actions_shortcut, trigger_canvas_print,
    write_printable_html,
};

/// Parse a Canvas HTML export the way the canvas loader does, with the GUI's emoji catalog.
fn parse_canvas_html(html: &str) -> Vec<CanvasBlock> {
    slackless_core::domain::canvas_doc::parse_canvas_html_with_ids_and_emoji(
        html,
        &crate::emoji::display_glyph,
    )
    .0
}

#[test]
fn parses_canvas_html_blocks_and_filters_by_query() {
    let html = r#"<html><head><style>body{color:red}</style></head><body>
        <h1>Architecture &amp; Plan</h1>
        <p>Overview of the <b>native</b> reader.</p>
        <ul class="checklist">
            <li data-checked="true">Fetch HTML</li>
            <li data-checked="false">Add find bar</li>
        </ul>
        <pre><code>cargo test</code></pre>
        <blockquote>Keep it fast.</blockquote>
        <hr/>
        <table><tr><th>Owner</th><th>Task</th></tr><tr><td>Ana</td><td>Ship</td></tr></table>
    </body></html>"#;
    let blocks = parse_canvas_html(html);
    assert_eq!(
        blocks,
        vec![
            CanvasBlock::Heading {
                level: 1,
                text: "Architecture & Plan".into(),
            },
            CanvasBlock::Paragraph("Overview of the native reader.".into()),
            CanvasBlock::Checklist(vec![
                (true, "Fetch HTML".into()),
                (false, "Add find bar".into()),
            ]),
            CanvasBlock::CodeBlock("cargo test".into()),
            CanvasBlock::Quote("Keep it fast.".into()),
            CanvasBlock::Divider,
            CanvasBlock::Table {
                header: vec!["Owner".into(), "Task".into()],
                rows: vec![vec!["Ana".into(), "Ship".into()]],
            },
        ]
    );
    assert!(blocks[0].matches("architecture"));
    assert!(!blocks[0].matches("cargo"));
    assert!(blocks[3].matches("cargo"));
}

#[test]
fn parses_canvas_images_and_extracts_heading_outline() {
    let html = r#"<html><body>
        <h1>Launch Plan</h1>
        <img src="https://files.slack.com/files-pri/T1-F1/arch.png" alt="Architecture diagram" width="800" height="400" />
        <h2>Milestones</h2>
        <h3>Risks</h3>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Launch Plan".into(), html);
    assert!(doc.blocks.iter().any(|b| matches!(
        b,
        CanvasBlock::Image {
            url,
            alt,
            width: Some(800),
            height: Some(400),
        }
            if url == "https://files.slack.com/files-pri/T1-F1/arch.png"
            && alt == "Architecture diagram"
    )));
    assert_eq!(
        doc.outline_headings(),
        vec![(1, "Launch Plan"), (2, "Milestones"), (3, "Risks")]
    );
}

#[test]
fn preserves_section_ids_and_roundtrips_canvas_markdown() {
    let html = r#"<html><body>
        <h1 id="temp:C:h1">Runbook</h1>
        <ul id="temp:C:chk1" class="checklist">
            <li data-checked="true">Verify backup</li>
            <li data-checked="false">Cut release</li>
        </ul>
        <p id="temp:C:p1">All clear.</p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Runbook".into(), html);
    assert_eq!(
        doc.section_ids,
        vec![
            Some("temp:C:h1".to_owned()),
            Some("temp:C:chk1".to_owned()),
            Some("temp:C:p1".to_owned()),
        ]
    );
    let md = doc.to_markdown();
    assert!(md.contains("# Runbook"));
    assert!(md.contains("- [x] Verify backup"));
    assert!(md.contains("- [ ] Cut release"));
    let reparsed = CanvasDoc::from_markdown("Runbook".into(), "Live".into(), &md);
    assert_eq!(reparsed.blocks, doc.blocks);
}

#[test]
fn moves_lines() {
    assert_eq!(
        move_last_line("First\nSecond\nThird", -1),
        "First\nThird\nSecond"
    );
    assert_eq!(move_last_line("Only", -1), "Only");
}

#[test]
fn context_menu_block_operations_copy_duplicate_move_and_delete() {
    let mut doc = CanvasDoc::from_markdown(
        "Spec".into(),
        "Live".into(),
        "# Intro\n\nFirst para\n\n- item a\n- item b",
    );
    assert_eq!(doc.blocks.len(), 3);
    assert_eq!(doc.block_plain_text(0).as_deref(), Some("# Intro"));
    assert_eq!(doc.block_plain_text(99), None);

    assert!(doc.duplicate_block(1));
    assert_eq!(doc.blocks.len(), 4);
    assert_eq!(doc.block_plain_text(1), doc.block_plain_text(2));
    assert!(!doc.duplicate_block(99));

    assert!(doc.move_block(3, -1));
    assert_eq!(
        doc.block_plain_text(2).as_deref(),
        Some("- item a\n- item b")
    );
    assert!(!doc.move_block(0, -1));
    assert!(!doc.move_block(3, 1));

    assert!(doc.delete_block(1));
    assert_eq!(doc.blocks.len(), 3);
    assert!(!doc.delete_block(99));

    let exported = doc.to_markdown();
    assert!(exported.starts_with("# Intro"));
    assert!(exported.contains("- item a\n- item b"));
}

#[test]
fn selection_inline_formatting_wraps_unwraps_and_handles_empty_selection() {
    // Bold wrap & toggle unwrap (both inner markers and surrounding markers).
    let (bolded, sel) = apply_inline_format("hello world", 6..11, InlineFormat::Bold);
    assert_eq!(bolded, "hello **world**");
    assert_eq!(&bolded[sel.clone()], "world");

    let (unwrapped, sel2) = apply_inline_format(&bolded, sel, InlineFormat::Bold);
    assert_eq!(unwrapped, "hello world");
    assert_eq!(&unwrapped[sel2], "world");

    // Unwrap when markers themselves are included in the selection.
    let (unwrapped_outer, _) = apply_inline_format("hello **world**", 6..15, InlineFormat::Bold);
    assert_eq!(unwrapped_outer, "hello world");

    // Italic does not accidentally unwrap bold `**...**`.
    let (italic_on_bold, _) = apply_inline_format("**world**", 2..7, InlineFormat::Italic);
    assert_eq!(italic_on_bold, "***world***");

    // Strike & Inline Code.
    let (struck, sel_s) = apply_inline_format("ship old", 5..8, InlineFormat::Strike);
    assert_eq!(struck, "ship ~~old~~");
    let (unstruck, _) = apply_inline_format(&struck, sel_s, InlineFormat::Strike);
    assert_eq!(unstruck, "ship old");

    let (coded, sel_c) = apply_inline_format("run cargo", 4..9, InlineFormat::Code);
    assert_eq!(coded, "run `cargo`");
    let (uncoded, _) = apply_inline_format(&coded, sel_c, InlineFormat::Code);
    assert_eq!(uncoded, "run cargo");

    // Link wrap and unwrap.
    let (linked, url_sel) = apply_inline_format("see docs here", 4..8, InlineFormat::Link);
    assert_eq!(linked, "see [docs](https://) here");
    assert_eq!(&linked[url_sel], "https://");
    let (unlinked, _) = apply_inline_format("see [docs](https://x.io)", 4..24, InlineFormat::Link);
    assert_eq!(unlinked, "see docs");

    // Empty selection inserts placeholder and selects it.
    let (empty_bold, ph_sel) = apply_inline_format("hi ", 3..3, InlineFormat::Bold);
    assert_eq!(empty_bold, "hi **bold**");
    assert_eq!(&empty_bold[ph_sel], "bold");

    // Multi-byte UTF-8 boundary clamping never panics.
    let (utf8_bold, _) = apply_inline_format("🚀 launch", 1..4, InlineFormat::Bold);
    assert!(utf8_bold.contains("**"));
}

#[test]
fn block_formatting_toggles_headings_quotes_lists_tables_and_code() {
    let (h1, _) = apply_block_format("Title", 0..5, BlockFormat::CycleHeading);
    assert_eq!(h1, "# Title");
    let (h2, _) = apply_block_format(&h1, 0..h1.len(), BlockFormat::CycleHeading);
    assert_eq!(h2, "## Title");
    let (h3, _) = apply_block_format(&h2, 0..h2.len(), BlockFormat::CycleHeading);
    assert_eq!(h3, "### Title");
    let (plain, _) = apply_block_format(&h3, 0..h3.len(), BlockFormat::CycleHeading);
    assert_eq!(plain, "Title");
    let (placeholder, _) = apply_block_format("", 0..0, BlockFormat::CycleHeading);
    assert_eq!(placeholder, "# Heading");

    // Multi-line quote toggle.
    let (quoted, qsel) = apply_block_format("line 1\nline 2", 0..13, BlockFormat::Quote);
    assert_eq!(quoted, "> line 1\n> line 2");
    let (unquoted, _) = apply_block_format(&quoted, qsel, BlockFormat::Quote);
    assert_eq!(unquoted, "line 1\nline 2");

    // Numbered list toggle.
    let (numbered, nsel) = apply_block_format("alpha\nbeta", 0..10, BlockFormat::Numbered);
    assert_eq!(numbered, "1. alpha\n2. beta");
    let (unnumbered, _) = apply_block_format(&numbered, nsel, BlockFormat::Numbered);
    assert_eq!(unnumbered, "alpha\nbeta");

    // Bullets & checklist toggle.
    let (bullets, bsel) = apply_block_format("one\ntwo", 0..7, BlockFormat::Bullet);
    assert_eq!(bullets, "- one\n- two");
    let (unbullets, _) = apply_block_format(&bullets, bsel, BlockFormat::Bullet);
    assert_eq!(unbullets, "one\ntwo");

    let (checks, csel) = apply_block_format("task a\ntask b", 0..13, BlockFormat::Checklist);
    assert_eq!(checks, "- [ ] task a\n- [ ] task b");
    let (unchecks, _) = apply_block_format(&checks, csel, BlockFormat::Checklist);
    assert_eq!(unchecks, "task a\ntask b");

    // Code block & Divider.
    let (fenced, _) = apply_block_format("fn main() {}", 0..12, BlockFormat::CodeBlock);
    assert_eq!(fenced, "```\nfn main() {}\n```");
    let (with_div, _) = apply_block_format("top", 3..3, BlockFormat::Divider);
    assert_eq!(with_div, "top\n\n---");
}

#[test]
fn parses_numbered_lists_multiline_quotes_and_quip_section_styles() {
    let html = r#"<html><body>
        <ol id="temp:C:ol1"><li>Step one</li><li>Step two</li></ol>
        <ul id="temp:C:ol2" data-section-style="6"><li>Alpha</li><li>Beta</li></ul>
        <blockquote id="temp:C:q1"><p>Line one</p><p>Line two</p></blockquote>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Steps".into(), html);
    assert_eq!(
        doc.blocks,
        vec![
            CanvasBlock::NumberedList(vec!["Step one".into(), "Step two".into()]),
            CanvasBlock::NumberedList(vec!["Alpha".into(), "Beta".into()]),
            CanvasBlock::Quote("Line one\nLine two".into()),
        ]
    );
    let md = doc.to_markdown();
    assert!(md.contains("1. Step one\n2. Step two"));
    assert!(md.contains("> Line one\n> Line two"));
    let reparsed = parse_canvas_markdown(&md);
    assert_eq!(reparsed, doc.blocks);
}

#[test]
fn interactive_checklist_add_toggle_and_delete_helpers() {
    let mut doc = CanvasDoc::from_markdown(
        "Tasks".into(),
        "Live".into(),
        "- [ ] Draft RFC\n- [x] Review API",
    );
    doc.section_ids = vec![Some("temp:C:chk".into())];

    let toggled_md = doc.toggle_checklist_item(0, 0).expect("toggle first item");
    assert_eq!(toggled_md, "- [x] Draft RFC\n- [x] Review API");

    let added_md = doc
        .add_checklist_item(0, "Ship v1".into())
        .expect("add checklist item");
    assert_eq!(added_md, "- [x] Draft RFC\n- [x] Review API\n- [ ] Ship v1");
    // Reject blank items.
    assert!(doc.add_checklist_item(0, "   ".into()).is_none());

    let after_del = doc
        .delete_checklist_item(0, 1)
        .expect("delete middle item")
        .expect("list still non-empty");
    assert_eq!(after_del, "- [x] Draft RFC\n- [ ] Ship v1");

    // Section op targets section_id when available.
    let op = section_replace_op(
        doc.section_ids[0].clone(),
        after_del.clone(),
        doc.to_markdown(),
    );
    assert_eq!(
        op,
        CanvasEditOp::Replace {
            section_id: Some("temp:C:chk".into()),
            markdown: after_del,
        }
    );

    // Deleting the remaining items removes the block entirely.
    assert!(doc.delete_checklist_item(0, 0).expect("del 1").is_some());
    assert!(doc.delete_checklist_item(0, 0).expect("del last").is_none());
    assert!(doc.blocks.is_empty());
}

#[test]
fn rich_tables_parse_serialize_and_support_row_and_column_helpers() {
    let html = r#"<html><body>
        <table>
            <thead><tr><th>Metric</th><th>Q3</th><th>Q4</th></tr></thead>
            <tbody>
                <tr><td>Latency</td><td>40ms</td></tr>
                <tr><td>Uptime</td><td>99.9%</td><td>99.99%</td></tr>
            </tbody>
        </table>
    </body></html>"#;
    let blocks = parse_canvas_html(html);
    assert_eq!(
        blocks,
        vec![CanvasBlock::Table {
            header: vec!["Metric".into(), "Q3".into(), "Q4".into()],
            rows: vec![
                vec!["Latency".into(), "40ms".into(), "".into()],
                vec!["Uptime".into(), "99.9%".into(), "99.99%".into()],
            ],
        }]
    );

    // Markdown pipe table with escaped pipes & alignment separator.
    let md = "| Key | Expr |\n| :--- | ---: |\n| or | a \\| b |";
    let parsed = parse_canvas_markdown(md);
    assert_eq!(
        parsed,
        vec![CanvasBlock::Table {
            header: vec!["Key".into(), "Expr".into()],
            rows: vec![vec!["or".into(), "a | b".into()]],
        }]
    );
    assert!(parsed[0].to_markdown().contains("a \\| b"));

    // Document-level table helpers.
    let mut doc = CanvasDoc::from_markdown("Metrics".into(), "Live".into(), md);
    let after_row = doc.table_add_row(0).expect("add row");
    assert_eq!(after_row.lines().count(), 4);
    let after_col = doc.table_add_column(0).expect("add column");
    assert!(after_col.contains("Column 3"));

    // Editor-level table insert, add row, add column.
    let (inserted, _) = insert_markdown_table("# Metrics", 9..9);
    assert!(inserted.contains("| Column 1 | Column 2 | Column 3 |"));
    let (with_row, _) = add_table_row_at(&inserted, inserted.len());
    assert_eq!(with_row.lines().count(), inserted.lines().count() + 1);
    let (with_col, _) = add_table_column_at(&with_row, with_row.len());
    assert!(with_col.contains("Column 4"));
}

#[test]
fn parses_quip_html_emoji_and_shortcodes_in_canvas_text() {
    let html = r#"<html><body>
        <h1>Launch <control><img alt="rocket" src="https://a.slack-edge.com/emoji.png"/></control></h1>
        <p>Status: <img alt=":white_check_mark:" class="emoji" src="https://x/y.png"/> and :tada: :thumbsup::skin-tone-3: :unknown_custom_999:</p>
    </body></html>"#;
    let blocks = parse_canvas_html(html);
    assert_eq!(
        blocks[0],
        CanvasBlock::Heading {
            level: 1,
            text: "Launch 🚀".into(),
        }
    );
    if let CanvasBlock::Paragraph(text) = &blocks[1] {
        assert!(text.contains('✅'));
        assert!(text.contains('🎉'));
        assert!(text.contains("👍🏼"));
        assert!(text.contains(":unknown_custom_999:"));
    } else {
        panic!("expected paragraph block");
    }

    assert_eq!(resolve_canvas_emoji("Ship :fire: now"), "Ship 🔥 now");
    let (with_emoji, _) = insert_text_at("Done ", 5..5, "🚀");
    assert_eq!(with_emoji, "Done 🚀");
}

#[test]
fn file_upload_markdown_and_image_roundtrip() {
    assert!(is_image_filename("diagram.PNG"));
    assert!(is_image_filename("photo.webp"));
    assert!(!is_image_filename("report.pdf"));

    let img_md = canvas_file_markdown("arch.png", "https://files.slack.com/files/arch.png");
    assert_eq!(
        img_md,
        "![arch.png](https://files.slack.com/files/arch.png)"
    );
    let parsed = parse_canvas_markdown(&img_md);
    assert_eq!(
        parsed,
        vec![CanvasBlock::Image {
            url: "https://files.slack.com/files/arch.png".into(),
            alt: "arch.png".into(),
            width: None,
            height: None,
        }]
    );

    let pdf_md = canvas_file_markdown("spec.pdf", "https://files.slack.com/files/spec.pdf");
    assert_eq!(pdf_md, "[spec.pdf](https://files.slack.com/files/spec.pdf)");
}

#[test]
fn slash_command_detection_filtering_and_insertion() {
    assert_eq!(detect_slash_query("/", 1), Some((0..1, String::new())));
    assert_eq!(
        detect_slash_query("Intro\n/tab", 10),
        Some((6..10, "tab".into()))
    );
    // Mid-line slashes (e.g. URLs) must NOT trigger slash commands.
    assert_eq!(detect_slash_query("https://example.com/path", 24), None);
    assert_eq!(detect_slash_query("/two words", 10), None);

    let table_hits = filter_slash_commands("tab");
    assert_eq!(table_hits.len(), 1);
    assert_eq!(table_hits[0].cmd, SlashCommand::Table);

    let all_hits = filter_slash_commands("");
    assert_eq!(all_hits.len(), 12);

    let (applied, _) = apply_slash_command("Intro\n/h2", 6..9, SlashCommand::Heading2);
    assert_eq!(applied, "Intro\n## Section");

    let (applied_num, _) = apply_slash_command("/num", 0..4, SlashCommand::NumberedList);
    assert_eq!(applied_num, "1. First item");
}

#[test]
fn section_actions_ops_target_section_ids_when_present() {
    let mut doc = CanvasDoc::from_markdown("Doc".into(), "Live".into(), "# A\n\nPara");
    doc.section_ids = vec![Some("temp:C:1".into()), Some("temp:C:2".into())];

    assert!(doc.insert_block_after(0, CanvasBlock::Paragraph("Inserted".into())));
    assert_eq!(doc.blocks.len(), 3);
    assert_eq!(doc.section_ids[1], None);

    let ins_op = section_insert_after_op(
        Some("temp:C:1".into()),
        "Inserted".into(),
        doc.to_markdown(),
    );
    assert_eq!(
        ins_op,
        CanvasEditOp::InsertAfter {
            section_id: "temp:C:1".into(),
            markdown: "Inserted".into(),
        }
    );

    let del_op = section_delete_op(Some("temp:C:2".into()), doc.to_markdown());
    assert_eq!(
        del_op,
        CanvasEditOp::Delete {
            section_id: "temp:C:2".into(),
        }
    );

    let fallback_del = section_delete_op(None, doc.to_markdown());
    assert!(matches!(
        fallback_del,
        CanvasEditOp::Replace {
            section_id: None,
            ..
        }
    ));
}

#[gpui::test]
fn canvas_renders_context_menus_pin_tab_and_rich_blocks_without_os_dialogs(
    cx: &mut gpui::TestAppContext,
) {
    struct CanvasHost {
        pinned: Rc<Cell<bool>>,
        uploaded: Rc<Cell<bool>>,
    }
    impl Render for CanvasHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let pinned = self.pinned.clone();
            let on_pin_tab: OpenBrowserFn = Rc::new(move |_, _| {
                pinned.set(true);
            });
            let uploaded = self.uploaded.clone();
            let on_upload_file: CanvasUploadFileFn =
                Rc::new(move |on_done: CanvasUploadCompleteFn, window, cx| {
                    uploaded.set(true);
                    on_done(
                        UploadedCanvasFile {
                            filename: "mock.png".into(),
                            url: "https://files.slack.com/mock.png".into(),
                        },
                        window,
                        cx,
                    );
                });
            canvas_view(
                "",
                None,
                CanvasActions {
                    on_pin_tab: Some(on_pin_tab),
                    on_upload_file: Some(on_upload_file),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let pinned = Rc::new(Cell::new(false));
    let uploaded = Rc::new(Cell::new(false));
    let pinned_c = pinned.clone();
    let uploaded_c = uploaded.clone();
    let (_root, cx) = cx.add_window_view(move |_, _| CanvasHost {
        pinned: pinned_c,
        uploaded: uploaded_c,
    });
    cx.update(|window, cx| {
        let _ = window.draw(cx);
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
    assert!(!pinned.get());
    assert!(!uploaded.get());
}

#[test]
fn drag_reorder_keeps_blocks_and_section_ids_aligned_and_builds_edit_op() {
    let html = r#"<html><body>
        <h1 id="temp:C:h1">Intro</h1>
        <p id="temp:C:p1">Alpha</p>
        <p id="temp:C:p2">Beta</p>
        <p id="temp:C:p3">Gamma</p>
    </body></html>"#;
    let mut doc = CanvasDoc::from_html("Spec".into(), html);
    assert_eq!(doc.blocks.len(), 4);

    // No-op & out-of-bounds guards.
    assert!(!doc.reorder_block(1, 1));
    assert!(!doc.reorder_block(9, 1));
    assert!(!doc.reorder_block(1, 9));
    assert!(doc.reorder_block_op(2, 2).is_none());

    // Drag downward: index 0 -> index 2 puts Intro after Beta.
    let op = doc
        .reorder_block_op(0, 2)
        .expect("reordering 0 -> 2 produces edit op");
    assert_eq!(
        doc.blocks,
        vec![
            CanvasBlock::Paragraph("Alpha".into()),
            CanvasBlock::Paragraph("Beta".into()),
            CanvasBlock::Heading {
                level: 1,
                text: "Intro".into(),
            },
            CanvasBlock::Paragraph("Gamma".into()),
        ]
    );
    assert_eq!(
        doc.section_ids,
        vec![
            Some("temp:C:p1".into()),
            Some("temp:C:p2".into()),
            Some("temp:C:h1".into()),
            Some("temp:C:p3".into()),
        ]
    );
    assert_eq!(
        op,
        CanvasEditOp::Replace {
            section_id: None,
            markdown: "Alpha\n\nBeta\n\n# Intro\n\nGamma".into(),
        }
    );

    // Drag upward: index 3 (Gamma) -> index 0 puts Gamma first.
    assert!(doc.reorder_block(3, 0));
    assert_eq!(doc.blocks[0], CanvasBlock::Paragraph("Gamma".into()));
    assert_eq!(doc.section_ids[0].as_deref(), Some("temp:C:p3"));

    // Menu move_block stays consistent with reorder_block and preserves section_ids.
    assert!(doc.move_block(0, 1));
    assert_eq!(doc.blocks[1], CanvasBlock::Paragraph("Gamma".into()));
    assert_eq!(doc.section_ids[1].as_deref(), Some("temp:C:p3"));

    // Shorter section_ids vec is padded cleanly before reordering.
    doc.section_ids.truncate(2);
    assert!(doc.reorder_block(0, 3));
    assert_eq!(doc.section_ids.len(), doc.blocks.len());

    // Preview labels stay compact and truncate long blocks cleanly.
    let long_para = CanvasBlock::Paragraph("a".repeat(80));
    let label = long_para.preview_label();
    assert!(label.ends_with('…'));
    assert!(label.chars().count() <= 43);
}

#[test]
fn parses_and_roundtrips_inline_audio_and_video_embeds() {
    // Extension & MIME classifiers.
    assert_eq!(
        classify_media_url("https://files.slack.com/clip.MP3?download=1"),
        Some((MediaKind::Audio, "audio/mpeg"))
    );
    assert_eq!(
        classify_media_url("voice-note.m4a"),
        Some((MediaKind::Audio, "audio/mp4"))
    );
    assert_eq!(
        classify_media_url("demo.webm#t=10"),
        Some((MediaKind::Video, "video/webm"))
    );
    assert_eq!(
        classify_media_url("recording.mov"),
        Some((MediaKind::Video, "video/quicktime"))
    );
    assert_eq!(classify_media_url("spec.pdf"), None);
    assert_eq!(
        classify_media_mime("audio/ogg"),
        Some((MediaKind::Audio, "audio/ogg".into()))
    );
    assert_eq!(
        media_format_pill(Some("video/quicktime"), "https://x/y"),
        Some("MOV".into())
    );
    assert_eq!(
        media_format_pill(Some("audio/mpeg"), "https://x/y"),
        Some("MP3".into())
    );

    // Quip HTML <audio>, <video><source>, and p.embedded-file / lnk[data-slack-file-id].
    let html = r#"<html><body>
        <audio id="temp:C:a1" src="https://files.slack.com/files/standup.mp3" title="Weekly Standup" data-duration="1:24"></audio>
        <video id="temp:C:v1" data-title="Beta Demo" data-duration="3:10" data-slack-file-id="sf:F01VID">
            <source src="https://files.slack.com/files/demo.webm" type="video/webm" />
        </video>
        <p id="temp:C:ef1" class="embedded-file">
            <lnk data-slack-file-id="sf:F02AUD" href="https://files.slack.com/files/note.m4a" data-mime="audio/mp4" data-duration="0:45">Voice memo</lnk>
        </p>
        <p id="temp:C:ef2" class="embedded-file">
            <lnk data-slack-file-id="sf:F03PDF" href="https://files.slack.com/files/spec.pdf">spec.pdf</lnk>
        </p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Media".into(), html);
    assert_eq!(
        doc.blocks,
        vec![
            CanvasBlock::MediaEmbed {
                kind: MediaKind::Audio,
                title: "Weekly Standup".into(),
                url: "https://files.slack.com/files/standup.mp3".into(),
                file_id: None,
                duration: Some("1:24".into()),
                mime: Some("audio/mpeg".into()),
            },
            CanvasBlock::MediaEmbed {
                kind: MediaKind::Video,
                title: "Beta Demo".into(),
                url: "https://files.slack.com/files/demo.webm".into(),
                file_id: Some("F01VID".into()),
                duration: Some("3:10".into()),
                mime: Some("video/webm".into()),
            },
            CanvasBlock::MediaEmbed {
                kind: MediaKind::Audio,
                title: "Voice memo".into(),
                url: "https://files.slack.com/files/note.m4a".into(),
                file_id: Some("F02AUD".into()),
                duration: Some("0:45".into()),
                mime: Some("audio/mp4".into()),
            },
            // Non-media embedded files stay paragraphs.
            CanvasBlock::Paragraph("spec.pdf".into()),
        ]
    );
    assert_eq!(doc.section_ids[0].as_deref(), Some("temp:C:a1"));
    assert_eq!(doc.section_ids[1].as_deref(), Some("temp:C:v1"));
    assert_eq!(doc.section_ids[2].as_deref(), Some("temp:C:ef1"));

    // Search matching across title, kind, duration, file_id.
    assert!(doc.blocks[0].matches("standup"));
    assert!(doc.blocks[0].matches("audio"));
    assert!(doc.blocks[1].matches("f01vid"));
    assert!(doc.blocks[1].matches("3:10"));
    assert!(!doc.blocks[0].matches("video"));

    // Markdown parsing & round-trip across audio and video extensions.
    let md = "[Kickoff audio](https://cdn.example.com/kickoff.ogg)\n\n\
              https://cdn.example.com/launch.mp4\n\n\
              [Clip](https://cdn.example.com/raw.wav)";
    let parsed = parse_canvas_markdown(md);
    assert_eq!(parsed.len(), 3);
    assert!(matches!(
        &parsed[0],
        CanvasBlock::MediaEmbed {
            kind: MediaKind::Audio,
            title,
            ..
        } if title == "Kickoff audio"
    ));
    assert!(matches!(
        &parsed[1],
        CanvasBlock::MediaEmbed {
            kind: MediaKind::Video,
            title,
            ..
        } if title == "launch.mp4"
    ));
    assert!(matches!(
        &parsed[2],
        CanvasBlock::MediaEmbed {
            kind: MediaKind::Audio,
            ..
        }
    ));
    let roundtripped = parse_canvas_markdown(&parsed[0].to_markdown());
    assert_eq!(roundtripped, vec![parsed[0].clone()]);
}

#[test]
fn parses_resolves_and_roundtrips_user_profile_cards() {
    assert_eq!(
        parse_slack_profile_url("https://acme.slack.com/team/U01ALICE?tab=about"),
        Some("U01ALICE".into())
    );
    assert_eq!(
        parse_slack_profile_url("https://acme.slack.com/archives/C01"),
        None
    );

    let html = r#"<html><body>
        <div id="temp:C:u1" class="user_unfurl" data-user-id="U01ALICE" data-title="Staff Engineer" data-handle="alice">Alice Rivera</div>
        <p id="temp:C:u2"><control><a href="https://acme.slack.com/team/U02BOB">@U02BOB</a></control></p>
        <p id="temp:C:u3"><a href="https://acme.slack.com/team/U03CAROL">Carol Lin</a></p>
        <p id="temp:C:p1">Ask <control><a href="https://acme.slack.com/team/U02BOB">@U02BOB</a></control> before shipping.</p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Team".into(), html);
    assert_eq!(
        doc.blocks,
        vec![
            CanvasBlock::ProfileCard {
                user_id: "U01ALICE".into(),
                display_name: Some("Alice Rivera".into()),
                title: Some("Staff Engineer".into()),
                handle: Some("alice".into()),
            },
            CanvasBlock::ProfileCard {
                user_id: "U02BOB".into(),
                display_name: None,
                title: None,
                handle: None,
            },
            CanvasBlock::ProfileCard {
                user_id: "U03CAROL".into(),
                display_name: Some("Carol Lin".into()),
                title: None,
                handle: None,
            },
            // Inline mention inside prose must NOT become a standalone profile card;
            // it is preserved as a canonical `<@U...>` inline mention token (`F-COLLAB-150`).
            CanvasBlock::Paragraph("Ask <@U02BOB> before shipping.".into()),
        ]
    );
    assert_eq!(doc.section_ids[0].as_deref(), Some("temp:C:u1"));
    assert_eq!(doc.section_ids[1].as_deref(), Some("temp:C:u2"));

    // Pure user resolver seam without booting full app.
    let lookup: CanvasUserLookupFn = Rc::new(|uid: &str| match uid {
        "U02BOB" => Some(CanvasUserProfile {
            user_id: "U02BOB".into(),
            display_name: "Bob Park".into(),
            title: Some("Design Lead".into()),
            handle: Some("bpark".into()),
        }),
        _ => None,
    });
    let resolved_bob = resolve_profile_card("U02BOB", None, None, None, Some(&lookup));
    assert_eq!(resolved_bob.display_name, "Bob Park");
    assert_eq!(resolved_bob.title.as_deref(), Some("Design Lead"));
    assert_eq!(resolved_bob.handle.as_deref(), Some("bpark"));
    assert_eq!(resolved_bob.initials(), "BP");

    // Fallback when lookup misses.
    let fallback_carol =
        resolve_profile_card("U03CAROL", Some("Carol Lin"), None, None, Some(&lookup));
    assert_eq!(fallback_carol.display_name, "Carol Lin");
    assert_eq!(fallback_carol.initials(), "CL");

    let bare_unknown = resolve_profile_card("U09ZED", None, None, None, None);
    assert_eq!(bare_unknown.display_name, "U09ZED");
    assert_eq!(bare_unknown.initials(), "U0");

    // Search matching & markdown round-trip.
    assert!(doc.blocks[0].matches("alice"));
    assert!(doc.blocks[0].matches("staff engineer"));
    assert!(doc.blocks[1].matches("u02bob"));

    let md = "[Carol Lin](https://slack.com/team/U03CAROL)\n\n\
              https://acme.slack.com/team/U02BOB\n\n\
              <@U04DAVE|dave>";
    let parsed_md = parse_canvas_markdown(md);
    assert_eq!(
        parsed_md,
        vec![
            CanvasBlock::ProfileCard {
                user_id: "U03CAROL".into(),
                display_name: Some("Carol Lin".into()),
                title: None,
                handle: None,
            },
            CanvasBlock::ProfileCard {
                user_id: "U02BOB".into(),
                display_name: None,
                title: None,
                handle: None,
            },
            CanvasBlock::ProfileCard {
                user_id: "U04DAVE".into(),
                display_name: None,
                title: None,
                handle: Some("dave".into()),
            },
        ]
    );
    assert_eq!(
        parse_canvas_markdown(&parsed_md[0].to_markdown()),
        vec![parsed_md[0].clone()]
    );
}

#[test]
fn parses_and_roundtrips_embedded_canvases_and_lists_by_link() {
    assert_eq!(
        parse_slack_doc_url("https://acme.slack.com/docs/T01TEAM/F01CANVAS"),
        Some((CanvasEmbedKind::Canvas, "F01CANVAS".into()))
    );
    assert_eq!(
        parse_slack_doc_url("https://acme.slack.com/lists/T01TEAM/F02LIST?view=board"),
        Some((CanvasEmbedKind::List, "F02LIST".into()))
    );
    assert_eq!(
        parse_slack_doc_url("https://acme.slack.com/archives/C01GENERAL"),
        None
    );

    let html = r#"<html><body>
        <p id="temp:C:c1" class="embedded-link"><a href="https://acme.slack.com/docs/T01/F01SPEC">Q4 Launch Spec</a></p>
        <div id="temp:C:c2" class="canvas_unfurl" data-slack-file-id="sf:F02RUNBOOK" data-title="Incident Runbook">Incident Runbook</div>
        <p id="temp:C:l1" class="embedded-link"><a href="https://acme.slack.com/lists/T01/F03BUGS">Release Blockers</a></p>
        <p id="temp:C:p1"><a href="https://example.com/docs/guide">External Docs</a></p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Hub".into(), html);
    assert_eq!(
        doc.blocks,
        vec![
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::Canvas,
                file_id: "F01SPEC".into(),
                title: "Q4 Launch Spec".into(),
                url: "https://acme.slack.com/docs/T01/F01SPEC".into(),
            },
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::Canvas,
                file_id: "F02RUNBOOK".into(),
                title: "Incident Runbook".into(),
                url: "https://slack.com/docs/T0/F02RUNBOOK".into(),
            },
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::List,
                file_id: "F03BUGS".into(),
                title: "Release Blockers".into(),
                url: "https://acme.slack.com/lists/T01/F03BUGS".into(),
            },
            // Ordinary external links remain paragraphs.
            CanvasBlock::Paragraph("External Docs".into()),
        ]
    );
    assert_eq!(doc.section_ids[0].as_deref(), Some("temp:C:c1"));
    assert_eq!(doc.section_ids[2].as_deref(), Some("temp:C:l1"));

    // Search matching & markdown round-trip.
    assert!(doc.blocks[0].matches("launch spec"));
    assert!(doc.blocks[0].matches("canvas"));
    assert!(doc.blocks[2].matches("f03bugs"));
    assert!(doc.blocks[2].matches("list"));

    let md = "[Q4 Launch Spec](https://acme.slack.com/docs/T01/F01SPEC)\n\n\
              https://acme.slack.com/lists/T01/F03BUGS";
    let parsed_md = parse_canvas_markdown(md);
    assert_eq!(
        parsed_md,
        vec![
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::Canvas,
                file_id: "F01SPEC".into(),
                title: "Q4 Launch Spec".into(),
                url: "https://acme.slack.com/docs/T01/F01SPEC".into(),
            },
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::List,
                file_id: "F03BUGS".into(),
                title: "List F03BUGS".into(),
                url: "https://acme.slack.com/lists/T01/F03BUGS".into(),
            },
        ]
    );
    assert_eq!(
        parse_canvas_markdown(&parsed_md[0].to_markdown()),
        vec![parsed_md[0].clone()]
    );
}

#[gpui::test]
fn canvas_renders_drag_reorder_media_profile_and_doc_embeds_with_mock_callbacks(
    cx: &mut gpui::TestAppContext,
) {
    struct RichCanvasHost {
        doc: CanvasDoc,
        editable: bool,
        media_opened: Rc<Cell<bool>>,
        profile_opened: Rc<Cell<bool>>,
        embed_opened: Rc<Cell<bool>>,
        edited: Rc<Cell<bool>>,
    }
    impl Render for RichCanvasHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let media_opened = self.media_opened.clone();
            let on_open_media: CanvasOpenMediaFn = Rc::new(move |_, _, _, _| {
                media_opened.set(true);
            });
            let profile_opened = self.profile_opened.clone();
            let on_open_profile: CanvasOpenProfileFn = Rc::new(move |_, _, _| {
                profile_opened.set(true);
            });
            let embed_opened = self.embed_opened.clone();
            let on_open_embed: CanvasOpenEmbedFn = Rc::new(move |_, _, _, _, _| {
                embed_opened.set(true);
            });
            let edited = self.edited.clone();
            let on_edit: Option<CanvasEditFn> = self.editable.then(|| {
                Rc::new(move |_: CanvasEditOp, _: &mut Window, _: &mut gpui::App| {
                    edited.set(true);
                }) as CanvasEditFn
            });
            let user_lookup: CanvasUserLookupFn = Rc::new(|uid: &str| {
                (uid == "U01ALICE").then(|| CanvasUserProfile {
                    user_id: "U01ALICE".into(),
                    display_name: "Alice Rivera".into(),
                    title: Some("Engineering Lead".into()),
                    handle: Some("alice".into()),
                })
            });
            let loaded = Ok(self.doc.clone());
            live_canvas_view(
                "F01RICH",
                Some(&loaded),
                "",
                None,
                CanvasActions {
                    on_edit,
                    on_open_media: Some(on_open_media),
                    user_lookup: Some(user_lookup),
                    on_open_profile: Some(on_open_profile),
                    on_open_embed: Some(on_open_embed),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let html = r#"<html><body>
        <h1 id="temp:C:h1">Launch Hub</h1>
        <audio id="temp:C:a1" src="https://files.slack.com/sync.mp3" title="Launch Sync" data-duration="1:15"></audio>
        <video id="temp:C:v1" src="https://files.slack.com/demo.mp4" title="Walkthrough" data-duration="2:40"></video>
        <p id="temp:C:u1"><control><a href="https://acme.slack.com/team/U01ALICE">@U01ALICE</a></control></p>
        <p id="temp:C:c1" class="embedded-link"><a href="https://acme.slack.com/docs/T01/F01SPEC">Design Doc</a></p>
        <p id="temp:C:l1" class="embedded-link"><a href="https://acme.slack.com/lists/T01/F02TASKS">Launch Tasks</a></p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Launch Hub".into(), html);
    assert_eq!(doc.blocks.len(), 6);

    for editable in [true, false] {
        let media_opened = Rc::new(Cell::new(false));
        let profile_opened = Rc::new(Cell::new(false));
        let embed_opened = Rc::new(Cell::new(false));
        let edited = Rc::new(Cell::new(false));
        let doc_c = doc.clone();
        let (m, p, e, ed) = (
            media_opened.clone(),
            profile_opened.clone(),
            embed_opened.clone(),
            edited.clone(),
        );
        let (_root, cx) = cx.add_window_view(move |_, _| RichCanvasHost {
            doc: doc_c,
            editable,
            media_opened: m,
            profile_opened: p,
            embed_opened: e,
            edited: ed,
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        assert!(!media_opened.get());
        assert!(!profile_opened.get());
        assert!(!embed_opened.get());
        assert!(!edited.get());
    }
}

#[test]
fn inline_mentions_tokenizer_handles_user_channel_usergroup_broadcast_and_quip_controls() {
    let text = "Ping <@U01ALICE> and <control><a>@U02BOB</a></control> in <#C01ENG|eng> \
                or <control><a>#C02OPS</a></control> with <!subteam^S01DES|@design> \
                (@here, @channel, not dev@here.com)";
    let segments = parse_inline_canvas_segments(text);
    assert!(segments.contains(&CanvasInlineSegment::UserMention {
        user_id: "U01ALICE".into(),
        label: None,
    }));
    assert!(segments.contains(&CanvasInlineSegment::UserMention {
        user_id: "U02BOB".into(),
        label: None,
    }));
    assert!(segments.contains(&CanvasInlineSegment::ChannelMention {
        channel_id: "C01ENG".into(),
        name: Some("eng".into()),
    }));
    assert!(segments.contains(&CanvasInlineSegment::ChannelMention {
        channel_id: "C02OPS".into(),
        name: None,
    }));
    assert!(segments.contains(&CanvasInlineSegment::UsergroupMention {
        group_id: "S01DES".into(),
        handle: "design".into(),
    }));
    assert_eq!(
        segments
            .iter()
            .filter(|s| matches!(s, CanvasInlineSegment::BroadcastMention(_)))
            .count(),
        2
    );
    // Email address must stay plain text.
    assert!(segments.iter().any(|s| matches!(
        s,
        CanvasInlineSegment::Text(t) if t.contains("dev@here.com")
    )));

    // HTML export preserves inline Quip `<control>` mentions and mrkdwn mentions inside text blocks.
    let html = r#"<html><body>
        <h2>Review with <control><a href="https://acme.slack.com/team/U01ALICE">@U01ALICE</a></control></h2>
        <p>Discuss in <control><a href="https://acme.slack.com/archives/C01ENG">#eng</a></control> with <!subteam^S01DES|@design> and @here.</p>
        <table><tr><th>Owner</th><th>Channel</th></tr><tr><td><@U01ALICE></td><td><#C01ENG|eng></td></tr></table>
    </body></html>"#;
    let blocks = parse_canvas_html(html);
    assert_eq!(blocks.len(), 3);
    match &blocks[0] {
        CanvasBlock::Heading { text, .. } => {
            assert!(parse_inline_canvas_segments(text).contains(
                &CanvasInlineSegment::UserMention {
                    user_id: "U01ALICE".into(),
                    label: None,
                }
            ));
        }
        other => panic!("expected heading, got {other:?}"),
    }
    match &blocks[1] {
        CanvasBlock::Paragraph(text) => {
            let segs = parse_inline_canvas_segments(text);
            assert!(segs.contains(&CanvasInlineSegment::ChannelMention {
                channel_id: "C01ENG".into(),
                name: Some("eng".into()),
            }));
            assert!(segs.contains(&CanvasInlineSegment::UsergroupMention {
                group_id: "S01DES".into(),
                handle: "design".into(),
            }));
            assert!(segs.contains(&CanvasInlineSegment::BroadcastMention("here".into())));
        }
        other => panic!("expected paragraph, got {other:?}"),
    }
    match &blocks[2] {
        CanvasBlock::Table { rows, .. } => {
            assert_eq!(rows[0][0], "<@U01ALICE>");
            assert_eq!(rows[0][1], "<#C01ENG|eng>");
        }
        other => panic!("expected table, got {other:?}"),
    }
}

#[test]
fn threaded_comments_filtering_and_counts() {
    let threads = vec![
        CanvasCommentThread {
            root_ts: Ts::from("1700000100.000100"),
            author: Some(UserId::from("U01ALICE")),
            text: "Open thread".into(),
            reply_count: 1,
            replies: vec![CanvasCommentReply {
                ts: Ts::from("1700000101.000200"),
                author: Some(UserId::from("U02BOB")),
                text: "Looks good".into(),
            }],
            resolved: false,
        },
        CanvasCommentThread {
            root_ts: Ts::from("1700000050.000100"),
            author: Some(UserId::from("U03SAM")),
            text: "Already resolved".into(),
            reply_count: 0,
            replies: Vec::new(),
            resolved: true,
        },
    ];

    assert_eq!(comment_thread_counts(&threads), (2, 1, 1));
    assert_eq!(
        filter_comment_threads(&threads, CanvasCommentFilter::All).len(),
        2
    );
    let open = filter_comment_threads(&threads, CanvasCommentFilter::Open);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].text, "Open thread");
    assert_eq!(open[0].replies.len(), 1);

    let resolved = filter_comment_threads(&threads, CanvasCommentFilter::Resolved);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].text, "Already resolved");
}

#[test]
fn share_access_request_builder_general_access_and_server_rule_notices() {
    let (channels, users) = parse_share_targets("#C01ENG, @U01ALICE C01ENG invalid W02ENT");
    assert_eq!(channels, vec![ChannelId::from("C01ENG")]);
    assert_eq!(
        users,
        vec![UserId::from("U01ALICE"), UserId::from("W02ENT")]
    );

    let with_post = build_share_access_request(
        "C01ENG, U01ALICE",
        CanvasAccessLevel::Write,
        false,
        Some("https://acme.slack.com/docs/T01/F01"),
    )
    .expect("valid request");
    assert_eq!(with_post.access_level, CanvasAccessLevel::Write);
    assert_eq!(
        with_post.post_permalink.as_deref(),
        Some("https://acme.slack.com/docs/T01/F01")
    );

    let silent = build_share_access_request(
        "C01ENG",
        CanvasAccessLevel::Read,
        true,
        Some("https://acme.slack.com/docs/T01/F01"),
    )
    .expect("valid silent request");
    assert_eq!(silent.post_permalink, None);

    let owner = build_share_access_request("U01ALICE", CanvasAccessLevel::Owner, false, None)
        .expect("valid owner request");
    assert_eq!(owner.access_level, CanvasAccessLevel::Owner);
    assert_eq!(owner.post_permalink, None);

    assert!(build_share_access_request("   ", CanvasAccessLevel::Read, false, None).is_err());

    let meta_private = CanvasMeta {
        org_or_workspace_access: Some("private".into()),
        ..Default::default()
    };
    let (badge, desc) = general_access_summary(Some(&meta_private), None, true);
    assert_eq!(badge, "Invite only");
    assert!(desc.contains("limited to canvas owners"));

    let meta_write = CanvasMeta {
        org_or_workspace_access: Some("write".into()),
        ..Default::default()
    };
    let (badge_w, _) = general_access_summary(Some(&meta_write), None, false);
    assert_eq!(badge_w, "Workspace can edit");
}

#[test]
fn printable_html_export_escapes_content_and_respects_print_policy() {
    let mut doc = CanvasDoc::from_markdown(
        "Q4 <script>alert(1)</script> Plan".into(),
        "Live canvas".into(),
        "# Overview\n\nPing <@U01ALICE|Alice> in <#C01ENG|eng> @here\n\n- [x] Done\n- [ ] Todo\n\n> Quoted line\n\n```\nlet x = a < b;\n```\n\n| Col |\n| --- |\n| Val |\n\n![Arch diagram](https://files.slack.com/arch.png)",
    );
    doc.push_block(CanvasBlock::MediaEmbed {
        kind: MediaKind::Video,
        title: "walkthrough.mp4".into(),
        url: "https://files.slack.com/walkthrough.mp4".into(),
        file_id: Some("F01VID".into()),
        duration: Some("1:30".into()),
        mime: Some("video/mp4".into()),
    });

    let html = canvas_to_printable_html(&doc);
    assert!(html.contains("@media print"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("class=\"mention\">@Alice</span>"));
    assert!(html.contains("class=\"mention\">#eng</span>"));
    assert!(html.contains("class=\"mention broadcast\">@here</span>"));
    assert!(html.contains("<figcaption>Arch diagram</figcaption>"));
    assert!(html.contains("walkthrough.mp4"));
    assert!(html.contains("let x = a &lt; b;"));

    assert!(canvas_print_allowed(None));
    assert!(canvas_print_allowed(Some(&CanvasMeta {
        canvas_printing_enabled: true,
        ..Default::default()
    })));
    assert!(!canvas_print_allowed(Some(&CanvasMeta {
        canvas_printing_enabled: false,
        ..Default::default()
    })));
    assert_eq!(canvas_export_stem("Q4 Launch / Plan!"), "q4-launch-plan");

    let tmp_path = std::env::temp_dir().join("slackless-canvas-export-test.html");
    write_printable_html(&doc, &tmp_path).expect("write printable html");
    let written = std::fs::read_to_string(&tmp_path).expect("read printable html");
    assert!(written.contains("<!DOCTYPE html>"));
    let _ = std::fs::remove_file(&tmp_path);

    // OS subprocess helpers are safely disabled in `#[cfg(test)]`.
    assert!(trigger_canvas_print(&doc).is_err());
}

#[test]
fn image_description_alt_text_edit_and_embedded_files_extraction() {
    let mut doc = CanvasDoc::from_markdown(
        "Media Doc".into(),
        "Live".into(),
        "# Intro\n\n![Old caption](https://files.slack.com/pic.png)",
    );
    doc.push_block(CanvasBlock::MediaEmbed {
        kind: MediaKind::Audio,
        title: "standup.mp3".into(),
        url: "https://files.slack.com/standup.mp3".into(),
        file_id: Some("F01AUD".into()),
        duration: Some("0:45".into()),
        mime: Some("audio/mpeg".into()),
    });
    doc.push_block(CanvasBlock::DocEmbed {
        kind: CanvasEmbedKind::Canvas,
        file_id: "F02CAN".into(),
        title: "Sub-spec".into(),
        url: "https://acme.slack.com/docs/T01/F02CAN".into(),
    });

    let updated_md = doc
        .set_image_alt(1, "  System topology diagram  ".into())
        .expect("image block updated");
    assert_eq!(
        updated_md,
        "![System topology diagram](https://files.slack.com/pic.png)"
    );
    assert!(doc.set_image_alt(0, "Not an image".into()).is_none());

    let files = doc.embedded_files();
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].block_ix, 1);
    assert_eq!(files[0].kind_label, "Image");
    assert_eq!(files[0].title, "System topology diagram");
    assert_eq!(files[1].block_ix, 2);
    assert_eq!(files[1].kind_label, "Audio");
    assert_eq!(files[2].block_ix, 3);
    assert_eq!(files[2].kind_label, "Canvas");
    assert_eq!(files[2].file_id.as_deref(), Some("F02CAN"));
}

#[test]
fn keyboard_focus_regions_block_activation_and_section_actions_shortcut() {
    assert_eq!(
        cycle_region(CanvasFocusRegion::Header, true, true, true),
        CanvasFocusRegion::Outline
    );
    assert_eq!(
        cycle_region(CanvasFocusRegion::Outline, true, true, true),
        CanvasFocusRegion::Document
    );
    assert_eq!(
        cycle_region(CanvasFocusRegion::Document, true, true, true),
        CanvasFocusRegion::Comments
    );
    assert_eq!(
        cycle_region(CanvasFocusRegion::Comments, true, true, true),
        CanvasFocusRegion::Header
    );
    assert_eq!(
        cycle_region(CanvasFocusRegion::Header, false, false, false),
        CanvasFocusRegion::Document
    );

    assert_eq!(step_block(None, 1, 4), Some(0));
    assert_eq!(step_block(None, -1, 4), Some(3));
    assert_eq!(step_block(Some(0), -1, 4), Some(0));
    assert_eq!(step_block(Some(3), 1, 4), Some(3));
    assert_eq!(step_block(Some(1), 1, 4), Some(2));
    assert_eq!(step_block(None, 1, 0), None);

    let doc = CanvasDoc {
        title: "KB".into(),
        meta: "Live".into(),
        blocks: vec![
            CanvasBlock::Paragraph("Plain".into()),
            CanvasBlock::Checklist(vec![(true, "Done".into()), (false, "Next".into())]),
            CanvasBlock::MediaEmbed {
                kind: MediaKind::Video,
                title: "demo.mp4".into(),
                url: "https://files.slack.com/demo.mp4".into(),
                file_id: None,
                duration: None,
                mime: None,
            },
            CanvasBlock::DocEmbed {
                kind: CanvasEmbedKind::List,
                file_id: "F09LIST".into(),
                title: "Tasks".into(),
                url: "https://acme.slack.com/lists/T01/F09LIST".into(),
            },
            CanvasBlock::ProfileCard {
                user_id: "U01ALICE".into(),
                display_name: Some("Alice".into()),
                title: None,
                handle: None,
            },
        ],
        section_ids: vec![None; 5],
    };

    assert_eq!(activate_focused_block(&doc, Some(0)), None);
    assert_eq!(
        activate_focused_block(&doc, Some(1)),
        Some(CanvasActivation::ToggleChecklist {
            block_ix: 1,
            item_ix: 1,
        })
    );
    assert_eq!(
        activate_focused_block(&doc, Some(2)),
        Some(CanvasActivation::OpenMedia {
            block_ix: 2,
            kind: MediaKind::Video,
            url: "https://files.slack.com/demo.mp4".into(),
        })
    );
    assert_eq!(
        activate_focused_block(&doc, Some(3)),
        Some(CanvasActivation::OpenDocEmbed {
            block_ix: 3,
            kind: CanvasEmbedKind::List,
            file_id: "F09LIST".into(),
            url: "https://acme.slack.com/lists/T01/F09LIST".into(),
        })
    );
    assert_eq!(
        activate_focused_block(&doc, Some(4)),
        Some(CanvasActivation::OpenProfile {
            block_ix: 4,
            user_id: "U01ALICE".into(),
        })
    );

    let mut kb = CanvasKeyboardState::default();
    assert_eq!(toggle_section_actions_shortcut(&mut kb, 5), Some(0));
    assert_eq!(kb.region, CanvasFocusRegion::Document);
    assert_eq!(kb.focused_block, Some(0));
    assert_eq!(toggle_section_actions_shortcut(&mut kb, 5), None);
    assert_eq!(toggle_section_actions_shortcut(&mut kb, 0), None);
}

#[gpui::test]
fn gpui_canvas_renders_mentions_comments_share_export_updated_banner_and_keyboard_focus(
    cx: &mut gpui::TestAppContext,
) {
    struct FullCanvasHost {
        doc: CanvasDoc,
        meta: CanvasMeta,
        threads: Vec<CanvasCommentThread>,
        print_called: Rc<Cell<bool>>,
        delete_called: Rc<Cell<bool>>,
        channel_opened: Rc<Cell<bool>>,
    }
    impl Render for FullCanvasHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let p_flag = self.print_called.clone();
            let on_print: CanvasExportFn = Rc::new(move |_, _, _| p_flag.set(true));
            let del_flag = self.delete_called.clone();
            let on_del: CanvasDeleteFn = Rc::new(move |_, _| del_flag.set(true));
            let ch_flag = self.channel_opened.clone();
            let on_open_channel: CanvasOpenChannelFn = Rc::new(move |_, _, _| ch_flag.set(true));
            let channel_lookup: CanvasChannelLookupFn =
                Rc::new(|cid: &str| (cid == "C01ENG").then(|| "eng".to_owned()));
            let user_lookup: CanvasUserLookupFn = Rc::new(|uid: &str| {
                (uid == "U01ALICE").then(|| CanvasUserProfile {
                    user_id: "U01ALICE".into(),
                    display_name: "Alice Rivera".into(),
                    title: Some("Lead".into()),
                    handle: Some("alice".into()),
                })
            });
            let on_load_comments: CanvasCommentsLoadFn = Rc::new(|_, _| {});
            let on_post_comment: CanvasCommentPostFn = Rc::new(|_, _, _, _| {});
            let on_resolve_comment: CanvasCommentResolveFn = Rc::new(|_, _, _, _| {});
            let on_resolve_all: CanvasCommentResolveAllFn = Rc::new(|_, _| {});
            let on_set_access: CanvasAccessSetFn = Rc::new(|_: ShareAccessRequest, _, _| {});
            let on_delete_access: CanvasAccessDeleteFn = Rc::new(|_, _, _, _| {});
            let on_refresh: OpenBrowserFn = Rc::new(|_, _| {});
            let on_dismiss: OpenBrowserFn = Rc::new(|_, _| {});
            let on_edit: CanvasEditFn = Rc::new(|_, _, _| {});
            let loaded = Ok(self.doc.clone());

            live_canvas_view(
                "F01FULL",
                Some(&loaded),
                "",
                None,
                CanvasActions {
                    on_edit: Some(on_edit),
                    canvas_url: Some("https://acme.slack.com/docs/T01/F01FULL".into()),
                    user_lookup: Some(user_lookup),
                    channel_lookup: Some(channel_lookup),
                    on_open_channel: Some(on_open_channel),
                    meta: Some(self.meta.clone()),
                    comment_threads: Some(self.threads.clone()),
                    on_load_comments: Some(on_load_comments),
                    on_post_comment: Some(on_post_comment),
                    on_resolve_comment: Some(on_resolve_comment),
                    on_resolve_all_comments: Some(on_resolve_all),
                    on_set_access: Some(on_set_access),
                    on_delete_access: Some(on_delete_access),
                    on_delete_canvas: Some(on_del),
                    on_print_canvas: Some(on_print),
                    on_refresh_canvas: Some(on_refresh),
                    status_banner: Some((true, "restricted_action".into())),
                    updated_note: Some("Canvas updated with latest changes".into()),
                    on_dismiss_updated: Some(on_dismiss),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let doc = CanvasDoc::from_markdown(
        "Full Canvas".into(),
        "Live canvas".into(),
        "# Intro\n\nAsk <@U01ALICE> in <#C01ENG|eng> @here\n\n## Architecture\n\n![System diagram](https://files.slack.com/diag.png)",
    );
    let meta = CanvasMeta {
        file_id: "F01FULL".into(),
        title: "Full Canvas".into(),
        permalink: Some("https://acme.slack.com/docs/T01/F01FULL".into()),
        editable: true,
        access: Some("write".into()),
        org_or_workspace_access: Some("private".into()),
        canvas_printing_enabled: false,
        canvas_creator_id: Some(UserId::from("U01ALICE")),
        editors: vec![UserId::from("U02BOB")],
        quip_thread_id: Some("Q01".into()),
        comment_channel_id: ChannelId::from("C01FULL"),
    };
    let threads = vec![CanvasCommentThread {
        root_ts: Ts::from("1700000100.000100"),
        author: Some(UserId::from("U01ALICE")),
        text: "Please review section 2".into(),
        reply_count: 1,
        replies: vec![CanvasCommentReply {
            ts: Ts::from("1700000105.000200"),
            author: Some(UserId::from("U02BOB")),
            text: "Looks good!".into(),
        }],
        resolved: false,
    }];

    let print_called = Rc::new(Cell::new(false));
    let delete_called = Rc::new(Cell::new(false));
    let channel_opened = Rc::new(Cell::new(false));

    let (p, del, ch) = (
        print_called.clone(),
        delete_called.clone(),
        channel_opened.clone(),
    );
    let (_root, cx) = cx.add_window_view(move |_, _| FullCanvasHost {
        doc: doc.clone(),
        meta: meta.clone(),
        threads: threads.clone(),
        print_called: p,
        delete_called: del,
        channel_opened: ch,
    });

    cx.update(|window, cx| {
        let _ = window.draw(cx);
        // Exercise focus region cycling (`F-COLLAB-194`).
        let next = cycle_canvas_focus_region("F01FULL", true, true, window, cx);
        assert_eq!(next, CanvasFocusRegion::Outline);
        let next2 = cycle_canvas_focus_region("F01FULL", true, true, window, cx);
        assert_eq!(next2, CanvasFocusRegion::Document);
        // Open Comments drawer & draw.
        crate::canvas::mutate_ui(
            "F01FULL",
            |s| {
                s.comments_open = true;
                s.files_strip_open = true;
                s.keyboard.section_menu_block = Some(0);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
        // Switch to Share & Access panel & confirm delete bar & draw.
        crate::canvas::mutate_ui(
            "F01FULL",
            |s| {
                s.comments_open = false;
                s.share_open = true;
                s.confirm_delete = true;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    cx.run_until_parked();

    assert!(!print_called.get());
    assert!(!delete_called.get());
    assert!(!channel_opened.get());

    // `clear_ui_store` drops cached per-canvas UI state cleanly (called on workspace switch).
    cx.update(|_, cx| {
        assert!(crate::canvas::ui_state("F01FULL", cx).share_open);
        crate::canvas::clear_ui_store(cx);
        assert!(!crate::canvas::ui_state("F01FULL", cx).share_open);
    });
}

#[gpui::test]
fn canvas_editor_slash_palette_save_and_error_states_update_doc_and_emit_edit_op(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Context, Render, Window};
    use gpui_kit::component::input::TextareaState;
    use std::cell::RefCell;

    struct EditorHost {
        doc: CanvasDoc,
        meta: CanvasMeta,
        editor: gpui::Entity<TextareaState>,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        show_error: bool,
    }
    impl Render for EditorHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let edits = self.edits.clone();
            let actions = CanvasActions {
                meta: Some(self.meta.clone()),
                on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                on_upload_file: Some(Rc::new(|_, _, _| {})),
                open_browser: Some(Rc::new(|_, _| {})),
                ..Default::default()
            };
            if self.show_error {
                let err: Result<CanvasDoc, String> = Err("access_denied".into());
                return live_canvas_view("F01ED", Some(&err), "", None, actions, cx);
            }
            let ok = Ok(self.doc.clone());
            live_canvas_view("F01ED", Some(&ok), "", None, actions, cx)
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let doc = CanvasDoc::from_markdown(
        "Design Spec".into(),
        "Live".into(),
        "# Design Spec\n\n- [ ] Write tests\n\n```rust\nfn ok() {}\n```\n\n> Ship fast\n\n| A | B |\n|---|---|\n| 1 | 2 |",
    );
    let meta = CanvasMeta {
        file_id: "F01ED".into(),
        title: "Design Spec".into(),
        editable: true,
        access: Some("write".into()),
        ..Default::default()
    };
    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let edits_in = edits.clone();
    let host_slot: Rc<RefCell<Option<gpui::Entity<EditorHost>>>> = Rc::new(RefCell::new(None));
    let host_slot_in = host_slot.clone();
    let win = cx.add_window(move |window, cx| {
        let editor = cx.new(|cx| {
            let mut st = TextareaState::new(window, cx);
            st.set_value("# Design Spec\n\n/tab", window, cx);
            st
        });
        let host = cx.new(|_| EditorHost {
            doc: doc.clone(),
            meta: meta.clone(),
            editor,
            edits: edits_in,
            show_error: false,
        });
        *host_slot_in.borrow_mut() = Some(host.clone());
        gpui_kit::base::Root::new(host, window, cx)
    });
    let host = host_slot.borrow_mut().take().expect("mounted EditorHost");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Enter edit mode with emoji popover + slash palette open and verify Save emits CanvasEditOp::Replace.
    vcx.update(|window, cx| {
        let ed = host.read(cx).editor.clone();
        crate::canvas::editor::push_undo_and_set(
            "F01ED",
            &ed,
            "# Old".into(),
            "# Design Spec\n\nUpdated body /tab".into(),
            None,
            window,
            cx,
        );
        crate::canvas::mutate_ui(
            "F01ED",
            |s| {
                s.editing = true;
                s.editor = Some(ed);
                s.emoji_popover_open = true;
                s.slash_menu_open = true;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("canvas-emoji-close-F01ED").is_some(),
        "emoji popover must render when emoji_popover_open is true"
    );
    assert!(
        vcx.debug_bounds("canvas-slash-close-F01ED").is_some(),
        "slash command palette must render when slash_menu_open is true"
    );
    assert!(
        vcx.debug_bounds("canvas-error").is_none(),
        "error fallback must stay hidden while editing a loaded canvas"
    );
    let save_pt = vcx
        .debug_bounds("canvas-save-btn")
        .expect("Save changes button must render in canvas editor")
        .center();
    vcx.simulate_click(save_pt, gpui::Modifiers::default());
    vcx.run_until_parked();

    let recorded = edits.borrow();
    assert_eq!(recorded.len(), 1, "Save changes must emit one CanvasEditOp");
    assert!(
        matches!(&recorded[0], CanvasEditOp::Replace { markdown, .. } if markdown.contains("Updated body")),
        "expected Replace with edited markdown, got {:?}",
        recorded[0]
    );
    drop(recorded);

    // 2. Render error fallback state: shows canvas-error + browser fallback button and hides editor.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.show_error = true;
            cx.notify();
        });
        let _ = window.draw(cx);
        assert!(!crate::canvas::ui_state("F01ED", cx).editing);
    });
    assert!(
        vcx.debug_bounds("canvas-error").is_some(),
        "error state must render canvas-error container"
    );
    assert!(
        vcx.debug_bounds("canvas-err-browser").is_some(),
        "error state with open_browser handler must render Open in browser button"
    );
    assert!(
        vcx.debug_bounds("canvas-save-btn").is_none(),
        "error state must not render editor Save button"
    );
    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_header_comments_sections_checklist_keyboard_and_delete_flows_emit_callbacks(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Modifiers, Render, Window};
    use std::cell::RefCell;

    type PostedComments = Rc<RefCell<Vec<(String, Option<Ts>)>>>;
    struct InteractiveCanvasHost {
        meta: CanvasMeta,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        posted_comments: PostedComments,
        resolved: Rc<RefCell<Vec<(Ts, bool)>>>,
        deleted: Rc<std::cell::Cell<bool>>,
    }
    impl Render for InteractiveCanvasHost {
        fn render(
            &mut self,
            _window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let edits = self.edits.clone();
            let posted = self.posted_comments.clone();
            let resolved = self.resolved.clone();
            let deleted = self.deleted.clone();
            let actions = CanvasActions {
                meta: Some(self.meta.clone()),
                on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                on_upload_file: Some(Rc::new(|on_done, window, cx| {
                    on_done(
                        UploadedCanvasFile {
                            filename: "diagram.png".into(),
                            url: "https://files.slack.com/files/diagram.png".into(),
                        },
                        window,
                        cx,
                    );
                })),
                on_load_comments: Some(Rc::new(|_, _| {})),
                on_post_comment: Some(Rc::new(move |text, ts, _, _| {
                    posted.borrow_mut().push((text, ts));
                })),
                on_resolve_comment: Some(Rc::new(move |ts, res, _, _| {
                    resolved.borrow_mut().push((ts, res));
                })),
                on_delete_canvas: Some(Rc::new(move |_, _| deleted.set(true))),
                ..Default::default()
            };
            canvas_view("", None, actions, cx)
        }
    }

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut doc = CanvasDoc::from_markdown(
        "Runbook".into(),
        "Sample".into(),
        "# Runbook\n\n- [ ] Verify alerts\n\nSecond paragraph.",
    );
    doc.section_ids = vec![
        Some("temp:C:h1".into()),
        Some("temp:C:chk".into()),
        Some("temp:C:p2".into()),
    ];
    let meta = CanvasMeta {
        file_id: "F0RUN".into(),
        title: "Runbook".into(),
        editable: true,
        access: Some("write".into()),
        ..Default::default()
    };

    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let posted: PostedComments = Rc::new(RefCell::new(Vec::new()));
    let resolved: Rc<RefCell<Vec<(Ts, bool)>>> = Rc::new(RefCell::new(Vec::new()));
    let deleted = Rc::new(std::cell::Cell::new(false));

    let (e_in, p_in, r_in, d_in) = (
        edits.clone(),
        posted.clone(),
        resolved.clone(),
        deleted.clone(),
    );
    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(1400.)),
        move |window, cx| {
            let host = cx.new(|_| InteractiveCanvasHost {
                meta,
                edits: e_in,
                posted_comments: p_in,
                resolved: r_in,
                deleted: d_in,
            });
            crate::canvas::mutate_ui("fixture", |s| s.local_doc = Some(doc.clone()), window, cx);
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Header Edit toggle opens and closes editor cleanly.
    let edit_pt = vcx
        .debug_bounds("canvas-edit-toggle-fixture")
        .expect("edit toggle button")
        .center();
    vcx.simulate_click(edit_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(vcx.read(|cx| crate::canvas::ui_state("fixture", cx).editing));
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let preview_pt = vcx
        .debug_bounds("canvas-edit-toggle-fixture")
        .expect("preview toggle button")
        .center();
    vcx.simulate_click(preview_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| crate::canvas::ui_state("fixture", cx).editing));
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 2. Header Upload file inserts image markdown via InsertAtEnd callback.
    let upload_pt = vcx
        .debug_bounds("canvas-header-upload-fixture")
        .expect("upload file button")
        .center();
    vcx.simulate_click(upload_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        edits.borrow().iter().any(|op| matches!(
            op,
            CanvasEditOp::InsertAtEnd { markdown } if markdown.contains("diagram.png")
        )),
        "header upload must emit InsertAtEnd with uploaded image markdown, got: {:?}",
        *edits.borrow()
    );

    // 3. Checklist add-item flow opens input, submits item, and emits section Replace edit.
    let add_chk_pt = vcx
        .debug_bounds("canvas-chk-add-fixture-1")
        .expect("add checklist item button")
        .center();
    vcx.simulate_click(add_chk_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let inp = crate::canvas::ui_state("fixture", cx)
            .checklist_add_input
            .expect("checklist input created");
        inp.update(cx, |s, cx| s.set_value("Page on-call", window, cx));
        let _ = window.draw(cx);
    });
    let save_chk_pt = vcx
        .debug_bounds("canvas-chk-save-fixture-1")
        .expect("save checklist item button")
        .center();
    vcx.simulate_click(save_chk_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        edits.borrow().iter().any(|op| matches!(
            op,
            CanvasEditOp::Replace { markdown, .. } if markdown.contains("Page on-call")
        )),
        "saving checklist item must emit Replace containing new item"
    );

    // 4. Inline keyboard section actions bar: Copy -> clipboard, Duplicate -> edits.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "fixture",
            |s| {
                s.keyboard.region = CanvasFocusRegion::Document;
                s.keyboard.focused_block = Some(0);
                s.keyboard.section_menu_block = Some(0);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let sec_copy = vcx
        .debug_bounds("canvas-kb-sec-copy-fixture-0")
        .expect("section copy button")
        .center();
    vcx.simulate_click(sec_copy, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| cx.read_from_clipboard().and_then(|c| c.text()))
            .as_deref(),
        Some("# Runbook")
    );
    let edits_before = edits.borrow().len();
    let sec_dup = vcx
        .debug_bounds("canvas-kb-sec-dup-fixture-0")
        .expect("section duplicate button")
        .center();
    vcx.simulate_click(sec_dup, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        edits.borrow().len() > edits_before,
        "section Duplicate must emit a canvas edit op"
    );

    // 5. Comments drawer: click Comments toggle, post a new thread, reply to thread 0, resolve it.
    let cmt_btn = vcx
        .debug_bounds("canvas-comments-fixture")
        .expect("comments toggle button")
        .center();
    vcx.simulate_click(cmt_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let st = crate::canvas::ui_state("fixture", cx);
        assert!(st.comments_open);
        let inp = st.comment_input.expect("comment composer created");
        inp.update(cx, |s, cx| s.set_value("Looks solid", window, cx));
        let _ = window.draw(cx);
    });
    let post_pt = vcx
        .debug_bounds("canvas-comment-post-fixture")
        .expect("post comment button")
        .center();
    vcx.simulate_click(post_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        posted
            .borrow()
            .iter()
            .any(|(t, ts)| t == "Looks solid" && ts.is_none()),
        "posting comment must invoke on_post_comment"
    );

    let reply_open = vcx
        .debug_bounds("canvas-cmt-reply-btn-fixture-0")
        .expect("reply button on first comment thread")
        .center();
    vcx.simulate_click(reply_open, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let inp = crate::canvas::ui_state("fixture", cx)
            .reply_input
            .expect("reply input created");
        inp.update(cx, |s, cx| s.set_value("Agreed", window, cx));
        let _ = window.draw(cx);
    });
    let reply_send = vcx
        .debug_bounds("canvas-cmt-reply-send-fixture-0")
        .expect("send reply button")
        .center();
    vcx.simulate_click(reply_send, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        posted
            .borrow()
            .iter()
            .any(|(t, ts)| t == "Agreed" && ts.is_some()),
        "sending reply must invoke on_post_comment with thread_ts"
    );

    let resolve_pt = vcx
        .debug_bounds("canvas-cmt-res-btn-fixture-0")
        .expect("resolve comment button")
        .center();
    vcx.simulate_click(resolve_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(resolved.borrow().len(), 1);
    assert!(resolved.borrow()[0].1);

    // 6. Delete confirmation -> deleted state -> Restore sample canvas.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui("fixture", |s| s.confirm_delete = true, window, cx);
        let _ = window.draw(cx);
    });
    let del_pt = vcx
        .debug_bounds("canvas-del-confirm-fixture")
        .expect("delete permanently button")
        .center();
    vcx.simulate_click(del_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        deleted.get(),
        "confirming delete must invoke on_delete_canvas"
    );
    assert!(vcx.read(|cx| crate::canvas::ui_state("fixture", cx).deleted));

    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let restore_pt = vcx
        .debug_bounds("canvas-restore-fixture")
        .expect("restore sample canvas button")
        .center();
    vcx.simulate_click(restore_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| crate::canvas::ui_state("fixture", cx).deleted));

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_keyboard_navigation_inline_section_actions_and_rich_blocks_emit_edit_ops(
    cx: &mut gpui::TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{AppContext as _, Modifiers, ParentElement as _, Styled as _};
    use gpui_kit::component::Root;
    use slackless_core::api::CanvasEditOp;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let rich_html = r#"<html><body>
        <h1 id="temp:C:h1">Launch Runbook</h1>
        <p id="temp:C:p1">Primary rollout summary with details.</p>
        <blockquote id="temp:C:q1">Always verify canary metrics before ramp.</blockquote>
        <pre id="temp:C:c1"><code>cargo test --workspace</code></pre>
        <hr id="temp:C:d1" />
        <ul id="temp:C:cl1" class="checklist"><li data-checked="false">Verify dashboards</li></ul>
        <table id="temp:C:t1"><tr><th>Step</th><th>Owner</th></tr><tr><td>Cut tag</td><td>Alice</td></tr></table>
        <p id="temp:C:e1" class="embedded-link"><a href="https://acme.slack.com/docs/T01/F09SPEC">Architecture Spec</a></p>
        <p id="temp:C:m1"><img src="https://files.slack.com/diagram.png" alt="Diagram" /></p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Launch Runbook".into(), rich_html);
    assert!(doc.blocks.len() >= 8);

    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let edits_cb = edits.clone();

    struct RichCanvasHost {
        doc: CanvasDoc,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        search: gpui::Entity<gpui_kit::component::input::TextareaState>,
    }
    impl gpui::Render for RichCanvasHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let edits_ref = self.edits.clone();
            let actions = crate::canvas::CanvasActions {
                on_edit: Some(Rc::new(move |op, _, _| {
                    edits_ref.borrow_mut().push(op);
                })),
                ..Default::default()
            };
            let state = crate::canvas::ui_state("rich-kb", cx);
            let active = state.local_doc.as_ref().unwrap_or(&self.doc);
            gpui::div()
                .size_full()
                .child(crate::canvas::render_popout_canvas(
                    "rich-kb",
                    active,
                    "",
                    Some(&self.search),
                    actions,
                    true,
                    cx,
                ))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(900.)),
        move |window, cx| {
            let search = cx.new(|cx| gpui_kit::component::input::TextareaState::new(window, cx));
            let host = cx.new(|_| RichCanvasHost {
                doc,
                edits: edits_cb,
                search,
            });
            Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Open inline section actions bar on block 1 via keyboard state -> assert Up/Down/Dup/Del render.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "rich-kb",
            |s| {
                s.reader_mode = false;
                s.keyboard.region = crate::canvas::keyboard::CanvasFocusRegion::Document;
                s.keyboard.focused_block = Some(1);
                s.keyboard.section_menu_block = Some(1);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("canvas-kb-sec-up-rich-kb-1").is_some());
    assert!(vcx.debug_bounds("canvas-kb-sec-dn-rich-kb-1").is_some());
    assert!(vcx.debug_bounds("canvas-kb-sec-dup-rich-kb-1").is_some());
    assert!(vcx.debug_bounds("canvas-kb-sec-del-rich-kb-1").is_some());

    // 2. Click Move down, Move up, Duplicate, and Delete -> each must emit a CanvasEditOp.
    for sel in [
        "canvas-kb-sec-dn-rich-kb-1",
        "canvas-kb-sec-dup-rich-kb-1",
        "canvas-kb-sec-del-rich-kb-1",
    ] {
        let before = edits.borrow().len();
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("section action button {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            crate::canvas::mutate_ui(
                "rich-kb",
                |s| {
                    s.keyboard.section_menu_block = Some(1);
                },
                window,
                cx,
            );
            let _ = window.draw(cx);
        });
        assert!(
            edits.borrow().len() > before,
            "clicking {sel} must emit a CanvasEditOp"
        );
    }

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_keyboard_f6_navigation_overflow_menu_find_bar_and_outline_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Modifiers, ParentElement as _, Styled as _};
    use gpui_kit::base::Root;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let html = r#"<html><body>
        <h1 id="temp:C:h1">Deployment Checklist</h1>
        <h2 id="temp:C:h2">Pre-flight</h2>
        <ul id="temp:C:cl1" class="checklist"><li data-checked="false">Run tests</li></ul>
        <p id="temp:C:p1">Verify metrics after deploy.</p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Deployment Checklist".into(), html);
    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let edits_cb = edits.clone();

    struct KbCanvasHost {
        doc: CanvasDoc,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        search: gpui::Entity<gpui_kit::component::input::TextareaState>,
    }
    impl gpui::Render for KbCanvasHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let edits_ref = self.edits.clone();
            let actions = crate::canvas::CanvasActions {
                on_edit: Some(Rc::new(move |op, _, _| {
                    edits_ref.borrow_mut().push(op);
                })),
                on_delete_canvas: Some(Rc::new(|_, _| {})),
                ..Default::default()
            };
            let state = crate::canvas::ui_state("kb-nav", cx);
            let active = state.local_doc.as_ref().unwrap_or(&self.doc);
            let query = self.search.read(cx).value().to_string();
            gpui::div()
                .size_full()
                .child(crate::canvas::render_popout_canvas(
                    "kb-nav",
                    active,
                    &query,
                    Some(&self.search),
                    actions,
                    true,
                    cx,
                ))
        }
    }

    let search_slot: Rc<RefCell<Option<gpui::Entity<gpui_kit::component::input::TextareaState>>>> =
        Rc::new(RefCell::new(None));
    let s_in = search_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(900.)),
        move |window, cx| {
            let search = cx.new(|cx| gpui_kit::component::input::TextareaState::new(window, cx));
            *s_in.borrow_mut() = Some(search.clone());
            let host = cx.new(|_| KbCanvasHost {
                doc,
                edits: edits_cb,
                search,
            });
            Root::new(host, window, cx)
        },
    );
    let search = search_slot.borrow_mut().take().expect("search state");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Outline click populates search query; Find Clear button clears it.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui("kb-nav", |s| s.reader_mode = false, window, cx);
        let _ = window.draw(cx);
    });
    let out_pt = vcx
        .debug_bounds("canvas-outline-1")
        .expect("outline item 1")
        .center();
    vcx.simulate_click(out_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert_eq!(search.read(cx).value(), "Pre-flight");
        let _ = window.draw(cx);
    });
    let clear_pt = vcx
        .debug_bounds("canvas-find-clear")
        .expect("find clear button")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| search.read(cx).value()), "");

    // 2. Overflow menu button & section actions dropdown menu build and open cleanly.
    for sel in ["canvas-more-menu-kb-nav", "canvas-sec-actions-kb-nav-2"] {
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("canvas menu button {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    // 3. Keyboard navigation: dismiss any open popup menu, attach & focus canvas focus_handle ->
    //    F6/Down/'.'/Escape/Enter exercise build_canvas_key_handler end to end.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        window.activate_window();
        let fh = cx.focus_handle();
        let fh_clone = fh.clone();
        crate::canvas::mutate_ui(
            "kb-nav",
            move |s| {
                s.focus_handle = Some(fh_clone);
                s.keyboard.region = crate::canvas::keyboard::CanvasFocusRegion::Document;
                s.keyboard.focused_block = Some(1);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
        fh.focus(window, cx);
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("kb-nav", cx).keyboard.focused_block),
        Some(2),
        "Down arrow must advance focused_block to checklist block 2"
    );
    vcx.simulate_keystrokes(".");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("kb-nav", cx)
            .keyboard
            .section_menu_block),
        Some(2),
        "'.' shortcut must open section actions on focused block"
    );
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("kb-nav", cx)
            .keyboard
            .section_menu_block),
        None,
        "Escape must close section actions"
    );
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        !edits.borrow().is_empty(),
        "Enter on focused checklist block must toggle item and emit CanvasEditOp"
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_share_panel_section_actions_and_checklist_edits_emit_callbacks(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::Modifiers;
    use gpui_kit::AppContext as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let doc = CanvasDoc::from_html(
        "Share & Sections".into(),
        "<html><body><h1>Title</h1><p>First section</p><p>Second section</p><ul class=\"checklist\"><li data-checked=\"false\">Item one</li></ul></body></html>",
    );
    let edits: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let edits_cb = edits.clone();
    let access_reqs: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let acc_cb = access_reqs.clone();

    struct ShareSecHost {
        doc: CanvasDoc,
        fixture_mode: bool,
        edits_cb: Rc<RefCell<Vec<String>>>,
        acc_cb: Rc<RefCell<Vec<String>>>,
    }
    impl gpui::Render for ShareSecHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let e_ref = self.edits_cb.clone();
            let a_ref = self.acc_cb.clone();
            let actions = crate::canvas::CanvasActions {
                canvas_url: Some("https://slack.test/docs/T1/F0SHR".into()),
                on_edit: Some(Rc::new(move |op, _, _| {
                    e_ref.borrow_mut().push(format!("{op:?}"));
                })),
                on_set_access: Some(Rc::new(move |req, _, _| {
                    a_ref.borrow_mut().push(format!(
                        "{}:{}+{}",
                        req.access_level.as_str(),
                        req.channel_ids.len(),
                        req.user_ids.len()
                    ));
                })),
                ..Default::default()
            };
            if self.fixture_mode {
                crate::canvas::canvas_view("", None, actions, cx)
            } else {
                let res: Result<CanvasDoc, String> = Ok(self.doc.clone());
                crate::canvas::live_canvas_view("fixture", Some(&res), "", None, actions, cx)
            }
        }
    }

    let host_slot: Rc<RefCell<Option<gpui::Entity<ShareSecHost>>>> = Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(1100.)),
        move |window, cx| {
            let host = cx.new(|_| ShareSecHost {
                doc,
                fixture_mode: false,
                edits_cb,
                acc_cb,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::component::Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Open Share panel in fixture mode: submit empty (error status), submit valid channel + user
    //    (fires on_set_access & updates local editors), click general access & limit sharing toggles.
    vcx.update(|window, cx| {
        let inp = cx.new(|cx| gpui_kit::component::input::TextareaState::new(window, cx));
        crate::canvas::mutate_ui(
            "fixture",
            |s| {
                s.share_open = true;
                s.share_target_input = Some(inp);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let submit_pt = vcx
        .debug_bounds("canvas-share-submit-fixture")
        .expect("canvas share submit button")
        .center();
    vcx.simulate_click(submit_pt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| crate::canvas::ui_state("fixture", cx)
            .share_status
            .as_ref()
            .is_some_and(|(is_err, _)| *is_err)),
        "submitting empty share target must set error share_status"
    );

    vcx.update(|window, cx| {
        if let Some(inp) = crate::canvas::ui_state("fixture", cx).share_target_input {
            inp.update(cx, |st, cx| st.set_value("C0GEN, U0ALICE", window, cx));
        }
        let _ = window.draw(cx);
    });
    let submit_pt2 = vcx
        .debug_bounds("canvas-share-submit-fixture")
        .expect("canvas share submit button after status banner")
        .center();
    vcx.simulate_click(submit_pt2, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        access_reqs.borrow().iter().any(|s| s.ends_with(":1+1")),
        "submitting C0GEN, U0ALICE must invoke on_set_access with 1 channel + 1 user, got {:?}",
        access_reqs.borrow()
    );
    // Switch to fixture canvas_view where general access & limit-sharing toggles are interactive.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.fixture_mode = true;
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    let gen_view = vcx
        .debug_bounds("canvas-gen-fixture-view")
        .expect("Workspace can view button")
        .center();
    vcx.simulate_click(gen_view, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let limit_pt = vcx
        .debug_bounds("canvas-limit-share-fixture")
        .expect("limit sharing checkbox")
        .center();
    vcx.simulate_click(limit_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("fixture", cx).share_general_access),
        "read"
    );
    assert!(vcx.read(|cx| crate::canvas::ui_state("fixture", cx).share_limit_sharing));

    // 2. Switch back to live_canvas_view and click Copy link, Move up/down, Duplicate, Delete.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.fixture_mode = false;
            cx.notify();
        });
        crate::canvas::mutate_ui(
            "fixture",
            |s| {
                s.share_open = false;
                s.keyboard.section_menu_block = Some(2);
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let copy_sec = vcx
        .debug_bounds("canvas-kb-sec-copy-fixture-2")
        .expect("section copy link button")
        .center();
    vcx.simulate_click(copy_sec, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            cx.read_from_clipboard()
                .and_then(|c| c.text())
                .is_some_and(|t| t.contains("Second section")),
            "clicking section copy button must write section markdown to clipboard"
        );
    });
    for sel in [
        "canvas-kb-sec-up-fixture-2",
        "canvas-kb-sec-dn-fixture-2",
        "canvas-kb-sec-dup-fixture-2",
        "canvas-kb-sec-del-fixture-2",
    ] {
        vcx.update(|window, cx| {
            crate::canvas::mutate_ui(
                "fixture",
                |s| s.keyboard.section_menu_block = Some(2),
                window,
                cx,
            );
            let _ = window.draw(cx);
        });
        let pt = vcx
            .debug_bounds(sel)
            .unwrap_or_else(|| panic!("section action {sel} must render"))
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    assert!(
        edits.borrow().len() >= 4,
        "section up/down/dup/del must emit CanvasEditOps, got {:?}",
        edits.borrow()
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_editor_toolbars_emoji_slash_and_undo_redo_transform_markdown(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Modifiers};
    use gpui_kit::VisualTestContext;
    use gpui_kit::component::input::TextareaState;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    struct EditorHost {
        doc: CanvasDoc,
    }
    impl Render for EditorHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let loaded = Ok(self.doc.clone());
            let on_edit: CanvasEditFn = Rc::new(|_, _, _| {});
            live_canvas_view(
                "F0EDIT",
                Some(&loaded),
                "",
                None,
                CanvasActions {
                    on_edit: Some(on_edit),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let doc = CanvasDoc::from_markdown(
        "Editor Doc".into(),
        "Live".into(),
        "First line\nSecond line",
    );
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(1200.)),
        move |window, cx| {
            let view = cx.new(|_| EditorHost { doc });
            gpui_kit::base::Root::new(view, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // Mount an active TextareaState in canvas UI store so the full editor toolbars render.
    let editor = vcx.update(|window, cx| {
        let ed = cx.new(|cx| {
            let mut st = TextareaState::new(window, cx);
            st.set_value("hello\nworld".to_owned(), window, cx);
            st
        });
        crate::canvas::mutate_ui(
            "F0EDIT",
            |s| {
                s.editing = true;
                s.editor = Some(ed.clone());
                s.undo_stack = vec!["hello\nworld".to_owned()];
                s.redo_stack.clear();
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
        ed
    });

    // 1. Inline formatting toolbar buttons transform markdown and push undo history.
    for (suffix, expected_substr) in [
        ("bold", "**"),
        ("italic", "*"),
        ("strike", "~~"),
        ("code", "`"),
        ("link", "]("),
    ] {
        let sel: &'static str = Box::leak(format!("canvas-inl-F0EDIT-{suffix}").into_boxed_str());
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                editor.read(cx).value().contains(expected_substr),
                "inline button {suffix} must insert `{expected_substr}` into {:?}",
                editor.read(cx).value()
            );
        });
    }

    // 2. Undo reverts the latest formatting change and Redo restores it.
    let before_undo = vcx.read(|cx| editor.read(cx).value().to_string());
    let undo_pt = vcx
        .debug_bounds("canvas-undo-F0EDIT")
        .expect("undo button")
        .center();
    vcx.simulate_click(undo_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_ne!(
            editor.read(cx).value().as_ref(),
            before_undo.as_str(),
            "Undo must restore previous markdown snapshot"
        );
    });
    let redo_pt = vcx
        .debug_bounds("canvas-redo-F0EDIT")
        .expect("redo button")
        .center();
    vcx.simulate_click(redo_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            editor.read(cx).value().as_ref(),
            before_undo.as_str(),
            "Redo must reapply undone markdown snapshot"
        );
    });

    // 3. Block toolbar: heading, table + row + col, line-up/line-down transform editor text.
    vcx.update(|window, cx| {
        editor.update(cx, |st, cx| {
            st.set_value("Alpha\nBeta".to_owned(), window, cx);
        });
        let _ = window.draw(cx);
    });
    for suffix in ["heading", "table"] {
        let sel: &'static str = Box::leak(format!("canvas-blk-F0EDIT-{suffix}").into_boxed_str());
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }
    assert!(
        vcx.read(|cx| editor.read(cx).value().contains("| Column 1 |")),
        "Table button must insert a markdown table"
    );
    for sel in [
        "canvas-tbl-row-F0EDIT",
        "canvas-tbl-col-F0EDIT",
        "canvas-line-up-F0EDIT",
        "canvas-line-down-F0EDIT",
    ] {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }
    assert!(
        vcx.read(|cx| editor.read(cx).value().contains("| Column 4 |")),
        "+ Col button must add Column 4 to the markdown table"
    );

    // 4. Emoji popover opens, inserts a quick emoji, and closes; Slash palette opens & inserts divider.
    let emoji_btn = vcx
        .debug_bounds("canvas-emoji-btn-F0EDIT")
        .expect("emoji popover toggle")
        .center();
    vcx.simulate_click(emoji_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let pick_pt = vcx
        .debug_bounds("canvas-pick-emoji-F0EDIT-thumbsup")
        .expect("thumbsup emoji button")
        .center();
    vcx.simulate_click(pick_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            !crate::canvas::ui_state("F0EDIT", cx).emoji_popover_open,
            "picking an emoji must close the emoji popover"
        );
    });

    let slash_btn = vcx
        .debug_bounds("canvas-slash-btn-F0EDIT")
        .expect("slash insert toggle")
        .center();
    vcx.simulate_click(slash_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let slash_item = vcx
        .debug_bounds("canvas-slash-item-F0EDIT-divider")
        .expect("slash divider item")
        .center();
    vcx.simulate_click(slash_item, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(
            editor.read(cx).value().contains("---"),
            "clicking divider in slash palette must insert `---`"
        );
        assert!(!crate::canvas::ui_state("F0EDIT", cx).slash_menu_open);
    });

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_comments_drawer_resolve_all_cancel_filters_and_empty_states_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Modifiers};
    use gpui_kit::VisualTestContext;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    struct CommentsHost {
        doc: CanvasDoc,
        threads: Vec<CanvasCommentThread>,
        resolved_all: Rc<Cell<usize>>,
    }
    impl Render for CommentsHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let loaded = Ok(self.doc.clone());
            let ra = self.resolved_all.clone();
            live_canvas_view(
                "F0CMTD",
                Some(&loaded),
                "",
                None,
                CanvasActions {
                    comment_threads: Some(self.threads.clone()),
                    on_resolve_all_comments: Some(Rc::new(move |_, _| ra.set(ra.get() + 1))),
                    on_post_comment: Some(Rc::new(|_, _, _, _| {})),
                    on_resolve_comment: Some(Rc::new(|_, _, _, _| {})),
                    status_banner: Some((false, "Saved comment".into())),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let doc = CanvasDoc::from_markdown(
        "Review Doc".into(),
        "Live".into(),
        "# Plan\n\n> Quoted note\n\n- [x] Done item\n- [ ] Open item\n\n```rust\nfn ok() {}\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n---",
    );
    let resolved_all = Rc::new(Cell::new(0usize));
    let ra_in = resolved_all.clone();
    let host_slot = Rc::new(std::cell::RefCell::new(None));
    let host_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1100.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| CommentsHost {
                doc,
                threads: vec![
                    CanvasCommentThread {
                        root_ts: "1700001.1".into(),
                        author: Some("U01".into()),
                        text: "Looks good :rocket:".into(),
                        resolved: false,
                        reply_count: 1,
                        replies: vec![CanvasCommentReply {
                            ts: "1700001.2".into(),
                            author: Some("U02".into()),
                            text: "Agreed".into(),
                        }],
                    },
                    CanvasCommentThread {
                        root_ts: "1700002.1".into(),
                        author: Some("U02".into()),
                        text: "Old note".into(),
                        resolved: true,
                        reply_count: 0,
                        replies: Vec::new(),
                    },
                ],
                resolved_all: ra_in,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("CommentsHost");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);

    // Open comments drawer -> click Resolve all -> Cancel -> check confirm flag resets.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "F0CMTD",
            |s| {
                s.comments_open = true;
                s.comment_filter = CanvasCommentFilter::All;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let res_all = vcx
        .debug_bounds("canvas-cmt-resall-F0CMTD")
        .expect("Resolve all button")
        .center();
    vcx.simulate_click(res_all, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(crate::canvas::ui_state("F0CMTD", cx).confirm_resolve_all);
    });
    let res_no = vcx
        .debug_bounds("canvas-cmt-resall-no-F0CMTD")
        .expect("Resolve all cancel button")
        .center();
    vcx.simulate_click(res_no, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!crate::canvas::ui_state("F0CMTD", cx).confirm_resolve_all);
    });

    // Empty comments states across all 3 filters (All, Open, Resolved).
    for filter in [
        CanvasCommentFilter::All,
        CanvasCommentFilter::Open,
        CanvasCommentFilter::Resolved,
    ] {
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.threads.clear();
                cx.notify();
            });
            crate::canvas::mutate_ui("F0CMTD", |s| s.comment_filter = filter, window, cx);
            let _ = window.draw(cx);
            assert!(crate::canvas::ui_state("F0CMTD", cx).comments_open);
        });
    }
    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_image_alt_editor_context_menu_and_share_promote_remove_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Modifiers};
    use gpui_kit::VisualTestContext;
    use slackless_core::api::{CanvasAccessLevel, CanvasMeta};
    use slackless_core::types::UserId;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let doc = CanvasDoc::from_markdown(
        "Image & Share Doc".into(),
        "Live".into(),
        "# Architecture\n\n![Old Diagram](https://files.slack.com/pri/arch.png)\n\nParagraph note.",
    );
    let edits: Rc<RefCell<Vec<slackless_core::api::CanvasEditOp>>> =
        Rc::new(RefCell::new(Vec::new()));
    let pinned = Rc::new(Cell::new(0usize));
    let promoted: Rc<RefCell<Vec<CanvasAccessLevel>>> = Rc::new(RefCell::new(Vec::new()));
    let revoked: Rc<RefCell<Vec<UserId>>> = Rc::new(RefCell::new(Vec::new()));

    struct ImgShareHost {
        doc: CanvasDoc,
        edits: Rc<RefCell<Vec<slackless_core::api::CanvasEditOp>>>,
        pinned: Rc<Cell<usize>>,
        promoted: Rc<RefCell<Vec<CanvasAccessLevel>>>,
        revoked: Rc<RefCell<Vec<UserId>>>,
    }
    impl Render for ImgShareHost {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let loaded = Ok(self.doc.clone());
            let ed = self.edits.clone();
            let pn = self.pinned.clone();
            let pr = self.promoted.clone();
            let rv = self.revoked.clone();
            let actions = crate::canvas::CanvasActions {
                on_edit: Some(Rc::new(move |op, _, _| ed.borrow_mut().push(op))),
                on_pin_tab: Some(Rc::new(move |_, _| pn.set(pn.get() + 1))),
                on_set_access: Some(Rc::new(move |req, _, _| {
                    pr.borrow_mut().push(req.access_level);
                })),
                on_delete_access: Some(Rc::new(move |_, users, _, _| {
                    rv.borrow_mut().extend(users);
                })),
                meta: Some(CanvasMeta {
                    editable: true,
                    editors: vec![UserId::from("U02")],
                    ..Default::default()
                }),
                canvas_url: Some("https://demo.slack.com/docs/T01/F0IMG1".into()),
                ..Default::default()
            };
            crate::canvas::live_canvas_view("F0IMG1", Some(&loaded), "", None, actions, cx)
        }
    }

    let ed_h = edits.clone();
    let pn_h = pinned.clone();
    let pr_h = promoted.clone();
    let rv_h = revoked.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| ImgShareHost {
                doc,
                edits: ed_h,
                pinned: pn_h,
                promoted: pr_h,
                revoked: rv_h,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // 1. Image block alt-text editor: open -> cancel -> re-open -> edit -> save -> emits CanvasEditOp.
    let edit_alt = vcx
        .debug_bounds("canvas-img-alt-edit-F0IMG1-1")
        .expect("canvas-img-alt-edit-F0IMG1-1")
        .center();
    vcx.simulate_click(edit_alt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            crate::canvas::ui_state("F0IMG1", cx).editing_image_block,
            Some(1)
        );
    });
    let cancel_alt = vcx
        .debug_bounds("canvas-img-alt-cancel-F0IMG1-1")
        .expect("canvas-img-alt-cancel-F0IMG1-1")
        .center();
    vcx.simulate_click(cancel_alt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            crate::canvas::ui_state("F0IMG1", cx).editing_image_block,
            None
        );
    });

    let edit_alt2 = vcx
        .debug_bounds("canvas-img-alt-edit-F0IMG1-1")
        .expect("canvas-img-alt-edit-F0IMG1-1")
        .center();
    vcx.simulate_click(edit_alt2, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        if let Some(inp) = crate::canvas::ui_state("F0IMG1", cx).image_alt_input {
            inp.update(cx, |ta, cx| ta.set_value("Updated Diagram Alt", window, cx));
        }
        let _ = window.draw(cx);
    });
    let save_alt = vcx
        .debug_bounds("canvas-img-alt-save-F0IMG1-1")
        .expect("canvas-img-alt-save-F0IMG1-1")
        .center();
    vcx.simulate_click(save_alt, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        !edits.borrow().is_empty(),
        "saving image alt text must emit CanvasEditOp"
    );

    // 2. Right-click block 0 -> activate Copy markdown from context menu -> writes to clipboard.
    let blk0 = vcx
        .debug_bounds("canvas-blk-F0IMG1-0")
        .expect("canvas-blk-F0IMG1-0")
        .center();
    vcx.simulate_mouse_down(blk0, gpui::MouseButton::Right, Modifiers::default());
    vcx.simulate_mouse_up(blk0, gpui::MouseButton::Right, Modifiers::default());
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let clip = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        assert!(
            clip.contains("Architecture"),
            "block context menu Copy markdown must copy block text; got {clip:?}"
        );
    });

    // 3. Pin tab toolbar button -> emits on_pin_tab and sets pinned_tab.
    let pin_btn = vcx
        .debug_bounds("canvas-pin-tab-F0IMG1")
        .expect("canvas-pin-tab-F0IMG1")
        .center();
    vcx.simulate_click(pin_btn, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(pinned.get(), 1);
    vcx.update(|_, cx| assert!(crate::canvas::ui_state("F0IMG1", cx).pinned_tab));

    // 4. Share drawer button -> open Share panel -> promote U02 to Owner & remove U02.
    let share_btn = vcx
        .debug_bounds("canvas-share-btn-F0IMG1")
        .expect("canvas-share-btn-F0IMG1")
        .center();
    vcx.simulate_click(share_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(crate::canvas::ui_state("F0IMG1", cx).share_open);
    });
    let promo_pt = vcx
        .debug_bounds("canvas-share-promote-F0IMG1-0")
        .expect("canvas-share-promote-F0IMG1-0")
        .center();
    vcx.simulate_click(promo_pt, Modifiers::default());
    let rm_pt = vcx
        .debug_bounds("canvas-share-rm-F0IMG1-0")
        .expect("canvas-share-rm-F0IMG1-0")
        .center();
    vcx.simulate_click(rm_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(promoted.borrow().as_slice(), [CanvasAccessLevel::Owner]);
    assert_eq!(revoked.borrow().as_slice(), [UserId::from("U02")]);

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_section_actions_checklist_comments_banners_and_editor_toolbar_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{
        AppContext as _, Context, Modifiers, ParentElement as _, Render, Styled as _,
        VisualTestContext, Window,
    };
    use slackless_core::types::{Ts, UserId};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let doc = CanvasDoc::from_markdown(
        "Runbook".into(),
        "Live".into(),
        "# Intro\n\n- [ ] Check alarms\n\n| Col1 | Col2 |\n|---|---|\n| A | B |\n\nClosing notes.",
    );
    let meta = CanvasMeta {
        file_id: "F0ACT".into(),
        title: "Runbook".into(),
        editable: true,
        access: Some("write".into()),
        ..Default::default()
    };
    let threads = vec![CanvasCommentThread {
        root_ts: Ts::from("1700030001.000100"),
        author: Some(UserId::from("U01ALICE")),
        text: "Please verify step 2".into(),
        reply_count: 1,
        resolved: false,
        replies: vec![CanvasCommentReply {
            ts: Ts::from("1700030002.000100"),
            author: Some(UserId::from("U02BOB")),
            text: "Looks good".into(),
        }],
    }];

    type PostedLog = Rc<RefCell<Vec<(Option<Ts>, String)>>>;

    struct ActHost {
        doc: CanvasDoc,
        meta: CanvasMeta,
        threads: Vec<CanvasCommentThread>,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        posted: PostedLog,
        resolved: Rc<RefCell<Vec<(Ts, bool)>>>,
        refreshed: Rc<Cell<usize>>,
        dismissed: Rc<Cell<usize>>,
        popped: Rc<Cell<usize>>,
        deleted: Rc<Cell<usize>>,
        drag_preview: gpui::Entity<super::blocks::CanvasBlockDrag>,
    }
    impl Render for ActHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let edits = self.edits.clone();
            let posted = self.posted.clone();
            let resolved = self.resolved.clone();
            let refreshed = self.refreshed.clone();
            let dismissed = self.dismissed.clone();
            let popped = self.popped.clone();
            let deleted = self.deleted.clone();
            let actions = CanvasActions {
                meta: Some(self.meta.clone()),
                comment_threads: Some(self.threads.clone()),
                on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                on_post_comment: Some(Rc::new(move |txt, root, _, _| {
                    posted.borrow_mut().push((root, txt));
                })),
                on_resolve_comment: Some(Rc::new(move |ts, res, _, _| {
                    resolved.borrow_mut().push((ts, res));
                })),
                on_refresh_canvas: Some(Rc::new(move |_, _| {
                    refreshed.set(refreshed.get() + 1);
                })),
                on_dismiss_updated: Some(Rc::new(move |_, _| {
                    dismissed.set(dismissed.get() + 1);
                })),
                on_pop_out: Some(Rc::new(move |_, _, _| {
                    popped.set(popped.get() + 1);
                })),
                on_delete_canvas: Some(Rc::new(move |_, _| {
                    deleted.set(deleted.get() + 1);
                })),
                on_upload_file: Some(Rc::new(|on_done, window, cx| {
                    on_done(
                        UploadedCanvasFile {
                            filename: "spec.png".into(),
                            url: "https://files.slack.com/spec.png".into(),
                        },
                        window,
                        cx,
                    );
                })),
                status_banner: Some((false, "Synced".into())),
                updated_note: Some("Updated just now".into()),
                ..Default::default()
            };
            let ok = Ok(self.doc.clone());
            gpui::div()
                .size_full()
                .child(live_canvas_view("F0ACT", Some(&ok), "", None, actions, cx))
                .child(self.drag_preview.clone())
        }
    }

    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let posted: PostedLog = Rc::new(RefCell::new(Vec::new()));
    let resolved: Rc<RefCell<Vec<(Ts, bool)>>> = Rc::new(RefCell::new(Vec::new()));
    let refreshed = Rc::new(Cell::new(0usize));
    let dismissed = Rc::new(Cell::new(0usize));
    let popped = Rc::new(Cell::new(0usize));
    let deleted = Rc::new(Cell::new(0usize));

    let (e_in, p_in, r_in, ref_in, dis_in, pop_in, del_in) = (
        edits.clone(),
        posted.clone(),
        resolved.clone(),
        refreshed.clone(),
        dismissed.clone(),
        popped.clone(),
        deleted.clone(),
    );
    let win = cx.open_window(
        gpui::size(gpui::px(1400.), gpui::px(1200.)),
        move |window, cx| {
            let drag_preview = cx.new(|_| super::blocks::CanvasBlockDrag {
                key: "F0ACT".into(),
                from_ix: 0,
                label: "Intro".into(),
                position: gpui::point(gpui::px(10.), gpui::px(20.)),
            });
            let host = cx.new(|_| ActHost {
                doc,
                meta,
                threads,
                edits: e_in,
                posted: p_in,
                resolved: r_in,
                refreshed: ref_in,
                dismissed: dis_in,
                popped: pop_in,
                deleted: del_in,
                drag_preview,
            });
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "F0ACT",
            |s| {
                s.keyboard.focused_block = Some(0);
                s.keyboard.section_menu_block = Some(0);
                s.confirm_delete = true;
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });

    // 1. Section action bar: copy, move down, duplicate, delete.
    let copy_pt = vcx
        .debug_bounds("canvas-kb-sec-copy-F0ACT-0")
        .expect("canvas-kb-sec-copy")
        .center();
    vcx.simulate_click(copy_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let clip = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        assert!(clip.contains("Intro"), "section copy got {clip:?}");
    });
    for sel in [
        "canvas-kb-sec-dn-F0ACT-0",
        "canvas-kb-sec-dup-F0ACT-0",
        "canvas-kb-sec-del-F0ACT-0",
    ] {
        vcx.update(|window, cx| {
            crate::canvas::mutate_ui(
                "F0ACT",
                |s| {
                    s.keyboard.focused_block = Some(0);
                    s.keyboard.section_menu_block = Some(0);
                },
                window,
                cx,
            );
            let _ = window.draw(cx);
        });
        let before = edits.borrow().len();
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            edits.borrow().len() > before,
            "clicking {sel} must emit CanvasEditOp"
        );
    }

    // 2. Updated banner (refresh + dismiss), Popout, and Delete confirm buttons.
    for sel in [
        "canvas-upd-refresh-F0ACT",
        "canvas-upd-dismiss-F0ACT",
        "canvas-popout-F0ACT",
        "canvas-del-confirm-F0ACT",
    ] {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
    }
    assert_eq!(refreshed.get(), 1);
    assert_eq!(dismissed.get(), 1);
    assert_eq!(popped.get(), 1);
    assert_eq!(deleted.get(), 1);

    // 3. Inline checklist add -> save emits CanvasEditOp.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui("F0ACT", |s| s.local_doc = None, window, cx);
        let _ = window.draw(cx);
    });
    let chk_add = vcx
        .debug_bounds("canvas-chk-add-F0ACT-1")
        .expect("canvas-chk-add")
        .center();
    vcx.simulate_click(chk_add, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        if let Some(inp) = crate::canvas::ui_state("F0ACT", cx).checklist_add_input {
            inp.update(cx, |ta, cx| ta.set_value("New task", window, cx));
        }
        let _ = window.draw(cx);
    });
    let before_chk = edits.borrow().len();
    let chk_save = vcx
        .debug_bounds("canvas-chk-save-F0ACT-1")
        .expect("canvas-chk-save")
        .center();
    vcx.simulate_click(chk_save, Modifiers::default());
    vcx.run_until_parked();
    assert!(
        edits.borrow().len() > before_chk,
        "saving checklist item must emit CanvasEditOp"
    );

    // 4. Comments drawer: post root comment, reply, resolve thread, resolve-all confirm/cancel.
    let cmt_btn = vcx
        .debug_bounds("canvas-comments-F0ACT")
        .expect("canvas-comments")
        .center();
    vcx.simulate_click(cmt_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        if let Some(inp) = crate::canvas::ui_state("F0ACT", cx).comment_input {
            inp.update(cx, |ta, cx| ta.set_value("Root note", window, cx));
        }
        let _ = window.draw(cx);
    });
    let post_pt = vcx
        .debug_bounds("canvas-comment-post-F0ACT")
        .expect("canvas-comment-post")
        .center();
    vcx.simulate_click(post_pt, Modifiers::default());
    let rep_btn = vcx
        .debug_bounds("canvas-cmt-reply-btn-F0ACT-0")
        .expect("canvas-cmt-reply-btn")
        .center();
    vcx.simulate_click(rep_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        if let Some(inp) = crate::canvas::ui_state("F0ACT", cx).reply_input {
            inp.update(cx, |ta, cx| ta.set_value("Reply note", window, cx));
        }
        let _ = window.draw(cx);
    });
    let rep_send = vcx
        .debug_bounds("canvas-cmt-reply-send-F0ACT-0")
        .expect("canvas-cmt-reply-send")
        .center();
    vcx.simulate_click(rep_send, Modifiers::default());
    let res_btn = vcx
        .debug_bounds("canvas-cmt-res-btn-F0ACT-0")
        .expect("canvas-cmt-res-btn")
        .center();
    vcx.simulate_click(res_btn, Modifiers::default());
    let resall = vcx
        .debug_bounds("canvas-cmt-resall-F0ACT")
        .expect("canvas-cmt-resall")
        .center();
    vcx.simulate_click(resall, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let resall_no = vcx
        .debug_bounds("canvas-cmt-resall-no-F0ACT")
        .expect("canvas-cmt-resall-no")
        .center();
    vcx.simulate_click(resall_no, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(posted.borrow().len(), 2);
    assert_eq!(resolved.borrow().len(), 1);
    vcx.update(|_, cx| assert!(!crate::canvas::ui_state("F0ACT", cx).confirm_resolve_all));

    // 5. Enter edit mode and click toolbar buttons (table row/col, line up/down, emoji picker, slash palette, undo/redo).
    let ed_btn = vcx
        .debug_bounds("canvas-edit-toggle-F0ACT")
        .expect("canvas-edit-toggle")
        .center();
    vcx.simulate_click(ed_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(crate::canvas::ui_state("F0ACT", cx).editing);
    });
    for sel in [
        "canvas-tbl-row-F0ACT",
        "canvas-tbl-col-F0ACT",
        "canvas-line-down-F0ACT",
        "canvas-line-up-F0ACT",
        "canvas-undo-F0ACT",
        "canvas-redo-F0ACT",
    ] {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }
    let emoji_btn = vcx
        .debug_bounds("canvas-emoji-btn-F0ACT")
        .expect("canvas-emoji-btn")
        .center();
    vcx.simulate_click(emoji_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(crate::canvas::ui_state("F0ACT", cx).emoji_popover_open);
    });
    let emoji_close = vcx
        .debug_bounds("canvas-emoji-close-F0ACT")
        .expect("canvas-emoji-close")
        .center();
    vcx.simulate_click(emoji_close, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(!crate::canvas::ui_state("F0ACT", cx).emoji_popover_open);
    });
    let slash_btn = vcx
        .debug_bounds("canvas-slash-btn-F0ACT")
        .expect("canvas-slash-btn")
        .center();
    vcx.simulate_click(slash_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert!(crate::canvas::ui_state("F0ACT", cx).slash_menu_open);
    });
    let slash_emoji = vcx
        .debug_bounds("canvas-slash-item-F0ACT-emoji")
        .expect("slash emoji item")
        .center();
    vcx.simulate_click(slash_emoji, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = crate::canvas::ui_state("F0ACT", cx);
        assert!(!st.slash_menu_open);
        assert!(st.emoji_popover_open);
    });
    let slash_btn2 = vcx
        .debug_bounds("canvas-slash-btn-F0ACT")
        .expect("canvas-slash-btn reopen")
        .center();
    vcx.simulate_click(slash_btn2, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let slash_file = vcx
        .debug_bounds("canvas-slash-item-F0ACT-file")
        .expect("slash file item")
        .center();
    vcx.simulate_click(slash_file, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let st = crate::canvas::ui_state("F0ACT", cx);
        assert!(!st.slash_menu_open);
        let text = st
            .editor
            .as_ref()
            .expect("editor")
            .read(cx)
            .value()
            .to_string();
        assert!(
            text.contains("spec.png") && text.contains("https://files.slack.com/spec.png"),
            "slash /file upload must insert markdown link into editor; got {text:?}"
        );
        crate::canvas::clear_ui_store(cx);
    });
}

#[gpui::test]
fn canvas_section_context_menu_alt_text_and_fixture_share_actions_work(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{
        AppContext as _, Context, IntoElement, Modifiers, MouseButton, ParentElement as _, Render,
        Styled as _, Window,
    };
    use gpui_kit::VisualTestContext;
    use slackless_core::domain::canvas_doc::CanvasBlock;
    use slackless_core::types::UserId;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let mut doc = CanvasDoc::from_markdown("Launch Plan".into(), String::new(), "");
    doc.blocks = vec![
        CanvasBlock::Heading {
            level: 1,
            text: "Overview".into(),
        },
        CanvasBlock::Paragraph("Body line".into()),
        CanvasBlock::Image {
            url: "https://example.invalid/arch.png".into(),
            alt: "Old alt".into(),
            width: Some(120),
            height: Some(80),
        },
    ];
    doc.section_ids = vec![
        Some("sec0".into()),
        Some("sec1".into()),
        Some("sec2".into()),
    ];

    struct CtxHost {
        doc: CanvasDoc,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
        fixture_mode: bool,
    }
    impl Render for CtxHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if self.fixture_mode {
                let actions = CanvasActions {
                    meta: Some(CanvasMeta {
                        file_id: "fixture".into(),
                        editors: vec![UserId::from("U0ALICE")],
                        editable: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                return gpui::div()
                    .size_full()
                    .child(canvas_view("", None, actions, cx));
            }
            let edits = self.edits.clone();
            let actions = CanvasActions {
                meta: Some(CanvasMeta {
                    file_id: "F0CTX".into(),
                    editable: true,
                    ..Default::default()
                }),
                on_edit: Some(Rc::new(move |op, _, _| edits.borrow_mut().push(op))),
                ..Default::default()
            };
            let ok = Ok(self.doc.clone());
            gpui::div().size_full().child(live_canvas_view(
                "F0CTX",
                Some(&ok),
                "",
                None,
                actions,
                cx,
            ))
        }
    }

    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let edits_in = edits.clone();
    let host_slot: Rc<RefCell<Option<gpui::Entity<CtxHost>>>> = Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| CtxHost {
                doc,
                edits: edits_in,
                fixture_mode: false,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("CtxHost");
    let mut vcx = VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Right-click middle block (block 1) and run Move up, Move down, Duplicate, Insert below, Delete,
    // Copy markdown, and Export Markdown (toast-producing copy actions last so no toast covers menu).
    for (keys, expected_edits) in [
        ("down down enter", 1usize),
        ("down down down enter", 2),
        ("down down down down enter", 3),
        ("down down down down down enter", 4),
        ("down down down down down down enter", 5),
    ] {
        let blk1 = vcx
            .debug_bounds("canvas-blk-F0CTX-1")
            .expect("canvas-blk-F0CTX-1")
            .center();
        vcx.simulate_mouse_down(blk1, MouseButton::Right, Modifiers::default());
        vcx.simulate_mouse_up(blk1, MouseButton::Right, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes(keys);
        vcx.run_until_parked();
        assert_eq!(
            edits.borrow().len(),
            expected_edits,
            "context menu `{keys}` must emit a CanvasEditOp"
        );
    }

    // Section actions dropdown -> Copy markdown; block context menu -> Export Markdown.
    let sec_btn = vcx
        .debug_bounds("canvas-sec-actions-F0CTX-1")
        .expect("canvas-sec-actions-F0CTX-1")
        .center();
    vcx.simulate_click(sec_btn, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    // After the 5 optimistic live mutations above (move up -> move down -> duplicate ->
    // insert below -> delete), block 0 is `"Body line"` and block 1 is `"New section"`.
    assert_eq!(
        vcx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some("New section")
    );

    let blk1 = vcx
        .debug_bounds("canvas-blk-F0CTX-1")
        .expect("canvas-blk-F0CTX-1")
        .center();
    vcx.simulate_mouse_down(blk1, MouseButton::Right, Modifiers::default());
    vcx.simulate_mouse_up(blk1, MouseButton::Right, Modifiers::default());
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("down down down down down down down enter");
    vcx.run_until_parked();
    assert!(
        vcx.read_from_clipboard()
            .and_then(|c| c.text())
            .is_some_and(|s| s.contains("Overview")),
        "Export Markdown context menu item must copy full canvas markdown"
    );

    // Image block alt-text editor: save emits edit op, cancel closes editor cleanly.
    let alt_edit = vcx
        .debug_bounds("canvas-img-alt-edit-F0CTX-2")
        .expect("canvas-img-alt-edit-F0CTX-2")
        .center();
    vcx.simulate_click(alt_edit, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let alt_save = vcx
        .debug_bounds("canvas-img-alt-save-F0CTX-2")
        .expect("canvas-img-alt-save-F0CTX-2")
        .center();
    vcx.simulate_click(alt_save, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(edits.borrow().len(), 6);

    let alt_edit2 = vcx
        .debug_bounds("canvas-img-alt-edit-F0CTX-2")
        .expect("canvas-img-alt-edit-F0CTX-2 reopen")
        .center();
    vcx.simulate_click(alt_edit2, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let alt_cancel = vcx
        .debug_bounds("canvas-img-alt-cancel-F0CTX-2")
        .expect("canvas-img-alt-cancel-F0CTX-2")
        .center();
    vcx.simulate_click(alt_cancel, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            crate::canvas::ui_state("F0CTX", cx)
                .editing_image_block
                .is_none()
        );
    });

    // Fixture-mode share drawer: Grant Owner & Remove access mutate local state & share_status.
    vcx.update(|window, cx| {
        host.update(cx, |h, cx| {
            h.fixture_mode = true;
            cx.notify();
        });
        crate::canvas::mutate_ui(
            "fixture",
            |s| {
                s.share_open = true;
                s.share_local_editors = vec![UserId::from("U0ALICE")];
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let promote_pt = vcx
        .debug_bounds("canvas-share-promote-fixture-0")
        .expect("canvas-share-promote-fixture-0")
        .center();
    vcx.simulate_click(promote_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        assert!(
            crate::canvas::ui_state("fixture", cx)
                .share_status
                .as_ref()
                .is_some_and(|(_, msg)| msg.contains("Granted Owner")),
            "fixture promote must update share_status"
        );
    });
    let rm_pt = vcx
        .debug_bounds("canvas-share-rm-fixture-0")
        .expect("canvas-share-rm-fixture-0")
        .center();
    vcx.simulate_click(rm_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        let st = crate::canvas::ui_state("fixture", cx);
        assert!(st.share_local_editors.is_empty());
        assert!(
            st.share_status
                .as_ref()
                .is_some_and(|(_, msg)| msg.contains("Removed access"))
        );
        crate::canvas::clear_ui_store(cx);
    });
}

#[gpui::test]
fn canvas_outline_and_find_clear_emit_input_change_events_to_host(cx: &mut gpui::TestAppContext) {
    use gpui::{
        AppContext as _, Context, Modifiers, ParentElement as _, Styled as _, Subscription,
    };
    use gpui_kit::base::Root;
    use gpui_kit::component::input::{InputEvent, TextareaState};
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let doc = CanvasDoc::from_markdown(
        "Deploy Plan".into(),
        "Live".into(),
        "# Deployment\n\nPrimary launch steps.\n\n## Rollback Steps\n\nRevert traffic safely.",
    );

    struct SubscribedCanvasHost {
        doc: CanvasDoc,
        search: gpui::Entity<TextareaState>,
        query: String,
        _sub: Subscription,
    }
    impl Render for SubscribedCanvasHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let ok = Ok(self.doc.clone());
            gpui::div().size_full().child(live_canvas_view(
                "F0SUBQ",
                Some(&ok),
                &self.query,
                Some(&self.search),
                CanvasActions::default(),
                cx,
            ))
        }
    }

    let host_slot: Rc<RefCell<Option<gpui::Entity<SubscribedCanvasHost>>>> =
        Rc::new(RefCell::new(None));
    let host_in = host_slot.clone();
    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(900.)),
        move |window, cx| {
            let search = cx.new(|cx| TextareaState::new(window, cx));
            let host = cx.new(|cx| {
                let sub = cx.subscribe(
                    &search,
                    |this: &mut SubscribedCanvasHost, input, event: &InputEvent, cx| {
                        if let InputEvent::Change = event {
                            this.query = input.read(cx).value().to_string();
                            cx.notify();
                        }
                    },
                );
                SubscribedCanvasHost {
                    doc,
                    search,
                    query: String::new(),
                    _sub: sub,
                }
            });
            *host_in.borrow_mut() = Some(host.clone());
            Root::new(host, window, cx)
        },
    );
    let host = host_slot.borrow_mut().take().expect("SubscribedCanvasHost");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(host.read(cx).query, "");
    });
    assert!(vcx.debug_bounds("canvas-find-clear").is_none());

    // Clicking an Outline heading updates both the textarea AND emits InputEvent::Change to the host.
    let outline_pt = vcx
        .debug_bounds("canvas-outline-1")
        .expect("canvas-outline-1")
        .center();
    vcx.simulate_click(outline_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(host.read(cx).query, "Rollback Steps");
        assert_eq!(host.read(cx).search.read(cx).value(), "Rollback Steps");
    });

    // Clicking Find Clear (`X`) empties the textarea AND emits InputEvent::Change to clear host query.
    let clear_pt = vcx
        .debug_bounds("canvas-find-clear")
        .expect("canvas-find-clear")
        .center();
    vcx.simulate_click(clear_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(host.read(cx).query, "");
        assert_eq!(host.read(cx).search.read(cx).value(), "");
        crate::canvas::clear_ui_store(cx);
    });
    assert!(vcx.debug_bounds("canvas-find-clear").is_none());
}

#[gpui::test]
fn canvas_production_f6_reader_mode_and_block_click_drive_keyboard_navigation(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Context, Modifiers, ParentElement as _, Styled as _};
    use gpui_kit::base::Root;
    use std::cell::RefCell;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let html = r#"<html><body>
        <h1 id="temp:C:h1">Deployment Checklist</h1>
        <h2 id="temp:C:h2">Verification</h2>
        <ul id="temp:C:cl1" class="checklist"><li data-checked="false">Run smoke tests</li></ul>
        <p id="temp:C:p1">Monitor error rate.</p>
    </body></html>"#;
    let doc = CanvasDoc::from_html("Deployment Checklist".into(), html);
    let edits: Rc<RefCell<Vec<CanvasEditOp>>> = Rc::new(RefCell::new(Vec::new()));
    let edits_in = edits.clone();

    struct ProdKbHost {
        doc: CanvasDoc,
        edits: Rc<RefCell<Vec<CanvasEditOp>>>,
    }
    impl Render for ProdKbHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let edits_cb = self.edits.clone();
            let actions = CanvasActions {
                on_edit: Some(Rc::new(move |op, _, _| edits_cb.borrow_mut().push(op))),
                ..Default::default()
            };
            let ok = Ok(self.doc.clone());
            gpui::div().size_full().child(live_canvas_view(
                "F0KBP",
                Some(&ok),
                "",
                None,
                actions,
                cx,
            ))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| ProdKbHost {
                doc,
                edits: edits_in,
            });
            Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    // 1. Without manually seeding `focus_handle`, production `cycle_canvas_focus_region` creates
    //    and focuses the canvas root so Up/Down/'.'/Escape/Enter work immediately.
    vcx.update(|window, cx| {
        window.activate_window();
        let _ = window.draw(cx);
        assert!(crate::canvas::ui_state("F0KBP", cx).focus_handle.is_none());
        assert_eq!(
            cycle_canvas_focus_region("F0KBP", true, true, window, cx),
            CanvasFocusRegion::Outline
        );
        assert_eq!(
            cycle_canvas_focus_region("F0KBP", true, true, window, cx),
            CanvasFocusRegion::Document
        );
        assert!(crate::canvas::ui_state("F0KBP", cx).focus_handle.is_some());
        let _ = window.draw(cx);
    });

    vcx.simulate_keystrokes("down down");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("F0KBP", cx).keyboard.focused_block),
        Some(2),
        "Down arrow must advance focused_block after production cycle_canvas_focus_region"
    );
    vcx.simulate_keystrokes(".");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("F0KBP", cx)
            .keyboard
            .section_menu_block),
        Some(2),
        "'.' must open inline section actions without pre-seeded focus_handle"
    );
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("F0KBP", cx)
            .keyboard
            .section_menu_block),
        None
    );
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(
        edits.borrow().len(),
        1,
        "Enter on focused checklist block must toggle checklist item"
    );

    // 2. Reader Mode F6 skips the hidden Outline region in both `cycle_canvas_focus_region` and
    //    the in-canvas `F6` key handler.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "F0KBP",
            |s| {
                s.reader_mode = true;
                s.keyboard.region = CanvasFocusRegion::Header;
            },
            window,
            cx,
        );
        assert_eq!(
            cycle_canvas_focus_region("F0KBP", true, true, window, cx),
            CanvasFocusRegion::Document,
            "Reader Mode cycle_canvas_focus_region must skip hidden Outline"
        );
        assert_eq!(
            cycle_canvas_focus_region("F0KBP", true, true, window, cx),
            CanvasFocusRegion::Header
        );
        let _ = window.draw(cx);
    });
    vcx.simulate_keystrokes("f6");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("F0KBP", cx).keyboard.region),
        CanvasFocusRegion::Document,
        "Reader Mode F6 keystroke must skip hidden Outline"
    );

    // 3. Clicking a non-input canvas block also lazily creates & focuses the canvas root.
    vcx.update(|window, cx| {
        window.blur(cx);
        crate::canvas::mutate_ui(
            "F0KBP",
            |s| {
                s.focus_handle = None;
                s.reader_mode = false;
                s.keyboard = CanvasKeyboardState::default();
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let blk0_pt = vcx
        .debug_bounds("canvas-blk-F0KBP-0")
        .expect("canvas-blk-F0KBP-0")
        .center();
    vcx.simulate_click(blk0_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = crate::canvas::ui_state("F0KBP", cx);
        assert!(st.focus_handle.is_some());
        assert_eq!(st.keyboard.region, CanvasFocusRegion::Document);
        assert_eq!(st.keyboard.focused_block, Some(0));
    });
    vcx.simulate_keystrokes("down");
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| crate::canvas::ui_state("F0KBP", cx).keyboard.focused_block),
        Some(1)
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_slash_palette_dismisses_cleanly_and_undo_preserves_toolbar_snapshot_after_typing(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{AppContext as _, Context, Modifiers, ParentElement as _, Styled as _};
    use gpui_kit::base::Root;
    use gpui_kit::component::input::InputEvent;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let doc = CanvasDoc::from_markdown("Editor Bugs".into(), "Live".into(), "alpha");

    struct SlashUndoHost {
        doc: CanvasDoc,
    }
    impl Render for SlashUndoHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let ok = Ok(self.doc.clone());
            gpui::div().size_full().child(live_canvas_view(
                "F0EDBUG",
                Some(&ok),
                "",
                None,
                CanvasActions {
                    on_edit: Some(Rc::new(|_, _, _| {})),
                    ..Default::default()
                },
                cx,
            ))
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(980.), gpui::px(1100.)),
        move |window, cx| {
            let host = cx.new(|_| SlashUndoHost { doc });
            Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    // Enter edit mode through the header Edit button (which wires the slash-dismissal subscription).
    let edit_btn = vcx
        .debug_bounds("canvas-edit-toggle-F0EDBUG")
        .expect("canvas-edit-toggle-F0EDBUG")
        .center();
    vcx.simulate_click(edit_btn, Modifiers::default());
    vcx.run_until_parked();
    let editor = vcx.update(|window, cx| {
        let _ = window.draw(cx);
        crate::canvas::ui_state("F0EDBUG", cx)
            .editor
            .expect("canvas editor state")
    });

    // 1. Typing `/h1` opens the slash palette; clicking `X` dismisses it while `/h1` stays in buffer.
    vcx.update(|window, cx| {
        editor.update(cx, |st, cx| {
            st.set_value("/h1".to_owned(), window, cx);
            st.set_selected_range(3..3, cx);
            cx.emit(InputEvent::Change);
        });
        let _ = window.draw(cx);
    });
    let close_pt = vcx
        .debug_bounds("canvas-slash-close-F0EDBUG")
        .expect("slash palette close button must render for /h1")
        .center();
    vcx.simulate_click(close_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = crate::canvas::ui_state("F0EDBUG", cx);
        assert!(!st.slash_menu_open);
        assert_eq!(st.slash_dismissed_at, Some(0));
        assert_eq!(editor.read(cx).value(), "/h1");
    });
    assert!(
        vcx.debug_bounds("canvas-slash-close-F0EDBUG").is_none(),
        "dismissed slash palette must stay closed while /h1 remains in buffer"
    );

    // Clearing the slash query resets dismissal; `/file` with `on_upload_file: None` also dismisses.
    vcx.update(|window, cx| {
        editor.update(cx, |st, cx| {
            st.set_value("plain".to_owned(), window, cx);
            st.set_selected_range(5..5, cx);
            cx.emit(InputEvent::Change);
        });
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert_eq!(
            crate::canvas::ui_state("F0EDBUG", cx).slash_dismissed_at,
            None
        );
        editor.update(cx, |st, cx| {
            st.set_value("/file".to_owned(), window, cx);
            st.set_selected_range(5..5, cx);
            cx.emit(InputEvent::Change);
        });
        let _ = window.draw(cx);
    });
    let file_pt = vcx
        .debug_bounds("canvas-slash-item-F0EDBUG-file")
        .expect("slash /file item must render")
        .center();
    vcx.simulate_click(file_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(editor.read(cx).value(), "/file");
    });
    assert!(
        vcx.debug_bounds("canvas-slash-close-F0EDBUG").is_none(),
        "clicking /file without an upload handler must dismiss the slash palette"
    );

    // 2. Undo after manual typing preserves the intermediate toolbar snapshot and Redo restores both.
    vcx.update(|window, cx| {
        editor.update(cx, |st, cx| {
            st.set_value("alpha".to_owned(), window, cx);
            st.set_selected_range(0..5, cx);
        });
        crate::canvas::mutate_ui(
            "F0EDBUG",
            |s| {
                s.undo_stack = vec!["alpha".to_owned()];
                s.redo_stack.clear();
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
    });
    let bold_pt = vcx
        .debug_bounds("canvas-inl-F0EDBUG-bold")
        .expect("bold button")
        .center();
    vcx.simulate_click(bold_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(editor.read(cx).value(), "**alpha**");
        // Simulate manual typing without pushing a toolbar snapshot.
        editor.update(cx, |st, cx| {
            st.set_value("**alpha** typed".to_owned(), window, cx);
        });
        let _ = window.draw(cx);
    });

    let click_btn = |vcx: &mut gpui_kit::VisualTestContext, sel: &'static str| {
        let pt = vcx.debug_bounds(sel).expect(sel).center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    };

    click_btn(&mut vcx, "canvas-undo-F0EDBUG");
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        "**alpha**",
        "First Undo after manual typing must restore the intermediate toolbar snapshot"
    );
    click_btn(&mut vcx, "canvas-undo-F0EDBUG");
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        "alpha",
        "Second Undo must restore the original pre-toolbar snapshot"
    );
    click_btn(&mut vcx, "canvas-redo-F0EDBUG");
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        "**alpha**"
    );
    click_btn(&mut vcx, "canvas-redo-F0EDBUG");
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        "**alpha** typed"
    );

    // Single-snapshot undo_stack + manual typing still enables Undo and restores the base snapshot.
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui(
            "F0EDBUG",
            |s| {
                s.undo_stack = vec!["base".to_owned()];
                s.redo_stack.clear();
            },
            window,
            cx,
        );
        editor.update(cx, |st, cx| {
            st.set_value("base manual".to_owned(), window, cx);
        });
        let _ = window.draw(cx);
    });
    click_btn(&mut vcx, "canvas-undo-F0EDBUG");
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        "base",
        "Undo must be enabled when manual typing diverges from a single-entry undo_stack"
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_editor_typing_slash_refreshes_palette_and_enables_undo(cx: &mut gpui::TestAppContext) {
    use gpui::{AppContext as _, Context, Focusable as _, Modifiers};
    use gpui_kit::base::Root;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    struct FixtureCanvasHost;
    impl Render for FixtureCanvasHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            canvas_view("", None, CanvasActions::default(), cx)
        }
    }

    let win = cx.open_window(gpui::size(gpui::px(1200.), gpui::px(900.)), |window, cx| {
        let host = cx.new(|_| FixtureCanvasHost);
        Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let edit_pt = vcx
        .debug_bounds("canvas-edit-toggle-fixture")
        .expect("canvas-edit-toggle-fixture")
        .center();
    vcx.simulate_click(edit_pt, Modifiers::default());
    vcx.run_until_parked();
    let (editor, initial_md) = vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let ed = crate::canvas::ui_state("fixture", cx)
            .editor
            .expect("fixture canvas editor");
        let md = ed.read(cx).value().to_string();
        ed.update(cx, |st, cx| st.set_selected_range(0..0, cx));
        ed.read(cx).focus_handle(cx).focus(window, cx);
        (ed, md)
    });

    // Type `/tab` at start of line without any manual `window.refresh()`.
    vcx.simulate_input("/tab");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    assert!(
        vcx.debug_bounds("canvas-slash-item-fixture-table")
            .is_some(),
        "typing /tab must refresh the window and render canvas-slash-item-fixture-table"
    );

    // Undo must be enabled immediately and revert the typed `/tab`.
    let undo_pt = vcx
        .debug_bounds("canvas-undo-fixture")
        .expect("canvas-undo-fixture")
        .center();
    vcx.simulate_click(undo_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        initial_md,
        "canvas-undo-fixture must be enabled after typing and revert typed text"
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_editor_typing_after_undo_clears_redo_and_preserves_text(cx: &mut gpui::TestAppContext) {
    use gpui::{AppContext as _, Context, Focusable as _, Modifiers};
    use gpui_kit::base::Root;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let doc = CanvasDoc::from_markdown("Redo Guard".into(), "Live".into(), "hello");
    struct RedoHost(CanvasDoc);
    impl Render for RedoHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let loaded = Ok(self.0.clone());
            live_canvas_view(
                "F0REDO",
                Some(&loaded),
                "",
                None,
                CanvasActions {
                    on_edit: Some(Rc::new(|_, _, _| {})),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| RedoHost(doc));
            Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let edit_pt = vcx
        .debug_bounds("canvas-edit-toggle-F0REDO")
        .expect("canvas-edit-toggle-F0REDO")
        .center();
    vcx.simulate_click(edit_pt, Modifiers::default());
    vcx.run_until_parked();
    let editor = vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let ed = crate::canvas::ui_state("F0REDO", cx)
            .editor
            .expect("editor");
        ed.update(cx, |st, cx| {
            st.set_value("hello".to_owned(), window, cx);
            st.set_selected_range(0..5, cx);
        });
        crate::canvas::mutate_ui(
            "F0REDO",
            |s| {
                s.undo_stack = vec!["hello".to_owned()];
                s.redo_stack.clear();
            },
            window,
            cx,
        );
        let _ = window.draw(cx);
        ed
    });

    // Bold -> Undo -> type " kept"
    let bold_pt = vcx
        .debug_bounds("canvas-inl-F0REDO-bold")
        .expect("canvas-inl-F0REDO-bold")
        .center();
    vcx.simulate_click(bold_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(editor.read(cx).value(), "**hello**");
    });

    let undo_pt = vcx
        .debug_bounds("canvas-undo-F0REDO")
        .expect("canvas-undo-F0REDO")
        .center();
    vcx.simulate_click(undo_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(editor.read(cx).value(), "hello");
        assert!(
            !crate::canvas::ui_state("F0REDO", cx).redo_stack.is_empty(),
            "Undo must populate redo_stack before typing"
        );
        editor.update(cx, |st, cx| st.set_selected_range(5..5, cx));
        editor.read(cx).focus_handle(cx).focus(window, cx);
    });

    vcx.simulate_input(" kept");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(editor.read(cx).value(), "hello kept");
        assert!(
            crate::canvas::ui_state("F0REDO", cx).redo_stack.is_empty(),
            "typing after Undo must clear redo_stack"
        );
    });

    // Clicking Redo must be disabled / no-op and preserve "kept".
    let redo_pt = vcx
        .debug_bounds("canvas-redo-F0REDO")
        .expect("canvas-redo-F0REDO")
        .center();
    vcx.simulate_click(redo_pt, Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| editor.read(cx).value().to_string()),
        "hello kept",
        "Redo must not overwrite text typed after Undo"
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_insert_emoji_preserves_selected_text(cx: &mut gpui::TestAppContext) {
    use gpui::{AppContext as _, Context, Modifiers};
    use gpui_kit::base::Root;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    let doc = CanvasDoc::from_markdown("Emoji Selection".into(), "Live".into(), "keep me");
    struct EmojiSelHost(CanvasDoc);
    impl Render for EmojiSelHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let loaded = Ok(self.0.clone());
            live_canvas_view(
                "F0EMJSEL",
                Some(&loaded),
                "",
                None,
                CanvasActions {
                    on_edit: Some(Rc::new(|_, _, _| {})),
                    ..Default::default()
                },
                cx,
            )
        }
    }

    let win = cx.open_window(
        gpui::size(gpui::px(1200.), gpui::px(900.)),
        move |window, cx| {
            let host = cx.new(|_| EmojiSelHost(doc));
            Root::new(host, window, cx)
        },
    );
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let edit_pt = vcx
        .debug_bounds("canvas-edit-toggle-F0EMJSEL")
        .expect("canvas-edit-toggle-F0EMJSEL")
        .center();
    vcx.simulate_click(edit_pt, Modifiers::default());
    vcx.run_until_parked();
    let editor = vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let ed = crate::canvas::ui_state("F0EMJSEL", cx)
            .editor
            .expect("editor");
        ed.update(cx, |st, cx| {
            st.set_value("keep me".to_owned(), window, cx);
            st.set_selected_range(0..7, cx);
        });
        let _ = window.draw(cx);
        ed
    });

    let slash_btn = vcx
        .debug_bounds("canvas-slash-btn-F0EMJSEL")
        .expect("canvas-slash-btn-F0EMJSEL")
        .center();
    vcx.simulate_click(slash_btn, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });

    let emoji_item = vcx
        .debug_bounds("canvas-slash-item-F0EMJSEL-emoji")
        .expect("canvas-slash-item-F0EMJSEL-emoji")
        .center();
    vcx.simulate_click(emoji_item, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        assert_eq!(
            editor.read(cx).value(),
            "keep me",
            "+ Insert -> Emoji must not delete selected text"
        );
        assert!(crate::canvas::ui_state("F0EMJSEL", cx).emoji_popover_open);
    });

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}

#[gpui::test]
fn canvas_fixture_share_removing_last_editor_stays_empty(cx: &mut gpui::TestAppContext) {
    use gpui::{AppContext as _, Context, Modifiers};
    use gpui_kit::base::Root;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
        crate::canvas::clear_ui_store(cx);
    });

    struct FixtureShareHost;
    impl Render for FixtureShareHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            canvas_view("", None, CanvasActions::default(), cx)
        }
    }

    let win = cx.open_window(gpui::size(gpui::px(1200.), gpui::px(900.)), |window, cx| {
        let host = cx.new(|_| FixtureShareHost);
        Root::new(host, window, cx)
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    vcx.update(|window, cx| {
        crate::canvas::mutate_ui("fixture", |s| s.share_open = true, window, cx);
        let _ = window.draw(cx);
    });

    let rm_pt = vcx
        .debug_bounds("canvas-share-rm-fixture-0")
        .expect("default fixture editor remove button")
        .center();
    vcx.simulate_click(rm_pt, Modifiers::default());
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
        let st = crate::canvas::ui_state("fixture", cx);
        assert!(st.share_local_editors.is_empty());
        assert!(st.share_editors_seeded);
    });
    assert!(
        vcx.debug_bounds("canvas-share-rm-fixture-0").is_none(),
        "removing the last fixture editor must stay empty on subsequent renders"
    );

    vcx.update(|_, cx| crate::canvas::clear_ui_store(cx));
}
