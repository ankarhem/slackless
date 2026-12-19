//! The channel bookmarks bar under the conversation tabs and its add-link dialog
//! (docs/research/api-reactions-saved.md: `bookmarks.list`, `bookmarks.add`).
//!
//! The bar shows a "N Pinned" chip that toggles the pins panel, then the conversation's
//! top-level bookmarks (links open their URL, folders open the conversation's folder tab),
//! then "Add a bookmark", which opens the add-link dialog the tab row's "+" > Link opens too.
//!
//! Fixture mode shows a fixed set per conversation kind with names drawn from the channel
//! (sample workspace only); live mode shows the channel's `bookmarks.list` once a bookmarks
//! surface has fetched it.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, WindowExt as _, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, ClipboardItem, Context, Div, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use slackless_core::types::{ChannelId, ConversationKind};

use crate::fixtures::Fixtures;

#[derive(Clone, Copy)]
enum BookmarkKind {
    Link,
    Doc,
    Folder,
    Workflow,
}

impl BookmarkKind {
    fn icon(self) -> IconName {
        match self {
            BookmarkKind::Link => IconName::Globe,
            BookmarkKind::Doc => IconName::FileText,
            BookmarkKind::Folder => IconName::Folder,
            BookmarkKind::Workflow => IconName::Zap,
        }
    }
}

/// Where clicking a bookmark goes.
#[derive(Clone)]
enum Target {
    /// Open the link in the browser.
    Url(String),
    /// Open the conversation's tab for this folder bookmark id.
    Folder(String),
    /// Run or inspect a conversation workflow trigger (`https://slack.com/shortcuts/Ft...`).
    Workflow(String),
}

#[derive(Clone)]
pub struct Bookmark {
    title: String,
    kind: BookmarkKind,
    target: Target,
}

impl Bookmark {
    /// A link bookmark opening `url` in the browser.
    pub fn link(title: String, url: String) -> Self {
        Self {
            title,
            kind: BookmarkKind::Link,
            target: Target::Url(url),
        }
    }

    /// A bookmark folder: clicking opens the conversation's tab for `folder_id`.
    pub fn folder(title: String, folder_id: String) -> Self {
        Self {
            title,
            kind: BookmarkKind::Folder,
            target: Target::Folder(folder_id),
        }
    }

    /// A channel workflow bookmark (`F-COLLAB-404`, `F-COLLAB-431`, `F-COLLAB-432`): clicking
    /// trips the workflow; right-click offers View workflow details & Copy conversation workflow URL.
    pub fn workflow(title: String, url: String) -> Self {
        Self {
            title,
            kind: BookmarkKind::Workflow,
            target: Target::Workflow(url),
        }
    }
}

/// Validate and normalize a user-supplied bookmark URL: rejects empty strings, embedded
/// whitespace/control characters, non-`http(s)://` schemes (e.g. `javascript:`, `file:`),
/// and hostless or malformed authority values (e.g. `https://`, `https://:8080`).
pub(crate) fn sanitize_bookmark_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let rest = trimmed
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .map(|_| &trimmed[8..])
        .or_else(|| {
            trimmed
                .get(..7)
                .filter(|s| s.eq_ignore_ascii_case("http://"))
                .map(|_| &trimmed[7..])
        })?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        let (ipv6, after_close) = after_open.split_once(']')?;
        if ipv6.is_empty() {
            return None;
        }
        if !after_close.is_empty() {
            let port = after_close.strip_prefix(':')?;
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        ipv6
    } else {
        let (host, port_opt) = match host_port.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        };
        if let Some(port) = port_opt
            && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        host
    };
    if host.is_empty() || host.starts_with('.') || host.contains("..") {
        return None;
    }
    Some(trimmed.to_owned())
}

/// The fixture bookmarks of `channel`: channels get a runbook, a roadmap doc and a shared
/// folder named after the channel; DMs get a single shared doc. Sample workspace only.
pub fn fixture(fixtures: &Fixtures, channel: &ChannelId) -> Vec<Bookmark> {
    let Some(conversation) = fixtures.conversation(channel).filter(|_| fixtures.sample) else {
        return Vec::new();
    };
    let name = conversation
        .name
        .clone()
        .unwrap_or_else(|| channel.to_string());
    let bookmark = |title: String, path: &str, kind| Bookmark {
        title,
        kind,
        target: Target::Url(format!("https://example.com/{name}/{path}")),
    };
    match conversation.kind() {
        ConversationKind::PublicChannel | ConversationKind::PrivateChannel => vec![
            bookmark(format!("{name} runbook"), "runbook", BookmarkKind::Link),
            bookmark("Roadmap".to_owned(), "roadmap", BookmarkKind::Doc),
            Bookmark::folder("Shared files".to_owned(), format!("fixture-folder-{name}")),
        ],
        ConversationKind::Im | ConversationKind::Mpim => {
            vec![bookmark("1:1 notes".to_owned(), "notes", BookmarkKind::Doc)]
        }
    }
}

/// A click callback of the bar.
pub type OnClick = Rc<dyn Fn(&mut Window, &mut App)>;
/// A folder chip's click callback, given the folder bookmark id.
pub type OnFolder = Rc<dyn Fn(&str, &mut Window, &mut App)>;
/// The add-link dialog's Add callback, given the title and the link.
type OnAdd = Rc<dyn Fn(String, String, &mut App)>;

/// A workflow bookmark run callback, given the workflow trigger URL.
pub type OnWorkflowRun = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// What the bar's clickable entries call back into.
pub struct BarClicks {
    /// The "N Pinned" chip: toggle the pins panel.
    pub pins: OnClick,
    /// A folder bookmark: open the conversation's tab for the folder id.
    pub folder: OnFolder,
    /// A workflow bookmark: trip `workflows.triggers.trip` for its URL.
    pub workflow_run: OnWorkflowRun,
    /// A workflow bookmark: open the Workflow Details dialog (`workflows.triggers.info`).
    pub workflow_details: crate::blockkit::WorkflowDetailsHandler,
    /// "Add a bookmark": open the add-link dialog.
    pub add: OnClick,
}

/// The bar: the pinned chip (with the count once known, highlighted while `pins_open`), the
/// bookmarks, then "Add a bookmark".
pub fn bar(
    bookmarks: Vec<Bookmark>,
    pin_count: Option<usize>,
    pins_open: bool,
    clicks: BarClicks,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let (border, muted, foreground, hover, link) = (
        theme.border,
        theme.muted_foreground,
        theme.foreground,
        theme.accent,
        theme.link,
    );
    let chip = |id: SharedString| {
        h_flex()
            .id(id)
            .flex_none()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_0p5()
            .rounded_md()
            .text_xs()
            .cursor_pointer()
            .hover(move |el| el.bg(hover))
    };
    let pin_color = if pins_open { link } else { muted };
    let on_pins = clicks.pins;
    let pins = chip("bookmark-pins".into())
        .debug_selector(|| "bookmark-pins".to_owned())
        .when(pins_open, |chip| chip.bg(hover))
        .text_color(if pins_open { foreground } else { muted })
        .child(Icon::new(IconName::Pin).text_color(pin_color).size(px(14.)))
        .child(match pin_count {
            Some(count) => format!("{count} Pinned"),
            None => "Pinned".to_owned(),
        })
        .on_click(move |_, window, cx| on_pins(window, cx));
    let marks = bookmarks.into_iter().enumerate().map(|(ix, bookmark)| {
        let title = bookmark.title.clone();
        let chip = chip(SharedString::from(format!("bookmark-{ix}")))
            .debug_selector(move || format!("bookmark-{ix}"))
            .text_color(foreground)
            .child(
                Icon::new(bookmark.kind.icon())
                    .text_color(if matches!(bookmark.kind, BookmarkKind::Workflow) {
                        link
                    } else {
                        muted
                    })
                    .size(px(14.)),
            )
            .child(bookmark.title);
        match bookmark.target {
            Target::Url(url) => chip
                .on_click(move |_, _, cx| {
                    if let Some(safe) = sanitize_bookmark_url(&url) {
                        cx.open_url(&safe);
                    }
                })
                .into_any_element(),
            Target::Folder(folder) => {
                let on_folder = clicks.folder.clone();
                chip.on_click(move |_, window, cx| on_folder(&folder, window, cx))
                    .into_any_element()
            }
            Target::Workflow(url) => {
                let on_run = clicks.workflow_run.clone();
                let on_run_menu = clicks.workflow_run.clone();
                let on_details = clicks.workflow_details.clone();
                let url_click = url.clone();
                let url_menu = url.clone();
                let url_copy = url.clone();
                let trigger_id = slackless_core::api::extract_workflow_trigger_id(&url);
                let req = crate::blockkit::WorkflowDetailsRequest {
                    trigger_id,
                    url: Some(url),
                    title,
                };
                chip.on_click(move |_, window, cx| on_run(&url_click, window, cx))
                    .context_menu(move |menu, _, _| {
                        let on_run = on_run_menu.clone();
                        let on_details = on_details.clone();
                        let url_run = url_menu.clone();
                        let url_copy = url_copy.clone();
                        let req = req.clone();
                        menu.item(
                            PopupMenuItem::new("Run workflow")
                                .icon(IconName::Zap)
                                .on_click(move |_, window, cx| on_run(&url_run, window, cx)),
                        )
                        .item(
                            PopupMenuItem::new("View workflow details")
                                .icon(IconName::Info)
                                .on_click(move |_, window, cx| on_details(req.clone(), window, cx)),
                        )
                        .item(
                            PopupMenuItem::new("Copy workflow URL")
                                .icon(IconName::Link)
                                .on_click(move |_, window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        url_copy.clone(),
                                    ));
                                    crate::actions::notify(
                                        "Workflow URL copied",
                                        "Copied conversation workflow URL to clipboard.",
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    })
                    .into_any_element()
            }
        }
    });
    let on_add = clicks.add;
    h_flex()
        .flex_none()
        .w_full()
        .items_center()
        .gap_1()
        .px_3()
        .h(px(32.))
        .border_b_1()
        .border_color(border)
        .overflow_hidden()
        .child(pins)
        .child(div().flex_none().w(px(1.)).h(px(16.)).bg(border))
        .child(
            h_flex()
                .id("bookmarks-scroll")
                .debug_selector(|| "bookmarks-scroll".to_owned())
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1()
                .overflow_x_scroll()
                .children(marks),
        )
        .child(
            chip("bookmark-add".into())
                .debug_selector(|| "bookmark-add".to_owned())
                .text_color(muted)
                .child(Icon::new(IconName::Plus).text_color(muted).size(px(14.)))
                .child("Add a bookmark")
                .on_click(move |_, window, cx| on_add(window, cx)),
        )
}

/// One labelled input of the add-link dialog.
fn field(label: &'static str, selector: &'static str, input: &Entity<InputState>, cx: &App) -> Div {
    v_flex()
        .gap_1()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(label),
        )
        .child(
            crate::ui::forms::single_line_input_box(input, cx)
                .debug_selector(move || selector.to_owned()),
        )
}

struct AddBookmarkForm {
    link: Entity<InputState>,
    title: Entity<InputState>,
    error: Option<&'static str>,
    on_add: OnAdd,
    _subs: Vec<Subscription>,
}

impl AddBookmarkForm {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = sanitize_bookmark_url(&self.link.read(cx).value()) else {
            self.error = Some("Enter a valid http:// or https:// URL.");
            cx.notify();
            return;
        };
        let title = self.title.read(cx).value().trim().to_string();
        let title = if title.is_empty() { url.clone() } else { title };
        (self.on_add)(title, url, cx);
        window.close_dialog(cx);
    }
}

impl Render for AddBookmarkForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let danger = cx.theme().danger;
        v_flex()
            .gap_3()
            .p_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(field("Link", "link-url-input", &self.link, cx))
                    .when_some(self.error, |col, msg| {
                        col.child(
                            div()
                                .debug_selector(|| "link-error".to_owned())
                                .text_xs()
                                .text_color(danger)
                                .child(msg),
                        )
                    }),
            )
            .child(field("Title", "link-title-input", &self.title, cx))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        crate::preferences::form_button(
                            Button::new("link-cancel").outline().label("Cancel"),
                            cx,
                        )
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        crate::preferences::form_button(
                            Button::new("link-add").primary().label("Add"),
                            cx,
                        )
                        .debug_selector(|| "link-add".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// The add-link dialog: link and title fields. Add calls `on_add(title, url, cx)` for a
/// valid `http(s)://` link (an empty title falls back to the link) and closes the dialog,
/// or shows an inline validation error when the link is invalid.
pub fn open_add_dialog(
    window: &mut Window,
    cx: &mut App,
    on_add: impl Fn(String, String, &mut App) + 'static,
) {
    let on_add: OnAdd = Rc::new(on_add);
    let form = cx.new(|cx| {
        let link = cx.new(|cx| InputState::new(window, cx).placeholder("https://…"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Title"));
        let _subs = vec![
            cx.subscribe_in(
                &link,
                window,
                |this: &mut AddBookmarkForm, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change if this.error.is_some() => {
                        this.error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &title,
                window,
                |this: &mut AddBookmarkForm, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit(window, cx);
                    }
                },
            ),
        ];
        AddBookmarkForm {
            link,
            title,
            error: None,
            on_add,
            _subs,
        }
    });
    let initial_focus = form.read(cx).link.read(cx).focus_handle(cx);
    crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, _| {
        dialog
            .title("Add a bookmark")
            .w(px(460.))
            .child(form.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui::{self, TestAppContext};

    #[test]
    fn sanitize_bookmark_url_allows_http_https_and_rejects_unsafe_schemes_or_newlines() {
        assert_eq!(
            sanitize_bookmark_url("  https://example.com/docs  ").as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(
            sanitize_bookmark_url("http://internal.local:8080/runbook").as_deref(),
            Some("http://internal.local:8080/runbook")
        );
        assert_eq!(
            sanitize_bookmark_url("http://[::1]:3000/status").as_deref(),
            Some("http://[::1]:3000/status")
        );
        assert_eq!(sanitize_bookmark_url(""), None);
        assert_eq!(sanitize_bookmark_url("   "), None);
        assert_eq!(sanitize_bookmark_url("https://"), None);
        assert_eq!(sanitize_bookmark_url("http://"), None);
        assert_eq!(sanitize_bookmark_url("https:///path"), None);
        assert_eq!(sanitize_bookmark_url("https://?q=1"), None);
        assert_eq!(sanitize_bookmark_url("https://:8080"), None);
        assert_eq!(sanitize_bookmark_url("https://user@"), None);
        assert_eq!(sanitize_bookmark_url("https://a b"), None);
        assert_eq!(sanitize_bookmark_url("https://example.com/a b"), None);
        assert_eq!(sanitize_bookmark_url("https://example.com:abc"), None);
        assert_eq!(sanitize_bookmark_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_bookmark_url("file:///etc/passwd"), None);
        assert_eq!(sanitize_bookmark_url("https://example.com/\nfoo"), None);
    }

    #[test]
    fn fixture_bookmarks_cover_channels_dms_non_sample_and_folder_target() {
        let mut fx = crate::fixtures::load();
        let ch = fx.channels[0].id.clone();
        let dm = fx.dms[0].id.clone();

        let ch_marks = fixture(&fx, &ch);
        assert_eq!(ch_marks.len(), 3);
        assert!(matches!(ch_marks[2].target, Target::Folder(_)));

        let dm_marks = fixture(&fx, &dm);
        assert_eq!(dm_marks.len(), 1);
        assert_eq!(dm_marks[0].title, "1:1 notes");

        assert!(fixture(&fx, &ChannelId::from("C_UNKNOWN")).is_empty());

        fx.sample = false;
        assert!(fixture(&fx, &ch).is_empty());
    }

    #[gpui::test]
    fn bookmark_bar_clicks_workflow_menu_and_add_dialog_emit_callbacks(cx: &mut TestAppContext) {
        use gpui_kit::base::Root;
        use gpui_kit::{Modifiers, MouseButton};
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        struct Host {
            marks: Vec<Bookmark>,
            pin_count: Option<usize>,
            pins_open: bool,
            events: Rc<RefCell<Vec<String>>>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let e1 = self.events.clone();
                let e2 = self.events.clone();
                let e3 = self.events.clone();
                let e4 = self.events.clone();
                let e5 = self.events.clone();
                let clicks = BarClicks {
                    pins: Rc::new(move |_, _| e1.borrow_mut().push("pins".into())),
                    folder: Rc::new(move |id, _, _| e2.borrow_mut().push(format!("folder:{id}"))),
                    workflow_run: Rc::new(move |url, _, _| {
                        e3.borrow_mut().push(format!("wf_run:{url}"))
                    }),
                    workflow_details: Rc::new(move |req, _, _| {
                        e4.borrow_mut()
                            .push(format!("wf_details:{}:{:?}", req.title, req.trigger_id))
                    }),
                    add: Rc::new(move |_, _| e5.borrow_mut().push("add".into())),
                };
                bar(
                    self.marks.clone(),
                    self.pin_count,
                    self.pins_open,
                    clicks,
                    cx,
                )
            }
        }
        let host_slot: Rc<RefCell<Option<Entity<Host>>>> = Rc::new(RefCell::new(None));
        let host_in = host_slot.clone();
        let ev_in = events.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| Host {
                marks: vec![Bookmark::folder("Docs".into(), "Bk01".into())],
                pin_count: Some(3),
                pins_open: true,
                events: ev_in,
            });
            *host_in.borrow_mut() = Some(host.clone());
            Root::new(host, window, cx)
        });
        let host = host_slot.borrow_mut().take().expect("Host");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let pins_bounds = vcx.debug_bounds("bookmark-pins").expect("bookmark-pins");
        let mark_bounds = vcx.debug_bounds("bookmark-0").expect("bookmark-0");
        let add_bounds = vcx.debug_bounds("bookmark-add").expect("bookmark-add");
        vcx.simulate_click(pins_bounds.center(), Modifiers::default());
        vcx.simulate_click(mark_bounds.center(), Modifiers::default());
        vcx.simulate_click(add_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            ["pins", "folder:Bk01", "add"],
            "pins, folder, and add bookmark clicks must invoke their callbacks"
        );

        events.borrow_mut().clear();
        let wf_url = "https://slack.com/shortcuts/Ft01ABC/hash";
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.marks = vec![Bookmark::workflow("Deploy".into(), wf_url.into())];
                h.pin_count = None;
                h.pins_open = false;
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        let wf_pt = vcx
            .debug_bounds("bookmark-0")
            .expect("workflow bookmark")
            .center();
        vcx.simulate_click(wf_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(events.borrow().as_slice(), [format!("wf_run:{wf_url}")]);

        for keys in ["down enter", "down down enter", "down down down enter"] {
            vcx.simulate_mouse_down(wf_pt, MouseButton::Right, Modifiers::default());
            vcx.simulate_mouse_up(wf_pt, MouseButton::Right, Modifiers::default());
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.simulate_keystrokes(keys);
            vcx.run_until_parked();
        }
        assert_eq!(
            events.borrow().as_slice(),
            [
                format!("wf_run:{wf_url}"),
                format!("wf_run:{wf_url}"),
                "wf_details:Deploy:Some(\"Ft01ABC\")".to_owned(),
            ]
        );
        let clip = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
        assert_eq!(clip.as_deref(), Some(wf_url));

        let added: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let added_in = added.clone();
        vcx.update(|window, cx| {
            open_add_dialog(window, cx, move |title, url, _| {
                added_in.borrow_mut().push((title, url));
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        let link_add = vcx.debug_bounds("link-add").expect("link-add").center();
        vcx.simulate_click(link_add, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(added.borrow().is_empty(), "empty link must not submit");
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(
            vcx.debug_bounds("link-error").is_some(),
            "submitting an invalid link must render an inline validation error"
        );

        vcx.simulate_input("https://a b");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("link-error").is_none(),
            "editing the link must clear the previous validation error"
        );
        let link_add = vcx.debug_bounds("link-add").expect("link-add").center();
        vcx.simulate_click(link_add, Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            added.borrow().is_empty(),
            "URL with whitespace must not submit"
        );
        assert!(
            vcx.debug_bounds("link-error").is_some(),
            "submitting a URL with whitespace must show the inline validation error"
        );

        let select_all = if vcx.update(|_, cx| cx.platform_info().is_mac()) {
            "cmd-a backspace"
        } else {
            "ctrl-a backspace"
        };
        vcx.simulate_keystrokes(select_all);
        vcx.simulate_input("https://example.com/spec");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let link_add = vcx.debug_bounds("link-add").expect("link-add").center();
        vcx.simulate_click(link_add, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            added.borrow().as_slice(),
            [(
                "https://example.com/spec".to_owned(),
                "https://example.com/spec".to_owned()
            )]
        );
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[gpui::test]
    fn add_bookmark_dialog_submits_on_enter_from_link_and_title(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;
        use gpui_kit::base::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct EmptyHost;
        impl Render for EmptyHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| EmptyHost);
            Root::new(host, window, cx)
        });

        // 1. Pressing Enter in the Link field submits a valid URL and closes the dialog.
        let added: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let added_in = added.clone();
        vcx.update(|window, cx| {
            open_add_dialog(window, cx, move |title, url, _| {
                added_in.borrow_mut().push((title, url));
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_input("https://example.com/enter-link");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(
            added.borrow().as_slice(),
            [(
                "https://example.com/enter-link".to_owned(),
                "https://example.com/enter-link".to_owned(),
            )]
        );
        assert!(
            !vcx.update(|window, cx| window.has_active_dialog(cx)),
            "pressing Enter with a valid link must close the dialog"
        );

        // 2. Pressing Enter in the Title field also submits with the typed title and closes.
        added.borrow_mut().clear();
        let added_in = added.clone();
        vcx.update(|window, cx| {
            open_add_dialog(window, cx, move |title, url, _| {
                added_in.borrow_mut().push((title, url));
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_input("https://example.com/enter-title");
        let title_pt = vcx
            .debug_bounds("link-title-input")
            .expect("title input rendered")
            .center();
        vcx.simulate_click(title_pt, Modifiers::default());
        vcx.simulate_input("Runbook");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(
            added.borrow().as_slice(),
            [(
                "Runbook".to_owned(),
                "https://example.com/enter-title".to_owned(),
            )]
        );
        assert!(
            !vcx.update(|window, cx| window.has_active_dialog(cx)),
            "pressing Enter in the title field must submit and close the dialog"
        );
    }

    #[gpui::test]
    fn bookmark_bar_keeps_add_button_visible_with_15_bookmarks_in_600px_window(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use gpui_kit::base::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let add_clicks: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
        struct OverflowHost {
            marks: Vec<Bookmark>,
            add_clicks: Rc<RefCell<usize>>,
        }
        impl Render for OverflowHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let clicks_in = self.add_clicks.clone();
                let clicks = BarClicks {
                    pins: Rc::new(|_, _| {}),
                    folder: Rc::new(|_, _, _| {}),
                    workflow_run: Rc::new(|_, _, _| {}),
                    workflow_details: Rc::new(|_, _, _| {}),
                    add: Rc::new(move |_, _| *clicks_in.borrow_mut() += 1),
                };
                v_flex()
                    .size_full()
                    .child(bar(self.marks.clone(), Some(2), false, clicks, cx))
            }
        }

        let marks: Vec<Bookmark> = (0..15)
            .map(|i| {
                Bookmark::link(
                    format!("Bookmark item {i:02}"),
                    format!("https://example.com/item-{i:02}"),
                )
            })
            .collect();
        let add_in = add_clicks.clone();
        let win = cx.open_window(gpui::size(px(600.), px(200.)), move |window, cx| {
            let host = cx.new(|_| OverflowHost {
                marks,
                add_clicks: add_in,
            });
            Root::new(host, window, cx)
        });
        let mut vcx = gpui::VisualTestContext::from_window(win.into(), cx);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let pins_bounds = vcx
            .debug_bounds("bookmark-pins")
            .expect("bookmark-pins must render");
        let add_bounds = vcx
            .debug_bounds("bookmark-add")
            .expect("bookmark-add must render");
        assert!(
            pins_bounds.origin.x >= px(0.) && pins_bounds.right() < add_bounds.origin.x,
            "Pins chip must remain visible on the left: pins={pins_bounds:?}, add={add_bounds:?}"
        );
        assert!(
            add_bounds.origin.x >= px(0.)
                && add_bounds.right() <= px(600.)
                && add_bounds.size.width > px(0.),
            "Add a bookmark button must remain within the 600px viewport: {add_bounds:?}"
        );

        vcx.simulate_click(add_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            *add_clicks.borrow(),
            1,
            "Add a bookmark button must stay clickable even with 15 bookmarks"
        );
    }

    #[gpui::test]
    fn add_bookmark_single_line_inputs_do_not_insert_newline_on_enter(cx: &mut TestAppContext) {
        use gpui_kit::base::Root;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let slot: Rc<std::cell::RefCell<Option<Entity<AddBookmarkForm>>>> =
            Rc::new(std::cell::RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let form = cx.new(|cx| {
                let link = cx.new(|cx| InputState::new(window, cx).placeholder("https://…"));
                let title = cx.new(|cx| InputState::new(window, cx).placeholder("Title"));
                let _subs = vec![
                    cx.subscribe_in(
                        &link,
                        window,
                        |this: &mut AddBookmarkForm, _, event: &InputEvent, window, cx| match event
                        {
                            InputEvent::Change if this.error.is_some() => {
                                this.error = None;
                                cx.notify();
                            }
                            InputEvent::PressEnter { .. } => this.submit(window, cx),
                            _ => {}
                        },
                    ),
                    cx.subscribe_in(
                        &title,
                        window,
                        |this: &mut AddBookmarkForm, _, event: &InputEvent, window, cx| {
                            if matches!(event, InputEvent::PressEnter { .. }) {
                                this.submit(window, cx);
                            }
                        },
                    ),
                ];
                AddBookmarkForm {
                    link,
                    title,
                    error: None,
                    on_add: Rc::new(|_, _, _| {}),
                    _subs,
                }
            });
            *slot_in.borrow_mut() = Some(form.clone());
            Root::new(form, window, cx)
        });
        let form = slot.borrow_mut().take().expect("AddBookmarkForm");

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let focus = form.read(cx).link.read(cx).focus_handle(cx);
            focus.focus(window, cx);
            let _ = window.draw(cx);
        });
        vcx.simulate_input("not-a-url");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        vcx.read(|cx| {
            let f = form.read(cx);
            let val = f.link.read(cx).value();
            assert_eq!(val, "not-a-url");
            assert!(
                !val.contains('\n'),
                "pressing Enter in bookmark Link InputState must not insert a newline; got {val:?}"
            );
            assert!(
                f.error.is_some(),
                "invalid URL submit on Enter should set validation error"
            );
        });
    }

    #[gpui::test]
    fn add_bookmark_dialog_enter_with_invalid_url_does_not_dismiss_dialog_or_insert_newline(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        struct EmptyHost;
        impl Render for EmptyHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| EmptyHost);
            Root::new(host, window, cx)
        });

        let added: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let added_in = added.clone();
        vcx.update(|window, cx| {
            open_add_dialog(window, cx, move |title, url, _| {
                added_in.borrow_mut().push((title, url));
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });

        vcx.simulate_input("not-a-url");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "pressing Enter with an invalid URL inside open_dialog must NOT propagate to Dialog::Confirm and dismiss the dialog"
            );
            assert_eq!(
                window.focused_input(cx).map(|input| input.value(cx)),
                Some(SharedString::from("not-a-url")),
                "pressing Enter must not insert a newline into the single-line Link input"
            );
        });
        assert!(added.borrow().is_empty(), "invalid URL must not submit");
        assert!(
            vcx.debug_bounds("link-error").is_some(),
            "inline validation error must remain visible after Enter with invalid URL"
        );
    }
}
