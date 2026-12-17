//! Document buffer, inline styles, block line kinds, and semantic inline atoms.

use std::ops::Range;
use std::sync::Arc;

use crate::types::rich_text::BroadcastRange;
use crate::types::{ChannelId, UserId, UsergroupId};

use super::parse::Piece;

/// A set of inline character formats.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Style(u8);

impl Style {
    pub const NONE: Style = Style(0);
    pub const BOLD: Style = Style(1);
    pub const ITALIC: Style = Style(1 << 1);
    pub const STRIKE: Style = Style(1 << 2);
    pub const CODE: Style = Style(1 << 3);
    pub const UNDERLINE: Style = Style(1 << 4);

    pub const fn contains(self, other: Style) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn with(self, other: Style) -> Style {
        Style(self.0 | other.0)
    }

    /// The formats both sets carry.
    pub const fn common(self, other: Style) -> Style {
        Style(self.0 & other.0)
    }

    pub const fn is_plain(self) -> bool {
        self.0 == 0
    }
}

/// What a run of text carries: its formats and the URL it links to.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct Attrs {
    pub style: Style,
    pub link: Option<Arc<str>>,
}

impl Attrs {
    pub fn is_plain(&self) -> bool {
        self.style.is_plain() && self.link.is_none()
    }
}

/// Unformatted text.
pub static PLAIN: Attrs = Attrs {
    style: Style::NONE,
    link: None,
};

/// How a line is laid out as a block; a plain paragraph line has none.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    Bullet,
    Ordered,
    Quote,
    /// A line inside a fenced code block.
    Code,
    /// An opening or closing ```` ``` ```` code fence line.
    Fence,
    /// A further line of the list item above it (Shift+Enter inside an item).
    Soft,
    /// A Big / Medium / Small heading line, `level` 1 to 3.
    Heading(u8),
    /// A horizontal rule (`---`); the line has no text of its own.
    Divider,
}

impl LineKind {
    /// The canonical markdown prefix inserted for this block kind.
    pub const fn markdown_prefix(self) -> &'static str {
        match self {
            LineKind::Bullet => "- ",
            LineKind::Ordered => "1. ",
            LineKind::Quote => "> ",
            LineKind::Soft => "    ",
            LineKind::Heading(1) => "# ",
            LineKind::Heading(2) => "## ",
            LineKind::Heading(_) => "### ",
            LineKind::Divider => "---",
            LineKind::Code | LineKind::Fence => "",
        }
    }
}

/// A semantic inline unit: user mention, channel reference, usergroup, broadcast, or emoji.
#[derive(Clone, PartialEq, Debug)]
pub enum Atom {
    User(UserId),
    Channel(ChannelId),
    Usergroup(UsergroupId),
    Broadcast(BroadcastRange),
    /// Shortcode without colons, in Slack's `name::skin-tone-N` form when toned.
    Emoji(Arc<str>),
}

/// An atom and the UTF-8 byte range it occupies in [`Doc::text`].
#[derive(Clone, PartialEq, Debug)]
pub struct Placed {
    pub range: Range<usize>,
    pub atom: Atom,
}

/// Editable markdown text with sorted, disjoint semantic atoms.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Doc {
    pub(super) text: String,
    pub(super) atoms: Vec<Placed>,
}

impl From<&str> for Doc {
    /// Plain or markdown text with no semantic atoms.
    fn from(text: &str) -> Self {
        Doc {
            text: text.to_owned(),
            atoms: Vec::new(),
        }
    }
}

impl Doc {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn atoms(&self) -> &[Placed] {
        &self.atoms
    }

    /// Whether nothing at all is typed.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Whether there is nothing to send: only whitespace and empty block prefixes.
    pub fn is_blank(&self) -> bool {
        let parsed = self.parse();
        parsed.lines.iter().all(|line| match line.kind {
            Some(LineKind::Divider) => false,
            Some(LineKind::Fence) => true,
            Some(LineKind::Code) => self.text[line.content.clone()].trim().is_empty(),
            _ => parsed
                .pieces(self, line.content.clone())
                .iter()
                .all(|piece| match piece {
                    Piece::Text { text, .. } => text.trim().is_empty(),
                    Piece::Atom { .. } => false,
                }),
        })
    }

    /// A copy without leading/trailing blank lines or empty list/quote/heading prefixes.
    pub fn trimmed(&self) -> Doc {
        let mut doc = self.clone();
        loop {
            let parsed = doc.parse();
            let Some(last) = parsed.lines.last() else {
                break;
            };
            let line_empty = match last.kind {
                Some(LineKind::Divider | LineKind::Fence) => false,
                _ => {
                    doc.text[last.content.clone()].trim().is_empty()
                        && !doc
                            .atoms
                            .iter()
                            .any(|a| a.range.start >= last.start && a.range.end <= last.end)
                }
            };
            if line_empty {
                let cut = if last.start > 0 { last.start - 1 } else { 0 };
                let end = doc.text.len();
                doc.replace(cut..end, "");
                if cut == 0 {
                    break;
                }
            } else {
                break;
            }
        }
        let floor = doc.atoms.last().map_or(0, |a| a.range.end);
        let trimmed_end = floor + doc.text[floor..].trim_end().len();
        if trimmed_end < doc.text.len() {
            let end = doc.text.len();
            doc.replace(trimmed_end..end, "");
        }
        let lead = doc.atoms.first().map_or(doc.text.len(), |a| a.range.start);
        let blank = lead - doc.text[..lead].trim_start().len();
        if blank > 0 {
            doc.replace(0..blank, "");
        }
        doc
    }

    /// Replace `range` with `text`. Any atom touched by `range` is dissolved.
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        let added = text.len();
        let moved = |offset: usize| offset - range.end + range.start + added;
        self.text.replace_range(range.clone(), text);

        self.atoms.retain_mut(|placed| {
            if placed.range.end <= range.start {
                return true;
            }
            if placed.range.start >= range.end {
                placed.range = moved(placed.range.start)..moved(placed.range.end);
                return true;
            }
            false
        });
    }

    /// Replace `range` with `atom`, shown as `text`.
    pub fn place(&mut self, range: Range<usize>, atom: Atom, text: &str) {
        self.replace(range.clone(), text);
        let placed = Placed {
            range: range.start..range.start + text.len(),
            atom,
        };
        let ix = self
            .atoms
            .partition_point(|other| other.range.start < placed.range.start);
        self.atoms.insert(ix, placed);
    }

    /// Add `text` at the end.
    pub fn append(&mut self, text: &str) {
        self.text.push_str(text);
    }

    /// Add `atom`, shown as `text`, at the end.
    pub fn append_atom(&mut self, atom: Atom, text: &str) {
        let start = self.text.len();
        self.text.push_str(text);
        let end = self.text.len();
        self.atoms.push(Placed {
            range: start..end,
            atom,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_and_attrs_bitmask_operations() {
        assert!(Style::NONE.is_plain());
        assert!(PLAIN.is_plain());

        let bi = Style::BOLD.with(Style::ITALIC);
        assert!(!bi.is_plain());
        assert!(bi.contains(Style::BOLD));
        assert!(bi.contains(Style::ITALIC));
        assert!(!bi.contains(Style::STRIKE));
        assert_eq!(bi.common(Style::ITALIC.with(Style::CODE)), Style::ITALIC);
        assert_eq!(Style::UNDERLINE.common(Style::BOLD), Style::NONE);

        let linked = Attrs {
            style: Style::NONE,
            link: Some(Arc::from("https://example.com")),
        };
        assert!(!linked.is_plain());
    }

    #[test]
    fn line_kind_markdown_prefixes_cover_all_variants() {
        assert_eq!(LineKind::Bullet.markdown_prefix(), "- ");
        assert_eq!(LineKind::Ordered.markdown_prefix(), "1. ");
        assert_eq!(LineKind::Quote.markdown_prefix(), "> ");
        assert_eq!(LineKind::Soft.markdown_prefix(), "    ");
        assert_eq!(LineKind::Heading(1).markdown_prefix(), "# ");
        assert_eq!(LineKind::Heading(2).markdown_prefix(), "## ");
        assert_eq!(LineKind::Heading(3).markdown_prefix(), "### ");
        assert_eq!(LineKind::Divider.markdown_prefix(), "---");
        assert_eq!(LineKind::Code.markdown_prefix(), "");
        assert_eq!(LineKind::Fence.markdown_prefix(), "");
    }

    #[test]
    fn doc_is_blank_handles_whitespace_prefixes_fences_dividers_and_atoms() {
        assert!(Doc::default().is_empty());
        assert!(Doc::from("").is_blank());
        assert!(Doc::from("   \n\t  ").is_blank());
        assert!(Doc::from("- \n> \n1. ").is_blank());
        assert!(Doc::from("```\n   \n```").is_blank());
        assert!(!Doc::from("```\nx\n```").is_blank());
        assert!(!Doc::from("---").is_blank());
        assert!(!Doc::from("hello").is_blank());

        let mut with_atom = Doc::from("  ");
        with_atom.append_atom(Atom::User(UserId::from("U1")), "@alice");
        assert!(!with_atom.is_blank());
        assert!(!with_atom.is_empty());
    }

    #[test]
    fn trimming_keeps_text_lines_and_placing_keeps_atoms_in_order() {
        assert_eq!(Doc::from("a\nb").trimmed().text(), "a\nb");

        let mut doc = Doc::from("a b c");
        for at in [4, 0, 2] {
            doc.place(at..at + 1, Atom::User(UserId::from("U1")), "x");
        }
        let starts: Vec<usize> = doc.atoms().iter().map(|a| a.range.start).collect();
        assert_eq!(starts, [0, 2, 4]);
    }

    #[test]
    fn doc_replace_and_place_shift_and_dissolve_atoms_correctly() {
        let mut doc = Doc::from("hi ");
        doc.append_atom(Atom::User(UserId::from("U1")), "@alice");
        doc.append(" and ");
        doc.append_atom(Atom::Channel(ChannelId::from("C1")), "#general");
        assert_eq!(doc.text(), "hi @alice and #general");
        assert_eq!(doc.atoms().len(), 2);
        assert_eq!(doc.atoms()[0].range, 3..9);
        assert_eq!(doc.atoms()[1].range, 14..22);

        // Insert before first atom -> shifts both atoms right.
        doc.replace(0..0, "oh ");
        assert_eq!(doc.text(), "oh hi @alice and #general");
        assert_eq!(doc.atoms()[0].range, 6..12);
        assert_eq!(doc.atoms()[1].range, 17..25);

        // Insert right at start of first atom -> shifts both atoms right without dissolving.
        doc.replace(6..6, "!");
        assert_eq!(doc.text(), "oh hi !@alice and #general");
        assert_eq!(doc.atoms()[0].range, 7..13);
        assert_eq!(doc.atoms()[1].range, 18..26);

        // Insert right at end of first atom -> first stays, second shifts right.
        doc.replace(13..13, ",");
        assert_eq!(doc.text(), "oh hi !@alice, and #general");
        assert_eq!(doc.atoms()[0].range, 7..13);
        assert_eq!(doc.atoms()[1].range, 19..27);

        // Edit touching inside first atom dissolves only the first atom.
        doc.replace(9..10, "A");
        assert_eq!(doc.text(), "oh hi !@aAice, and #general");
        assert_eq!(doc.atoms().len(), 1);
        assert_eq!(doc.atoms()[0].atom, Atom::Channel(ChannelId::from("C1")));
        assert_eq!(doc.atoms()[0].range, 19..27);

        // Place a new atom before the remaining one -> kept sorted by range.start.
        doc.place(0..2, Atom::Broadcast(BroadcastRange::Here), "@here");
        assert_eq!(doc.text(), "@here hi !@aAice, and #general");
        assert_eq!(doc.atoms().len(), 2);
        assert_eq!(doc.atoms()[0].range, 0..5);
        assert_eq!(doc.atoms()[1].range, 22..30);
    }

    #[test]
    fn doc_trimmed_strips_outer_whitespace_and_empty_trailing_lines_while_keeping_atoms() {
        let mut doc = Doc::from("  \n");
        doc.append_atom(Atom::User(UserId::from("U1")), "@alice");
        doc.append("  \n- \n> \n   ");
        let trimmed = doc.trimmed();
        assert_eq!(trimmed.text(), "@alice");
        assert_eq!(trimmed.atoms().len(), 1);
        assert_eq!(trimmed.atoms()[0].range, 0..6);

        // Dividers and fenced code blocks at the end are preserved.
        assert_eq!(Doc::from("hi\n---\n  ").trimmed().text(), "hi\n---");
        assert_eq!(Doc::from("```\nx\n```\n").trimmed().text(), "```\nx\n```");
        // Empty-prefix-only document trims to empty.
        assert_eq!(Doc::from("- ").trimmed().text(), "");
    }
}
