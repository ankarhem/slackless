//! How the conversation tabs render: a tab row entry, and the bodies of the tabs that list
//! fetched data (Files & links, a bookmark folder). Each body renders a lazily loaded list
//! ([`Loaded`], fetched each time its tab opens, see `app::render`) with loading, error and empty
//! states; every clickable row opens its file or link in the browser, and a row with
//! nothing to open is plain (no hover).

use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, Div, FontWeight, Hsla, InteractiveElement as _, ParentElement as _, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, div, px,
};
use slackless_core::api::ChannelBookmark;
use slackless_core::types::File;

use crate::files::{file_icon, human_size};
use crate::fixtures::Fixtures;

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
pub type FileOpenPdfFn = std::rc::Rc<dyn Fn(File, &mut gpui_kit::gpui::Window, &mut App)>;

/// One shared-file row: type tile, name, `kind · size · shared by`; opens PDFs in the in-app
/// viewer when `on_open_pdf` is provided, else opens the file's permalink in the browser.
fn file_row(
    fixtures: &Fixtures,
    file: &File,
    on_open_pdf: Option<&FileOpenPdfFn>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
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
    let name = file_display_label(file);
    let row = h_flex()
        .id(SharedString::from(format!("file-{}", file.id)))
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
                .bg(tile)
                .child(
                    Icon::new(icon)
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
                        .child(name),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{meta}{shared_by}")),
                ),
        );
    if let Some(open_pdf) = on_open_pdf
        && crate::files::is_pdf(file)
        && crate::files::download_url(file).is_some()
    {
        let hover = theme.muted;
        let open_pdf = open_pdf.clone();
        let pdf_file = file.clone();
        return row
            .cursor_pointer()
            .hover(move |el| el.bg(hover))
            .on_click(move |_, window, cx| open_pdf(pdf_file.clone(), window, cx));
    }
    match file_open_link(file) {
        Some(link) => {
            let hover = theme.muted;
            row.cursor_pointer()
                .hover(move |el| el.bg(hover))
                .on_click(move |_, _, cx| cx.open_url(&link))
        }
        None => row,
    }
}

/// The Files & links body: the conversation's shared files, newest first.
#[cfg(test)]
pub fn files_view(fixtures: &Fixtures, files: Option<&Loaded<File>>, cx: &App) -> Div {
    files_view_with_open(fixtures, files, None, cx)
}

/// Same as [`files_view`], opening PDF rows in the in-app multi-page viewer via `on_open_pdf`.
pub fn files_view_with_open(
    fixtures: &Fixtures,
    files: Option<&Loaded<File>>,
    on_open_pdf: Option<&FileOpenPdfFn>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let body = match files {
        None => state_line("Loading files…", muted),
        Some(Err(error)) => state_line(&format!("Could not load files: {error}"), muted),
        Some(Ok(files)) if files.is_empty() => state_line("No files shared here yet.", muted),
        Some(Ok(files)) => v_flex()
            .id("tab-files-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_3()
            .children(
                files
                    .iter()
                    .map(|file| file_row(fixtures, file, on_open_pdf, cx)),
            ),
    };
    v_flex().flex_1().min_h_0().bg(theme.background).child(body)
}

/// Callbacks for mutating bookmarks inside a folder tab (`F-CORE-062`).
pub type BookmarkAddFn = std::rc::Rc<dyn Fn(&mut gpui_kit::gpui::Window, &mut App)>;
pub type BookmarkRemoveFn = std::rc::Rc<dyn Fn(String, &mut App)>;

/// One bookmark row of a folder tab; opens `link` in the browser, with a remove action.
fn bookmark_row(
    bookmark: &ChannelBookmark,
    link: &str,
    on_remove: Option<&BookmarkRemoveFn>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let (muted, hover, danger) = (theme.muted_foreground, theme.muted, theme.danger);
    let host = bookmark_host_suffix(link);
    let safe_link = crate::bookmarks::sanitize_bookmark_url(link);
    let bm_id = bookmark.id.clone();
    let remove_btn = on_remove.cloned().map(|remove| {
        div()
            .id(SharedString::from(format!("folder-bookmark-rm-{bm_id}")))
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
        .id(SharedString::from(format!(
            "folder-bookmark-{}",
            bookmark.id
        )))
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
                        .child(bookmark.title.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("Link{host}")),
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
pub fn folder_view(
    folder_id: &str,
    bookmarks: Option<&Loaded<ChannelBookmark>>,
    on_add: Option<BookmarkAddFn>,
    on_remove: Option<BookmarkRemoveFn>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let (muted, border, hover) = (theme.muted_foreground, theme.border, theme.accent);
    let toolbar = on_add.map(|add| {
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
    let body = match bookmarks {
        None => state_line("Loading bookmarks…", muted),
        Some(Err(error)) => state_line(&format!("Could not load bookmarks: {error}"), muted),
        Some(Ok(bookmarks)) => {
            let entries: Vec<(&ChannelBookmark, &str)> = bookmarks
                .iter()
                .filter(|bookmark| bookmark.parent_id.as_deref() == Some(folder_id))
                .filter_map(|bookmark| {
                    let link = bookmark.link.as_deref().filter(|link| !link.is_empty())?;
                    Some((bookmark, link))
                })
                .collect();
            if entries.is_empty() {
                state_line("No bookmarks in this folder yet.", muted)
            } else {
                v_flex()
                    .id("tab-folder-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .py_3()
                    .children(entries.into_iter().map(|(bookmark, link)| {
                        bookmark_row(bookmark, link, on_remove.as_ref(), cx)
                    }))
            }
        }
    };
    v_flex()
        .flex_1()
        .min_h_0()
        .bg(theme.background)
        .children(toolbar)
        .child(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui::{self, Context, IntoElement, Render, TestAppContext, Window};
    use slackless_core::types::FileId;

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
}
