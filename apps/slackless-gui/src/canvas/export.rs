//! Canvas Print and PDF export helpers and print-availability policy guard (`F-COLLAB-182`,
//! `F-COLLAB-184`).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use gpui_kit::gpui::{App, Window};
use slackless_core::api::CanvasMeta;

use crate::canvas::mentions::{CanvasInlineSegment, parse_inline_canvas_segments};
use crate::canvas::model::{CanvasBlock, CanvasDoc};
use crate::canvas::parse::resolve_canvas_emoji;

/// Counter ensuring concurrent print/PDF exports never collide on temp HTML paths.
static EXPORT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Maximum age before temporary canvas export HTML files are pruned.
const TEMP_HTML_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Maximum number of recent temporary canvas export HTML files retained on disk.
const TEMP_HTML_MAX_FILES: usize = 8;

/// Remove stale temporary canvas print HTML files (`slackless-print-*.html`) in `dir` older
/// than `max_age` or exceeding `max_files` newest entries.
pub(super) fn prune_stale_export_files(dir: &Path, max_age: Duration, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut kept: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("slackless-print-") && name.ends_with(".html")) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let expired = now.duration_since(modified).is_ok_and(|age| age > max_age);
        if expired {
            let _ = std::fs::remove_file(&path);
        } else {
            kept.push((modified, path));
        }
    }
    if kept.len() > max_files {
        kept.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, path) in kept.into_iter().skip(max_files) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn next_temp_html_path(prefix: &str, stem: &str) -> PathBuf {
    let seq = EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{prefix}-{stem}-{}-{seq}.html", std::process::id()))
}

/// Whether workspace/canvas policy allows printing or exporting this canvas as PDF (`F-COLLAB-184`).
pub fn canvas_print_allowed(meta: Option<&CanvasMeta>) -> bool {
    meta.map(|m| m.canvas_printing_enabled).unwrap_or(true)
}

/// Escape text safely for HTML body & attribute contexts.
pub fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Whether `url` uses a safe web scheme (`http://` or `https://`) for exported HTML attributes.
fn is_safe_export_url(url: &str) -> bool {
    slackless_core::domain::canvas_doc::is_http_url(url)
}

/// Format inline canvas text (resolving emoji & rendering mention pills) into escaped HTML.
fn format_inline_html(text: &str) -> String {
    let segments = parse_inline_canvas_segments(text);
    if segments.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for seg in segments {
        match seg {
            CanvasInlineSegment::Text(t) => {
                out.push_str(&html_escape(&resolve_canvas_emoji(&t)));
            }
            CanvasInlineSegment::UserMention { user_id, label } => {
                let display = label.unwrap_or(user_id);
                let _ = write!(
                    out,
                    "<span class=\"mention\">@{}</span>",
                    html_escape(&display)
                );
            }
            CanvasInlineSegment::ChannelMention { channel_id, name } => {
                let display = name.unwrap_or(channel_id);
                let _ = write!(
                    out,
                    "<span class=\"mention\">#{}</span>",
                    html_escape(&display)
                );
            }
            CanvasInlineSegment::UsergroupMention { handle, .. } => {
                let _ = write!(
                    out,
                    "<span class=\"mention\">@{}</span>",
                    html_escape(&handle)
                );
            }
            CanvasInlineSegment::BroadcastMention(kind) => {
                let _ = write!(
                    out,
                    "<span class=\"mention broadcast\">@{}</span>",
                    html_escape(&kind)
                );
            }
        }
    }
    out
}

/// Render a [`CanvasDoc`] into a clean, self-contained HTML5 document with `@media print` CSS
/// suitable for native printing (`F-COLLAB-182`).
pub fn canvas_to_printable_html(doc: &CanvasDoc) -> String {
    let escaped_title = html_escape(&resolve_canvas_emoji(&doc.title));
    let escaped_meta = html_escape(&doc.meta);

    let mut body = String::new();
    let _ = writeln!(body, "<header class=\"doc-header\">");
    let _ = writeln!(body, "  <h1>{escaped_title}</h1>");
    if !doc.meta.is_empty() {
        let _ = writeln!(body, "  <p class=\"doc-meta\">{escaped_meta}</p>");
    }
    let _ = writeln!(body, "</header>");

    for block in &doc.blocks {
        match block {
            CanvasBlock::Heading { level, text } => {
                let tag = match level {
                    1 => "h1",
                    2 => "h2",
                    _ => "h3",
                };
                let _ = writeln!(body, "<{tag}>{}</{tag}>", format_inline_html(text));
            }
            CanvasBlock::Paragraph(text) => {
                let _ = writeln!(body, "<p>{}</p>", format_inline_html(text));
            }
            CanvasBlock::Bullets(items) => {
                body.push_str("<ul>\n");
                for item in items {
                    let _ = writeln!(body, "  <li>{}</li>", format_inline_html(item));
                }
                body.push_str("</ul>\n");
            }
            CanvasBlock::NumberedList(items) => {
                body.push_str("<ol>\n");
                for item in items {
                    let _ = writeln!(body, "  <li>{}</li>", format_inline_html(item));
                }
                body.push_str("</ol>\n");
            }
            CanvasBlock::Checklist(items) => {
                body.push_str("<ul class=\"checklist\">\n");
                for (done, item) in items {
                    let checked_attr = if *done { " checked" } else { "" };
                    let done_cls = if *done { " class=\"done\"" } else { "" };
                    let _ = writeln!(
                        body,
                        "  <li{done_cls}><input type=\"checkbox\" disabled{checked_attr} /> {}</li>",
                        format_inline_html(item)
                    );
                }
                body.push_str("</ul>\n");
            }
            CanvasBlock::CodeBlock(code) => {
                let _ = writeln!(body, "<pre><code>{}</code></pre>", html_escape(code));
            }
            CanvasBlock::Quote(text) => {
                body.push_str("<blockquote>\n");
                for line in text.lines() {
                    let _ = writeln!(body, "  <p>{}</p>", format_inline_html(line));
                }
                body.push_str("</blockquote>\n");
            }
            CanvasBlock::Table { header, rows } => {
                body.push_str("<table>\n<thead><tr>");
                for cell in header {
                    let _ = write!(body, "<th>{}</th>", format_inline_html(cell));
                }
                body.push_str("</tr></thead>\n<tbody>\n");
                for row in rows {
                    body.push_str("<tr>");
                    for cell in row {
                        let _ = write!(body, "<td>{}</td>", format_inline_html(cell));
                    }
                    body.push_str("</tr>\n");
                }
                body.push_str("</tbody>\n</table>\n");
            }
            CanvasBlock::Image { url, alt, .. } => {
                let esc_alt = html_escape(&resolve_canvas_emoji(alt));
                let _ = writeln!(body, "<figure>");
                if is_safe_export_url(url) {
                    let esc_url = html_escape(url.trim());
                    let _ = writeln!(body, "  <img src=\"{esc_url}\" alt=\"{esc_alt}\" />");
                    if !alt.is_empty() {
                        let _ = writeln!(body, "  <figcaption>{esc_alt}</figcaption>");
                    }
                } else {
                    let fallback = if esc_alt.is_empty() {
                        "Image".to_owned()
                    } else {
                        esc_alt
                    };
                    let _ = writeln!(body, "  <figcaption>{fallback}</figcaption>");
                }
                let _ = writeln!(body, "</figure>");
            }
            CanvasBlock::MediaEmbed {
                kind,
                title,
                url,
                duration,
                ..
            } => {
                let dur = duration
                    .as_deref()
                    .map(|d| format!(" ({})", html_escape(d)))
                    .unwrap_or_default();
                let esc_title = html_escape(&resolve_canvas_emoji(title));
                if is_safe_export_url(url) {
                    let _ = writeln!(
                        body,
                        "<div class=\"embed-card\"><strong>{}:</strong> <a href=\"{}\">{esc_title}</a>{dur}</div>",
                        kind.label(),
                        html_escape(url.trim()),
                    );
                } else {
                    let _ = writeln!(
                        body,
                        "<div class=\"embed-card\"><strong>{}:</strong> {esc_title}{dur}</div>",
                        kind.label(),
                    );
                }
            }
            CanvasBlock::ProfileCard {
                user_id,
                display_name,
                title,
                handle,
            } => {
                let name = display_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(user_id.as_str());
                let sub = title
                    .as_deref()
                    .or(handle.as_deref())
                    .map(|s| format!(" — {}", html_escape(s)))
                    .unwrap_or_default();
                let _ = writeln!(
                    body,
                    "<div class=\"embed-card\"><strong>{}</strong>{sub}</div>",
                    html_escape(name),
                );
            }
            CanvasBlock::DocEmbed {
                kind, title, url, ..
            } => {
                let esc_title = html_escape(&resolve_canvas_emoji(title));
                if is_safe_export_url(url) {
                    let _ = writeln!(
                        body,
                        "<div class=\"embed-card\"><strong>{}:</strong> <a href=\"{}\">{esc_title}</a></div>",
                        kind.label(),
                        html_escape(url.trim()),
                    );
                } else {
                    let _ = writeln!(
                        body,
                        "<div class=\"embed-card\"><strong>{}:</strong> {esc_title}</div>",
                        kind.label(),
                    );
                }
            }
            CanvasBlock::Divider => {
                body.push_str("<hr />\n");
            }
        }
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>{escaped_title}</title>
<style>
  :root {{ color-scheme: light; }}
  body {{
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    max-width: 760px;
    margin: 32px auto;
    padding: 0 24px;
    color: #1d1c1d;
    line-height: 1.55;
    font-size: 14px;
  }}
  .doc-header {{ border-bottom: 1px solid #ddd; padding-bottom: 12px; margin-bottom: 20px; }}
  .doc-meta {{ color: #616061; font-size: 12px; margin: 4px 0 0; }}
  h1, h2, h3 {{ margin: 18px 0 8px; page-break-after: avoid; }}
  ul.checklist {{ list-style: none; padding-left: 4px; }}
  ul.checklist li.done {{ color: #616061; text-decoration: line-through; }}
  pre {{
    background: #f6f6f6;
    border: 1px solid #e0e0e0;
    border-radius: 6px;
    padding: 12px;
    overflow-x: auto;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12px;
    break-inside: avoid;
  }}
  blockquote {{
    border-left: 3px solid #1264a3;
    margin: 12px 0;
    padding: 4px 12px;
    color: #4a4a4a;
    background: #f8f9fa;
  }}
  table {{ border-collapse: collapse; width: 100%; margin: 12px 0; break-inside: avoid; }}
  th, td {{ border: 1px solid #d8d8d8; padding: 6px 10px; text-align: left; }}
  th {{ background: #f2f2f2; font-weight: 600; }}
  figure {{ margin: 14px 0; break-inside: avoid; }}
  figure img {{ max-width: 100%; height: auto; border-radius: 6px; border: 1px solid #e0e0e0; }}
  figcaption {{ font-size: 12px; color: #616061; margin-top: 4px; }}
  .embed-card {{
    border: 1px solid #dcdcdc;
    border-radius: 6px;
    padding: 8px 12px;
    margin: 10px 0;
    background: #fafafa;
    break-inside: avoid;
  }}
  .mention {{
    background: #e8f5fa;
    color: #1264a3;
    border-radius: 4px;
    padding: 0 4px;
    font-weight: 500;
  }}
  .mention.broadcast {{ background: #fff3cd; color: #7a4f01; }}
  hr {{ border: none; border-top: 1px solid #ddd; margin: 18px 0; }}
  @media print {{
    body {{ margin: 0; max-width: none; padding: 0; }}
    @page {{ margin: 16mm; }}
  }}
</style>
</head>
<body>
{body}
</body>
</html>
"#
    )
}

/// Sanitize a canvas title into a safe filename stem.
pub fn canvas_export_stem(title: &str) -> String {
    let mut stem: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while stem.contains("--") {
        stem = stem.replace("--", "-");
    }
    let trimmed = stem.trim_matches('-');
    if trimmed.is_empty() {
        "canvas".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// The page "Print canvas" opens in the browser: the export page, plus a script that brings up
/// the print panel once it has loaded.
fn print_page_html(doc: &CanvasDoc) -> String {
    canvas_to_printable_html(doc).replace(
        "</body>",
        "<script>window.addEventListener('load',function(){window.print();});</script>\n</body>",
    )
}

/// The PDF's file name: the title as shown (emoji resolved), without path separators or a leading
/// dot that would hide the file.
fn canvas_pdf_name(title: &str) -> String {
    let title = resolve_canvas_emoji(title).replace(['/', '\\', ':'], "-");
    let title = title.trim().trim_start_matches('.').trim_start();
    // A file name holds 255 bytes; this leaves room for " (12).pdf".
    let title = title[..title.floor_char_boundary(200)].trim_end();
    let title = if title.is_empty() { "Canvas" } else { title };
    format!("{title}.pdf")
}

/// Save `doc` as a PDF in the download folder (`F-COLLAB-182`): renders the export page via
/// [`slackless_platform::pdf`], and the file is named, numbered and announced like a download.
pub(super) fn download_canvas_pdf(doc: &CanvasDoc, window: &mut Window, cx: &mut App) {
    let html = canvas_to_printable_html(doc);
    let name = canvas_pdf_name(&doc.title);
    window
        .spawn(cx, async move |cx| {
            let pdf = slackless_platform::pdf::render_html_to_pdf(&html).await;
            cx.update(|window, cx| match pdf {
                Ok(pdf) => crate::media::save_download(name, pdf, window, cx),
                Err(err) => crate::actions::notify("Download failed", err, window, cx),
            })
            .ok();
        })
        .detach();
}

/// Write printable HTML for `doc` to `path` (pure filesystem helper, safe to test on temp dirs).
#[cfg(test)]
pub fn write_printable_html(doc: &CanvasDoc, path: &Path) -> std::io::Result<()> {
    let html = canvas_to_printable_html(doc);
    std::fs::write(path, html)
}

/// Open a print-ready HTML export in the OS print/browser flow (`F-COLLAB-182`).
/// Runs disk I/O and the `open` subprocess on a background thread so the GPUI UI thread never
/// blocks, and prunes stale temporary print HTML files to bound temp-directory growth.
/// Never spawns OS subprocesses or dialogs in `#[cfg(test)]`.
pub fn trigger_canvas_print(doc: &CanvasDoc) -> Result<PathBuf, String> {
    #[cfg(test)]
    {
        let _ = (
            doc,
            next_temp_html_path,
            TEMP_HTML_MAX_AGE,
            TEMP_HTML_MAX_FILES,
        );
        Err("OS print dialog disabled in test builds".to_owned())
    }
    #[cfg(not(test))]
    {
        let stem = canvas_export_stem(&doc.title);
        let path = next_temp_html_path("slackless-print", &stem);
        let html = print_page_html(doc);
        let path_bg = path.clone();
        std::thread::Builder::new()
            .name("canvas-print".into())
            .spawn(move || {
                prune_stale_export_files(
                    &std::env::temp_dir(),
                    TEMP_HTML_MAX_AGE,
                    TEMP_HTML_MAX_FILES,
                );
                if let Err(err) = std::fs::write(&path_bg, html) {
                    tracing::warn!(path = %path_bg.display(), %err, "Failed to write print HTML");
                    return;
                }
                use slackless_platform::ShellOpener as _;
                if let Err(err) = slackless_platform::current().open_file(&path_bg) {
                    tracing::warn!(path = %path_bg.display(), %err, "Failed to open print HTML");
                }
            })
            .map_err(|e| format!("Failed to schedule print preview: {e}"))?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_print_page_brings_up_the_print_panel() {
        let doc =
            CanvasDoc::from_markdown("Plan".into(), "Live canvas".into(), "# Overview\n\nBody");
        // WebKit draws the PDF from the export page as it is.
        assert!(!canvas_to_printable_html(&doc).contains("window.print()"));
        assert!(print_page_html(&doc).contains("window.print()"));
    }

    #[test]
    fn canvas_pdfs_are_named_after_their_title() {
        for (title, name) in [
            ("Q4 Launch / Plan: Draft", "Q4 Launch - Plan- Draft.pdf"),
            (r"Q4 \ Plan", "Q4 - Plan.pdf"),
            ("Möte om Q4 :rocket:", "Möte om Q4 🚀.pdf"),
            ("  .hidden notes ", "hidden notes.pdf"),
            ("", "Canvas.pdf"),
        ] {
            assert_eq!(canvas_pdf_name(title), name, "{title:?}");
        }
        // A long title is cut between characters, well within a file name's 255 bytes.
        assert_eq!(
            canvas_pdf_name(&":rocket:".repeat(100)),
            format!("{}.pdf", "🚀".repeat(50))
        );
    }

    #[test]
    fn stale_pruning_keeps_the_newest_print_files_and_everything_else() {
        let dir = std::env::temp_dir().join(format!(
            "slackless-canvas-export-prune-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");

        // 5 print files pruned down to max_files=2; an unrelated file is never touched.
        for i in 0..5 {
            std::fs::write(dir.join(format!("slackless-print-doc-{i}.html")), "x")
                .expect("write print tmp");
        }
        let unrelated = dir.join("keep-me.html");
        std::fs::write(&unrelated, "keep").expect("write unrelated");

        prune_stale_export_files(&dir, Duration::from_secs(3600), 2);
        let remaining_tmp = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("slackless-print-"))
            })
            .count();
        assert_eq!(remaining_tmp, 2);
        assert!(unrelated.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canvas_html_export_renders_all_block_types_mentions_and_escapes() {
        use crate::canvas::model::{CanvasEmbedKind, MediaKind};

        let doc = CanvasDoc {
            title: "Q4 <Launch> :rocket:".into(),
            meta: "Updated & verified".into(),
            section_ids: Vec::new(),
            blocks: vec![
                CanvasBlock::Heading {
                    level: 1,
                    text: "Goals".into(),
                },
                CanvasBlock::Heading {
                    level: 2,
                    text: "Team".into(),
                },
                CanvasBlock::Heading {
                    level: 3,
                    text: "Notes".into(),
                },
                CanvasBlock::Paragraph(
                    "Ping <@U01ALICE|Alice> in <#C01ENG01|eng> <!subteam^S01ONCALL|@oncall> <!here>"
                        .into(),
                ),
                CanvasBlock::Bullets(vec!["Bullet <a>".into()]),
                CanvasBlock::NumberedList(vec!["Step 1".into(), "Step 2".into()]),
                CanvasBlock::Checklist(vec![(true, "Done".into()), (false, "Todo".into())]),
                CanvasBlock::CodeBlock("if a < b { ok(); }".into()),
                CanvasBlock::Quote("Line 1\nLine <2>".into()),
                CanvasBlock::Table {
                    header: vec!["Col <A>".into(), "Col B".into()],
                    rows: vec![vec!["Val 1".into(), "Val & 2".into()]],
                },
                CanvasBlock::Image {
                    url: "https://files.slack.com/pic.png?a=1&b=2".into(),
                    alt: "Diagram <v1>".into(),
                    width: Some(320),
                    height: Some(200),
                },
                CanvasBlock::MediaEmbed {
                    kind: MediaKind::Video,
                    title: "Demo :rocket:".into(),
                    url: "https://files.slack.com/demo.mp4".into(),
                    file_id: Some("F2".into()),
                    duration: Some("1:23".into()),
                    mime: Some("video/mp4".into()),
                },
                CanvasBlock::ProfileCard {
                    user_id: "U1".into(),
                    display_name: Some("Alice <Lead>".into()),
                    handle: Some("alice".into()),
                    title: Some("Staff Eng".into()),
                },
                CanvasBlock::DocEmbed {
                    kind: CanvasEmbedKind::Canvas,
                    title: "Runbook :fire:".into(),
                    url: "https://acme.slack.com/docs/T1/F1".into(),
                    file_id: "F1".into(),
                },
                CanvasBlock::Divider,
            ],
        };
        let html = canvas_to_printable_html(&doc);
        assert!(html.contains("&lt;Launch&gt;"));
        assert!(html.contains("Updated &amp; verified"));
        assert!(
            html.contains("<h1>Goals</h1>")
                && html.contains("<h2>Team</h2>")
                && html.contains("<h3>Notes</h3>")
        );
        assert!(html.contains("<span class=\"mention\">@Alice</span>"));
        assert!(html.contains("<span class=\"mention\">#eng</span>"));
        assert!(html.contains("@oncall"));
        assert!(html.contains("<span class=\"mention broadcast\">@here</span>"));
        assert!(html.contains("<li>Bullet &lt;a&gt;</li>"));
        assert!(html.contains("<ol>") && html.contains("<li>Step 1</li>"));
        assert!(html.contains("class=\"done\"") && html.contains("checked"));
        assert!(html.contains("<pre><code>if a &lt; b { ok(); }</code></pre>"));
        assert!(html.contains("<blockquote>") && html.contains("Line &lt;2&gt;"));
        assert!(html.contains("<th>Col &lt;A&gt;</th>") && html.contains("<td>Val &amp; 2</td>"));
        assert!(html.contains("<figcaption>Diagram &lt;v1&gt;</figcaption>"));
        assert!(html.contains("Video:") && html.contains("(1:23)"));
        assert!(html.contains("Alice &lt;Lead&gt;") && html.contains("Staff Eng"));
        assert!(html.contains("https://acme.slack.com/docs/T1/F1"));
        assert!(html.contains("<hr />"));
        assert_eq!(canvas_export_stem("  Q4 / Launch!!  "), "q4-launch");
        assert_eq!(canvas_export_stem("!!!"), "canvas");
    }

    #[test]
    fn canvas_html_export_rejects_unsafe_url_schemes_from_in_memory_blocks() {
        use crate::canvas::model::{CanvasEmbedKind, MediaKind};

        assert!(is_safe_export_url("https://files.slack.com/ok.png"));
        assert!(is_safe_export_url("HTTP://files.slack.com/ok.mp4"));
        for bad in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "  javascript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "",
        ] {
            assert!(
                !is_safe_export_url(bad),
                "expected unsafe export URL: {bad}"
            );
        }

        let doc = CanvasDoc {
            title: "XSS Export Guard".into(),
            meta: String::new(),
            section_ids: Vec::new(),
            blocks: vec![
                CanvasBlock::Image {
                    url: "javascript:alert(1)".into(),
                    alt: "JS <Img>".into(),
                    width: None,
                    height: None,
                },
                CanvasBlock::Image {
                    url: "file:///etc/passwd".into(),
                    alt: String::new(),
                    width: None,
                    height: None,
                },
                CanvasBlock::Image {
                    url: "data:image/svg+xml,<svg onload=alert(1)>".into(),
                    alt: "SVG".into(),
                    width: None,
                    height: None,
                },
                CanvasBlock::MediaEmbed {
                    kind: MediaKind::Video,
                    title: "Bad <Video>".into(),
                    url: "  JaVaScRiPt:alert(1)".into(),
                    file_id: None,
                    duration: Some("0:10".into()),
                    mime: Some("video/mp4".into()),
                },
                CanvasBlock::MediaEmbed {
                    kind: MediaKind::Audio,
                    title: "Local Audio".into(),
                    url: "file:///etc/passwd".into(),
                    file_id: None,
                    duration: None,
                    mime: Some("audio/mpeg".into()),
                },
                CanvasBlock::DocEmbed {
                    kind: CanvasEmbedKind::Canvas,
                    file_id: "F01BAD".into(),
                    title: "Evil <Doc>".into(),
                    url: "vbscript:msgbox(1)".into(),
                },
                CanvasBlock::DocEmbed {
                    kind: CanvasEmbedKind::List,
                    file_id: "F02BAD".into(),
                    title: "Data List".into(),
                    url: "data:text/html,<script>alert(1)</script>".into(),
                },
                // Safe blocks in the same doc still render normal `<img>` and `<a href=...>`.
                CanvasBlock::Image {
                    url: "  https://files.slack.com/safe.png  ".into(),
                    alt: "Safe Img".into(),
                    width: None,
                    height: None,
                },
                CanvasBlock::MediaEmbed {
                    kind: MediaKind::Video,
                    title: "Safe Clip".into(),
                    url: "http://files.slack.com/safe.mp4".into(),
                    file_id: None,
                    duration: None,
                    mime: Some("video/mp4".into()),
                },
                CanvasBlock::DocEmbed {
                    kind: CanvasEmbedKind::Canvas,
                    file_id: "F01OK".into(),
                    title: "Safe Doc".into(),
                    url: "https://acme.slack.com/docs/T1/F01OK".into(),
                },
            ],
        };

        let html = canvas_to_printable_html(&doc);
        let lower = html.to_ascii_lowercase();
        for forbidden in [
            "href=\"javascript:",
            "href=\"vbscript:",
            "href=\"data:",
            "href=\"file:",
            "src=\"javascript:",
            "src=\"vbscript:",
            "src=\"data:",
            "src=\"file:",
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "file:///etc/passwd",
        ] {
            assert!(
                !lower.contains(forbidden),
                "exported HTML must not contain {forbidden:?}"
            );
        }

        // Unsafe blocks fall back to plain escaped text.
        assert!(html.contains("<figcaption>JS &lt;Img&gt;</figcaption>"));
        assert!(html.contains("<figcaption>Image</figcaption>"));
        assert!(html.contains("<strong>Video:</strong> Bad &lt;Video&gt; (0:10)</div>"));
        assert!(html.contains("<strong>Audio:</strong> Local Audio</div>"));
        assert!(html.contains("<strong>Canvas:</strong> Evil &lt;Doc&gt;</div>"));
        assert!(html.contains("<strong>List:</strong> Data List</div>"));

        // Safe blocks still render attributes cleanly (with trimmed URLs).
        assert!(html.contains("<img src=\"https://files.slack.com/safe.png\" alt=\"Safe Img\" />"));
        assert!(html.contains("<a href=\"http://files.slack.com/safe.mp4\">Safe Clip</a>"));
        assert!(html.contains("<a href=\"https://acme.slack.com/docs/T1/F01OK\">Safe Doc</a>"));
    }
}
