//! Pure canvas text formatting, selection wrap/unwrap, table editing, slash command detection,
//! emoji quick-insert, and file-upload markdown helpers (`F-COLLAB-133..136`, `F-COLLAB-139..140`,
//! `F-COLLAB-143`).

use std::ops::Range;

use crate::canvas::model::serialize_markdown_table;
use crate::canvas::parse::{
    is_markdown_table_separator, split_markdown_table_row, strip_numbered_prefix,
};

/// Inline markdown formatting actions for the canvas selection bar (`F-COLLAB-133`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineFormat {
    Bold,
    Italic,
    Strike,
    Code,
    Link,
}

/// Block / line-level formatting actions for the canvas toolbar (`F-COLLAB-133..136`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockFormat {
    CycleHeading,
    Quote,
    Bullet,
    Numbered,
    Checklist,
    Table,
    CodeBlock,
    Divider,
}

/// Slash command entries available via `/` at line start or the `+ Insert` palette (`F-COLLAB-143`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    Heading1,
    Heading2,
    Heading3,
    BulletList,
    NumberedList,
    Checklist,
    Quote,
    CodeBlock,
    Table,
    Divider,
    Emoji,
    File,
}

/// Display metadata for one slash-command entry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlashCommandSpec {
    pub(crate) cmd: SlashCommand,
    pub(crate) trigger: &'static str,
    pub(crate) label: &'static str,
    pub(crate) description: &'static str,
}

pub(crate) const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        cmd: SlashCommand::Heading1,
        trigger: "h1",
        label: "Heading 1",
        description: "Large section heading (#)",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Heading2,
        trigger: "h2",
        label: "Heading 2",
        description: "Medium section heading (##)",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Heading3,
        trigger: "h3",
        label: "Heading 3",
        description: "Small section heading (###)",
    },
    SlashCommandSpec {
        cmd: SlashCommand::BulletList,
        trigger: "bullet",
        label: "Bullet list",
        description: "Unordered list (- )",
    },
    SlashCommandSpec {
        cmd: SlashCommand::NumberedList,
        trigger: "numbered",
        label: "Numbered list",
        description: "Ordered list (1. )",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Checklist,
        trigger: "checklist",
        label: "Checklist",
        description: "Interactive task checklist (- [ ] )",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Quote,
        trigger: "quote",
        label: "Quote",
        description: "Blockquote callout (> )",
    },
    SlashCommandSpec {
        cmd: SlashCommand::CodeBlock,
        trigger: "code",
        label: "Code block",
        description: "Fenced code snippet (```)",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Table,
        trigger: "table",
        label: "Table",
        description: "3-column markdown table",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Divider,
        trigger: "divider",
        label: "Divider",
        description: "Horizontal rule (---)",
    },
    SlashCommandSpec {
        cmd: SlashCommand::Emoji,
        trigger: "emoji",
        label: "Emoji",
        description: "Open quick emoji picker",
    },
    SlashCommandSpec {
        cmd: SlashCommand::File,
        trigger: "file",
        label: "Upload file",
        description: "Attach or embed a file/image",
    },
];

/// Curated frequently-used shortcodes for the canvas editor emoji quick-insert popover (`F-COLLAB-139`).
pub(crate) const CANVAS_QUICK_EMOJIS: &[&str] = &[
    "white_check_mark",
    "rocket",
    "tada",
    "fire",
    "bulb",
    "eyes",
    "thumbsup",
    "warning",
    "star",
    "sparkles",
    "heart",
    "memo",
    "calendar",
    "pushpin",
    "link",
    "100",
    "hammer_and_wrench",
    "chart_with_upwards_trend",
];

/// Clamp a byte index to the nearest valid UTF-8 char boundary <= `idx` within `text`.
fn clamp_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn clamp_range(text: &str, range: Range<usize>) -> Range<usize> {
    let a = clamp_boundary(text, range.start);
    let b = clamp_boundary(text, range.end);
    if a <= b { a..b } else { b..a }
}

/// Insert `snippet` replacing `selection`, returning `(new_text, caret_range_after_snippet)`.
pub(crate) fn insert_text_at(
    text: &str,
    selection: Range<usize>,
    snippet: &str,
) -> (String, Range<usize>) {
    let sel = clamp_range(text, selection);
    let mut out = String::with_capacity(text.len() + snippet.len());
    out.push_str(&text[..sel.start]);
    out.push_str(snippet);
    out.push_str(&text[sel.end..]);
    let end = sel.start + snippet.len();
    (out, end..end)
}

/// Toggle or wrap the active selection with inline markdown formatting (`F-COLLAB-133`).
/// Falls back cleanly to placeholder insertion at the cursor/end when no text is selected.
pub(crate) fn apply_inline_format(
    text: &str,
    selection: Range<usize>,
    fmt: InlineFormat,
) -> (String, Range<usize>) {
    let sel = clamp_range(text, selection);
    if fmt == InlineFormat::Link {
        return apply_link_format(text, sel);
    }
    let (marker, placeholder) = match fmt {
        InlineFormat::Bold => ("**", "bold"),
        InlineFormat::Italic => ("*", "italic"),
        InlineFormat::Strike => ("~~", "strikethrough"),
        InlineFormat::Code => ("`", "code"),
        InlineFormat::Link => unreachable!(),
    };
    let mlen = marker.len();

    if sel.is_empty() {
        let wrapped = format!("{marker}{placeholder}{marker}");
        let (out, _) = insert_text_at(text, sel.clone(), &wrapped);
        let inner_start = sel.start + mlen;
        let inner_end = inner_start + placeholder.len();
        return (out, inner_start..inner_end);
    }

    let selected = &text[sel.clone()];
    // Case 1: markers are inside the selection (`**word**` selected).
    if selected.len() >= mlen * 2 && selected.starts_with(marker) && selected.ends_with(marker) {
        // Avoid stripping `**` when toggling single `*` italic on bold-only text (`**word**`),
        // while allowing italic unwrap on bold+italic (`***word***` -> `**word**`).
        let is_bold_not_italic = fmt == InlineFormat::Italic
            && selected.starts_with("**")
            && selected.ends_with("**")
            && !(selected.starts_with("***") && selected.ends_with("***"));
        let inner = &selected[mlen..selected.len() - mlen];
        // Don't strip outer markers across multiple disjoint formatted spans like `**a** and **b**`.
        let inner_check = if fmt == InlineFormat::Italic {
            inner
                .strip_prefix("**")
                .and_then(|s| s.strip_suffix("**"))
                .unwrap_or(inner)
        } else {
            inner
        };
        if !is_bold_not_italic && !inner_check.contains(marker) {
            let mut out = String::with_capacity(text.len() - mlen * 2);
            out.push_str(&text[..sel.start]);
            out.push_str(inner);
            out.push_str(&text[sel.end..]);
            return (out, sel.start..(sel.start + inner.len()));
        }
    }

    // Case 2: markers immediately surround the selection (`**` before, `**` after).
    // Use `ends_with` / `starts_with` on the already-boundary-aligned prefix/suffix slices so
    // adjacent multi-byte UTF-8 characters can never cause a mid-character byte slice panic.
    let before = &text[..sel.start];
    let after = &text[sel.end..];
    let surrounded = before.ends_with(marker) && after.starts_with(marker);
    let bold_guard = fmt == InlineFormat::Italic
        && before.ends_with("**")
        && after.starts_with("**")
        && !(before.ends_with("***") && after.starts_with("***"));
    if surrounded && !bold_guard {
        let mut out = String::with_capacity(text.len() - mlen * 2);
        out.push_str(&text[..sel.start - mlen]);
        out.push_str(selected);
        out.push_str(&text[sel.end + mlen..]);
        let new_start = sel.start - mlen;
        return (out, new_start..(new_start + selected.len()));
    }

    // Case 3: wrap selection.
    let mut out = String::with_capacity(text.len() + mlen * 2);
    out.push_str(&text[..sel.start]);
    out.push_str(marker);
    out.push_str(selected);
    out.push_str(marker);
    out.push_str(&text[sel.end..]);
    let new_start = sel.start + mlen;
    (out, new_start..(new_start + selected.len()))
}

fn apply_link_format(text: &str, sel: Range<usize>) -> (String, Range<usize>) {
    if sel.is_empty() {
        let snippet = "[label](https://)";
        let (out, _) = insert_text_at(text, sel.clone(), snippet);
        let url_start = sel.start + "[label](".len();
        let url_end = url_start + "https://".len();
        return (out, url_start..url_end);
    }
    let selected = &text[sel.clone()];
    // If the entire selection is a single `[label](url)`, unwrap to `label`.
    if let Some(rest) = selected.strip_prefix('[')
        && let Some(mid) = rest.find("](")
        && let Some(url_part) = rest[mid + 2..].strip_suffix(')')
        && !rest[..mid].contains(']')
        && !url_part.contains(')')
    {
        let label = &rest[..mid];
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..sel.start]);
        out.push_str(label);
        out.push_str(&text[sel.end..]);
        return (out, sel.start..(sel.start + label.len()));
    }
    let snippet = format!("[{selected}](https://)");
    let mut out = String::with_capacity(text.len() + 11);
    out.push_str(&text[..sel.start]);
    out.push_str(&snippet);
    out.push_str(&text[sel.end..]);
    let url_start = sel.start + 1 + selected.len() + 2;
    let url_end = url_start + "https://".len();
    (out, url_start..url_end)
}

/// Compute the byte range covering all complete lines intersecting `sel`.
fn line_span_for_selection(text: &str, sel: Range<usize>) -> Range<usize> {
    let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
    let end_probe = if sel.end > sel.start && text.as_bytes().get(sel.end - 1) == Some(&b'\n') {
        sel.end - 1
    } else {
        sel.end
    };
    let end = text[end_probe..]
        .find('\n')
        .map_or(text.len(), |off| end_probe + off);
    start..end
}

/// Apply block / line-level formatting to the active selection or current line (`F-COLLAB-133..136`).
pub(crate) fn apply_block_format(
    text: &str,
    selection: Range<usize>,
    fmt: BlockFormat,
) -> (String, Range<usize>) {
    let sel = clamp_range(text, selection);
    match fmt {
        BlockFormat::Table => return insert_markdown_table(text, sel),
        BlockFormat::Divider => {
            let snippet = if text.trim().is_empty() {
                "---"
            } else if sel.start == text.len() {
                "\n\n---"
            } else {
                "\n---\n"
            };
            return insert_text_at(text, sel, snippet);
        }
        BlockFormat::CodeBlock => {
            if !sel.is_empty() {
                let selected = &text[sel.clone()];
                let wrapped = format!("```\n{selected}\n```");
                let (out, _) = insert_text_at(text, sel.clone(), &wrapped);
                let inner_start = sel.start + 4;
                return (out, inner_start..(inner_start + selected.len()));
            }
            let snippet = if text.trim().is_empty() {
                "```\ncode\n```"
            } else {
                "\n\n```\ncode\n```"
            };
            let prefix_len = snippet.len() - "code\n```".len();
            let (out, _) = insert_text_at(text, sel.clone(), snippet);
            let start = sel.start + prefix_len;
            return (out, start..(start + 4));
        }
        _ => {}
    }

    if text.trim().is_empty() {
        let placeholder = match fmt {
            BlockFormat::CycleHeading => "# Heading",
            BlockFormat::Quote => "> Quoted note",
            BlockFormat::Bullet => "- List item",
            BlockFormat::Numbered => "1. First item",
            BlockFormat::Checklist => "- [ ] Task item",
            BlockFormat::Table | BlockFormat::CodeBlock | BlockFormat::Divider => unreachable!(),
        };
        let end = placeholder.len();
        return (placeholder.to_owned(), end..end);
    }

    let span = line_span_for_selection(text, sel);
    let segment = &text[span.clone()];
    let lines: Vec<&str> = segment.split('\n').collect();

    let transformed: Vec<String> = match fmt {
        BlockFormat::CycleHeading => lines.iter().map(|l| cycle_heading_line(l)).collect(),
        BlockFormat::Quote => {
            let all_quoted = lines
                .iter()
                .all(|l| l.trim_start().starts_with("> ") || l.trim() == ">");
            lines
                .iter()
                .map(|l| {
                    let t = l.trim_start();
                    if all_quoted {
                        t.strip_prefix("> ")
                            .or_else(|| t.strip_prefix('>'))
                            .unwrap_or(t)
                            .to_owned()
                    } else if t.is_empty() {
                        "> ".to_owned()
                    } else {
                        format!("> {t}")
                    }
                })
                .collect()
        }
        BlockFormat::Bullet => {
            let all_bullets = lines
                .iter()
                .all(|l| l.trim_start().starts_with("- ") || l.trim_start().starts_with("* "));
            lines
                .iter()
                .map(|l| {
                    let t = l.trim_start();
                    if all_bullets {
                        t.strip_prefix("- ")
                            .or_else(|| t.strip_prefix("* "))
                            .unwrap_or(t)
                            .to_owned()
                    } else {
                        format!("- {t}")
                    }
                })
                .collect()
        }
        BlockFormat::Numbered => {
            let all_numbered = lines
                .iter()
                .all(|l| strip_numbered_prefix(l.trim_start()).is_some());
            lines
                .iter()
                .enumerate()
                .map(|(ix, l)| {
                    let t = l.trim_start();
                    if all_numbered {
                        strip_numbered_prefix(t).unwrap_or(t).to_owned()
                    } else {
                        format!("{}. {t}", ix + 1)
                    }
                })
                .collect()
        }
        BlockFormat::Checklist => {
            let all_checked_list = lines.iter().all(|l| {
                let t = l.trim_start();
                t.starts_with("- [ ] ") || t.starts_with("- [x] ") || t.starts_with("- [X] ")
            });
            lines
                .iter()
                .map(|l| {
                    let t = l.trim_start();
                    if all_checked_list {
                        t.strip_prefix("- [ ] ")
                            .or_else(|| t.strip_prefix("- [x] "))
                            .or_else(|| t.strip_prefix("- [X] "))
                            .unwrap_or(t)
                            .to_owned()
                    } else {
                        format!("- [ ] {t}")
                    }
                })
                .collect()
        }
        BlockFormat::Table | BlockFormat::CodeBlock | BlockFormat::Divider => unreachable!(),
    };

    let replacement = transformed.join("\n");
    let mut out = String::with_capacity(text.len() + 16);
    out.push_str(&text[..span.start]);
    out.push_str(&replacement);
    out.push_str(&text[span.end..]);
    let new_end = span.start + replacement.len();
    (out, span.start..new_end)
}

fn cycle_heading_line(line: &str) -> String {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("### ") {
        rest.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("## ") {
        format!("### {rest}")
    } else if let Some(rest) = trimmed.strip_prefix("# ") {
        format!("## {rest}")
    } else {
        format!("# {trimmed}")
    }
}

/// Insert a default 3-column markdown pipe table at `selection` (`F-COLLAB-136`).
pub(crate) fn insert_markdown_table(text: &str, selection: Range<usize>) -> (String, Range<usize>) {
    let template =
        "| Column 1 | Column 2 | Column 3 |\n| --- | --- | --- |\n| Value 1 | Value 2 | Value 3 |";
    let sel = clamp_range(text, selection);
    let snippet = if text.trim().is_empty() || sel.start == 0 || text[..sel.start].ends_with("\n\n")
    {
        template.to_owned()
    } else if text[..sel.start].ends_with('\n') {
        format!("\n{template}")
    } else {
        format!("\n\n{template}")
    };
    insert_text_at(text, sel, &snippet)
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    // Single-line backtick spans (e.g. ````inline````) are not fenced code blocks.
    if ch == '`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((ch, len))
}

fn is_fence_close(trimmed: &str, fence_char: char, fence_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= fence_len && trimmed[count..].trim().is_empty()
}

/// Locate the markdown pipe table covering `cursor_line` (or the last table in `lines`), returning
/// `(start_line_ix, end_line_ix_exclusive)`. Skips fenced code blocks (` ``` ` / `~~~`) and
/// recognizes valid GFM tables with or without leading pipes (`Col 1 | Col 2\n--- | ---`).
fn find_markdown_table_lines(lines: &[&str], cursor_line: usize) -> Option<(usize, usize)> {
    let mut in_code = vec![false; lines.len()];
    let mut open_fence: Option<(char, usize)> = None;
    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some((fch, flen)) = open_fence {
            in_code[idx] = true;
            if is_fence_close(trimmed, fch, flen) {
                open_fence = None;
            }
        } else if let Some(fence) = parse_fence_open(trimmed) {
            in_code[idx] = true;
            open_fence = Some(fence);
        }
    }

    let mut tables = Vec::new();
    let mut i = 1;
    while i < lines.len() {
        if !in_code[i]
            && !in_code[i - 1]
            && is_markdown_table_separator(lines[i])
            && lines[i - 1].contains('|')
            && !is_markdown_table_separator(lines[i - 1])
        {
            let start = i - 1;
            let mut end = i + 1;
            while end < lines.len() && !in_code[end] {
                let trimmed = lines[end].trim();
                if trimmed.is_empty()
                    || !trimmed.contains('|')
                    || is_markdown_table_separator(trimmed)
                {
                    break;
                }
                end += 1;
            }
            tables.push((start, end));
            i = end + 1;
        } else {
            i += 1;
        }
    }
    tables
        .iter()
        .copied()
        .find(|&(s, e)| cursor_line >= s && cursor_line < e)
        .or_else(|| tables.last().copied())
}

fn cursor_line_index(text: &str, cursor: usize) -> usize {
    let clamped = clamp_boundary(text, cursor);
    text[..clamped].bytes().filter(|&b| b == b'\n').count()
}

/// Append a new empty row to the markdown table at `cursor` (or insert a new table if none exists)
/// (`F-COLLAB-136`).
pub(crate) fn add_table_row_at(text: &str, cursor: usize) -> (String, Range<usize>) {
    let lines: Vec<&str> = text.lines().collect();
    let cur_line = cursor_line_index(text, cursor);
    let Some((start, end)) = find_markdown_table_lines(&lines, cur_line) else {
        let c = clamp_boundary(text, cursor);
        return insert_markdown_table(text, c..c);
    };
    let mut header = split_markdown_table_row(lines[start]);
    let mut col_count = header.len().max(1);
    let mut rows = Vec::new();
    for &line in &lines[start + 1..end] {
        if is_markdown_table_separator(line) {
            continue;
        }
        let cells = split_markdown_table_row(line);
        col_count = col_count.max(cells.len());
        rows.push(cells);
    }
    header.resize(col_count, String::new());
    for row in &mut rows {
        row.resize(col_count, String::new());
    }
    rows.push(vec![String::new(); col_count]);
    let rebuilt = serialize_markdown_table(&header, &rows);
    replace_line_range(&lines, start, end, &rebuilt)
}

/// Append a new column to the markdown table at `cursor` (or insert a new table if none exists)
/// (`F-COLLAB-136`).
pub(crate) fn add_table_column_at(text: &str, cursor: usize) -> (String, Range<usize>) {
    let lines: Vec<&str> = text.lines().collect();
    let cur_line = cursor_line_index(text, cursor);
    let Some((start, end)) = find_markdown_table_lines(&lines, cur_line) else {
        let c = clamp_boundary(text, cursor);
        return insert_markdown_table(text, c..c);
    };
    let mut header = split_markdown_table_row(lines[start]);
    let mut base_cols = header.len().max(1);
    let mut rows = Vec::new();
    for &line in &lines[start + 1..end] {
        if is_markdown_table_separator(line) {
            continue;
        }
        let cells = split_markdown_table_row(line);
        base_cols = base_cols.max(cells.len());
        rows.push(cells);
    }
    header.resize(base_cols, String::new());
    header.push(format!("Column {}", header.len() + 1));
    let col_count = header.len();
    for row in &mut rows {
        row.resize(col_count, String::new());
    }
    let rebuilt = serialize_markdown_table(&header, &rows);
    replace_line_range(&lines, start, end, &rebuilt)
}

fn replace_line_range(
    lines: &[&str],
    start: usize,
    end: usize,
    replacement: &str,
) -> (String, Range<usize>) {
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len() + 2);
    for &l in &lines[..start] {
        out_lines.push(l.to_owned());
    }
    let prefix_bytes: usize = out_lines.iter().map(|l| l.len() + 1).sum();
    for l in replacement.lines() {
        out_lines.push(l.to_owned());
    }
    let end_bytes = prefix_bytes + replacement.len();
    for &l in &lines[end..] {
        out_lines.push(l.to_owned());
    }
    (out_lines.join("\n"), end_bytes..end_bytes)
}

/// Detect a `/query` slash-command trigger at the start of the active line right before `cursor`
/// (`F-COLLAB-143`). Returns `(byte_range_of_slash_query, lowercase_query)`.
pub(crate) fn detect_slash_query(text: &str, cursor: usize) -> Option<(Range<usize>, String)> {
    let cur = clamp_boundary(text, cursor);
    let line_start = text[..cur].rfind('\n').map_or(0, |i| i + 1);
    let before = &text[line_start..cur];
    let trimmed_start = before.trim_start();
    let leading_ws = before.len() - trimmed_start.len();
    let after_slash = trimmed_start.strip_prefix('/')?;
    if after_slash
        .chars()
        .any(|c| c.is_whitespace() || c == '/' || c == '`')
    {
        return None;
    }
    let slash_pos = line_start + leading_ws;
    Some((slash_pos..cur, after_slash.to_ascii_lowercase()))
}

/// Filter slash commands matching `query` by trigger, label, or description (`F-COLLAB-143`).
pub(crate) fn filter_slash_commands(query: &str) -> Vec<&'static SlashCommandSpec> {
    let q = query.trim().to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .filter(|spec| {
            q.is_empty()
                || spec.trigger.contains(&q)
                || spec.label.to_ascii_lowercase().contains(&q)
                || spec.description.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

/// Apply a slash command by replacing `replace_range` (the `/query` or active selection) with its
/// markdown snippet (`F-COLLAB-143`).
pub(crate) fn apply_slash_command(
    text: &str,
    replace_range: Range<usize>,
    cmd: SlashCommand,
) -> (String, Range<usize>) {
    let range = clamp_range(text, replace_range);
    let snippet = match cmd {
        SlashCommand::Heading1 => "# Heading",
        SlashCommand::Heading2 => "## Section",
        SlashCommand::Heading3 => "### Subheading",
        SlashCommand::BulletList => "- List item",
        SlashCommand::NumberedList => "1. First item",
        SlashCommand::Checklist => "- [ ] Task item",
        SlashCommand::Quote => "> Quoted note",
        SlashCommand::CodeBlock => "```\ncode\n```",
        SlashCommand::Table => {
            "| Column 1 | Column 2 | Column 3 |\n| --- | --- | --- |\n| Value 1 | Value 2 | Value 3 |"
        }
        SlashCommand::Divider => "---",
        SlashCommand::Emoji | SlashCommand::File => "",
    };
    insert_text_at(text, range, snippet)
}

/// Whether `filename` has an image file extension that should render as `![name](url)`.
pub(crate) fn is_image_filename(filename: &str) -> bool {
    let Some((_, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
    )
}

/// Format an uploaded file as Slack canvas markdown (`![name](url)` for images, `[name](url)`
/// for other files; `F-COLLAB-140`).
pub(crate) fn canvas_file_markdown(filename: &str, url: &str) -> String {
    if is_image_filename(filename) {
        format!("![{filename}]({url})")
    } else {
        format!("[{filename}]({url})")
    }
}

/// Swap the last non-empty line with its neighbor (`delta = -1` moves up, `1` moves down, `F-SHELL-269`).
pub(crate) fn move_last_line(markdown: &str, delta: isize) -> String {
    let mut lines: Vec<String> = markdown.lines().map(str::to_owned).collect();
    let Some(ix) = lines.iter().rposition(|l| !l.trim().is_empty()) else {
        return markdown.to_owned();
    };
    let target = ix as isize + delta;
    if target < 0 || target as usize >= lines.len() {
        return markdown.to_owned();
    }
    lines.swap(ix, target as usize);
    lines.join("\n")
}

#[cfg(test)]
mod utf8_tests {
    use super::*;

    #[test]
    fn apply_inline_format_handles_adjacent_multibyte_utf8_without_panicking() {
        let (out1, _) = apply_inline_format("éword!", 2..6, InlineFormat::Italic);
        assert_eq!(out1, "é*word*!");

        let (out2, _) = apply_inline_format("🎉word🎉", 4..8, InlineFormat::Bold);
        assert_eq!(out2, "🎉**word**🎉");

        let (out3, _) = apply_inline_format("é*word*é", 3..7, InlineFormat::Italic);
        assert_eq!(out3, "éwordé");
    }

    #[test]
    fn apply_link_and_inline_format_handle_multi_span_bold_italic_and_extensionless_images() {
        // Multi-link and trailing-paren selections must not be falsely unwrapped with data loss.
        let multi = "[first](https://a.com) and [second](https://b.com)";
        let (out_multi, _) = apply_link_format(multi, 0..multi.len());
        assert!(out_multi.contains("second"));

        let paren = "[docs](https://a.com) (see note)";
        let (out_paren, _) = apply_link_format(paren, 0..paren.len());
        assert!(out_paren.contains("(see note)"));

        // Single valid link still unwraps cleanly.
        let single = "[docs](https://a.com)";
        let (out_single, sel_single) = apply_link_format(single, 0..single.len());
        assert_eq!(out_single, "docs");
        assert_eq!(sel_single, 0..4);

        // Two disjoint bold spans selected together must not strip outer markers and corrupt both.
        let two_bold = "**foo** and **bar**";
        let (out_two, _) = apply_inline_format(two_bold, 0..two_bold.len(), InlineFormat::Bold);
        assert_ne!(out_two, "foo** and **bar");

        // Bold+italic `***hello***` toggled with Italic unwraps to `**hello**` (not `****hello****`),
        // both when outer markers are selected and when only inner text is selected.
        let bi = "***hello***";
        let (out_bi, _) = apply_inline_format(bi, 0..bi.len(), InlineFormat::Italic);
        assert_eq!(out_bi, "**hello**");
        let (out_bi_inner, sel_inner) = apply_inline_format(bi, 3..8, InlineFormat::Italic);
        assert_eq!(out_bi_inner, "**hello**");
        assert_eq!(sel_inner, 2..7);

        // Extensionless filenames matching an image extension must not be classified as images.
        assert!(!is_image_filename("png"));
        assert!(!is_image_filename("jpg"));
        assert!(!is_image_filename("svg"));
        assert!(is_image_filename("photo.PNG"));
        assert!(is_image_filename("diagram.svg"));
    }

    #[test]
    fn find_markdown_table_skips_fenced_code_blocks_and_supports_pipeless_gfm_tables() {
        // Pipes inside ``` and ~~~ fenced code blocks must NEVER be treated as tables.
        let backtick_code = "```markdown\n| Fake | Table |\n| --- | --- |\n| 1 | 2 |\n```";
        let bt_lines: Vec<&str> = backtick_code.lines().collect();
        assert_eq!(find_markdown_table_lines(&bt_lines, 2), None);

        let tilde_code = "~~~\nFake | Table\n--- | ---\n1 | 2\n~~~";
        let tilde_lines: Vec<&str> = tilde_code.lines().collect();
        assert_eq!(find_markdown_table_lines(&tilde_lines, 2), None);

        // Adding a row when only a fenced code block contains pipes leaves the code block untouched.
        let (after_code_row, _) = add_table_row_at(backtick_code, backtick_code.len());
        assert!(
            after_code_row.starts_with(backtick_code),
            "code block pipes must stay intact: {after_code_row}"
        );
        assert!(
            after_code_row.contains("| Column 1 | Column 2 | Column 3 |"),
            "should insert a new table outside the code block"
        );

        // Valid GFM table WITHOUT leading/trailing pipes is detected and edited cleanly.
        let gfm = "Col 1 | Col 2\n--- | ---\nVal 1 | Val 2";
        let gfm_lines: Vec<&str> = gfm.lines().collect();
        assert_eq!(find_markdown_table_lines(&gfm_lines, 1), Some((0, 3)));

        let (gfm_row, _) = add_table_row_at(gfm, 0);
        assert_eq!(gfm_row.lines().count(), 4);
        assert!(gfm_row.contains("| Col 1 | Col 2 |"));
        assert!(gfm_row.contains("| Val 1 | Val 2 |"));

        let (gfm_col, _) = add_table_column_at(gfm, 0);
        assert!(gfm_col.contains("| Col 1 | Col 2 | Column 3 |"));
        assert!(gfm_col.contains("| Val 1 | Val 2 |  |"));

        // Consecutive pipe lines without a separator line are NOT a table.
        let non_table = "| not a table |\n| still not a table |";
        let non_lines: Vec<&str> = non_table.lines().collect();
        assert_eq!(find_markdown_table_lines(&non_lines, 0), None);
    }

    #[test]
    fn table_add_row_and_col_preserve_pipes_inside_inline_backtick_code_spans() {
        let md = "| Expr | Desc |\n| --- | --- |\n| `a | b` | bitwise or |";

        let (with_row, _) = add_table_row_at(md, 0);
        assert_eq!(
            with_row,
            "| Expr | Desc |\n| --- | --- |\n| `a \\| b` | bitwise or |\n|  |  |"
        );

        let (with_col, _) = add_table_column_at(md, 0);
        assert_eq!(
            with_col,
            "| Expr | Desc | Column 3 |\n| --- | --- | --- |\n| `a \\| b` | bitwise or |  |"
        );

        // Round-tripping + Row after + Col preserves the 3-column structure without adding bogus columns.
        let (with_col_and_row, _) = add_table_row_at(&with_col, 0);
        assert_eq!(
            with_col_and_row,
            "| Expr | Desc | Column 3 |\n| --- | --- | --- |\n| `a \\| b` | bitwise or |  |\n|  |  |  |"
        );
    }
}
