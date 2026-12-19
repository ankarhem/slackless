//! How the conversation tabs render: a tab row entry, and the bodies of the tabs that list
//! fetched data (Files & links, a bookmark folder). Each body renders a lazily loaded list
//! ([`Loaded`], fetched each time its tab opens, see `app::render`) with loading, error and empty
//! states; every clickable row opens its file or link in the browser, and a row with
//! nothing to open is plain (no hover).

use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, Div, ElementId, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ListAlignment, ListState, ParentElement as _, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, list, px,
};
use slackless_core::api::ChannelBookmark;
use slackless_core::types::File;

use crate::files::{file_icon, human_size};
use crate::fixtures::Fixtures;

/// Overdraw px for virtualized channel tab lists (`FilesTabList` / `FolderTabList`).
const TAB_LIST_OVERDRAW: f32 = 200.;

/// Window-keyed GPUI [`ListState`] cache for stateless channel tab bodies, splicing surgically
/// when items are inserted/removed within the same scope and resetting only on empty/disjoint
/// list transitions.
struct TabListCache {
    state: ListState,
    row_keys: Vec<String>,
}

impl TabListCache {
    fn new() -> Self {
        Self {
            state: ListState::new(0, ListAlignment::Top, px(TAB_LIST_OVERDRAW)),
            row_keys: Vec::new(),
        }
    }

    fn sync(&mut self, new_keys: &[String]) -> ListState {
        let old_len = self.row_keys.len();
        let new_len = new_keys.len();
        if old_len == 0 || new_len == 0 || self.state.item_count() != old_len {
            self.state.reset(new_len);
        } else if self.row_keys.as_slice() != new_keys {
            let prefix = self
                .row_keys
                .iter()
                .zip(new_keys.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let old_tail = &self.row_keys[prefix..];
            let new_tail = &new_keys[prefix..];
            let suffix = old_tail
                .iter()
                .rev()
                .zip(new_tail.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let old_end = old_len - suffix;
            let new_mid = new_len - prefix - suffix;
            if prefix == 0 && suffix == 0 {
                self.state.reset(new_len);
            } else {
                self.state.splice(prefix..old_end, new_mid);
            }
        }
        if self.row_keys.as_slice() != new_keys {
            self.row_keys.clear();
            self.row_keys.extend_from_slice(new_keys);
        }
        self.state.clone()
    }
}

#[cfg(test)]
#[derive(Default)]
struct TabListProbe {
    files: Option<ListState>,
    folder: Option<ListState>,
}

#[cfg(test)]
impl gpui_kit::gpui::Global for TabListProbe {}

/// A lazily loaded tab's data: the items, or the error text shown in their place. While
/// the load is in flight the tab has no entry at all.
pub type Loaded<T> = Result<Vec<T>, String>;

/// One conversation tab; the active tab carries the link-colored underline.
pub fn tab(
    id: SharedString,
    label: SharedString,
    icon: IconName,
    active: bool,
    foreground: Hsla,
    muted: Hsla,
    underline: Hsla,
) -> Stateful<Div> {
    let color = if active { foreground } else { muted };
    div()
        .id(id)
        .flex_none()
        .h_full()
        .flex()
        .items_center()
        .gap_1p5()
        .px_0p5()
        .cursor_pointer()
        .text_size(px(14.))
        .text_color(color)
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .when(active, |tab| tab.border_b_2().border_color(underline))
        .hover(|el| el.text_color(foreground))
        .child(Icon::new(icon).text_color(color).size(px(14.)))
        .child(label)
}

/// A muted centered line for a tab body's loading, error and empty states.
pub fn state_line(text: &str, muted: Hsla) -> Stateful<Div> {
    v_flex()
        .id(SharedString::from(format!("tab-state-line-{text}")))
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .text_color(muted)
        .child(text.to_owned())
}

fn file_display_label(file: &File) -> String {
    file.name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| file.title.as_deref().filter(|s| !s.is_empty()))
        .map(str::to_owned)
        .unwrap_or_else(|| file.id.to_string())
}

fn file_kind_label(file: &File) -> String {
    file.pretty_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            file.filetype
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_uppercase)
        })
        .unwrap_or_else(|| "File".to_owned())
}

fn file_open_link(file: &File) -> Option<String> {
    [
        file.permalink.as_deref(),
        file.url_private_download.as_deref(),
        file.url_private.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find_map(crate::bookmarks::sanitize_bookmark_url)
}

fn bookmark_host_suffix(link: &str) -> String {
    link.split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .filter(|host| !host.is_empty())
        .map(|host| format!(" · {host}"))
        .unwrap_or_default()
}

/// Callback for opening a PDF row from a conversation's Files & links tab inside the in-app
/// multi-page PDF viewer.
pub type FileOpenPdfFn = std::rc::Rc<dyn Fn(File, &mut Window, &mut App)>;

enum FileRowAction {
    OpenPdf(Box<File>),
    OpenUrl(String),
    None,
}

struct FileRowData {
    id: SharedString,
    icon: IconName,
    tile: Hsla,
    name: SharedString,
    meta_line: SharedString,
    action: FileRowAction,
}

#[derive(IntoElement)]
struct FilesTabList {
    scope: SharedString,
    rows: Vec<FileRowData>,
    row_keys: Vec<String>,
    on_open_pdf: Option<FileOpenPdfFn>,
}

impl RenderOnce for FilesTabList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let cache = window.use_keyed_state(
            (ElementId::from("tab-files-list-state"), self.scope),
            cx,
            |_, _| TabListCache::new(),
        );
        let row_keys = self.row_keys;
        let list_state = cache.update(cx, |cache, _| cache.sync(&row_keys));
        #[cfg(test)]
        if cx.has_global::<TabListProbe>() {
            cx.global_mut::<TabListProbe>().files = Some(list_state.clone());
        }
        let rows = self.rows;
        let on_open_pdf = self.on_open_pdf;
        list(list_state, move |ix, _window, cx| {
            let Some(row) = rows.get(ix) else {
                return div().into_any_element();
            };
            file_row_from_data(row, on_open_pdf.as_ref(), cx).into_any_element()
        })
        .flex_1()
        .min_h_0()
        .w_full()
        .py_3()
    }
}

/// One shared-file row: type tile, name, `kind · size · shared by`; opens PDFs in the in-app
/// viewer when `on_open_pdf` is provided, else opens the file's permalink in the browser.
fn file_row_from_data(
    data: &FileRowData,
    on_open_pdf: Option<&FileOpenPdfFn>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let row_sel = data.id.clone();
    let row = h_flex()
        .id(SharedString::from(format!("file-{}", data.id)))
        .debug_selector(move || format!("file-{row_sel}"))
        .items_center()
        .gap_3()
        .mx_3()
        .my_1()
        .px_2()
        .py_1p5()
        .rounded_md()
        .child(
            div()
                .size(px(36.))
                .flex_none()
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .bg(data.tile)
                .child(
                    Icon::new(data.icon)
                        .text_color(crate::theme::avatar_foreground())
                        .size(px(18.)),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(data.name.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(data.meta_line.clone()),
                ),
        );
    match (&data.action, on_open_pdf) {
        (FileRowAction::OpenPdf(pdf_file), Some(open_pdf)) => {
            let hover = theme.muted;
            let open_pdf = open_pdf.clone();
            let pdf_file = (**pdf_file).clone();
            row.cursor_pointer()
                .hover(move |el| el.bg(hover))
                .on_click(move |_, window, cx| open_pdf(pdf_file.clone(), window, cx))
        }
        (FileRowAction::OpenUrl(link), _) => {
            let hover = theme.muted;
            let link = link.clone();
            row.cursor_pointer()
                .hover(move |el| el.bg(hover))
                .on_click(move |_, _, cx| cx.open_url(&link))
        }
        _ => row,
    }
}

/// The Files & links body: the conversation's shared files, newest first.
#[cfg(test)]
pub fn files_view(fixtures: &Fixtures, files: Option<&Loaded<File>>, cx: &App) -> Div {
    files_view_with_open(fixtures, files, None, cx)
}

/// Same as [`files_view`], opening PDF rows in the in-app multi-page viewer via `on_open_pdf`.
#[cfg(test)]
pub fn files_view_with_open(
    fixtures: &Fixtures,
    files: Option<&Loaded<File>>,
    on_open_pdf: Option<&FileOpenPdfFn>,
    cx: &App,
) -> Div {
    files_view_for_channel(
        SharedString::new_static("default"),
        fixtures,
        files,
        on_open_pdf,
        cx,
    )
}

/// Same as [`files_view_with_open`], keyed by `scope` (e.g. `"{workspace_epoch}:{channel_id}"`)
/// so switching between channels with identical cross-posted file IDs gets independent scroll state.
pub fn files_view_for_channel(
    scope: impl Into<SharedString>,
    fixtures: &Fixtures,
    files: Option<&Loaded<File>>,
    on_open_pdf: Option<&FileOpenPdfFn>,
    cx: &App,
) -> Div {
    let scope: SharedString = scope.into();
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let body: AnyElement = match files {
        None => state_line("Loading files…", muted).into_any_element(),
        Some(Err(error)) => {
            state_line(&format!("Could not load files: {error}"), muted).into_any_element()
        }
        Some(Ok(files)) if files.is_empty() => {
            state_line("No files shared here yet.", muted).into_any_element()
        }
        Some(Ok(files)) => {
            let mut row_keys = Vec::with_capacity(files.len());
            let mut rows = Vec::with_capacity(files.len());
            for file in files {
                let id_str = file.id.to_string();
                row_keys.push(id_str.clone());
                let (icon, tile) = file_icon(file, cx);
                let kind = file_kind_label(file);
                let meta = match file.size {
                    Some(size) => format!("{kind} · {}", human_size(size)),
                    None => kind,
                };
                let shared_by = file
                    .user
                    .as_ref()
                    .map(|user| format!(" · {}", fixtures.user_name(user)))
                    .unwrap_or_default();
                let action = if on_open_pdf.is_some()
                    && crate::files::is_pdf(file)
                    && crate::files::download_url(file).is_some()
                {
                    FileRowAction::OpenPdf(Box::new(file.clone()))
                } else if let Some(link) = file_open_link(file) {
                    FileRowAction::OpenUrl(link)
                } else {
                    FileRowAction::None
                };
                rows.push(FileRowData {
                    id: SharedString::from(id_str),
                    icon,
                    tile,
                    name: SharedString::from(file_display_label(file)),
                    meta_line: SharedString::from(format!("{meta}{shared_by}")),
                    action,
                });
            }
            v_flex()
                .id("tab-files-list")
                .flex_1()
                .min_h_0()
                .w_full()
                .child(FilesTabList {
                    scope,
                    rows,
                    row_keys,
                    on_open_pdf: on_open_pdf.cloned(),
                })
                .into_any_element()
        }
    };
    v_flex()
        .size_full()
        .flex_1()
        .min_h_0()
        .bg(theme.background)
        .child(body)
}

/// Callbacks for mutating bookmarks inside a folder tab (`F-CORE-062`).
pub type BookmarkAddFn = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;
pub type BookmarkRemoveFn = std::rc::Rc<dyn Fn(String, &mut App)>;

struct BookmarkRowData {
    id: SharedString,
    title: SharedString,
    subtitle: SharedString,
    safe_link: Option<String>,
}

#[derive(IntoElement)]
struct FolderTabList {
    scope: SharedString,
    rows: Vec<BookmarkRowData>,
    row_keys: Vec<String>,
    on_remove: Option<BookmarkRemoveFn>,
}

impl RenderOnce for FolderTabList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let cache = window.use_keyed_state(
            (ElementId::from("tab-folder-list-state"), self.scope),
            cx,
            |_, _| TabListCache::new(),
        );
        let row_keys = self.row_keys;
        let list_state = cache.update(cx, |cache, _| cache.sync(&row_keys));
        #[cfg(test)]
        if cx.has_global::<TabListProbe>() {
            cx.global_mut::<TabListProbe>().folder = Some(list_state.clone());
        }
        let rows = self.rows;
        let on_remove = self.on_remove;
        list(list_state, move |ix, _window, cx| {
            let Some(row) = rows.get(ix) else {
                return div().into_any_element();
            };
            bookmark_row_from_data(row, on_remove.as_ref(), cx).into_any_element()
        })
        .flex_1()
        .min_h_0()
        .w_full()
        .py_3()
    }
}

/// One bookmark row of a folder tab; opens `link` in the browser, with a remove action.
fn bookmark_row_from_data(
    data: &BookmarkRowData,
    on_remove: Option<&BookmarkRemoveFn>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let (muted, hover, danger) = (theme.muted_foreground, theme.muted, theme.danger);
    let safe_link = data.safe_link.clone();
    let row_sel = data.id.clone();
    let remove_btn = on_remove.cloned().map(|remove| {
        let bm_id = data.id.to_string();
        let rm_sel = bm_id.clone();
        div()
            .id(SharedString::from(format!("folder-bookmark-rm-{bm_id}")))
            .debug_selector(move || format!("folder-bookmark-rm-{rm_sel}"))
            .size(px(24.))
            .flex_none()
            .rounded_sm()
            .flex()
            .items_center()
            .justify_center()
            .text_color(muted)
            .hover(move |el| el.text_color(danger))
            .child(Icon::new(IconName::X).size(px(14.)))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                remove(bm_id.clone(), cx);
            })
    });
    h_flex()
        .id(SharedString::from(format!("folder-bookmark-{}", data.id)))
        .debug_selector(move || format!("folder-bookmark-{row_sel}"))
        .items_center()
        .gap_3()
        .mx_3()
        .my_1()
        .px_2()
        .py_1p5()
        .rounded_md()
        .cursor_pointer()
        .hover(move |el| el.bg(hover))
        .child(Icon::new(IconName::Globe).text_color(muted).size(px(16.)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(data.title.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(data.subtitle.clone()),
                ),
        )
        .children(remove_btn)
        .on_click(move |_, _, cx| {
            if let Some(url) = &safe_link {
                cx.open_url(url);
            }
        })
}

/// A folder tab's body: the link bookmarks inside the folder, with add/remove controls (`F-CORE-062`).
#[cfg(test)]
pub fn folder_view(
    folder_id: &str,
    bookmarks: Option<&Loaded<ChannelBookmark>>,
    on_add: Option<BookmarkAddFn>,
    on_remove: Option<BookmarkRemoveFn>,
    cx: &App,
) -> Div {
    folder_view_for_channel(
        SharedString::new_static("default"),
        folder_id,
        bookmarks,
        on_add,
        on_remove,
        cx,
    )
}

/// Same as [`folder_view`], keyed by `channel_scope` (e.g. `"{workspace_epoch}:{channel_id}"`)
/// so switching channels gets independent scroll state even if folder IDs collide.
pub fn folder_view_for_channel(
    channel_scope: impl Into<SharedString>,
    folder_id: &str,
    bookmarks: Option<&Loaded<ChannelBookmark>>,
    on_add: Option<BookmarkAddFn>,
    on_remove: Option<BookmarkRemoveFn>,
    cx: &App,
) -> Div {
    let channel_scope: SharedString = channel_scope.into();
    let theme = cx.theme();
    let (muted, border, hover) = (theme.muted_foreground, theme.border, theme.accent);
    let toolbar = on_add.map(|add| {
        let add_sel = folder_id.to_owned();
        h_flex()
            .flex_none()
            .px_4()
            .py_2()
            .justify_end()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .id(SharedString::from(format!("folder-add-{folder_id}")))
                    .debug_selector(move || format!("folder-add-{add_sel}"))
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .hover(move |el| el.bg(hover))
                    .child(Icon::new(IconName::Plus).size(px(13.)))
                    .child("Add link to folder")
                    .on_click(move |_, window, cx| add(window, cx)),
            )
    });
    let body: AnyElement = match bookmarks {
        None => state_line("Loading bookmarks…", muted).into_any_element(),
        Some(Err(error)) => {
            state_line(&format!("Could not load bookmarks: {error}"), muted).into_any_element()
        }
        Some(Ok(bookmarks)) => {
            let mut row_keys = Vec::new();
            let mut rows = Vec::new();
            for bookmark in bookmarks {
                if bookmark.parent_id.as_deref() != Some(folder_id) {
                    continue;
                }
                let Some(link) = bookmark.link.as_deref().filter(|link| !link.is_empty()) else {
                    continue;
                };
                row_keys.push(bookmark.id.clone());
                let host = bookmark_host_suffix(link);
                rows.push(BookmarkRowData {
                    id: SharedString::from(bookmark.id.clone()),
                    title: SharedString::from(bookmark.title.clone()),
                    subtitle: SharedString::from(format!("Link{host}")),
                    safe_link: crate::bookmarks::sanitize_bookmark_url(link),
                });
            }
            if rows.is_empty() {
                state_line("No bookmarks in this folder yet.", muted).into_any_element()
            } else {
                v_flex()
                    .id("tab-folder-list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(FolderTabList {
                        scope: SharedString::from(format!("{channel_scope}:{folder_id}")),
                        rows,
                        row_keys,
                        on_remove,
                    })
                    .into_any_element()
            }
        }
    };
    v_flex()
        .size_full()
        .flex_1()
        .min_h_0()
        .bg(theme.background)
        .children(toolbar)
        .child(body)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::*;
    use gpui::{
        AppContext as _, Context, Entity, IntoElement, Modifiers, Render, TestAppContext,
        VisualTestContext, Window,
    };
    use slackless_core::types::{ChannelId, FileId};

    #[test]
    fn file_formatters_and_bookmark_host_handle_empty_strings_and_query_fragments() {
        let empty_fields = File {
            id: FileId::from("F0EMPTY"),
            name: Some(String::new()),
            title: Some("Spec Doc".into()),
            pretty_type: Some(String::new()),
            filetype: Some("pdf".into()),
            permalink: Some("javascript:alert(1)".into()),
            url_private: Some("https://files.slack.com/pri/spec.pdf".into()),
            ..Default::default()
        };
        assert_eq!(file_display_label(&empty_fields), "Spec Doc");
        assert_eq!(file_kind_label(&empty_fields), "PDF");
        assert_eq!(
            file_open_link(&empty_fields).as_deref(),
            Some("https://files.slack.com/pri/spec.pdf")
        );

        let bare = File {
            id: FileId::from("F0BARE"),
            name: Some(String::new()),
            title: Some(String::new()),
            pretty_type: Some(String::new()),
            filetype: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(file_display_label(&bare), "F0BARE");
        assert_eq!(file_kind_label(&bare), "File");
        assert_eq!(file_open_link(&bare), None);

        assert_eq!(
            bookmark_host_suffix("https://example.com/path"),
            " · example.com"
        );
        assert_eq!(
            bookmark_host_suffix("https://example.com?a=1"),
            " · example.com"
        );
        assert_eq!(
            bookmark_host_suffix("https://example.com#top"),
            " · example.com"
        );
        assert_eq!(bookmark_host_suffix("https://"), "");
        assert_eq!(bookmark_host_suffix("not-a-url"), "");
    }

    #[gpui::test]
    fn files_view_and_folder_view_render_all_states_without_id_collisions(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        struct Host {
            fixtures: Fixtures,
            files: Option<Loaded<File>>,
            bookmarks: Option<Loaded<ChannelBookmark>>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                v_flex()
                    .child(files_view(&self.fixtures, self.files.as_ref(), cx))
                    .child(folder_view(
                        "BkFolder",
                        self.bookmarks.as_ref(),
                        Some(std::rc::Rc::new(|_, _| {})),
                        Some(std::rc::Rc::new(|_, _| {})),
                        cx,
                    ))
            }
        }
        let fixtures = crate::fixtures::load();
        let (view, vcx) = cx.add_window_view(|_, _| Host {
            fixtures,
            files: None,
            bookmarks: None,
        });
        vcx.update(|window, cx| {
            // Loading
            let _ = window.draw(cx);
            // Errors
            view.update(cx, |h, cx| {
                h.files = Some(Err("timeout".into()));
                h.bookmarks = Some(Err("forbidden".into()));
                cx.notify();
            });
            let _ = window.draw(cx);
            // Empty
            view.update(cx, |h, cx| {
                h.files = Some(Ok(Vec::new()));
                h.bookmarks = Some(Ok(Vec::new()));
                cx.notify();
            });
            let _ = window.draw(cx);
            // Populated
            view.update(cx, |h, cx| {
                h.files = Some(Ok(vec![File {
                    id: FileId::from("F1"),
                    name: Some("arch.pdf".into()),
                    size: Some(4096),
                    permalink: Some("https://slack.com/files/F1".into()),
                    ..Default::default()
                }]));
                h.bookmarks = Some(Ok(vec![ChannelBookmark {
                    id: "Bk1".into(),
                    channel_id: slackless_core::types::ChannelId::from("C1"),
                    title: "Runbook".into(),
                    link: Some("https://example.com/runbook?v=1".into()),
                    kind: Some("link".into()),
                    parent_id: Some("BkFolder".into()),
                    ..Default::default()
                }]));
                cx.notify();
            });
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn files_view_virtualizes_200_plus_files_and_preserves_pdf_click_and_empty_state(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct Host {
            fixtures: Fixtures,
            files: Option<Loaded<File>>,
            on_open_pdf: FileOpenPdfFn,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let view = files_view_with_open(
                    &self.fixtures,
                    self.files.as_ref(),
                    Some(&self.on_open_pdf),
                    cx,
                );
                v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(view))
            }
        }

        let opened_pdfs: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let opened_cb = opened_pdfs.clone();
        let on_open_pdf: FileOpenPdfFn = Rc::new(move |file, _, _| {
            opened_cb.borrow_mut().push(file.id.to_string());
        });

        let make_files = |prefix: &str, count: usize| -> Vec<File> {
            (0..count)
                .map(|i| File {
                    id: FileId::from(format!("{prefix}{i:03}")),
                    name: Some(format!("spec-{i:03}.pdf")),
                    filetype: Some("pdf".into()),
                    pretty_type: Some("PDF".into()),
                    size: Some(1024 + i as i64),
                    url_private_download: Some(format!(
                        "https://files.slack.com/files-pri/T1-{prefix}{i:03}/spec.pdf"
                    )),
                    ..Default::default()
                })
                .collect()
        };

        let fixtures = crate::fixtures::load();
        let files_initial = make_files("F", 220);
        let host_slot: Rc<RefCell<Option<Entity<Host>>>> = Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let win = cx.open_window(gpui::size(px(640.), px(360.)), move |window, cx| {
            let host = cx.new(|_| Host {
                fixtures,
                files: Some(Ok(files_initial)),
                on_open_pdf,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let view = host_slot.borrow_mut().take().expect("Host mounted");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        assert!(
            vcx.debug_bounds("file-F000").is_some(),
            "first visible file row must render"
        );
        assert!(
            vcx.debug_bounds("file-F219").is_none(),
            "off-screen file row 219 must be virtualized out"
        );
        let built = (0..220usize)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("file-F{i:03}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            built > 0 && built < 40,
            "expected far fewer than 220 file rows built, got {built}"
        );

        let pt = vcx
            .debug_bounds("file-F000")
            .expect("file-F000 bounds")
            .center();
        vcx.simulate_click(pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            opened_pdfs.borrow().as_slice(),
            ["F000"],
            "clicking a PDF row must invoke on_open_pdf"
        );

        // Transition to empty state, then to a new 220-file set.
        vcx.update(|window, cx| {
            view.update(cx, |h, cx| {
                h.files = Some(Ok(Vec::new()));
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("file-F000").is_none(),
            "empty state must clear file rows"
        );

        vcx.update(|window, cx| {
            view.update(cx, |h, cx| {
                h.files = Some(Ok(make_files("G", 220)));
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("file-G000").is_some(),
            "repopulated list must render top row"
        );
        assert!(
            vcx.debug_bounds("file-G219").is_none(),
            "repopulated list must remain virtualized"
        );
    }

    #[gpui::test]
    fn folder_view_virtualizes_200_plus_bookmarks_and_preserves_add_remove_and_empty_state(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct Host {
            folder_id: String,
            bookmarks: Option<Loaded<ChannelBookmark>>,
            on_add: BookmarkAddFn,
            on_remove: BookmarkRemoveFn,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let view = folder_view(
                    &self.folder_id,
                    self.bookmarks.as_ref(),
                    Some(self.on_add.clone()),
                    Some(self.on_remove.clone()),
                    cx,
                );
                v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(view))
            }
        }

        let add_clicks = Rc::new(Cell::new(0usize));
        let add_cb = add_clicks.clone();
        let on_add: BookmarkAddFn = Rc::new(move |_, _| {
            add_cb.set(add_cb.get() + 1);
        });
        let removed_ids: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let rm_cb = removed_ids.clone();
        let on_remove: BookmarkRemoveFn = Rc::new(move |id, _| {
            rm_cb.borrow_mut().push(id);
        });

        let mut bookmarks: Vec<ChannelBookmark> = (0..220usize)
            .map(|i| ChannelBookmark {
                id: format!("Bk{i:03}"),
                channel_id: ChannelId::from("C1"),
                title: format!("Runbook {i:03}"),
                link: Some(format!("https://example.com/runbook/{i}")),
                kind: Some("link".into()),
                parent_id: Some("BkFolder".into()),
                ..Default::default()
            })
            .collect();
        bookmarks.push(ChannelBookmark {
            id: "BkOther0".into(),
            channel_id: ChannelId::from("C1"),
            title: "Other folder link".into(),
            link: Some("https://example.com/other".into()),
            kind: Some("link".into()),
            parent_id: Some("BkOther".into()),
            ..Default::default()
        });

        let host_slot: Rc<RefCell<Option<Entity<Host>>>> = Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let win = cx.open_window(gpui::size(px(640.), px(360.)), move |window, cx| {
            let host = cx.new(|_| Host {
                folder_id: "BkFolder".into(),
                bookmarks: Some(Ok(bookmarks)),
                on_add,
                on_remove,
            });
            *host_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let view = host_slot.borrow_mut().take().expect("Host mounted");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        assert!(
            vcx.debug_bounds("folder-bookmark-Bk000").is_some(),
            "first visible bookmark row must render"
        );
        assert!(
            vcx.debug_bounds("folder-bookmark-Bk219").is_none(),
            "off-screen bookmark row 219 must be virtualized out"
        );
        assert!(
            vcx.debug_bounds("folder-bookmark-BkOther0").is_none(),
            "bookmarks belonging to other folders must be filtered out"
        );
        let built = (0..220usize)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(
                    format!("folder-bookmark-Bk{i:03}").into_boxed_str(),
                ))
                .is_some()
            })
            .count();
        assert!(
            built > 0 && built < 40,
            "expected far fewer than 220 bookmark rows built, got {built}"
        );

        let add_pt = vcx
            .debug_bounds("folder-add-BkFolder")
            .expect("folder add button bounds")
            .center();
        vcx.simulate_click(add_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            add_clicks.get(),
            1,
            "clicking add button must invoke on_add"
        );

        let rm_pt = vcx
            .debug_bounds("folder-bookmark-rm-Bk000")
            .expect("bookmark remove button bounds")
            .center();
        vcx.simulate_click(rm_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            removed_ids.borrow().as_slice(),
            ["Bk000"],
            "clicking remove button must invoke on_remove with bookmark id"
        );

        // Transition to empty state: bookmark rows disappear, toolbar add button stays.
        vcx.update(|window, cx| {
            view.update(cx, |h, cx| {
                h.bookmarks = Some(Ok(Vec::new()));
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("folder-bookmark-Bk000").is_none(),
            "empty folder state must clear bookmark rows"
        );
        assert!(
            vcx.debug_bounds("folder-add-BkFolder").is_some(),
            "folder toolbar must remain visible in empty state"
        );
    }

    #[gpui::test]
    fn channel_scope_resets_scroll_for_identical_files_and_folder_delete_splices_in_place(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.set_global(TabListProbe::default());
        });

        // Part 1: Switching channel scopes resets FilesTabList scroll even when both channels
        // contain the exact same cross-posted file IDs.
        struct FilesHost {
            channel: String,
            fixtures: Fixtures,
            files: Vec<File>,
        }
        impl Render for FilesHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let loaded = Ok(self.files.clone());
                let view = files_view_for_channel(
                    self.channel.clone(),
                    &self.fixtures,
                    Some(&loaded),
                    None,
                    cx,
                );
                v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(view))
            }
        }

        let shared_files: Vec<File> = (0..220usize)
            .map(|i| File {
                id: FileId::from(format!("F{i:03}")),
                name: Some(format!("shared-{i:03}.pdf")),
                filetype: Some("pdf".into()),
                pretty_type: Some("PDF".into()),
                size: Some(2048),
                ..Default::default()
            })
            .collect();
        let files_slot: Rc<RefCell<Option<Entity<FilesHost>>>> = Rc::new(RefCell::new(None));
        let files_in = files_slot.clone();
        let fixtures = crate::fixtures::load();
        let files_win = cx.open_window(gpui::size(px(640.), px(360.)), move |window, cx| {
            let host = cx.new(|_| FilesHost {
                channel: "0:C1".into(),
                fixtures,
                files: shared_files,
            });
            *files_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let files_host = files_slot.borrow_mut().take().expect("FilesHost mounted");
        let mut files_vcx = VisualTestContext::from_window(files_win.into(), cx);

        files_vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let list_c1 = cx
                .global::<TabListProbe>()
                .files
                .clone()
                .expect("C1 FilesTabList ListState");
            list_c1.scroll_to(gpui::ListOffset {
                item_ix: 60,
                offset_in_item: px(8.),
            });
            let _ = window.draw(cx);
            assert_eq!(list_c1.logical_scroll_top().item_ix, 60);
        });
        assert!(files_vcx.debug_bounds("file-F060").is_some());
        assert!(files_vcx.debug_bounds("file-F000").is_none());

        // Switch to channel C2 with the exact same file IDs -> independent ListState at top 0.
        files_vcx.update(|window, cx| {
            files_host.update(cx, |h, cx| {
                h.channel = "0:C2".into();
                cx.notify();
            });
            let _ = window.draw(cx);
            let list_c2 = cx
                .global::<TabListProbe>()
                .files
                .clone()
                .expect("C2 FilesTabList ListState");
            assert_eq!(
                list_c2.logical_scroll_top().item_ix,
                0,
                "switching channel scopes must reset scroll even for identical cross-posted file IDs"
            );
        });
        assert!(
            files_vcx.debug_bounds("file-F000").is_some(),
            "C2 must start scrolled to top showing F000"
        );
        assert!(
            files_vcx.debug_bounds("file-F060").is_none(),
            "C2 must not inherit C1's scroll offset at F060"
        );

        // Part 2: Deleting a bookmark midway down FolderTabList uses surgical splice and
        // preserves logical_scroll_top().item_ix instead of jumping to top.
        struct FolderHost {
            bookmarks: Vec<ChannelBookmark>,
        }
        impl Render for FolderHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let loaded = Ok(self.bookmarks.clone());
                let weak = cx.weak_entity();
                let on_remove: BookmarkRemoveFn = Rc::new(move |bm_id, cx| {
                    let _ = weak.update(cx, |host, cx| {
                        host.bookmarks.retain(|b| b.id != bm_id);
                        cx.notify();
                    });
                });
                let view = folder_view_for_channel(
                    "0:C1",
                    "BkFolder",
                    Some(&loaded),
                    None,
                    Some(on_remove),
                    cx,
                );
                v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(view))
            }
        }

        let bookmarks: Vec<ChannelBookmark> = (0..220usize)
            .map(|i| ChannelBookmark {
                id: format!("Bk{i:03}"),
                channel_id: ChannelId::from("C1"),
                title: format!("Runbook {i:03}"),
                link: Some(format!("https://example.com/runbook/{i}")),
                kind: Some("link".into()),
                parent_id: Some("BkFolder".into()),
                ..Default::default()
            })
            .collect();
        let folder_slot: Rc<RefCell<Option<Entity<FolderHost>>>> = Rc::new(RefCell::new(None));
        let folder_in = folder_slot.clone();
        let folder_win = cx.open_window(gpui::size(px(640.), px(360.)), move |window, cx| {
            let host = cx.new(|_| FolderHost { bookmarks });
            *folder_in.borrow_mut() = Some(host.clone());
            gpui_kit::base::Root::new(host, window, cx)
        });
        let folder_host = folder_slot.borrow_mut().take().expect("FolderHost mounted");
        let mut folder_vcx = VisualTestContext::from_window(folder_win.into(), cx);

        folder_vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let list_state = cx
                .global::<TabListProbe>()
                .folder
                .clone()
                .expect("FolderTabList ListState");
            list_state.scroll_to(gpui::ListOffset {
                item_ix: 60,
                offset_in_item: px(10.),
            });
            let _ = window.draw(cx);
            assert_eq!(list_state.logical_scroll_top().item_ix, 60);
            assert_eq!(list_state.logical_scroll_top().offset_in_item, px(10.));
        });
        assert!(folder_vcx.debug_bounds("folder-bookmark-Bk060").is_some());
        assert!(folder_vcx.debug_bounds("folder-bookmark-Bk000").is_none());

        // Delete bookmark Bk062 (visible below scroll top 60) via its remove button.
        let rm_pt = folder_vcx
            .debug_bounds("folder-bookmark-rm-Bk062")
            .expect("folder-bookmark-rm-Bk062 must render in viewport")
            .center();
        folder_vcx.simulate_click(rm_pt, Modifiers::default());
        folder_vcx.run_until_parked();
        folder_vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let list_state = cx
                .global::<TabListProbe>()
                .folder
                .clone()
                .expect("FolderTabList ListState after delete");
            assert_eq!(list_state.item_count(), 219);
            assert_eq!(
                list_state.logical_scroll_top().item_ix,
                60,
                "deleting a bookmark below scroll top must splice and preserve item_ix"
            );
            assert_eq!(
                list_state.logical_scroll_top().offset_in_item,
                px(10.),
                "deleting a bookmark below scroll top must preserve offset_in_item"
            );
        });
        assert!(folder_vcx.debug_bounds("folder-bookmark-Bk062").is_none());
        assert!(folder_vcx.debug_bounds("folder-bookmark-Bk060").is_some());

        // Delete bookmark Bk020 (above scroll top 60) -> anchor shifts cleanly from 60 to 59.
        folder_vcx.update(|window, cx| {
            folder_host.update(cx, |h, cx| {
                h.bookmarks.retain(|b| b.id != "Bk020");
                cx.notify();
            });
            let _ = window.draw(cx);
            let list_state = cx
                .global::<TabListProbe>()
                .folder
                .clone()
                .expect("FolderTabList ListState after above-viewport delete");
            assert_eq!(list_state.item_count(), 218);
            assert_eq!(
                list_state.logical_scroll_top().item_ix,
                59,
                "deleting a bookmark above scroll top must shift item_ix by -1 via splice"
            );
        });
    }
}
