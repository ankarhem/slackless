//! Inline formatting in Obsidian Live Preview: toggling bold (`*...*`), italic (`_..._`),
//! underline (`<u>...</u>`), strikethrough (`~...~`), code (`` `...` ``), clearing inline
//! markers, and linking text (`[label](url)`).

use std::ops::Range;

use super::marks::{LineKind, Style};
use super::parse::{InlineKind, empty_pair_at};
use super::state::Editor;

/// Canonical markdown delimiters inserted by toolbar buttons and keyboard shortcuts.
fn delimiters(style: Style) -> (&'static str, &'static str) {
    if style == Style::BOLD {
        ("*", "*")
    } else if style == Style::ITALIC {
        ("_", "_")
    } else if style == Style::STRIKE {
        ("~", "~")
    } else if style == Style::CODE {
        ("`", "`")
    } else if style == Style::UNDERLINE {
        ("<u>", "</u>")
    } else {
        ("", "")
    }
}

fn is_non_formatted_line(kind: Option<LineKind>) -> bool {
    matches!(
        kind,
        Some(LineKind::Code | LineKind::Fence | LineKind::Divider)
    )
}

impl Editor {
    /// The formats in effect at the selection or caret. Toolbar buttons light up from this.
    pub fn active_style(&self) -> Style {
        let parsed = self.now.doc.parse();
        let selection = &self.now.selection;
        if selection.is_empty() {
            parsed.attrs_at(&self.now.doc, selection.start).style
        } else {
            parsed.common_style(&self.now.doc, selection.clone())
        }
    }

    /// Toggle `style` on the selection (per-line within non-code content, keeping surrounding
    /// whitespace outside the delimiters), or insert/exit an empty delimiter pair at the caret
    /// when nothing is selected.
    pub fn toggle_style(&mut self, style: Style) {
        let (open, close) = delimiters(style);
        if open.is_empty() {
            return;
        }
        let range = self.now.selection.clone();
        let parsed = self.now.doc.parse();

        if range.is_empty() {
            let caret = range.start;
            let line = parsed.line_at(caret);
            if is_non_formatted_line(line.kind) {
                return;
            }
            // Toggle off an armed empty pair directly around the caret (`*|*`, `**|**`, etc.).
            if let Some((pair_range, pair_style)) = empty_pair_at(self.now.doc.text(), line, caret)
                && pair_style == style
            {
                self.history.checkpoint(&self.now);
                self.replace(pair_range, "");
                return;
            }
            // If caret is inside an existing matching construct, step out if at the end or
            // unwrap the construct.
            if let Some(found) = line.inlines.iter().rev().find(|c| {
                c.kind == InlineKind::Style(style) && caret >= c.inner.start && caret <= c.inner.end
            }) {
                let (open_r, close_r, inner_end) =
                    (found.open.clone(), found.close.clone(), found.inner.end);
                if caret == inner_end {
                    self.now.selection = close_r.end..close_r.end;
                    self.history.break_run();
                } else {
                    self.history.checkpoint(&self.now);
                    self.replace(close_r, "");
                    self.replace(open_r, "");
                }
                return;
            }
            // Insert empty delimiter pair and place caret inside so typed text is styled.
            self.history.checkpoint(&self.now);
            let inserted = format!("{open}{close}");
            self.replace(caret..caret, &inserted);
            let inside = caret + open.len();
            self.now.selection = inside..inside;
            return;
        }

        // Non-empty selection: collect per-line slices clamped to non-code `line.content`,
        // trimming leading/trailing whitespace so markers never hug spaces.
        enum LineOp {
            Unwrap {
                open_r: Range<usize>,
                close_r: Range<usize>,
                inner_len: usize,
            },
            Wrap {
                target: Range<usize>,
                inner_delims: Vec<Range<usize>>,
            },
        }

        let text = self.now.doc.text();
        let mut ops: Vec<LineOp> = Vec::new();
        for line in &parsed.lines {
            if line.end < range.start || line.start > range.end || is_non_formatted_line(line.kind)
            {
                continue;
            }
            let slice_start = line.content.start.max(range.start);
            let slice_end = line.content.end.min(range.end);
            if slice_start >= slice_end {
                continue;
            }
            let raw = &text[slice_start..slice_end];
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lead = raw.len() - raw.trim_start().len();
            let target = slice_start + lead..slice_start + lead + trimmed.len();

            if let Some(found) = line.inlines.iter().rev().find(|c| {
                c.kind == InlineKind::Style(style)
                    && target.start >= c.outer.start
                    && target.end <= c.outer.end
            }) {
                ops.push(LineOp::Unwrap {
                    open_r: found.open.clone(),
                    close_r: found.close.clone(),
                    inner_len: found.inner.len(),
                });
            } else {
                let mut inner_delims: Vec<Range<usize>> = Vec::new();
                for c in &line.inlines {
                    if c.kind == InlineKind::Style(style)
                        && c.outer.start >= target.start
                        && c.outer.end <= target.end
                    {
                        inner_delims.push(c.open.clone());
                        inner_delims.push(c.close.clone());
                    }
                }
                inner_delims.sort_unstable_by_key(|r| r.start);
                inner_delims.dedup();
                ops.push(LineOp::Wrap {
                    target,
                    inner_delims,
                });
            }
        }
        if ops.is_empty() {
            return;
        }

        // If every line is already wrapped, unwrap them all; otherwise wrap the unwrapped ones.
        let all_wrapped = ops.iter().all(|op| matches!(op, LineOp::Unwrap { .. }));
        self.history.checkpoint(&self.now);
        let single_line = ops.len() == 1;
        if all_wrapped {
            let mut single_sel = None;
            for op in ops.into_iter().rev() {
                if let LineOp::Unwrap {
                    open_r,
                    close_r,
                    inner_len,
                } = op
                {
                    let new_start = open_r.start;
                    self.replace(close_r, "");
                    self.replace(open_r, "");
                    if single_line {
                        single_sel = Some(new_start..new_start + inner_len);
                    }
                }
            }
            if let Some(sel) = single_sel {
                self.now.selection = sel;
            }
        } else {
            let mut single_sel = None;
            for op in ops.into_iter().rev() {
                if let LineOp::Wrap {
                    target,
                    inner_delims,
                } = op
                {
                    // Use `**` / `~~` if directly abutting word characters so single-marker
                    // word-boundary rules don't reject it.
                    let (o, c) = if style == Style::BOLD || style == Style::STRIKE {
                        let before_word = self.now.doc.text()[..target.start]
                            .chars()
                            .next_back()
                            .is_some_and(char::is_alphanumeric);
                        let after_word = self.now.doc.text()[target.end..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric);
                        if before_word || after_word {
                            if style == Style::BOLD {
                                ("**", "**")
                            } else {
                                ("~~", "~~")
                            }
                        } else {
                            (open, close)
                        }
                    } else {
                        (open, close)
                    };
                    self.replace(target.end..target.end, c);
                    let mut removed = 0usize;
                    for delim in inner_delims.into_iter().rev() {
                        removed += delim.len();
                        self.replace(delim, "");
                    }
                    self.replace(target.start..target.start, o);
                    if single_line {
                        single_sel = Some(target.start + o.len()..target.end - removed + o.len());
                    }
                }
            }
            if let Some(sel) = single_sel {
                self.now.selection = sel;
            }
        }
    }

    /// Clear every inline style delimiter overlapping the selection (or enclosing the caret).
    /// Links and block prefixes are kept.
    pub fn clear_styles(&mut self) {
        let range = self.now.selection.clone();
        let parsed = self.now.doc.parse();
        let mut removals: Vec<Range<usize>> = Vec::new();
        for line in &parsed.lines {
            if line.end < range.start || line.start > range.end {
                continue;
            }
            for c in &line.inlines {
                if !matches!(c.kind, InlineKind::Style(_)) {
                    continue;
                }
                let overlaps = if range.is_empty() {
                    range.start >= c.outer.start && range.start <= c.outer.end
                } else {
                    c.outer.end > range.start && c.outer.start < range.end
                };
                if overlaps {
                    removals.push(c.open.clone());
                    removals.push(c.close.clone());
                }
            }
        }
        if removals.is_empty() {
            return;
        }
        removals.sort_by_key(|r| r.start);
        removals.dedup();
        self.history.checkpoint(&self.now);
        for rem in removals.into_iter().rev() {
            self.replace(rem, "");
        }
    }

    /// The outer range of the markdown link `[label](url)` touched by the selection, if any.
    pub fn active_link(&self) -> Option<Range<usize>> {
        let parsed = self.now.doc.parse();
        parsed.link_at(&self.now.selection).map(|c| c.outer.clone())
    }

    /// Link the selection to `url` as `[label](url)`, preserving any atoms inside the
    /// selection (or updating the URL if already on a link). With nothing selected, inserts
    /// `url`.
    pub fn set_link(&mut self, url: &str) {
        self.set_link_with_text(url, None);
    }

    /// Link the selection (or insert at the caret) with `url` and optional explicit display
    /// `text`. When `text` is `Some` and non-empty, inserts or replaces with `[text](url)` (or
    /// wraps the selection in place when `text` matches the selected slice so inline atoms stay
    /// intact). When `text` is `None` or blank, behaves like [`Editor::set_link`].
    pub fn set_link_with_text(&mut self, url: &str, text: Option<&str>) {
        let range = self.now.selection.clone();
        let parsed = self.now.doc.parse();
        let explicit_label = text.map(str::trim).filter(|label| !label.is_empty());

        if let Some(existing) = parsed.link_at(&range) {
            self.history.checkpoint(&self.now);
            if let Some(label) = explicit_label
                && self.now.doc.text()[existing.inner.clone()] != *label
            {
                let outer = existing.outer.clone();
                let replacement = format!("[{label}]({url})");
                let end = outer.start + replacement.len();
                self.replace(outer, &replacement);
                self.now.selection = end..end;
            } else {
                let close_r = existing.close.clone();
                let replacement = format!("]({url})");
                let end = close_r.start + replacement.len();
                self.replace(close_r, &replacement);
                self.now.selection = end..end;
            }
            return;
        }
        let line = parsed.line_at(range.start);
        if is_non_formatted_line(line.kind) {
            return;
        }
        if range.is_empty() {
            self.history.checkpoint(&self.now);
            if let Some(label) = explicit_label {
                let inserted = format!("[{label}]({url})");
                let end = range.start + inserted.len();
                self.replace(range, &inserted);
                self.now.selection = end..end;
            } else {
                self.replace(range, url);
            }
            return;
        }
        // Clamp to a single line's non-empty content.
        let start = range.start.max(line.content.start);
        let end = range.end.min(line.content.end);
        if start >= end {
            return;
        }
        if let Some(label) = explicit_label {
            if self.now.doc.text()[start..end] == *label {
                // Label unchanged from the selected slice: wrap via two edge insertions so any
                // @mention or :emoji: atoms inside `range` stay intact.
                let suffix = format!("]({url})");
                self.history.checkpoint(&self.now);
                self.replace(end..end, &suffix);
                self.replace(start..start, "[");
                let after = end + 1 + suffix.len();
                self.now.selection = after..after;
            } else {
                let replacement = format!("[{label}]({url})");
                let after = start + replacement.len();
                self.history.checkpoint(&self.now);
                self.replace(start..end, &replacement);
                self.now.selection = after..after;
            }
            return;
        }
        if self.now.doc.text()[start..end].trim().is_empty() {
            return;
        }
        let suffix = format!("]({url})");
        self.history.checkpoint(&self.now);
        self.replace(end..end, &suffix);
        self.replace(start..start, "[");
        let after = end + 1 + suffix.len();
        self.now.selection = after..after;
    }

    /// Remove the markdown link wrapper around [`Editor::active_link`]; the label stays.
    pub fn unlink(&mut self) {
        let parsed = self.now.doc.parse();
        let Some(link) = parsed.link_at(&self.now.selection) else {
            return;
        };
        let (open_r, close_r) = (link.open.clone(), link.close.clone());
        let label_len = link.inner.len();
        let start = open_r.start;
        self.history.checkpoint(&self.now);
        self.replace(close_r, "");
        self.replace(open_r, "");
        self.now.selection = start..start + label_len;
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::editor::{Doc, LineKind};

    #[test]
    fn set_link_inside_block_prefix_clamped_user_edit_and_adjacent_code_blocks() {
        // 1. Selecting wholly inside a block prefix (e.g. `0..1` of `"- hello"`) and calling
        //    `set_link_with_text` with an explicit label must not panic on an inverted range.
        let mut ed = Editor::default();
        let mut doc = Doc::default();
        doc.append("- hello");
        ed.load(doc);
        ed.select(0..1);
        ed.set_link_with_text("https://example.com", Some("label"));
        assert_eq!(ed.doc().text(), "- hello");

        // 2. Empty `user_edit` clamps out-of-bounds selection to document length.
        ed.user_edit(0..0, "", 999..1000);
        assert_eq!(ed.selection(), 7..7);

        // 3. `toggle_code_block` across two adjacent fenced code blocks unwraps both instead of
        //    wrapping them in nested triple backticks.
        let mut ed2 = Editor::default();
        let text = "```\na\n```\n```\nb\n```";
        let mut doc2 = Doc::default();
        doc2.append(text);
        ed2.load(doc2);
        ed2.select(0..text.len());
        ed2.toggle_block(LineKind::Code);
        assert_eq!(ed2.doc().text(), "a\nb");
    }

    #[test]
    fn set_link_and_set_link_with_text_preserve_urls_for_inline_atoms() {
        use std::sync::Arc;

        use crate::editor::{Atom, Directory, from_mrkdwn};
        use slackless_core::types::rich_text::LinkElement;
        use slackless_core::types::{ChannelId, RichTextContainer, RichTextElement, UserId};

        struct TestDir;
        impl Directory for TestDir {
            fn mention(&self, id: &UserId) -> String {
                match id.as_str() {
                    "U1" => "Alice".into(),
                    other => other.into(),
                }
            }
            fn channel_name(&self, id: &ChannelId) -> String {
                id.as_str().to_owned()
            }
            fn emoji_text(&self, shortcode: &str) -> Option<String> {
                match shortcode {
                    "rocket" => Some("🚀".into()),
                    _ => None,
                }
            }
        }

        // 1. Linking an emoji atom via `set_link` and `set_link_with_text` preserves the URL
        //    across `to_mrkdwn`, `to_draft`, `from_mrkdwn(&doc.to_draft())`, and `to_rich_text`.
        for use_explicit_label in [false, true] {
            let mut ed = Editor::default();
            ed.place_atom(0..0, Atom::Emoji(Arc::from("rocket")), "🚀");
            ed.select(0.."🚀".len());
            if use_explicit_label {
                ed.set_link_with_text("https://example.com", Some("🚀"));
            } else {
                ed.set_link("https://example.com");
            }
            assert_eq!(ed.doc().to_mrkdwn(), "<https://example.com|:rocket:>");
            let draft = ed.doc().to_draft();
            assert_eq!(draft, "<https://example.com|:rocket:>");
            let restored = from_mrkdwn(&draft, &TestDir);
            assert_eq!(restored.text(), "[🚀](https://example.com)");
            assert_eq!(
                restored.parse().attrs_at(&restored, 1).link.as_deref(),
                Some("https://example.com")
            );
            let rt = ed.doc().to_rich_text();
            assert_eq!(
                rt.elements,
                vec![RichTextContainer::Section(
                    slackless_core::types::rich_text::RichTextSection {
                        elements: vec![RichTextElement::Link(LinkElement {
                            url: "https://example.com".to_owned(),
                            text: Some("🚀".to_owned()),
                            style: None,
                        })],
                    }
                )]
            );
        }

        // 2. Linking a mention atom via `set_link` and `set_link_with_text` preserves the URL
        //    across `to_mrkdwn`, `to_draft`, `from_mrkdwn(&doc.to_draft())`, and `to_rich_text`.
        for use_explicit_label in [false, true] {
            let mut ed = Editor::default();
            ed.place_atom(0..0, Atom::User(UserId::from("U1")), "@Alice");
            ed.select(0.."@Alice".len());
            if use_explicit_label {
                ed.set_link_with_text("https://example.com", Some("@Alice"));
            } else {
                ed.set_link("https://example.com");
            }
            assert_eq!(ed.doc().to_mrkdwn(), "<https://example.com|@Alice>");
            let draft = ed.doc().to_draft();
            assert_eq!(draft, "<https://example.com|@Alice>");
            let restored = from_mrkdwn(&draft, &TestDir);
            assert_eq!(restored.text(), "[@Alice](https://example.com)");
            assert_eq!(
                restored.parse().attrs_at(&restored, 1).link.as_deref(),
                Some("https://example.com")
            );
            let rt = ed.doc().to_rich_text();
            assert_eq!(
                rt.elements,
                vec![RichTextContainer::Section(
                    slackless_core::types::rich_text::RichTextSection {
                        elements: vec![RichTextElement::Link(LinkElement {
                            url: "https://example.com".to_owned(),
                            text: Some("@Alice".to_owned()),
                            style: None,
                        })],
                    }
                )]
            );
        }
    }

    #[test]
    fn intraword_toggle_bold_and_strike_round_trip_through_draft() {
        use crate::editor::from_mrkdwn;
        use slackless_core::domain::mrkdwn::PlainDirectory;

        for (style, expected) in [
            (Style::BOLD, "foo**bar**baz"),
            (Style::STRIKE, "foo~~bar~~baz"),
        ] {
            let mut ed = Editor::default();
            ed.load(Doc::from("foobarbaz"));
            ed.select(3..6);
            ed.toggle_style(style);
            assert_eq!(ed.doc().text(), expected);
            let draft = ed.doc().to_draft();
            assert_eq!(draft, expected);
            let restored = from_mrkdwn(&draft, &PlainDirectory);
            assert_eq!(restored.text(), expected);
            let parsed = restored.parse();
            assert!(parsed.attrs_at(&restored, 5).style.contains(style));
            assert!(!parsed.attrs_at(&restored, 1).style.contains(style));
            assert!(!parsed.attrs_at(&restored, 11).style.contains(style));
        }

        // Standalone word toggle still serializes with single markers in drafts.
        let mut standalone = Editor::default();
        standalone.load(Doc::from("hello bold world"));
        standalone.select(6..10);
        standalone.toggle_style(Style::BOLD);
        assert_eq!(standalone.doc().to_draft(), "hello *bold* world");
    }
}
