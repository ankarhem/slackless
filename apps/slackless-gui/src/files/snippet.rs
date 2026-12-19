//! Collapsible line-numbered code snippet card with lazy full-file fetching.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AsyncApp, AsyncWindowContext, ClipboardItem, EntityId, FontWeight, Global,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, RenderOnce,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use slackless_core::types::{File, FileId};

use super::meta::{
    SNIPPET_COLLAPSED_LINES, download_url, extra_usize, file_name, snippet_hidden_lines,
    snippet_is_truncated, snippet_visible_and_omitted,
};

/// Maximum number of per-file snippet states retained in [`SnippetStore`].
pub(super) const MAX_SNIPPET_STORE_ENTRIES: usize = 64;
/// Maximum byte length per `SelectableParagraph` chunk inside a snippet card. Kept under
/// `messages::code_block::cached_highlight`'s 32 KiB cache cap so syntax tokens stay cached
/// across frames while turning a 1,000-line snippet into 1–3 paragraphs instead of 1,000.
const SNIPPET_CHUNK_MAX_BYTES: usize = 24 * 1024;
/// Maximum number of pre-chunked snippet layouts kept in the thread-local render cache.
const MAX_LAYOUT_CACHE_ENTRIES: usize = 64;

#[derive(Clone, Default)]
pub(super) struct SnippetCardState {
    pub(super) expanded: bool,
    pub(super) copied: bool,
    pub(super) copying: bool,
    pub(super) loading: bool,
    pub(super) full_text: Option<Arc<str>>,
    pub(super) error: Option<String>,
    last_used: u64,
}

/// Persistent per-file snippet state stored as a GPUI [`Global`] (bounded LRU of 64 entries) so
/// expanded snippets and fetched full-file text survive when virtualized
/// [`crate::messages::MessageList`] rows scroll out of view and back in.
#[derive(Default)]
pub(super) struct SnippetStore {
    pub(super) generation: u64,
    pub(super) entries: HashMap<FileId, SnippetCardState>,
    clock: u64,
}

impl Global for SnippetStore {}

impl SnippetStore {
    pub(super) fn entry_mut(&mut self, file_id: FileId) -> &mut SnippetCardState {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if !self.entries.contains_key(&file_id) {
            while self.entries.len() >= MAX_SNIPPET_STORE_ENTRIES {
                let Some(victim) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&victim);
            }
        }
        let entry = self.entries.entry(file_id).or_default();
        entry.last_used = tick;
        entry
    }

    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
        self.clock = 0;
    }
}

struct SnippetChunk {
    gutter: SharedString,
    code: SharedString,
}

#[derive(Clone, PartialEq, Eq)]
struct PreparedKey {
    file_id: FileId,
    is_full_text: bool,
    expanded: bool,
    len: usize,
    edge_hash: u64,
}

struct PreparedSnippet {
    key: PreparedKey,
    total_lines: usize,
    visible_count: usize,
    omitted_lines: usize,
    lang: crate::syntax::Lang,
    chunks: Arc<[SnippetChunk]>,
}

thread_local! {
    static SNIPPET_LAYOUT_CACHE: RefCell<Vec<Arc<PreparedSnippet>>> =
        const { RefCell::new(Vec::new()) };
}

/// Clear cached snippet state, pre-split snippet layouts, and clip transcripts (e.g. on
/// workspace switch), bumping generations so any in-flight fetches are discarded cleanly.
#[allow(dead_code)]
pub(crate) fn clear_snippet_store(cx: &mut App) {
    if cx.has_global::<SnippetStore>() {
        cx.global_mut::<SnippetStore>().clear();
    }
    super::media_cards::clear_clip_transcript_store(cx);
    SNIPPET_LAYOUT_CACHE.with(|cache| cache.borrow_mut().clear());
}

fn snippet_edge_hash(text: &str, filetype: Option<&str>, name: Option<&str>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    feed(filetype.unwrap_or_default().as_bytes());
    feed(name.unwrap_or_default().as_bytes());
    let bytes = text.as_bytes();
    if bytes.len() <= 256 {
        feed(bytes);
    } else {
        feed(&bytes[..128]);
        feed(&bytes[bytes.len() - 128..]);
    }
    h
}

fn build_prepared_snippet(
    key: PreparedKey,
    file: &File,
    text: &str,
    expanded: bool,
) -> PreparedSnippet {
    let trimmed = text.trim_end_matches(['\n', '\r']);
    let total_lines = trimmed.lines().count();
    let (visible_count, omitted_lines) = snippet_visible_and_omitted(total_lines, expanded);
    let gutter_digits = visible_count.max(1).to_string().len().max(2);

    let mut sample = String::new();
    for (i, line) in trimmed.lines().take(10).enumerate() {
        if i > 0 {
            sample.push('\n');
        }
        sample.push_str(line);
    }
    let lang = crate::syntax::Lang::detect(
        file.filetype.as_deref(),
        file.name.as_deref().or(file.title.as_deref()),
        &sample,
    );

    let mut chunks = Vec::new();
    let mut code_buf = String::new();
    let mut gutter_buf = String::new();
    let mut lines_in_chunk = 0usize;

    for (ix, line) in trimmed.lines().take(visible_count).enumerate() {
        let next_len = code_buf.len() + usize::from(lines_in_chunk > 0) + line.len();
        if lines_in_chunk > 0 && next_len > SNIPPET_CHUNK_MAX_BYTES {
            chunks.push(SnippetChunk {
                gutter: SharedString::from(std::mem::take(&mut gutter_buf)),
                code: SharedString::from(std::mem::take(&mut code_buf)),
            });
            lines_in_chunk = 0;
        }
        if lines_in_chunk > 0 {
            gutter_buf.push('\n');
            code_buf.push('\n');
        }
        let _ = write!(gutter_buf, "{:>width$}", ix + 1, width = gutter_digits);
        code_buf.push_str(line);
        lines_in_chunk += 1;
    }
    if lines_in_chunk > 0 {
        chunks.push(SnippetChunk {
            gutter: SharedString::from(gutter_buf),
            code: SharedString::from(code_buf),
        });
    }

    PreparedSnippet {
        key,
        total_lines,
        visible_count,
        omitted_lines,
        lang,
        chunks: Arc::from(chunks),
    }
}

fn prepare_snippet(
    file: &File,
    text: &str,
    is_full_text: bool,
    expanded: bool,
) -> Arc<PreparedSnippet> {
    let key = PreparedKey {
        file_id: file.id.clone(),
        is_full_text,
        expanded,
        len: text.len(),
        edge_hash: snippet_edge_hash(
            text,
            file.filetype.as_deref(),
            file.name.as_deref().or(file.title.as_deref()),
        ),
    };
    SNIPPET_LAYOUT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(pos) = cache.iter().position(|entry| entry.key == key) {
            let hit = cache.remove(pos);
            let cloned = hit.clone();
            cache.push(hit);
            return cloned;
        }
        let built = Arc::new(build_prepared_snippet(key, file, text, expanded));
        if cache.len() >= MAX_LAYOUT_CACHE_ENTRIES {
            cache.remove(0);
        }
        cache.push(built.clone());
        built
    })
}

/// Claim an exclusive full-snippet fetch for Copy; returns `None` if a copy or expand fetch
/// is already in flight for `file_id`, otherwise `Some(generation)` to guard completion against
/// workspace switches.
fn begin_copy_fetch(store: &mut SnippetStore, file_id: FileId) -> Option<u64> {
    let gen_id = store.generation;
    let entry = store.entry_mut(file_id);
    if entry.copying || entry.loading {
        return None;
    }
    entry.copying = true;
    entry.copied = false;
    entry.error = None;
    Some(gen_id)
}

/// Complete a live full-snippet Copy fetch if `SnippetStore` is still on `gen_id`: writes the
/// fetched full content to the clipboard on success, or records a clear error without silently
/// copying truncated preview text on failure. When `window` is `None` (the originating pop-out
/// closed mid-fetch), still clears `entry.copying = false` and refreshes remaining windows.
fn finish_copy_fetch(
    file_id: FileId,
    gen_id: u64,
    res: Result<Vec<u8>, String>,
    owner_view: EntityId,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let same_gen = cx
        .try_global::<SnippetStore>()
        .is_some_and(|store| store.generation == gen_id);
    if !same_gen {
        return;
    }
    let has_window = window.is_some();
    match res {
        Ok(bytes) => {
            let decoded = String::from_utf8_lossy(&bytes).into_owned();
            let entry = cx.default_global::<SnippetStore>().entry_mut(file_id);
            entry.full_text = Some(Arc::from(decoded.as_str()));
            entry.loading = false;
            entry.copying = false;
            entry.error = None;
            entry.copied = true;
            cx.write_to_clipboard(ClipboardItem::new_string(decoded));
        }
        Err(err) => {
            let entry = cx.default_global::<SnippetStore>().entry_mut(file_id);
            entry.loading = false;
            entry.copying = false;
            entry.copied = false;
            entry.error = Some(format!("Could not copy full snippet ({err})."));
            if let Some(window) = window {
                crate::actions::notify(
                    "Could not copy snippet",
                    format!("Could not load full snippet ({err})."),
                    window,
                    cx,
                );
            }
        }
    }
    if has_window {
        cx.notify(owner_view);
    } else {
        cx.refresh_windows();
    }
}

/// Complete a live full-snippet expand fetch if `SnippetStore` is still on `gen_id`.
fn finish_expand_fetch(
    file_id: FileId,
    gen_id: u64,
    res: Result<Vec<u8>, String>,
    owner_view: EntityId,
    cx: &mut App,
) {
    let same_gen = cx
        .try_global::<SnippetStore>()
        .is_some_and(|store| store.generation == gen_id);
    if !same_gen {
        return;
    }
    let entry = cx.default_global::<SnippetStore>().entry_mut(file_id);
    entry.loading = false;
    match res {
        Ok(bytes) => {
            let decoded = String::from_utf8_lossy(&bytes);
            entry.full_text = Some(Arc::from(decoded.as_ref()));
            entry.error = None;
        }
        Err(err) => {
            entry.error = Some(format!("Could not load full snippet ({err})."));
        }
    }
    cx.notify(owner_view);
}

/// Await a copy fetch inside a window task, falling back to [`AsyncApp::update`] if the
/// originating window closes mid-fetch so `entry.copying` can never stay permanently locked.
async fn run_copy_fetch_task(
    fid: FileId,
    gen_id: u64,
    fut: impl std::future::Future<Output = Result<Vec<u8>, String>>,
    owner_view: EntityId,
    cx: &mut AsyncWindowContext,
) {
    let res = fut.await;
    let mut pending = Some((fid, res));
    let updated = cx.update(|window, cx| {
        if let Some((fid, res)) = pending.take() {
            finish_copy_fetch(fid, gen_id, res, owner_view, Some(window), cx);
        }
    });
    if updated.is_err()
        && let Some((fid, res)) = pending.take()
    {
        AsyncApp::update(cx, |cx| {
            finish_copy_fetch(fid, gen_id, res, owner_view, None, cx);
        });
    }
}

/// Slack's collapsible line-numbered code snippet card (`Chalk_Custom.terminal`, etc.):
/// shows 5 lines collapsed with a centered `Show more (N lines)` toggle plus Copy & Download.
/// For server-truncated Slack previews (`preview_is_truncated` / `lines_more > 0`), lazily fetches
/// the full file text via [`crate::media::fetch`] on expand or Copy. Code lines participate in
/// window text selection (without selecting line numbers).
#[derive(IntoElement)]
pub(super) struct SnippetCard {
    pub(super) file: File,
    pub(super) order_base: u64,
}

impl RenderOnce for SnippetCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let owner_view = window.current_view();
        let file = self.file;
        let order_base = self.order_base;
        let file_id = file.id.clone();
        let id_str = file.id.to_string();
        let SnippetCardState {
            expanded,
            copied,
            copying,
            loading,
            full_text,
            error,
            ..
        } = cx
            .try_global::<SnippetStore>()
            .and_then(|store| store.entries.get(&file_id))
            .cloned()
            .unwrap_or_default();
        let theme = cx.theme();
        let has_full_text = full_text.is_some();
        let active_text = full_text
            .as_deref()
            .unwrap_or_else(|| file.preview.as_deref().unwrap_or_default());
        let prepared = prepare_snippet(&file, active_text, has_full_text, expanded);
        let preview_line_count = if has_full_text {
            file.preview
                .as_deref()
                .unwrap_or_default()
                .trim_end_matches(['\n', '\r'])
                .lines()
                .count()
        } else {
            prepared.total_lines
        };
        let is_truncated = snippet_is_truncated(&file, preview_line_count);
        let total_lines = prepared.total_lines;
        let visible_count = prepared.visible_count;
        let omitted_lines = prepared.omitted_lines;
        let hidden_lines = snippet_hidden_lines(&file, total_lines, has_full_text);
        let can_expand = total_lines > SNIPPET_COLLAPSED_LINES || hidden_lines > 0 || is_truncated;
        let title = file
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| file_name(&file));
        let kind = file
            .pretty_type
            .clone()
            .or_else(|| file.filetype.as_ref().map(|t| t.to_uppercase()));
        let dl_url = download_url(&file);
        let fetch_url = file.url_private.clone().or_else(|| dl_url.clone());
        let name = file_name(&file);
        let copy_full_text = full_text;
        let copy_preview = if copy_full_text.is_some() {
            None
        } else {
            file.preview.clone()
        };
        let code_bg = crate::theme::code_block_background(cx);
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();
        let secondary = theme.secondary;
        let secondary_hover = theme.secondary_hover;
        let success = theme.success;

        let copy_file_id = file_id.clone();
        let copy_fetch_url = fetch_url.clone();
        let copy_btn = h_flex()
            .id(SharedString::from(format!("snippet-copy-{id_str}")))
            .debug_selector(|| format!("snippet-copy-{id_str}"))
            .items_center()
            .gap_1()
            .px_1p5()
            .py(px(2.))
            .rounded_sm()
            .text_xs()
            .text_color(if copied { success } else { muted })
            .when(!copying, |b| {
                b.cursor_pointer()
                    .hover(move |b| b.bg(secondary_hover).text_color(fg))
            })
            .child(
                Icon::new(if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .size(px(12.))
                .text_color(if copied { success } else { muted }),
            )
            .child(if copying {
                "Copying\u{2026}"
            } else if copied {
                "Copied"
            } else {
                "Copy"
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                let live_state = cx
                    .try_global::<SnippetStore>()
                    .and_then(|s| s.entries.get(&copy_file_id))
                    .cloned();
                if live_state
                    .as_ref()
                    .is_some_and(|st| st.copying || st.loading)
                {
                    return;
                }
                let ready_full = live_state
                    .and_then(|st| st.full_text)
                    .or_else(|| copy_full_text.clone());
                if let Some(full) = ready_full {
                    cx.write_to_clipboard(ClipboardItem::new_string(full.as_ref().to_owned()));
                    let entry = cx
                        .default_global::<SnippetStore>()
                        .entry_mut(copy_file_id.clone());
                    entry.copied = true;
                    entry.error = None;
                    cx.notify(owner_view);
                    return;
                }
                if is_truncated
                    && let Some(fut) = copy_fetch_url
                        .clone()
                        .and_then(|url| crate::media::fetch(url, cx))
                {
                    let fid = copy_file_id.clone();
                    let Some(gen_id) =
                        begin_copy_fetch(cx.default_global::<SnippetStore>(), fid.clone())
                    else {
                        return;
                    };
                    cx.notify(owner_view);
                    window
                        .spawn(cx, async move |cx| {
                            run_copy_fetch_task(fid, gen_id, fut, owner_view, cx).await;
                        })
                        .detach();
                    return;
                }
                let text = copy_preview.clone().unwrap_or_default();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                cx.default_global::<SnippetStore>()
                    .entry_mut(copy_file_id.clone())
                    .copied = true;
                cx.notify(owner_view);
            });

        let dl_btn = dl_url.map(|url| {
            let name = name.clone();
            h_flex()
                .id(SharedString::from(format!("snippet-dl-{id_str}")))
                .items_center()
                .gap_1()
                .px_1p5()
                .py(px(2.))
                .rounded_sm()
                .text_xs()
                .text_color(muted)
                .cursor_pointer()
                .hover(move |b| b.bg(secondary_hover).text_color(fg))
                .child(
                    Icon::new(IconName::Download)
                        .size(px(12.))
                        .text_color(muted),
                )
                .child("Download")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    crate::media::download(url.clone(), name.clone(), window, cx);
                })
        });

        let header = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::FileCode)
                            .size(px(14.))
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(title),
                    )
                    .when_some(kind, |row, k| {
                        row.child(div().text_xs().text_color(muted).child(k))
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(copy_btn)
                    .children(dl_btn),
            );

        let line_key = format!("snippet-{id_str}");
        let mut code_rows = v_flex().min_w_full();
        for (chunk_ix, chunk) in prepared.chunks.iter().enumerate() {
            let code_el: AnyElement = if chunk.code.is_empty() {
                div().whitespace_nowrap().child(" ").into_any_element()
            } else {
                div()
                    .whitespace_nowrap()
                    .child(crate::messages::selectable_code(
                        &line_key,
                        chunk_ix,
                        chunk.code.to_string(),
                        prepared.lang,
                        order_base + chunk_ix as u64,
                        cx,
                    ))
                    .into_any_element()
            };
            code_rows = code_rows.child(
                h_flex()
                    .flex_none()
                    .items_start()
                    .gap_3()
                    .child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .text_color(muted.opacity(0.65))
                            .child(chunk.gutter.clone()),
                    )
                    .child(div().flex_none().child(code_el)),
            );
        }
        let mut code_body = v_flex()
            .w_full()
            .px_2p5()
            .py_2()
            .font_family(mono)
            .text_size(px(12.))
            .line_height(px(18.))
            .child(
                div()
                    .id(SharedString::from(format!("snippet-code-{id_str}")))
                    .w_full()
                    .overflow_x_scroll()
                    .child(code_rows),
            );
        if expanded && loading {
            code_body = code_body.child(
                div()
                    .pt_1()
                    .text_xs()
                    .text_color(muted)
                    .child("Loading full snippet\u{2026}"),
            );
        } else if expanded && let Some(err) = error.as_ref() {
            code_body =
                code_body.child(div().pt_1().text_xs().text_color(muted).child(err.clone()));
        }
        let truncation_notice = if expanded && !loading && omitted_lines > 0 {
            Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(border)
                    .bg(secondary.opacity(0.5))
                    .text_xs()
                    .text_color(muted)
                    .child(Icon::new(IconName::Info).size(px(12.)).text_color(muted))
                    .child(format!(
                        "Showing first {visible_count} of {total_lines} lines ({omitted_lines} more not shown) \u{2014} copy or download for the full file."
                    )),
            )
        } else if expanded && !loading && is_truncated && !has_full_text && error.is_none() {
            let total = extra_usize(&file, "lines")
                .or_else(|| extra_usize(&file, "lines_more").map(|m| visible_count + m))
                .unwrap_or(total_lines)
                .max(total_lines);
            Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(border)
                    .bg(secondary.opacity(0.5))
                    .text_xs()
                    .text_color(muted)
                    .child(Icon::new(IconName::Info).size(px(12.)).text_color(muted))
                    .child(format!(
                        "Showing preview ({visible_count} of {total} lines) \u{2014} download for the full file."
                    )),
            )
        } else {
            None
        };

        let toggle_row = can_expand.then(|| {
            let toggle_file_id = file_id.clone();
            let expand_fetch_url = fetch_url.clone();
            let label = if expanded {
                "Show less".to_owned()
            } else if hidden_lines > 0 {
                format!(
                    "Show more ({hidden_lines} {})",
                    if hidden_lines == 1 { "line" } else { "lines" }
                )
            } else {
                "Show more".to_owned()
            };
            h_flex()
                .w_full()
                .justify_center()
                .py_1p5()
                .border_t_1()
                .border_color(border)
                .child(
                    div()
                        .id(SharedString::from(format!("snippet-toggle-{id_str}")))
                        .debug_selector(|| format!("snippet-toggle-{id_str}"))
                        .px_2p5()
                        .py(px(2.))
                        .rounded(px(999.))
                        .bg(secondary)
                        .border_1()
                        .border_color(border)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .cursor_pointer()
                        .hover(move |b| b.bg(secondary_hover))
                        .child(label)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            let should_fetch = {
                                let entry = cx
                                    .default_global::<SnippetStore>()
                                    .entry_mut(toggle_file_id.clone());
                                entry.expanded = !entry.expanded;
                                let fetch = entry.expanded
                                    && is_truncated
                                    && entry.full_text.is_none()
                                    && !entry.loading
                                    && !entry.copying;
                                if fetch {
                                    entry.error = None;
                                }
                                fetch
                            };
                            cx.notify(owner_view);
                            if should_fetch {
                                if let Some(fut) = expand_fetch_url
                                    .clone()
                                    .and_then(|url| crate::media::fetch(url, cx))
                                {
                                    let gen_id = {
                                        let store = cx.default_global::<SnippetStore>();
                                        let gen_id = store.generation;
                                        store.entry_mut(toggle_file_id.clone()).loading = true;
                                        gen_id
                                    };
                                    cx.notify(owner_view);
                                    let fid = toggle_file_id.clone();
                                    cx.spawn(async move |cx| {
                                        let res = fut.await;
                                        cx.update(|cx| {
                                            finish_expand_fetch(fid, gen_id, res, owner_view, cx);
                                        });
                                    })
                                    .detach();
                                } else {
                                    cx.default_global::<SnippetStore>()
                                        .entry_mut(toggle_file_id.clone())
                                        .error = Some(
                                        "Full snippet requires a live Slack session (showing preview)."
                                            .to_owned(),
                                    );
                                    cx.notify(owner_view);
                                }
                            }
                        }),
                )
        });

        v_flex()
            .w_full()
            .max_w(px(720.))
            .rounded(px(6.))
            .border_1()
            .border_color(border)
            .bg(code_bg)
            .overflow_hidden()
            .child(header)
            .child(code_body)
            .children(truncation_notice)
            .children(toggle_row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_store_caps_lru_at_64_entries_and_evicts_least_recently_used() {
        let mut store = SnippetStore::default();
        for i in 0..MAX_SNIPPET_STORE_ENTRIES {
            let entry = store.entry_mut(FileId::from(format!("F{i}")));
            entry.expanded = true;
            entry.full_text = Some(Arc::from(format!("body-{i}")));
        }
        assert_eq!(store.entries.len(), MAX_SNIPPET_STORE_ENTRIES);

        // Touch F0 so F1 becomes the least-recently-used entry.
        store.entry_mut(FileId::from("F0")).copied = true;

        // Inserting one more entry must evict F1 and keep F0.
        store.entry_mut(FileId::from("F_NEW")).expanded = true;
        assert_eq!(store.entries.len(), MAX_SNIPPET_STORE_ENTRIES);
        assert!(store.entries.contains_key(&FileId::from("F0")));
        assert!(
            !store.entries.contains_key(&FileId::from("F1")),
            "least-recently-used entry F1 should be evicted"
        );
        assert!(store.entries.contains_key(&FileId::from("F_NEW")));

        store.clear();
        assert!(store.entries.is_empty());
    }

    #[test]
    fn prepare_snippet_caches_and_chunks_large_snippets_into_few_paragraphs() {
        let big_text: String = (1..=600)
            .map(|n| {
                format!("let value_{n:04} = \"payload-{n:04}-0123456789abcdef0123456789abcdef\";\n")
            })
            .collect();
        assert!(big_text.len() > SNIPPET_CHUNK_MAX_BYTES);
        let file = File {
            id: FileId::from("F_CHUNK_TEST"),
            name: Some("large.rs".into()),
            filetype: Some("rust".into()),
            ..Default::default()
        };

        let first = prepare_snippet(&file, &big_text, true, true);
        let second = prepare_snippet(&file, &big_text, true, true);
        assert!(
            Arc::ptr_eq(&first, &second),
            "repeated renders must reuse cached PreparedSnippet without re-splitting"
        );
        assert_eq!(first.total_lines, 600);
        assert_eq!(first.visible_count, 600);
        assert_eq!(first.omitted_lines, 0);
        assert!(
            first.chunks.len() >= 2 && first.chunks.len() <= 8,
            "600-line snippet should split into a handful of chunks, got {}",
            first.chunks.len()
        );
        for chunk in first.chunks.iter() {
            assert!(chunk.code.len() <= SNIPPET_CHUNK_MAX_BYTES);
            assert_eq!(
                chunk.code.lines().count(),
                chunk.gutter.lines().count(),
                "gutter line count must match code chunk line count"
            );
        }
    }

    #[test]
    fn copy_fetch_guard_blocks_concurrent_copy_and_expand_fetches() {
        let mut store = SnippetStore::default();
        let fid = FileId::from("F_GUARD");

        assert_eq!(begin_copy_fetch(&mut store, fid.clone()), Some(0));
        assert!(store.entries[&fid].copying);
        // Second concurrent copy click must be suppressed while copying.
        assert_eq!(begin_copy_fetch(&mut store, fid.clone()), None);

        // Reset copying and simulate an in-flight expand fetch (`loading == true`).
        store.entry_mut(fid.clone()).copying = false;
        store.entry_mut(fid.clone()).loading = true;
        assert_eq!(
            begin_copy_fetch(&mut store, fid),
            None,
            "copy fetch must not start concurrently while expand fetch is loading"
        );
    }

    #[gpui_kit::gpui::test]
    fn copy_fetch_error_notifies_without_copying_truncated_preview_and_success_copies_full_text(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use ::gpui::{AppContext as _, Context, Render};
        use gpui_kit::component::WindowExt as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct EmptyHost;
        impl Render for EmptyHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }

        let mut owner_id = None;
        let win = cx.open_window(::gpui::size(px(400.), px(300.)), |window, cx| {
            let host = cx.new(|_| EmptyHost);
            owner_id = Some(host.entity_id());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let owner_view = owner_id.expect("owner view entity id");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            let fid = FileId::from("F_COPY_ERR");
            cx.write_to_clipboard(ClipboardItem::new_string("sentinel-clipboard".to_owned()));
            let gen_id = begin_copy_fetch(cx.default_global::<SnippetStore>(), fid.clone())
                .expect("claim copy fetch");
            let notifs_before = window.notifications(cx).len();

            finish_copy_fetch(
                fid.clone(),
                gen_id,
                Err("503 Service Unavailable".into()),
                owner_view,
                Some(window),
                cx,
            );

            // Clipboard must NOT be overwritten with truncated preview text on failure.
            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip, "sentinel-clipboard");
            let st = &cx.global::<SnippetStore>().entries[&fid];
            assert!(!st.copying);
            assert!(!st.copied, "failed copy fetch must not mark snippet copied");
            assert!(
                st.error
                    .as_deref()
                    .is_some_and(|e| e.contains("503 Service Unavailable")),
                "error message must record fetch failure, got {:?}",
                st.error
            );
            assert!(
                window.notifications(cx).len() > notifs_before,
                "failed copy fetch must notify user"
            );

            // A subsequent successful fetch copies full text and marks copied.
            let gen_id2 = begin_copy_fetch(cx.default_global::<SnippetStore>(), fid.clone())
                .expect("claim retry copy fetch");
            finish_copy_fetch(
                fid.clone(),
                gen_id2,
                Ok(b"fn full_snippet() {}\n".to_vec()),
                owner_view,
                Some(window),
                cx,
            );
            let clip_ok = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(clip_ok, "fn full_snippet() {}\n");
            let st_ok = &cx.global::<SnippetStore>().entries[&fid];
            assert!(!st_ok.copying);
            assert!(st_ok.copied);
            assert!(st_ok.error.is_none());
            assert_eq!(st_ok.full_text.as_deref(), Some("fn full_snippet() {}\n"));
        });
    }

    #[gpui_kit::gpui::test]
    fn workspace_switch_invalidates_stale_snippet_copy_expand_and_clip_transcripts(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use ::gpui::AppContext as _;

        let (_root, vcx) = cx.add_window_view(|_, _| ::gpui::Empty);
        vcx.update(|window, cx| {
            let owner_view = cx.new(|_| ::gpui::Empty).entity_id();
            let fid_copy = FileId::from("F_WS_COPY");
            let fid_expand = FileId::from("F_WS_EXPAND");
            let fid_clip = FileId::from("F_WS_CLIP");

            cx.write_to_clipboard(ClipboardItem::new_string("keep-me".to_owned()));
            let gen_copy = begin_copy_fetch(cx.default_global::<SnippetStore>(), fid_copy.clone())
                .expect("start copy fetch");
            let gen_expand = {
                let store = cx.default_global::<SnippetStore>();
                store.entry_mut(fid_expand.clone()).loading = true;
                store.generation
            };
            super::super::media_cards::set_clip_transcript_expanded(fid_clip.clone(), true, cx);
            assert!(super::super::media_cards::is_clip_transcript_expanded_for_test(&fid_clip, cx));

            // Workspace switch calls `clear_snippet_store`, which must clear BOTH SnippetStore
            // and ClipTranscriptStore and bump generations.
            clear_snippet_store(cx);
            assert!(cx.global::<SnippetStore>().entries.is_empty());
            assert!(
                !super::super::media_cards::is_clip_transcript_expanded_for_test(&fid_clip, cx),
                "clear_snippet_store must also clear ClipTranscriptStore"
            );

            // Stale copy and expand completions from the outgoing workspace must be discarded
            // without touching the clipboard or repopulating SnippetStore.
            finish_copy_fetch(
                fid_copy.clone(),
                gen_copy,
                Ok(b"secret workspace A snippet".to_vec()),
                owner_view,
                Some(window),
                cx,
            );
            finish_expand_fetch(
                fid_expand.clone(),
                gen_expand,
                Ok(b"secret workspace A expand".to_vec()),
                owner_view,
                cx,
            );

            let clip = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default();
            assert_eq!(
                clip, "keep-me",
                "stale copy completion after workspace switch must never overwrite clipboard"
            );
            assert!(
                cx.global::<SnippetStore>().entries.is_empty(),
                "stale copy/expand completions must not repopulate SnippetStore"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn closed_window_copy_fetch_resets_copying_via_async_app_fallback(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use ::gpui::AppContext as _;

        let _main_win = cx.add_window(|_, _| ::gpui::Empty);
        let popout_win = cx.add_window(|_, _| ::gpui::Empty);
        let fid_err = FileId::from("F_CLOSED_ERR");
        let fid_ok = FileId::from("F_CLOSED_OK");

        {
            let mut vcx = gpui_kit::VisualTestContext::from_window(popout_win.into(), cx);
            vcx.update(|window, cx| {
                let owner_view = cx.new(|_| ::gpui::Empty).entity_id();
                let gen_err =
                    begin_copy_fetch(cx.default_global::<SnippetStore>(), fid_err.clone())
                        .expect("start err copy");
                let gen_ok = begin_copy_fetch(cx.default_global::<SnippetStore>(), fid_ok.clone())
                    .expect("start ok copy");
                let f1 = fid_err.clone();
                let f2 = fid_ok.clone();
                window
                    .spawn(cx, async move |cx| {
                        run_copy_fetch_task(
                            f1,
                            gen_err,
                            async { Err("network reset".to_owned()) },
                            owner_view,
                            cx,
                        )
                        .await;
                        run_copy_fetch_task(
                            f2,
                            gen_ok,
                            async { Ok(b"copied after close".to_vec()) },
                            owner_view,
                            cx,
                        )
                        .await;
                    })
                    .detach();
                // Close the pop-out window mid-copy before the fetches resolve.
                window.remove_window();
            });
            vcx.run_until_parked();
        }

        cx.update(|cx| {
            let store = cx.global::<SnippetStore>();
            let err_state = store.entries.get(&fid_err).expect("err entry present");
            assert!(
                !err_state.copying,
                "closing pop-out window mid-copy must reset copying = false on failure"
            );
            assert!(err_state.error.is_some());

            let ok_state = store.entries.get(&fid_ok).expect("ok entry present");
            assert!(
                !ok_state.copying,
                "closing pop-out window mid-copy must reset copying = false on success"
            );
            assert!(ok_state.copied);
            assert_eq!(ok_state.full_text.as_deref(), Some("copied after close"));
        });
    }
}
