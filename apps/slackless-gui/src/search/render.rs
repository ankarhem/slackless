//! Rendering for `SearchView`: header tabs/pills, empty states, and per-tab result lists.

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, list, px,
    uniform_list,
};
use slackless_core::search::{SearchHitKind, UnifiedSearchHit};
use slackless_core::store::{SearchMode, SearchSort};
use slackless_core::types::{ChannelId, File, Message, Ts};

use super::query::transcript_match_excerpt_for_terms;
use super::state::{SearchEvent, SearchScope, SearchSource, SearchTab, SearchView};
use super::{SearchBlockKitSurface, SearchLinkEvent};
use crate::actions::{self, ActionSet, MenuOrigin};
use crate::messages::{
    BlockKitHooks, LinkHandler, list_stamp, message_row_linked_with_kit, message_suggest_handler,
};

/// Fixed uniform height of a channel or person search result row (fits icon/avatar + 2 truncated lines).
const UNIFORM_TWO_LINE_ROW_HEIGHT: f32 = 60.;
/// Fixed uniform height of a DM search result row (fits 28px avatar + single truncated line).
const UNIFORM_DM_ROW_HEIGHT: f32 = 48.;

/// Return the parent thread root when `message` is a thread reply (as opposed to a top-level
/// message or thread root whose `thread_ts == ts`).
fn reply_thread_ts(message: &Message) -> Option<Ts> {
    message
        .thread_ts
        .as_ref()
        .filter(|root| !root.as_str().is_empty() && **root != message.ts)
        .cloned()
}

impl SearchView {
    fn link_handler(&self, cx: &mut Context<Self>) -> LinkHandler {
        let view_weak = cx.weak_entity();
        Rc::new(move |target, _, cx| {
            cx.stop_propagation();
            let _ = view_weak.update(cx, |_, cx| {
                cx.emit(SearchLinkEvent(target));
            });
        })
    }

    fn block_kit_hooks_for<'a>(
        surface: &'a SearchBlockKitSurface,
        channel: &ChannelId,
        message: &Message,
        window: &mut Window,
        cx: &mut gpui_kit::gpui::App,
    ) -> BlockKitHooks<'a> {
        if crate::blockkit::needs_prepare_inputs(message) {
            crate::blockkit::prepare_inputs(&surface.kit, message, window, cx);
        }
        let on_suggest = surface.on_block_suggestions.as_ref().map(|cb| {
            let inner = message_suggest_handler(channel, message, cb);
            Rc::new(move |req, cx: &mut gpui_kit::gpui::App| {
                cx.stop_propagation();
                inner(req, cx);
            }) as crate::blockkit::SuggestHandler
        });
        let on_workflow_details = surface.on_workflow_details.as_ref().map(|cb| {
            let cb = Rc::clone(cb);
            Rc::new(
                move |req, window: &mut Window, cx: &mut gpui_kit::gpui::App| {
                    cx.stop_propagation();
                    cb(req, window, cx);
                },
            ) as crate::blockkit::WorkflowDetailsHandler
        });
        let on_call_refresh = surface.on_call_refresh.as_ref().map(|cb| {
            let cb = Rc::clone(cb);
            Rc::new(move |call_id, cx: &mut gpui_kit::gpui::App| {
                cx.stop_propagation();
                cb(call_id, cx);
            }) as crate::blockkit::CallRefreshHandler
        });
        BlockKitHooks {
            kit: Some(&surface.kit),
            on_suggest,
            on_workflow_details,
            on_call_refresh,
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, border, hover, foreground, link, secondary) = (
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.foreground,
            theme.link,
            theme.secondary,
        );
        let summary = match (self.tab, self.source) {
            (SearchTab::Messages, SearchSource::Local) => {
                let scope_note = if self.scope == SearchScope::AllWorkspaces {
                    " · all workspaces"
                } else {
                    ""
                };
                if self.local_loading {
                    format!("Searching…{scope_note}")
                } else {
                    let mode_tag = match self.mode {
                        SearchMode::Keyword => "local",
                        SearchMode::Hybrid => "hybrid",
                        SearchMode::Semantic => "semantic",
                    };
                    match self.local_results.len() {
                        0 => format!("Local · {mode_tag}{scope_note}"),
                        1 => format!("1 {mode_tag} hit{scope_note}"),
                        n => format!("{n} {mode_tag} hits{scope_note}"),
                    }
                }
            }
            (SearchTab::Messages, SearchSource::Remote) => {
                if self.remote_messages_loading && self.remote_messages.is_empty() {
                    "Searching Slack…".to_owned()
                } else if self.remote_messages_total > 0 {
                    format!("{} on Slack", self.remote_messages_total)
                } else {
                    format!("{} on Slack", self.remote_messages.len())
                }
            }
            (SearchTab::Transcripts, _) => {
                let scope_note = if self.scope == SearchScope::AllWorkspaces {
                    " · all workspaces"
                } else {
                    ""
                };
                if self.local_loading {
                    format!("Searching…{scope_note}")
                } else {
                    match self.transcript_results.len() {
                        0 => format!("Huddle transcripts · instant{scope_note}"),
                        1 => format!("1 transcript hit{scope_note}"),
                        n => format!("{n} transcript hits{scope_note}"),
                    }
                }
            }
            (SearchTab::Files, _) => {
                if self.remote_files_loading && self.remote_files.is_empty() {
                    "Searching Slack files…".to_owned()
                } else if self.remote_files_total > 0 {
                    format!("{} files on Slack", self.remote_files_total)
                } else {
                    format!("{} files", self.remote_files.len())
                }
            }
            (SearchTab::Channels, _) => {
                format!("{} channels", self.cached_channels.len())
            }
            (SearchTab::People, _) => {
                format!("{} people", self.cached_people.len())
            }
            (SearchTab::Dms, _) => {
                format!("{} DMs", self.cached_dms.len())
            }
        };

        let pill = |id: &'static str, label: &'static str, active: bool| {
            div()
                .id(id)
                .px_2()
                .py(px(3.))
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .when(active, |el| {
                    el.bg(secondary)
                        .text_color(foreground)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |el| {
                    el.text_color(muted).hover(|h| h.text_color(foreground))
                })
                .child(label)
        };

        let tab_btn = |id: &'static str, label: &'static str, active: bool| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .h(px(32.))
                .flex()
                .items_center()
                .px_1()
                .cursor_pointer()
                .text_sm()
                .text_color(if active { foreground } else { muted })
                .when(active, |t| {
                    t.font_weight(FontWeight::SEMIBOLD)
                        .border_b_2()
                        .border_color(link)
                })
                .hover(|h| h.text_color(foreground))
                .child(label)
        };

        v_flex()
            .flex_none()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .h(px(46.))
                    .px_4()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Search).text_color(muted).size(px(16.)))
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::BOLD)
                            .child(format!(
                                "Results for \u{201C}{}\u{201D}",
                                self.display_query()
                            )),
                    )
                    .child(div().text_xs().text_color(muted).child(summary))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("search-close")
                            .size(px(28.))
                            .flex_none()
                            .rounded_sm()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|el| el.bg(hover))
                            .child(Icon::new(IconName::X).text_color(muted).size(px(16.)))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SearchEvent::Close))),
                    ),
            )
            .child(
                h_flex()
                    .min_h(px(36.))
                    .px_4()
                    .py_1()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1p5()
                    .items_center()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_4()
                            .child(
                                tab_btn(
                                    "search-tab-messages",
                                    "Messages",
                                    self.tab == SearchTab::Messages,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_tab(SearchTab::Messages, cx);
                                    },
                                )),
                            )
                            .child(
                                tab_btn(
                                    "search-tab-transcripts",
                                    "Huddles",
                                    self.tab == SearchTab::Transcripts,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_tab(SearchTab::Transcripts, cx);
                                    },
                                )),
                            )
                            .when(!self.fixtures.sample, |tabs| {
                                tabs.child(
                                    tab_btn(
                                        "search-tab-files",
                                        "Files",
                                        self.tab == SearchTab::Files,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.set_tab(SearchTab::Files, cx);
                                        },
                                    )),
                                )
                            })
                            .child(
                                tab_btn(
                                    "search-tab-channels",
                                    "Channels",
                                    self.tab == SearchTab::Channels,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_tab(SearchTab::Channels, cx);
                                    },
                                )),
                            )
                            .child(
                                tab_btn(
                                    "search-tab-people",
                                    "People",
                                    self.tab == SearchTab::People,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_tab(SearchTab::People, cx);
                                    },
                                )),
                            )
                            .child(
                                tab_btn("search-tab-dms", "DMs", self.tab == SearchTab::Dms)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_tab(SearchTab::Dms, cx);
                                    })),
                            ),
                    )
                    .child(div().flex_1())
                    .when(
                        (self.tab == SearchTab::Messages && self.source == SearchSource::Local)
                            || self.tab == SearchTab::Transcripts,
                        |bar| {
                            bar.child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .p(px(2.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .child(
                                        pill(
                                            "search-mode-keyword",
                                            "Keyword",
                                            self.mode == SearchMode::Keyword,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_mode(SearchMode::Keyword, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        pill(
                                            "search-mode-hybrid",
                                            "Hybrid",
                                            self.mode == SearchMode::Hybrid,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_mode(SearchMode::Hybrid, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        pill(
                                            "search-mode-semantic",
                                            "Semantic",
                                            self.mode == SearchMode::Semantic,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_mode(SearchMode::Semantic, cx);
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .p(px(2.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .child(
                                        pill(
                                            "search-scope-current",
                                            "This workspace",
                                            self.scope == SearchScope::CurrentWorkspace,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_scope(SearchScope::CurrentWorkspace, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        pill(
                                            "search-scope-all",
                                            "All workspaces",
                                            self.scope == SearchScope::AllWorkspaces,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_scope(SearchScope::AllWorkspaces, cx);
                                            }),
                                        ),
                                    ),
                            )
                        },
                    )
                    .when(
                        self.tab == SearchTab::Messages && !self.fixtures.sample,
                        |bar| {
                            bar.child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .p(px(2.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .child(
                                        pill(
                                            "search-src-local",
                                            "Local (instant)",
                                            self.source == SearchSource::Local,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_source(SearchSource::Local, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        pill(
                                            "search-src-remote",
                                            "Slack (remote)",
                                            self.source == SearchSource::Remote,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.set_source(SearchSource::Remote, cx);
                                            }),
                                        ),
                                    ),
                            )
                        },
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                pill(
                                    "search-sort-recent",
                                    "Most recent",
                                    self.sort == SearchSort::Recent,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_sort(SearchSort::Recent, cx);
                                    },
                                )),
                            )
                            .child(
                                pill(
                                    "search-sort-relevant",
                                    "Most relevant",
                                    self.sort == SearchSort::Relevant,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_sort(SearchSort::Relevant, cx);
                                    },
                                )),
                            ),
                    ),
            )
    }

    fn empty_state(&self, cx: &mut Context<Self>) -> Div {
        let display_query = self.display_query();
        let (title, hint, offer_remote) = match (self.tab, self.source) {
            (SearchTab::Messages, SearchSource::Local) => {
                if self.local_loading {
                    (
                        format!(
                            "Searching local archives for \u{201C}{}\u{201D}…",
                            display_query
                        ),
                        "Querying your local FTS5 archive index.",
                        false,
                    )
                } else if self.archive.is_none()
                    && (self.scope == SearchScope::CurrentWorkspace
                        || self.workspace_sources.is_empty())
                {
                    (
                        "Your local archive is empty".to_owned(),
                        "Messages you open are cached locally for instant offline search.",
                        !self.fixtures.sample && self.has_active_query(),
                    )
                } else if let Some(error) = &self.local_error {
                    (
                        format!("Local search failed: {error}"),
                        "Check the query syntax and try again.",
                        false,
                    )
                } else if !self.has_active_query() {
                    (
                        "Search your workspace".to_owned(),
                        "Type in the search bar and press Enter. Supports in:#ch, from:@user, -exclude, \"phrase\", has:file.",
                        false,
                    )
                } else {
                    (
                        format!("No local matches for \u{201C}{}\u{201D}", display_query),
                        "Local search only checks channels you've synced. Search Slack remotely for older history, unjoined channels, and files.",
                        !self.fixtures.sample,
                    )
                }
            }
            (SearchTab::Messages, SearchSource::Remote) => {
                if self.remote_messages_loading {
                    (
                        format!("Searching Slack for \u{201C}{}\u{201D}…", display_query),
                        "Querying Slack's full server index across workspace history and channels.",
                        false,
                    )
                } else if let Some(err) = &self.remote_messages_error {
                    (
                        format!("Remote search failed: {err}"),
                        "Switch back to Local for instant offline results.",
                        false,
                    )
                } else {
                    (
                        format!("No Slack matches for \u{201C}{}\u{201D}", display_query),
                        "Try fewer words, or narrow with in:#channel, from:@user, or -exclude.",
                        false,
                    )
                }
            }
            (SearchTab::Files, _) => {
                if self.remote_files_loading {
                    (
                        format!(
                            "Searching Slack files for \u{201C}{}\u{201D}…",
                            display_query
                        ),
                        "Searching server-indexed file names and contents.",
                        false,
                    )
                } else if let Some(err) = &self.remote_files_error {
                    (
                        format!("File search failed: {err}"),
                        "Try again in a moment.",
                        false,
                    )
                } else {
                    (
                        format!("No files matching \u{201C}{}\u{201D}", display_query),
                        "Try a filename, extension, or keyword.",
                        false,
                    )
                }
            }
            (SearchTab::Transcripts, _) => {
                if self.local_loading {
                    (
                        format!(
                            "Searching huddle transcripts for \u{201C}{}\u{201D}…",
                            display_query
                        ),
                        "Querying local multilingual (EN/SV) huddle transcript archives.",
                        false,
                    )
                } else {
                    (
                        format!(
                            "No huddle transcript matches for \u{201C}{}\u{201D}",
                            display_query
                        ),
                        "Finalized live captions and local multilingual (EN/SV) huddle transcripts are indexed here automatically.",
                        false,
                    )
                }
            }
            (SearchTab::Channels | SearchTab::People | SearchTab::Dms, _) => {
                ("No matches".to_owned(), "Try another query.", false)
            }
        };
        let muted = cx.theme().muted_foreground;
        let tile = cx.theme().muted;
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .p_8()
            .child(
                div()
                    .size(px(56.))
                    .rounded_full()
                    .bg(tile)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Search).text_color(muted).size(px(24.))),
            )
            .child(div().font_weight(FontWeight::BOLD).child(title))
            .child(div().text_sm().text_color(muted).child(hint))
            .when(offer_remote, |col| {
                col.child(
                    div().pt_2().child(
                        Button::new("search-empty-remote")
                            .debug_selector(|| "search-empty-remote".to_owned())
                            .primary()
                            .with_size(Size::Small)
                            .icon(IconName::Globe)
                            .label(format!(
                                "Search Slack remotely for \u{201C}{}\u{201D}",
                                display_query
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_source(SearchSource::Remote, cx);
                            })),
                    ),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn message_hit_row(
        &self,
        ix: usize,
        channel: &ChannelId,
        channel_name: Option<&str>,
        message: &Message,
        kit_surface: &SearchBlockKitSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, border, hover) = (theme.muted_foreground, theme.border, theme.accent);
        let label = self
            .fixtures
            .conversation(channel)
            .map(|c| self.fixtures.conversation_label(c))
            .or_else(|| channel_name.map(|n| format!("#{n}")))
            .unwrap_or_else(|| channel.to_string());
        let open_channel = channel.clone();
        let thread_ts = reply_thread_ts(message);
        let ts = message.ts.clone();
        let view_weak = cx.weak_entity();
        let open_view = cx.weak_entity();
        let act_channel = channel.clone();
        let act_ts = message.ts.clone();
        let handler: crate::actions::ActionHandler = Rc::new(move |action, _, cx| {
            cx.stop_propagation();
            let _ = view_weak.update(cx, |view, cx| {
                if let Some(hit) = view
                    .remote_messages
                    .iter()
                    .find(|h| h.channel == act_channel && h.message.ts == act_ts)
                {
                    cx.emit(SearchEvent::MessageAction {
                        channel: act_channel.clone(),
                        message: Box::new(hit.message.clone()),
                        action,
                    });
                }
            });
        });
        let links = self.link_handler(cx);
        let hooks = Self::block_kit_hooks_for(kit_surface, channel, message, window, cx);
        let row = message_row_linked_with_kit(
            &self.fixtures,
            Some(channel),
            message,
            Some(&handler),
            Some(&links),
            None,
            hooks,
            cx,
        );
        let transcript_match = (!self.cached_free_terms.is_empty())
            .then(|| {
                message.files.iter().find_map(|file| {
                    let transcript = self
                        .fixtures
                        .file_transcript(&file.id)
                        .map(Cow::Borrowed)
                        .or_else(|| {
                            slackless_core::domain::webvtt::inline_clip_transcript(file)
                                .map(Cow::Owned)
                        })?;
                    let excerpt =
                        transcript_match_excerpt_for_terms(&transcript, &self.cached_free_terms)?;
                    let filename = file
                        .name
                        .as_deref()
                        .or(file.title.as_deref())
                        .unwrap_or(file.id.as_str())
                        .to_owned();
                    Some((filename, excerpt))
                })
            })
            .flatten();
        let row_key = format!("search-remote-hit-{ix}-{}", message.ts.as_str());
        let overlay_key = row_key.clone();
        let set = ActionSet {
            own: message.user.as_ref() == Some(&self.fixtures.self_user),
            reply: thread_ts.is_none(),
            saved: false,
            pinned: message.pinned_to.contains(channel),
            in_thread: thread_ts.is_some(),
        };
        let hover_fixtures = Arc::clone(&self.fixtures);
        let quick = crate::preferences::active_quick_reactions(&self.fixtures.quick_reactions, cx);
        let menu_handler = handler.clone();
        let stamp = list_stamp(&message.ts);
        actions::HoverOverlay::new(SharedString::from(row_key), move |ov, _, cx| {
            let revealed = ov.revealed(cx);
            v_flex()
                .id(("search-hit", ix))
                .debug_selector(move || format!("search-hit-{ix}"))
                .w_full()
                .relative()
                .gap_1()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(border)
                .cursor_pointer()
                .when(revealed, |el| el.bg(hover))
                .child(
                    div()
                        .debug_selector(move || format!("search-hit-header-{ix}"))
                        .text_xs()
                        .text_color(muted)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{label} · {stamp}")),
                )
                .child(row)
                .when_some(transcript_match, |col, (filename, excerpt)| {
                    col.child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .pl(px(44.))
                            .text_xs()
                            .text_color(muted)
                            .child(
                                Icon::new(IconName::Captions)
                                    .size(px(12.))
                                    .text_color(muted)
                                    .flex_none(),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(format!("Transcript ({filename}): {excerpt}")),
                            ),
                    )
                })
                .when(revealed, |el| {
                    el.child(
                        actions::hover_toolbar(
                            &overlay_key,
                            &quick,
                            &hover_fixtures,
                            set,
                            &handler,
                            &ov,
                            cx,
                        )
                        .top(px(3.)),
                    )
                })
                .on_hover(ov.host_on_hover())
                .on_click(move |_, _, cx| {
                    let _ = open_view.update(cx, |_, cx| {
                        cx.emit(SearchEvent::Open {
                            channel: open_channel.clone(),
                            thread_ts: thread_ts.clone(),
                            ts: ts.clone(),
                        });
                    });
                })
                .context_menu(move |menu, window, cx| {
                    actions::actions_menu(menu, set, &menu_handler, MenuOrigin::Context, window, cx)
                })
                .into_any_element()
        })
    }

    fn file_hit_row(
        &self,
        ix: usize,
        file: &File,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, border, hover, foreground) = (
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.foreground,
        );
        let title = file
            .title
            .clone()
            .or_else(|| file.name.clone())
            .unwrap_or_else(|| file.id.to_string())
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let filename = file
            .name
            .clone()
            .unwrap_or_else(|| format!("{}.bin", file.id))
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let owner = file
            .user
            .as_ref()
            .map(|u| self.fixtures.user_name(u))
            .unwrap_or("Someone");
        let kind = file
            .pretty_type
            .as_deref()
            .or(file.filetype.as_deref())
            .unwrap_or("File");
        let size = file
            .size
            .map(|b| crate::composer::format_bytes(b.max(0) as usize))
            .unwrap_or_default();
        let meta = if size.is_empty() {
            format!("{kind} · Shared by {owner}")
        } else {
            format!("{kind} · {size} · Shared by {owner}")
        };
        let download_url = file
            .url_private_download
            .clone()
            .or_else(|| file.url_private.clone());
        let permalink = file.permalink.clone();
        h_flex()
            .id(("search-file", ix))
            .debug_selector(move || format!("search-file-{ix}"))
            .w_full()
            .items_center()
            .gap_3()
            .px_4()
            .py_2p5()
            .border_b_1()
            .border_color(border)
            .hover(|el| el.bg(hover))
            .child(
                Icon::new(IconName::FileText)
                    .text_color(muted)
                    .size(px(18.))
                    .flex_none(),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(foreground)
                            .child(title),
                    )
                    .child(div().truncate().text_xs().text_color(muted).child(meta)),
            )
            .when_some(download_url, |row, url| {
                let name = filename.clone();
                row.child(
                    Button::new(("search-file-dl", ix))
                        .ghost()
                        .with_size(Size::Small)
                        .icon(IconName::Download)
                        .tooltip("Download")
                        .on_click(move |_, window, cx| {
                            crate::media::download(url.clone(), name.clone(), window, cx);
                        }),
                )
            })
            .when_some(permalink, |row, url| {
                row.child(
                    Button::new(("search-file-open", ix))
                        .ghost()
                        .with_size(Size::Small)
                        .icon(IconName::ExternalLink)
                        .tooltip("Open in Slack")
                        .on_click(move |_, _, cx| {
                            cx.open_url(&url);
                        }),
                )
            })
    }

    fn local_message_hit_row(
        &self,
        ix: usize,
        hit: &UnifiedSearchHit,
        kit_surface: &SearchBlockKitSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, border, hover, fg, link_color, pill_bg) = (
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.foreground,
            theme.link,
            theme.secondary.opacity(0.65),
        );
        let is_foreign = hit.workspace != self.workspace;
        let show_ws_badge = self.scope == SearchScope::AllWorkspaces || is_foreign;
        let ws_label = hit
            .workspace_name
            .clone()
            .unwrap_or_else(|| hit.workspace.to_string());
        let ch_label = if !is_foreign {
            self.fixtures
                .conversation(&hit.channel)
                .map(|c| self.fixtures.conversation_label(c))
                .or_else(|| hit.channel_name.clone())
                .unwrap_or_else(|| hit.channel.to_string())
        } else {
            hit.channel_name
                .clone()
                .unwrap_or_else(|| hit.channel.to_string())
        };
        let kind_badge = (hit.kind != SearchHitKind::Message).then(|| hit.kind.label());

        let open_workspace = hit.workspace.clone();
        let open_channel = hit.channel.clone();
        let thread_ts = reply_thread_ts(&hit.message);
        let ts = hit.message.ts.clone();

        let (body_el, local_handler): (AnyElement, Option<crate::actions::ActionHandler>) =
            if !is_foreign {
                let view_weak = cx.weak_entity();
                let act_channel = hit.channel.clone();
                let act_ts = hit.message.ts.clone();
                let handler: crate::actions::ActionHandler = Rc::new(move |action, _, cx| {
                    cx.stop_propagation();
                    let _ = view_weak.update(cx, |view, cx| {
                        if let Some(hit) = view.local_results.iter().find(|h| {
                            h.workspace == view.workspace
                                && h.channel == act_channel
                                && h.message.ts == act_ts
                        }) {
                            cx.emit(SearchEvent::MessageAction {
                                channel: act_channel.clone(),
                                message: Box::new(hit.message.clone()),
                                action,
                            });
                        }
                    });
                });
                let links = self.link_handler(cx);
                let hooks =
                    Self::block_kit_hooks_for(kit_surface, &hit.channel, &hit.message, window, cx);
                let el = message_row_linked_with_kit(
                    &self.fixtures,
                    Some(&hit.channel),
                    &hit.message,
                    Some(&handler),
                    Some(&links),
                    None,
                    hooks,
                    cx,
                )
                .into_any_element();
                (el, Some(handler))
            } else {
                let author = hit
                    .user_name
                    .clone()
                    .or_else(|| hit.message.user.as_ref().map(|u| u.to_string()))
                    .or_else(|| hit.message.bot_id.as_ref().map(|b| b.to_string()))
                    .unwrap_or_else(|| "Unknown".to_owned());
                let plain = slackless_core::domain::mrkdwn::mrkdwn_to_plain(&hit.message.text);
                let files: Vec<String> = hit
                    .message
                    .files
                    .iter()
                    .filter_map(|f| f.name.clone().or_else(|| f.title.clone()))
                    .collect();
                let el = v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(author),
                    )
                    .when(!plain.trim().is_empty(), |col| {
                        col.child(
                            div()
                                .text_sm()
                                .line_height(px(20.))
                                .text_color(fg)
                                .child(plain),
                        )
                    })
                    .when(!files.is_empty(), |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("Files: {}", files.join(", "))),
                        )
                    })
                    .into_any_element();
                (el, None)
            };

        let transcript_match = hit
            .transcript_excerpt
            .as_ref()
            .map(|excerpt| {
                let name = hit
                    .transcript_file_id
                    .as_ref()
                    .and_then(|fid| {
                        hit.message
                            .files
                            .iter()
                            .find(|f| f.id == *fid)
                            .and_then(|f| f.name.as_deref().or(f.title.as_deref()))
                    })
                    .or_else(|| hit.transcript_file_id.as_ref().map(|fid| fid.as_str()))
                    .unwrap_or("clip")
                    .to_owned();
                (name, excerpt.clone())
            })
            .or_else(|| {
                (!self.cached_free_terms.is_empty())
                    .then(|| {
                        hit.message.files.iter().find_map(|file| {
                            let transcript = self
                                .fixtures
                                .file_transcript(&file.id)
                                .map(Cow::Borrowed)
                                .or_else(|| {
                                    slackless_core::domain::webvtt::inline_clip_transcript(file)
                                        .map(Cow::Owned)
                                })?;
                            let excerpt = transcript_match_excerpt_for_terms(
                                &transcript,
                                &self.cached_free_terms,
                            )?;
                            let filename = file
                                .name
                                .as_deref()
                                .or(file.title.as_deref())
                                .unwrap_or(file.id.as_str())
                                .to_owned();
                            Some((filename, excerpt))
                        })
                    })
                    .flatten()
            });

        let semantic_pill = self
            .mode
            .uses_embeddings()
            .then_some(hit.semantic_score)
            .flatten()
            .map(|score| {
                if self.mode == SearchMode::Semantic {
                    format!("{}% match", (score.clamp(0.0, 1.0) * 100.0).round() as u32)
                } else {
                    "Hybrid".to_owned()
                }
            });
        let stamp = list_stamp(&hit.message.ts);
        let build_card = move |body_el: AnyElement| {
            v_flex()
                .id(("search-hit", ix))
                .debug_selector(move || format!("search-hit-{ix}"))
                .w_full()
                .relative()
                .gap_1()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(border)
                .cursor_pointer()
                .child(
                    h_flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1p5()
                        .when(show_ws_badge, |row| {
                            row.child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(link_color.opacity(0.14))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(link_color)
                                    .child(ws_label),
                            )
                        })
                        .child(
                            div()
                                .debug_selector(move || format!("search-hit-header-{ix}"))
                                .text_xs()
                                .text_color(muted)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("{ch_label} · {stamp}")),
                        )
                        .when_some(kind_badge, |row, kind| {
                            row.child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(pill_bg)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(kind),
                            )
                        })
                        .when_some(semantic_pill, |row, label| {
                            row.child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(pill_bg)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(label),
                            )
                        }),
                )
                .child(body_el)
                .when_some(transcript_match, |col, (filename, excerpt)| {
                    col.child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .when(!is_foreign, |row| row.pl(px(44.)))
                            .text_xs()
                            .text_color(muted)
                            .child(
                                Icon::new(IconName::Captions)
                                    .size(px(12.))
                                    .text_color(muted)
                                    .flex_none(),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(format!("Transcript ({filename}): {excerpt}")),
                            ),
                    )
                })
        };

        if let Some(handler) = local_handler {
            let row_key = format!("search-local-hit-{ix}-{}", hit.message.ts.as_str());
            let overlay_key = row_key.clone();
            let set = ActionSet {
                own: hit.message.user.as_ref() == Some(&self.fixtures.self_user),
                reply: thread_ts.is_none(),
                saved: false,
                pinned: hit.message.pinned_to.contains(&hit.channel),
                in_thread: thread_ts.is_some(),
            };
            let hover_fixtures = Arc::clone(&self.fixtures);
            let quick =
                crate::preferences::active_quick_reactions(&self.fixtures.quick_reactions, cx);
            let menu_handler = handler.clone();
            let open_view = cx.weak_entity();
            actions::HoverOverlay::new(SharedString::from(row_key), move |ov, _, cx| {
                let revealed = ov.revealed(cx);
                build_card(body_el)
                    .when(revealed, |el| el.bg(hover))
                    .when(revealed, |el| {
                        el.child(
                            actions::hover_toolbar(
                                &overlay_key,
                                &quick,
                                &hover_fixtures,
                                set,
                                &handler,
                                &ov,
                                cx,
                            )
                            .top(px(3.)),
                        )
                    })
                    .on_hover(ov.host_on_hover())
                    .on_click(move |_, _, cx| {
                        let _ = open_view.update(cx, |_, cx| {
                            cx.emit(SearchEvent::Open {
                                channel: open_channel.clone(),
                                thread_ts: thread_ts.clone(),
                                ts: ts.clone(),
                            });
                        });
                    })
                    .context_menu(move |menu, window, cx| {
                        actions::actions_menu(
                            menu,
                            set,
                            &menu_handler,
                            MenuOrigin::Context,
                            window,
                            cx,
                        )
                    })
                    .into_any_element()
            })
            .into_any_element()
        } else {
            build_card(body_el)
                .hover(|el| el.bg(hover))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SearchEvent::OpenInWorkspace {
                        workspace: open_workspace.clone(),
                        channel: open_channel.clone(),
                        thread_ts: thread_ts.clone(),
                        ts: ts.clone(),
                    });
                }))
                .into_any_element()
        }
    }

    fn semantic_status_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.mode.uses_embeddings() {
            return None;
        }
        let show = self.semantic_downloading
            || self.semantic_indexing
            || self.semantic_model_missing
            || self.semantic_index_empty;
        if !show {
            return None;
        }
        let theme = cx.theme();
        let (border, fg, muted, card_bg, link_color) = (
            theme.border,
            theme.foreground,
            theme.muted_foreground,
            theme.secondary.opacity(0.42),
            theme.link,
        );
        let (title, detail) = if self.semantic_downloading {
            (
                "Downloading local embedding model…".to_owned(),
                self.semantic_status_note.clone().unwrap_or_else(|| {
                    "Fetching all-MiniLM-L6-v2 ONNX weights (~23 MB)…".to_owned()
                }),
            )
        } else if self.semantic_indexing {
            (
                "Building semantic vector index…".to_owned(),
                self.semantic_status_note.clone().unwrap_or_else(|| {
                    "Embedding local messages, snippets, canvases, and transcripts…".to_owned()
                }),
            )
        } else if self.semantic_model_missing {
            (
                "Local semantic model not downloaded (~23 MB)".to_owned(),
                self.semantic_status_note.clone().unwrap_or_else(|| {
                    "Download all-MiniLM-L6-v2 (INT8 ONNX) once for offline semantic & hybrid search. Everything stays 100% local."
                        .to_owned()
                }),
            )
        } else {
            (
                "Semantic index is empty".to_owned(),
                self.semantic_status_note.clone().unwrap_or_else(|| {
                    "Build semantic_index.sqlite from your local archive to enable vector similarity search."
                        .to_owned()
                }),
            )
        };

        let mut actions = h_flex().flex_none().flex_wrap().items_center().gap_2();
        if self.semantic_model_missing && !self.semantic_downloading {
            actions = actions
                .child(
                    Button::new("search-sem-download")
                        .primary()
                        .with_size(Size::Small)
                        .icon(IconName::Download)
                        .label("Download model (~23 MB)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_semantic_model_download(cx);
                        })),
                )
                .child(
                    Button::new("search-sem-fallback-kw")
                        .outline()
                        .with_size(Size::Small)
                        .label("Use Keyword")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_mode(SearchMode::Keyword, cx);
                        })),
                );
        } else if self.semantic_index_empty && !self.semantic_indexing && !self.semantic_downloading
        {
            actions = actions.child(
                Button::new("search-sem-index-now")
                    .primary()
                    .with_size(Size::Small)
                    .icon(IconName::RefreshCw)
                    .label("Index archive now")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.start_semantic_indexing(cx);
                    })),
            );
        }

        Some(
            h_flex()
                .debug_selector(|| "search-semantic-banner".to_owned())
                .flex_none()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .px_4()
                .py_2p5()
                .border_b_1()
                .border_color(border)
                .bg(card_bg)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(
                                    if self.semantic_downloading || self.semantic_indexing {
                                        link_color
                                    } else {
                                        fg
                                    },
                                )
                                .child(title),
                        )
                        .child(div().text_xs().text_color(muted).child(detail)),
                )
                .child(actions),
        )
    }

    fn render_local_message_list_item(
        &self,
        ix: usize,
        kit_surface: &SearchBlockKitSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(hit) = self.local_results.get(ix) {
            return self
                .local_message_hit_row(ix, hit, kit_surface, window, cx)
                .into_any_element();
        }
        if ix == self.local_results.len() && self.has_local_messages_footer() {
            let theme = cx.theme();
            let (muted, border) = (theme.muted_foreground, theme.border);
            return h_flex()
                .w_full()
                .px_4()
                .py_3()
                .items_center()
                .justify_between()
                .border_t_1()
                .border_color(border)
                .child(div().text_xs().text_color(muted).child(
                    "Showing instant local results. Need older history or unjoined channels?",
                ))
                .child(
                    Button::new("search-footer-remote")
                        .debug_selector(|| "search-footer-remote".to_owned())
                        .outline()
                        .with_size(Size::Small)
                        .icon(IconName::Globe)
                        .label("Search Slack remotely")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_source(SearchSource::Remote, cx);
                        })),
                )
                .into_any_element();
        }
        div().into_any_element()
    }

    fn render_local_messages(&self, cx: &mut Context<Self>) -> AnyElement {
        let banner = self.semantic_status_banner(cx);
        if self.local_results.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .children(banner)
                .child(self.empty_state(cx))
                .into_any_element();
        }
        let kit_surface = self.ensure_block_kit(cx);
        v_flex()
            .flex_1()
            .min_h_0()
            .children(banner)
            .child(
                v_flex()
                    .id(SharedString::from("search-results"))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
                    .child(
                        list(
                            self.local_messages_list.clone(),
                            cx.processor(move |this, ix, window, cx| {
                                this.render_local_message_list_item(ix, &kit_surface, window, cx)
                            }),
                        )
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    ),
            )
            .into_any_element()
    }

    fn render_remote_message_list_item(
        &self,
        ix: usize,
        kit_surface: &SearchBlockKitSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(hit) = self.remote_messages.get(ix) {
            return self
                .message_hit_row(
                    ix,
                    &hit.channel,
                    hit.channel_name.as_deref(),
                    &hit.message,
                    kit_surface,
                    window,
                    cx,
                )
                .into_any_element();
        }
        if ix == self.remote_messages.len() && self.has_remote_messages_footer() {
            let has_more = self.remote_messages_page < self.remote_messages_pages;
            let next_page = self.remote_messages_page + 1;
            let loading = self.remote_messages_loading;
            let error = self.remote_messages_error.clone();
            let danger = cx.theme().danger;
            return v_flex()
                .w_full()
                .when_some(error, |col, err| {
                    col.child(
                        h_flex()
                            .debug_selector(|| "search-remote-messages-error".to_owned())
                            .justify_center()
                            .items_center()
                            .gap_1p5()
                            .px_4()
                            .pt_3()
                            .text_xs()
                            .text_color(danger)
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(14.))
                                    .text_color(danger),
                            )
                            .child(format!("Could not load more results: {err}")),
                    )
                })
                .when(has_more, |col| {
                    col.child(
                        h_flex().justify_center().py_3().child(
                            Button::new("search-remote-more")
                                .debug_selector(|| "search-remote-more".to_owned())
                                .outline()
                                .with_size(Size::Small)
                                .label(if loading {
                                    "Loading…"
                                } else {
                                    "Load more from Slack"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.remote_messages_loading {
                                        this.request_remote_messages(next_page, cx);
                                    }
                                })),
                        ),
                    )
                })
                .into_any_element();
        }
        div().into_any_element()
    }

    fn render_remote_messages(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.remote_messages.is_empty() {
            return self.empty_state(cx).into_any_element();
        }
        let kit_surface = self.ensure_block_kit(cx);
        v_flex()
            .id(SharedString::from("search-results-remote"))
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
            .child(
                list(
                    self.remote_messages_list.clone(),
                    cx.processor(move |this, ix, window, cx| {
                        this.render_remote_message_list_item(ix, &kit_surface, window, cx)
                    }),
                )
                .flex_1()
                .min_h_0()
                .w_full(),
            )
            .into_any_element()
    }

    fn render_transcript_list_item(
        &self,
        ix: usize,
        query_for_click: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(hit) = self.transcript_results.get(ix) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let (muted, border, fg, link_color, hover, pill_bg) = (
            theme.muted_foreground,
            theme.border,
            theme.foreground,
            theme.link,
            theme.accent,
            theme.secondary.opacity(0.6),
        );
        let seg = &hit.segment;
        let is_foreign = hit.workspace != self.workspace;
        let show_ws_badge = self.scope == SearchScope::AllWorkspaces || is_foreign;
        let ws_label = hit
            .workspace_name
            .clone()
            .unwrap_or_else(|| hit.workspace.to_string());
        let ch_label = if !is_foreign {
            self.fixtures
                .conversation(&seg.channel)
                .map(|c| self.fixtures.conversation_label(c))
                .or_else(|| hit.channel_name.clone())
                .unwrap_or_else(|| seg.channel.to_string())
        } else {
            hit.channel_name
                .clone()
                .unwrap_or_else(|| seg.channel.to_string())
        };
        let speaker = if !is_foreign {
            seg.speaker_id
                .as_ref()
                .map(|u| self.fixtures.user_name(u).to_owned())
                .or_else(|| hit.speaker_name.clone())
                .unwrap_or_else(|| "Speaker".to_owned())
        } else {
            hit.speaker_name
                .clone()
                .or_else(|| seg.speaker_id.as_ref().map(|u| u.to_string()))
                .unwrap_or_else(|| "Speaker".to_owned())
        };
        let avatar = match (&seg.speaker_id, is_foreign) {
            (Some(uid), false) => crate::avatars::user_chip(&self.fixtures, uid, 28.),
            _ => div()
                .size(px(28.))
                .rounded_md()
                .bg(pill_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(IconName::Headphones)
                        .size(px(14.))
                        .text_color(muted),
                ),
        };
        let ts = Ts::from(format!("{}.000000", seg.at_ms.div_euclid(1_000)));
        let stamp = list_stamp(&ts);
        let lang_badge = seg.lang.as_deref().map(|l| l.to_ascii_uppercase());
        let workspace_id = hit.workspace.clone();
        let call_id = seg.call_id.clone();
        let channel = seg.channel.clone();
        let seg_id = seg.id;
        let hl_query = query_for_click.map(str::to_owned);
        h_flex()
            .id(("search-transcript", ix))
            .debug_selector(move || format!("search-transcript-{ix}"))
            .w_full()
            .min_w_0()
            .items_start()
            .gap_3()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(border)
            .cursor_pointer()
            .hover(move |el| el.bg(hover))
            .child(div().flex_none().mt(px(2.)).child(avatar))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1p5()
                            .when(show_ws_badge, |row| {
                                row.child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(link_color.opacity(0.14))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(link_color)
                                        .child(ws_label),
                                )
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(speaker),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("in {ch_label} \u{b7} {stamp}")),
                            )
                            .when_some(lang_badge, |row, code| {
                                row.child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(link_color.opacity(0.14))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(link_color)
                                        .child(code),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(fg)
                            .child(seg.text.clone()),
                    ),
            )
            .on_click(cx.listener(move |_, _, _, cx| {
                if is_foreign {
                    cx.emit(SearchEvent::OpenTranscriptInWorkspace {
                        workspace: workspace_id.clone(),
                        call_id: call_id.clone(),
                        channel: channel.clone(),
                        highlight_segment_id: Some(seg_id),
                        highlight_query: hl_query.clone(),
                    });
                } else {
                    cx.emit(SearchEvent::OpenTranscript {
                        call_id: call_id.clone(),
                        channel: channel.clone(),
                        highlight_segment_id: Some(seg_id),
                        highlight_query: hl_query.clone(),
                    });
                }
            }))
            .into_any_element()
    }

    fn render_transcripts(&self, cx: &mut Context<Self>) -> AnyElement {
        let banner = self.semantic_status_banner(cx);
        if self.transcript_results.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .children(banner)
                .child(self.empty_state(cx))
                .into_any_element();
        }
        let free_query = self.free_text_query();
        let query_for_click = (!free_query.is_empty()).then_some(free_query);
        v_flex()
            .flex_1()
            .min_h_0()
            .children(banner)
            .child(
                v_flex()
                    .id(SharedString::from("search-transcripts-local"))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
                    .child(
                        list(
                            self.transcripts_list.clone(),
                            cx.processor(move |this, ix, _, cx| {
                                this.render_transcript_list_item(ix, query_for_click.as_deref(), cx)
                            }),
                        )
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    ),
            )
            .into_any_element()
    }

    fn render_file_list_item(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        if let Some(file) = self.remote_files.get(ix) {
            return self.file_hit_row(ix, file, cx).into_any_element();
        }
        if ix == self.remote_files.len() && self.has_remote_files_footer() {
            let has_more = self.remote_files_page < self.remote_files_pages;
            let next_page = self.remote_files_page + 1;
            let loading = self.remote_files_loading;
            let error = self.remote_files_error.clone();
            let danger = cx.theme().danger;
            return v_flex()
                .w_full()
                .when_some(error, |col, err| {
                    col.child(
                        h_flex()
                            .debug_selector(|| "search-remote-files-error".to_owned())
                            .justify_center()
                            .items_center()
                            .gap_1p5()
                            .px_4()
                            .pt_3()
                            .text_xs()
                            .text_color(danger)
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(14.))
                                    .text_color(danger),
                            )
                            .child(format!("Could not load more files: {err}")),
                    )
                })
                .when(has_more, |col| {
                    col.child(
                        h_flex().justify_center().py_3().child(
                            Button::new("search-files-more")
                                .debug_selector(|| "search-files-more".to_owned())
                                .outline()
                                .with_size(Size::Small)
                                .label(if loading {
                                    "Loading…"
                                } else {
                                    "Load more files"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.remote_files_loading {
                                        this.request_remote_files(next_page, cx);
                                    }
                                })),
                        ),
                    )
                })
                .into_any_element();
        }
        div().into_any_element()
    }

    fn render_files(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.remote_files.is_empty() {
            return self.empty_state(cx).into_any_element();
        }
        v_flex()
            .id(SharedString::from("search-files-remote"))
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
            .child(
                list(
                    self.files_list.clone(),
                    cx.processor(|this, ix, _, cx| this.render_file_list_item(ix, cx)),
                )
                .flex_1()
                .min_h_0()
                .w_full(),
            )
            .into_any_element()
    }

    fn render_channel_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (muted, border, hover, fg) = (
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.foreground,
        );
        let end = range.end.min(self.cached_channels.len());
        let start = range.start.min(end);
        (start..end)
            .map(|ix| {
                let ch = &self.cached_channels[ix];
                let id = ch.id.clone();
                let icon = if ch.is_private {
                    IconName::Lock
                } else {
                    IconName::Hash
                };
                let name = ch.name.clone().unwrap_or_else(|| ch.id.to_string());
                let desc = ch
                    .purpose
                    .as_ref()
                    .map(|p| p.value.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| ch.topic.as_ref().map(|t| t.value.clone()))
                    .unwrap_or_default();
                h_flex()
                    .id(("search-ch", ix))
                    .debug_selector(move || format!("search-ch-{ix}"))
                    .w_full()
                    .h(px(UNIFORM_TWO_LINE_ROW_HEIGHT))
                    .items_center()
                    .gap_3()
                    .px_4()
                    .border_b_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(move |el| el.bg(hover))
                    .child(Icon::new(icon).size(px(16.)).text_color(muted).flex_none())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(name),
                            )
                            .when(!desc.is_empty(), |col| {
                                col.child(div().truncate().text_xs().text_color(muted).child(desc))
                            }),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SearchEvent::OpenChannel(id.clone()));
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_channels(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.cached_channels.is_empty() {
            let muted = cx.theme().muted_foreground;
            return v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("No matching channels"),
                )
                .into_any_element();
        }
        uniform_list(
            "search-channels-list",
            self.cached_channels.len(),
            cx.processor(|this, range: Range<usize>, _, cx| this.render_channel_rows(range, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full()
        .track_scroll(&self.channels_scroll)
        .into_any_element()
    }

    fn render_person_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (muted, border, hover, fg) = (
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.foreground,
        );
        let end = range.end.min(self.cached_people.len());
        let start = range.start.min(end);
        (start..end)
            .map(|ix| {
                let user = &self.cached_people[ix];
                let uid = user.id.clone();
                let name = self.fixtures.name_of(user).to_owned();
                let title = user.profile.title.clone().unwrap_or_default();
                let avatar = crate::avatars::user_chip(&self.fixtures, &uid, 32.);
                h_flex()
                    .id(("search-person", ix))
                    .debug_selector(move || format!("search-person-{ix}"))
                    .w_full()
                    .h(px(UNIFORM_TWO_LINE_ROW_HEIGHT))
                    .items_center()
                    .gap_3()
                    .px_4()
                    .border_b_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(move |el| el.bg(hover))
                    .child(avatar)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(name),
                            )
                            .when(!title.is_empty(), |col| {
                                col.child(div().truncate().text_xs().text_color(muted).child(title))
                            }),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SearchEvent::OpenProfile(uid.clone()));
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_people(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.cached_people.is_empty() {
            let muted = cx.theme().muted_foreground;
            return v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("No matching people"),
                )
                .into_any_element();
        }
        uniform_list(
            "search-people-list",
            self.cached_people.len(),
            cx.processor(|this, range: Range<usize>, _, cx| this.render_person_rows(range, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full()
        .track_scroll(&self.people_scroll)
        .into_any_element()
    }

    fn render_dm_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (border, hover, fg, bg) = (
            theme.border,
            theme.accent,
            theme.foreground,
            theme.background,
        );
        let end = range.end.min(self.cached_dms.len());
        let start = range.start.min(end);
        (start..end)
            .map(|ix| {
                let dm = &self.cached_dms[ix];
                let id = dm.id.clone();
                let label = self.fixtures.conversation_label(dm);
                let avatar = crate::avatars::conversation_avatar(&self.fixtures, dm, 28., bg, cx);
                h_flex()
                    .id(("search-dm", ix))
                    .debug_selector(move || format!("search-dm-{ix}"))
                    .w_full()
                    .h(px(UNIFORM_DM_ROW_HEIGHT))
                    .items_center()
                    .gap_3()
                    .px_4()
                    .border_b_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(move |el| el.bg(hover))
                    .child(avatar)
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(label),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SearchEvent::OpenChannel(id.clone()));
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn render_dms(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.cached_dms.is_empty() {
            let muted = cx.theme().muted_foreground;
            return v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(div().text_sm().text_color(muted).child("No matching DMs"))
                .into_any_element();
        }
        uniform_list(
            "search-dms-list",
            self.cached_dms.len(),
            cx.processor(|this, range: Range<usize>, _, cx| this.render_dm_rows(range, cx)),
        )
        .flex_1()
        .min_h_0()
        .w_full()
        .track_scroll(&self.dms_scroll)
        .into_any_element()
    }
}

impl Render for SearchView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.tab;
        let _perf = crate::perf::RenderTimer::start("SearchView", move || format!("tab={tab:?}"));
        self.ensure_tab_caches();
        self.sync_lists_for_render();
        self.reset_block_kit_if_stale(cx);
        let header = self.header(cx);
        let body = match (self.tab, self.source) {
            (SearchTab::Channels, _) => self.render_channels(cx),
            (SearchTab::People, _) => self.render_people(cx),
            (SearchTab::Dms, _) => self.render_dms(cx),
            (SearchTab::Messages, SearchSource::Local) => self.render_local_messages(cx),
            (SearchTab::Messages, SearchSource::Remote) => self.render_remote_messages(cx),
            (SearchTab::Transcripts, _) => self.render_transcripts(cx),
            (SearchTab::Files, _) => self.render_files(cx),
        };
        v_flex().size_full().child(header).child(body)
    }
}
