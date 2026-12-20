//! Root `Render` implementation for `App`: window chrome, workspace rail, resizable panes, and overlays.

use super::*;

/// Mount `view` as a cached pane filling its parent. GPUI replays the pane's last subtree until
/// the view (or a view inside it) is notified, the theme or preferences refresh every window,
/// focus moves or the pane is resized; nothing else re-renders it, so a pane must own its data
/// and `notify` when that changes, as every view the root mounts does. A cached view is laid
/// out from this style rather than measured, so only panes the root sizes can be cached: the
/// content-sized composer and huddle strip stay plain children.
pub(crate) fn cached_pane<V: Render>(view: Entity<V>) -> AnyElement {
    view.cached(gpui::StyleRefinement::default().size_full())
        .into_any_element()
}

/// Workspace-scoped byte-budgeted image cache shared across all views in the main window and
/// cleared automatically whenever `App::workspace_epoch` advances on workspace switch.
struct WorkspaceImageCache {
    epoch: u64,
    cache: Entity<crate::media::BoundedImageCache>,
}

impl gpui::Global for WorkspaceImageCache {}

struct PinsKitEntry {
    epoch: u64,
    kit: Entity<crate::blockkit::BlockKitState>,
    _observe: Subscription,
}

/// Workspace-scoped interactive Block Kit state for the Pins right-hand panel, keyed by `App`
/// `EntityId` so multiple `App` instances stay isolated and clean up on release, and reset
/// automatically whenever that `App`'s `workspace_epoch` advances on workspace switch.
#[derive(Default)]
struct PinsBlockKitGlobal {
    entries: HashMap<gpui::EntityId, PinsKitEntry>,
}

impl gpui::Global for PinsBlockKitGlobal {}

/// A pane that can show an inline media card (a transcript, a thread, a page of results): a
/// [`cached_pane`], except while a clip is actively playing, loading, or settling after a seek.
/// The media ticks then redraw the root, so the pane re-renders with it: its card shows the
/// newest frame and the card's viewport probe, which decides the mini-player, sees every frame.
pub(crate) fn media_pane<V: Render>(view: Entity<V>, cx: &gpui::App) -> AnyElement {
    if crate::media::inline_media_active(cx) {
        view.into_any_element()
    } else {
        cached_pane(view)
    }
}

/// Exact fixed heights of the three rows inside [`ChannelChromeView`], matching
/// [`App::conversation_header`], [`App::conversation_tabs`], and [`bookmarks::bar`].
const CHANNEL_HEADER_HEIGHT: Pixels = px(50.);
const CHANNEL_TABS_HEIGHT: Pixels = px(40.);
const CHANNEL_BOOKMARKS_HEIGHT: Pixels = px(32.);

/// Cached wrapper around [`App::global_bar`]: replays across `MessageList` scroll ticks and
/// invalidates only when `App`, the global `search` input, or `preferences` notify.
pub(super) struct TopBarView {
    app: gpui::WeakEntity<App>,
    _observers: [Subscription; 3],
    #[cfg(test)]
    renders: Cell<usize>,
}

impl TopBarView {
    pub(super) fn new(
        app: &Entity<App>,
        search: &Entity<InputState>,
        preferences: &Entity<Preferences>,
        cx: &mut gpui::App,
    ) -> Entity<Self> {
        let weak = app.downgrade();
        cx.new(|cx| {
            let _observers = [
                cx.observe(app, |_, _, cx| cx.notify()),
                cx.observe(search, |_, _, cx| cx.notify()),
                cx.observe(preferences, |_, _, cx| cx.notify()),
            ];
            Self {
                app: weak,
                _observers,
                #[cfg(test)]
                renders: Cell::new(0),
            }
        })
    }

    #[cfg(test)]
    pub(super) fn renders(&self) -> usize {
        self.renders.get()
    }
}

impl Render for TopBarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.renders.set(self.renders.get() + 1);
        let Some(app) = self.app.upgrade() else {
            return div().into_any_element();
        };
        app.update(cx, |app, cx| app.global_bar(cx).into_any_element())
    }
}

/// Cached wrapper around [`Sidebar::workspace_switcher`]: replays across scroll ticks and
/// invalidates only when the active workspace's [`Sidebar`] notifies or swaps.
pub(super) struct WorkspaceSwitcherView {
    sidebar: Entity<Sidebar>,
    _observe: Subscription,
    #[cfg(test)]
    renders: Cell<usize>,
}

impl WorkspaceSwitcherView {
    pub(super) fn new(sidebar: Entity<Sidebar>, cx: &mut gpui::App) -> Entity<Self> {
        cx.new(|cx| {
            let _observe = cx.observe(&sidebar, |_, _, cx| cx.notify());
            Self {
                sidebar,
                _observe,
                #[cfg(test)]
                renders: Cell::new(0),
            }
        })
    }

    pub(super) fn set_sidebar(&mut self, sidebar: Entity<Sidebar>, cx: &mut Context<Self>) {
        if self.sidebar == sidebar {
            return;
        }
        self._observe = cx.observe(&sidebar, |_, _, cx| cx.notify());
        self.sidebar = sidebar;
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn renders(&self) -> usize {
        self.renders.get()
    }
}

impl Render for WorkspaceSwitcherView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.renders.set(self.renders.get() + 1);
        self.sidebar.update(cx, |s, cx| s.workspace_switcher(cx))
    }
}

/// Cached wrapper around [`Sidebar::tab_rail`]: replays across scroll ticks and invalidates only
/// when the active workspace's [`Sidebar`] notifies or swaps.
pub(super) struct TabRailView {
    sidebar: Entity<Sidebar>,
    _observe: Subscription,
    #[cfg(test)]
    renders: Cell<usize>,
}

impl TabRailView {
    pub(super) fn new(sidebar: Entity<Sidebar>, cx: &mut gpui::App) -> Entity<Self> {
        cx.new(|cx| {
            let _observe = cx.observe(&sidebar, |_, _, cx| cx.notify());
            Self {
                sidebar,
                _observe,
                #[cfg(test)]
                renders: Cell::new(0),
            }
        })
    }

    pub(super) fn set_sidebar(&mut self, sidebar: Entity<Sidebar>, cx: &mut Context<Self>) {
        if self.sidebar == sidebar {
            return;
        }
        self._observe = cx.observe(&sidebar, |_, _, cx| cx.notify());
        self.sidebar = sidebar;
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn renders(&self) -> usize {
        self.renders.get()
    }
}

impl Render for TabRailView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.renders.set(self.renders.get() + 1);
        self.sidebar.update(cx, |s, cx| s.tab_rail(cx))
    }
}

/// Cached wrapper around the active channel's header + tabs + optional bookmarks bar: replays
/// across `MessageList` scroll ticks and invalidates only when `App` or active [`Sidebar`] notify.
pub(super) struct ChannelChromeView {
    app: gpui::WeakEntity<App>,
    sidebar: Entity<Sidebar>,
    _app_observe: Subscription,
    _sidebar_observe: Subscription,
    #[cfg(test)]
    renders: Cell<usize>,
}

impl ChannelChromeView {
    pub(super) fn new(
        app: &Entity<App>,
        sidebar: Entity<Sidebar>,
        cx: &mut gpui::App,
    ) -> Entity<Self> {
        let weak = app.downgrade();
        cx.new(|cx| {
            let _app_observe = cx.observe(app, |_, _, cx| cx.notify());
            let _sidebar_observe = cx.observe(&sidebar, |_, _, cx| cx.notify());
            Self {
                app: weak,
                sidebar,
                _app_observe,
                _sidebar_observe,
                #[cfg(test)]
                renders: Cell::new(0),
            }
        })
    }

    pub(super) fn set_sidebar(&mut self, sidebar: Entity<Sidebar>, cx: &mut Context<Self>) {
        if self.sidebar == sidebar {
            return;
        }
        self._sidebar_observe = cx.observe(&sidebar, |_, _, cx| cx.notify());
        self.sidebar = sidebar;
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn renders(&self) -> usize {
        self.renders.get()
    }
}

impl Render for ChannelChromeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.renders.set(self.renders.get() + 1);
        let Some(app) = self.app.upgrade() else {
            return div().into_any_element();
        };
        app.update(cx, |app, cx| {
            app.render_channel_chrome(cx).into_any_element()
        })
    }
}

impl App {
    /// Shared Canvas callbacks used by both live and sample canvases (profile/channel links,
    /// media links, print/PDF export, lookups, and pop-out).
    fn build_common_canvas_actions(
        &self,
        live_file_id: Option<String>,
        cx: &Context<Self>,
    ) -> crate::canvas::CanvasActions {
        let this_pop = cx.weak_entity();
        let pop_fid = live_file_id.clone();
        let on_pop_out: crate::canvas::CanvasPopOutFn = Rc::new(move |doc, window, cx| {
            let _ = this_pop.update(cx, |app, cx| {
                app.pop_out_canvas(doc, pop_fid.clone(), window, cx);
            });
        });
        let user_lookup = crate::canvas::user_lookup_from_fixtures(self.fixtures.clone());
        let channel_lookup = crate::canvas::channel_lookup_from_fixtures(self.fixtures.clone());
        let this_prof = cx.weak_entity();
        let on_open_profile: crate::canvas::CanvasOpenProfileFn =
            Rc::new(move |user_id, _window, cx| {
                let _ = this_prof.update(cx, |app, cx| {
                    app.open_profile(user_id, cx);
                });
            });
        let this_ch = cx.weak_entity();
        let on_open_channel: crate::canvas::CanvasOpenChannelFn =
            Rc::new(move |channel_id, _window, cx| {
                let _ = this_ch.update(cx, |app, cx| {
                    app.select(channel_id, cx);
                });
            });
        let is_live = live_file_id.is_some();
        let this_emb = cx.weak_entity();
        let on_open_embed: crate::canvas::CanvasOpenEmbedFn =
            Rc::new(move |kind, fid, url, _window, cx| {
                if !is_live {
                    let _ = this_emb.update(cx, |app, cx| match kind {
                        crate::canvas::CanvasEmbedKind::Canvas => {
                            app.select_tab(ConversationTab::Canvas, cx);
                        }
                        crate::canvas::CanvasEmbedKind::List => {
                            app.select_tab(ConversationTab::List, cx);
                        }
                    });
                } else if !fid.is_empty() {
                    let _ = this_emb.update(cx, |app, cx| match kind {
                        crate::canvas::CanvasEmbedKind::Canvas => {
                            app.open_live_canvas(fid, cx);
                        }
                        crate::canvas::CanvasEmbedKind::List => {
                            app.open_live_list(fid, cx);
                        }
                    });
                } else if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                }
            });
        let on_open_media: crate::canvas::CanvasOpenMediaFn =
            Rc::new(move |url, _kind, window, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                } else {
                    notify(
                        "Media link",
                        format!("Cannot open unsupported media URL: {url}"),
                        window,
                        cx,
                    );
                }
            });
        let on_print_canvas: crate::canvas::CanvasExportFn =
            Rc::new(
                move |doc, window, cx| match crate::canvas::trigger_canvas_print(&doc) {
                    Ok(_) => notify(
                        "Print canvas",
                        "Opened the print panel; its PDF menu saves a PDF.",
                        window,
                        cx,
                    ),
                    Err(err) => notify("Print canvas", err, window, cx),
                },
            );
        crate::canvas::CanvasActions {
            on_pop_out: Some(on_pop_out),
            on_open_media: Some(on_open_media),
            user_lookup: Some(user_lookup),
            channel_lookup: Some(channel_lookup),
            on_open_profile: Some(on_open_profile),
            on_open_channel: Some(on_open_channel),
            on_open_embed: Some(on_open_embed),
            on_print_canvas: Some(on_print_canvas),
            ..Default::default()
        }
    }

    fn render_canvas_tab(
        &self,
        conversation: Option<&Conversation>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        if self.fixtures.sample {
            let mut actions = self.build_common_canvas_actions(None, cx);
            actions.on_pin_tab = Some(Rc::new(move |window, cx| {
                notify(
                    "Pinned to channel tabs",
                    "Canvas pinned to channel header tabs.",
                    window,
                    cx,
                );
            }));
            actions.on_upload_file = Some(Rc::new(move |on_done, window, cx| {
                let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Upload file to canvas".into()),
                });
                window
                    .spawn(cx, async move |cx| {
                        let Ok(Ok(Some(paths))) = rx.await else {
                            return;
                        };
                        let Some(path) = paths.into_iter().next() else {
                            return;
                        };
                        let filename = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("attachment")
                            .to_owned();
                        let url = format!("file://{}", path.display());
                        let _ = cx.update(|window, cx| {
                            on_done(
                                crate::canvas::UploadedCanvasFile {
                                    filename: filename.clone(),
                                    url,
                                },
                                window,
                                cx,
                            );
                            notify(
                                "Inserted file",
                                format!("Added {filename} to canvas."),
                                window,
                                cx,
                            );
                        });
                    })
                    .detach();
            }));
            return canvas_view(&self.canvas_query, Some(&self.canvas_search), actions, cx);
        }

        let file_id = self.ws.active_canvas.clone().or_else(|| {
            conversation
                .and_then(|c| c.properties.as_ref())
                .and_then(|p| p.canvas.as_ref())
                .and_then(|cv| cv.file_id.as_ref())
                .map(|f| f.to_string())
        });
        let loaded = file_id.as_deref().and_then(|id| self.ws.canvases.get(id));
        let mut actions = self.build_common_canvas_actions(file_id.clone(), cx);
        if file_id.is_none() {
            actions.on_pop_out = None;
        }
        actions.open_browser = file_id.as_ref().map(|id| {
            let url = self.canvas_link(id);
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                cx.open_url(&url);
            }) as crate::canvas::OpenBrowserFn
        });
        actions.on_edit = file_id.as_ref().map(|id| {
            let fid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |op, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::EditCanvas {
                        file_id: fid.clone(),
                        op,
                    });
                });
            }) as crate::canvas::CanvasEditFn
        });
        actions.on_request_access = file_id.as_ref().map(|id| {
            let fid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::RequestFilePermission {
                        file_id: fid.clone(),
                        request_type: "upgrade".to_owned(),
                    });
                });
            }) as crate::canvas::OpenBrowserFn
        });
        actions.canvas_url = file_id.as_ref().map(|id| self.canvas_link(id));
        let tab_limit_msg = conversation.and_then(|conv| {
            let specs = self.conversation_tab_specs(conv);
            tabs::tab_limit_message(&specs)
        });
        actions.on_pin_tab = file_id.as_ref().map(|_| {
            let ch = self.channel.clone();
            let label = loaded
                .and_then(|res| res.as_ref().ok())
                .map(|doc| doc.title.clone());
            let limit_err = tab_limit_msg.clone();
            let this = cx.weak_entity();
            Rc::new(move |window: &mut Window, cx: &mut gpui::App| {
                if let Some(msg) = &limit_err {
                    notify("Tab limit reached", msg.clone(), window, cx);
                    return;
                }
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(ChannelCommand::AddConversationTab {
                        channel: ch.clone(),
                        tab_type: "canvas".to_owned(),
                        label: label.clone(),
                    });
                });
                notify(
                    "Pinned to channel tabs",
                    "Canvas added to the channel header tabs.",
                    window,
                    cx,
                );
            }) as crate::canvas::OpenBrowserFn
        });
        actions.on_upload_file = file_id.as_ref().map(|_| {
            let ch = self.channel.clone();
            let origin_ws = self.workspace;
            let origin_epoch = self.workspace_epoch;
            let this = cx.weak_entity();
            Rc::new(
                move |on_done: crate::canvas::CanvasUploadCompleteFn,
                      window: &mut Window,
                      cx: &mut gpui::App| {
                    let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                        files: true,
                        directories: false,
                        multiple: false,
                        prompt: Some("Upload file to canvas".into()),
                    });
                    let ch_u = ch.clone();
                    let this_u = this.clone();
                    window
                        .spawn(cx, async move |cx| {
                            let Ok(Ok(Some(paths))) = rx.await else {
                                return;
                            };
                            let Some(path) = paths.into_iter().next() else {
                                return;
                            };
                            // Check Slack's 1 GiB cap before reading so a huge file cannot OOM.
                            let read_path = path.clone();
                            let bytes = cx
                                .background_executor()
                                .spawn(async move {
                                    let meta = std::fs::metadata(&read_path)?;
                                    if meta.len() > crate::composer::MAX_UPLOAD_BYTES {
                                        return Err(std::io::Error::new(
                                            std::io::ErrorKind::InvalidData,
                                            "File exceeds Slack's 1 GB upload limit.",
                                        ));
                                    }
                                    std::fs::read(&read_path)
                                })
                                .await;
                            let bytes = match bytes {
                                Ok(bytes) if !bytes.is_empty() => bytes,
                                Ok(_) => return,
                                Err(err) => {
                                    let _ = cx.update(|window, cx| {
                                        notify("Could not read file", err.to_string(), window, cx)
                                    });
                                    return;
                                }
                            };
                            let filename = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("attachment")
                                .to_owned();
                            let _ = cx.update(|window, cx| {
                                let uploaded_live = this_u
                                    .update(cx, |app, _| {
                                        if app.workspace_epoch != origin_epoch {
                                            return None;
                                        }
                                        if let Some(bridge) = app.workspace_bridge(origin_ws) {
                                            bridge.send(CollabCommand::UploadFiles {
                                                channel: ch_u.clone(),
                                                thread_ts: None,
                                                broadcast: false,
                                                content: None,
                                                files: vec![slackless_core::api::UploadFile {
                                                    filename: filename.clone(),
                                                    bytes: bytes.into(),
                                                }],
                                            });
                                            return Some(true);
                                        }
                                        Some(false)
                                    })
                                    .unwrap_or(None);
                                match uploaded_live {
                                    Some(true) => {
                                        // Never leak local `file://` paths into live Slack canvas
                                        // documents; the file is uploaded to the conversation and
                                        // can be linked once Slack assigns a remote URL.
                                        let _ = on_done;
                                        notify(
                                            "Uploaded file to channel",
                                            format!(
                                                "Uploaded {filename} to the conversation. Paste its Slack link into the canvas once shared."
                                            ),
                                            window,
                                            cx,
                                        );
                                    }
                                    Some(false) => {
                                        notify(
                                            "File upload unavailable",
                                            "Connect to a live workspace to upload files."
                                                .to_owned(),
                                            window,
                                            cx,
                                        );
                                    }
                                    None => {}
                                }
                            });
                        })
                        .detach();
                },
            ) as crate::canvas::CanvasUploadFileFn
        });
        actions.meta = file_id
            .as_deref()
            .and_then(|id| self.ws.canvas_metas.get(id).cloned());
        actions.comment_threads = file_id
            .as_deref()
            .and_then(|id| self.ws.canvas_comments.get(id).cloned());
        actions.status_banner = file_id
            .as_deref()
            .and_then(|id| self.ws.canvas_status.get(id).cloned());
        actions.updated_note = file_id
            .as_deref()
            .and_then(|id| self.ws.canvas_updated_notes.get(id).cloned());
        actions.on_load_comments = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::LoadCanvasComments {
                        canvas_id: cid.clone(),
                    });
                });
            }) as crate::canvas::CanvasCommentsLoadFn
        });
        actions.on_post_comment = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |text, thread_ts, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::PostCanvasComment {
                        canvas_id: cid.clone(),
                        text,
                        thread_ts,
                    });
                });
            }) as crate::canvas::CanvasCommentPostFn
        });
        actions.on_resolve_comment = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(
                move |thread_ts, resolved, _: &mut Window, cx: &mut gpui::App| {
                    let _ = this.update(cx, |app, _| {
                        app.bridge.send(CollabCommand::ResolveCanvasComment {
                            canvas_id: cid.clone(),
                            thread_ts,
                            resolved,
                        });
                    });
                },
            ) as crate::canvas::CanvasCommentResolveFn
        });
        actions.on_resolve_all_comments = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::ResolveAllCanvasComments {
                        canvas_id: cid.clone(),
                    });
                });
            }) as crate::canvas::CanvasCommentResolveAllFn
        });
        actions.on_set_access = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(
                move |req: crate::canvas::ShareAccessRequest,
                      _: &mut Window,
                      cx: &mut gpui::App| {
                    let _ = this.update(cx, |app, _| {
                        app.bridge.send(CollabCommand::SetCanvasAccess {
                            canvas_id: cid.clone(),
                            access_level: req.access_level,
                            channel_ids: req.channel_ids,
                            user_ids: req.user_ids,
                            post_permalink: req.post_permalink,
                        });
                    });
                },
            ) as crate::canvas::CanvasAccessSetFn
        });
        actions.on_delete_access = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(
                move |channel_ids, user_ids, _: &mut Window, cx: &mut gpui::App| {
                    let _ = this.update(cx, |app, _| {
                        app.bridge.send(CollabCommand::DeleteCanvasAccess {
                            canvas_id: cid.clone(),
                            channel_ids,
                            user_ids,
                        });
                    });
                },
            ) as crate::canvas::CanvasAccessDeleteFn
        });
        actions.on_delete_canvas = file_id.as_ref().map(|id| {
            let cid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::DeleteCanvas {
                        canvas_id: cid.clone(),
                    });
                });
            }) as crate::canvas::CanvasDeleteFn
        });
        actions.on_refresh_canvas = file_id.as_ref().map(|id| {
            let fid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, cx| {
                    app.ws.canvas_updated_notes.remove(&fid);
                    app.bridge.send(CollabCommand::LoadCanvas {
                        file_id: fid.clone(),
                    });
                    cx.notify();
                });
            }) as crate::canvas::OpenBrowserFn
        });
        actions.on_dismiss_updated = file_id.as_ref().map(|id| {
            let fid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, cx| {
                    app.ws.canvas_updated_notes.remove(&fid);
                    cx.notify();
                });
            }) as crate::canvas::OpenBrowserFn
        });
        crate::canvas::live_canvas_view(
            file_id.as_deref().unwrap_or("live-canvas"),
            loaded,
            &self.canvas_query,
            Some(&self.canvas_search),
            actions,
            cx,
        )
    }

    fn render_list_tab(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        if self.fixtures.sample {
            return list_view(cx);
        }
        let file_id = self.ws.active_list.clone();
        let loaded = file_id.as_deref().and_then(|id| self.ws.lists.get(id));
        let open_browser = file_id.as_ref().map(|id| {
            let url = self.canvas_link(id);
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                cx.open_url(&url);
            }) as crate::canvas::OpenBrowserFn
        });
        let this = cx.weak_entity();
        let on_sort: crate::lists::SortColumnFn = Rc::new(move |col_ix, _window, cx| {
            let _ = this.update(cx, |app, cx| {
                app.list_sort = match app.list_sort {
                    Some((c, true)) if c == col_ix => Some((col_ix, false)),
                    Some((c, false)) if c == col_ix => None,
                    _ => Some((col_ix, true)),
                };
                cx.notify();
            });
        });
        let on_create_item = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |initial_fields, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::CreateListItem {
                        list_id: lid.clone(),
                        initial_fields,
                    });
                });
            }) as crate::lists::CreateListItemFn
        });
        let on_update_cell = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |row_id, cell, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::UpdateListCell {
                        list_id: lid.clone(),
                        row_id,
                        cells: vec![cell],
                    });
                });
            }) as crate::lists::UpdateListCellFn
        });
        let on_delete_item = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |row_id, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::DeleteListItem {
                        list_id: lid.clone(),
                        row_id,
                    });
                });
            }) as crate::lists::DeleteListItemFn
        });
        let on_archive_item = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |row_id, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::ArchiveListItem {
                        list_id: lid.clone(),
                        row_id,
                    });
                });
            }) as crate::lists::DeleteListItemFn
        });
        let on_set_access = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(
                move |req: crate::lists::ListShareAccessRequest,
                      _: &mut Window,
                      cx: &mut gpui::App| {
                    let _ = this.update(cx, |app, _| {
                        app.bridge.send(CollabCommand::SetListAccess {
                            list_id: lid.clone(),
                            access_level: req.access_level,
                            channel_ids: req.channel_ids,
                            user_ids: req.user_ids,
                            post_permalink: req.post_permalink,
                        });
                    });
                },
            ) as crate::lists::ListAccessSetFn
        });
        let on_delete_access = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(
                move |channel_ids: Vec<ChannelId>,
                      user_ids: Vec<UserId>,
                      _: &mut Window,
                      cx: &mut gpui::App| {
                    let _ = this.update(cx, |app, _| {
                        app.bridge.send(CollabCommand::DeleteListAccess {
                            list_id: lid.clone(),
                            channel_ids,
                            user_ids,
                        });
                    });
                },
            ) as crate::lists::ListAccessDeleteFn
        });
        let on_load_comments = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |record_id, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::FetchListRecordComments {
                        list_id: lid.clone(),
                        record_id,
                    });
                });
            }) as crate::lists::DeleteListItemFn
        });
        let on_post_comment = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(
                move |record_id: String, text: String, _: &mut Window, cx: &mut gpui::App| {
                    let trimmed = text.trim();
                    if lid.is_empty() || record_id.is_empty() || trimmed.is_empty() {
                        return;
                    }
                    let (channel, thread_ts) =
                        crate::lists::resolve_record_comment_target(&lid, &record_id, cx);
                    let content = MessageContent::plain(trimmed.to_owned());
                    let _ = this.update(cx, |app, _| {
                        app.bridge.send(MessagingCommand::SendMessage {
                            channel,
                            content,
                            thread_ts: Some(thread_ts),
                            broadcast: false,
                        });
                    });
                },
            ) as crate::lists::ListPostCommentFn
        });
        let on_open_in_threads = file_id.as_ref().map(|id| {
            let lid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |record_id, _: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, cx| {
                    app.bridge.send(CollabCommand::FetchListRecordComments {
                        list_id: lid.clone(),
                        record_id,
                    });
                    app.open_threads(cx);
                    app.threads.update(cx, |view, cx| {
                        view.set_filter(crate::threads_view::ThreadsFilter::ListItems, cx);
                    });
                });
            }) as crate::lists::DeleteListItemFn
        });
        let on_add_tab = file_id.as_ref().map(|_| {
            let ch = self.channel.clone();
            let title = loaded
                .and_then(|res| res.as_ref().ok())
                .map(|data| data.title.clone())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "List".to_owned());
            let this = cx.weak_entity();
            Rc::new(move |window: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, cx| {
                    app.bridge.send(ChannelCommand::AddConversationTab {
                        channel: ch.clone(),
                        tab_type: "list".to_owned(),
                        label: Some(title.clone()),
                    });
                    crate::actions::notify(
                        "Tab added",
                        format!("Pinned \"{title}\" as a conversation tab."),
                        window,
                        cx,
                    );
                });
            }) as crate::lists::ListCommandFn
        });
        let on_delete_list = file_id.as_ref().map(|id| {
            let fid = id.clone();
            let this = cx.weak_entity();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| {
                let _ = this.update(cx, |app, cx| {
                    app.bridge.send(CollabCommand::DeleteFile {
                        file_id: fid.clone(),
                    });
                    app.select_tab(ConversationTab::Messages, cx);
                });
            }) as crate::lists::ListCommandFn
        });
        crate::lists::live_list_view(
            loaded,
            &self.fixtures,
            &self.list_query,
            Some(&self.list_search),
            self.list_sort,
            crate::lists::ListActions {
                on_sort: Some(on_sort),
                on_create_item,
                on_update_cell,
                on_delete_item,
                on_archive_item,
                on_set_access,
                on_delete_access,
                on_load_comments,
                on_post_comment,
                on_open_in_threads,
                on_add_tab,
                on_delete_list,
                open_browser,
            },
            cx,
        )
    }

    /// Keep sidebar-backed cached chrome views observing the active workspace's [`Sidebar`]
    /// after workspace switches.
    pub(super) fn sync_chrome_sidebar(&self, cx: &mut Context<Self>) {
        if self.workspace_switcher.read(cx).sidebar == self.sidebar {
            return;
        }
        let sidebar = self.sidebar.clone();
        self.workspace_switcher
            .update(cx, |view, cx| view.set_sidebar(sidebar.clone(), cx));
        self.tab_rail
            .update(cx, |view, cx| view.set_sidebar(sidebar.clone(), cx));
        self.channel_chrome
            .update(cx, |view, cx| view.set_sidebar(sidebar, cx));
    }

    /// Allocation-free check matching [`Self::render_channel_chrome`] for whether the 32px
    /// bookmarks bar is visible on the active conversation.
    fn has_bookmarks_bar(&self) -> bool {
        if self
            .fixture_bookmarks
            .get(&self.channel)
            .is_some_and(|added| !added.is_empty())
        {
            return true;
        }
        if self.fixtures.sample {
            return self.fixtures.conversation(&self.channel).is_some()
                || !pins::pinned(&self.fixtures, &self.channel).is_empty();
        }
        if let Some(Ok(pinned)) = self.ws.pins.get(&self.channel)
            && !pinned.is_empty()
        {
            return true;
        }
        let Some(Ok(list)) = self.ws.bookmarks.get(&self.channel) else {
            return false;
        };
        list.iter().any(|bookmark| {
            bookmark.parent_id.as_deref().unwrap_or_default().is_empty()
                && (bookmark.kind.as_deref() == Some("folder")
                    || bookmark
                        .link
                        .as_deref()
                        .is_some_and(|link| !link.is_empty()))
        })
    }

    /// Render the active channel's header + tabs + optional bookmarks bar inside
    /// [`ChannelChromeView`].
    pub(super) fn render_channel_chrome(&self, cx: &mut Context<Self>) -> Div {
        let conversation = self.fixtures.conversation(&self.channel);
        let title = conversation
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| self.channel.to_string());
        let topic = conversation
            .and_then(|c| c.topic.as_ref())
            .map(|t| t.value.as_str())
            .unwrap_or("");
        let header = self.conversation_header(&title, topic, conversation, cx);
        let tabs = self.conversation_tabs(cx);
        let this = cx.weak_entity();
        // The bookmarks bar: the sample workspace's fixture set (plus links added in the
        // dialog), or the live channel's `bookmarks.list` once fetched. Like Slack, no
        // bar for a conversation with neither bookmarks nor pins.
        let (mut bookmark_list, pin_count) = if self.fixtures.sample {
            (
                bookmarks::fixture(&self.fixtures, &self.channel),
                Some(pins::pinned(&self.fixtures, &self.channel).len()),
            )
        } else {
            // The pin count is unknown until the channel's pins have been fetched.
            let pinned = self
                .ws
                .pins
                .get(&self.channel)
                .and_then(|loaded| loaded.as_ref().ok());
            (self.live_bookmarks(), pinned.map(Vec::len))
        };
        if let Some(added) = self.fixture_bookmarks.get(&self.channel) {
            bookmark_list.extend(added.iter().cloned());
        }
        let clicks = bookmarks::BarClicks {
            pins: Rc::new({
                let this = this.clone();
                move |_window, cx| {
                    let _ = this.update(cx, |app, cx| app.toggle_pins(cx));
                }
            }),
            folder: Rc::new({
                let this = this.clone();
                move |folder, _window, cx| {
                    let _ = this.update(cx, |app, cx| app.open_folder_tab(folder, cx));
                }
            }),
            workflow_run: Rc::new({
                let this = this.clone();
                move |url, window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        app.trip_workflow_url(url, "channel_bookmark", window, cx);
                    });
                }
            }),
            workflow_details: Rc::new({
                let this = this.clone();
                move |req, window, cx| {
                    let _ = this.update(cx, |app, cx| app.open_workflow_details(req, window, cx));
                }
            }),
            add: Rc::new(move |window, cx| {
                let _ = this.update(cx, |app, cx| app.open_link_dialog(window, cx));
            }),
        };
        let bookmark_bar =
            (!bookmark_list.is_empty() || pin_count.is_some_and(|n| n > 0)).then(|| {
                bookmarks::bar(
                    bookmark_list,
                    pin_count,
                    self.right_pane.is_pins(),
                    clicks,
                    cx,
                )
            });
        v_flex()
            .size_full()
            .child(header)
            .child(tabs)
            .children(bookmark_bar)
    }

    fn render_channel_column(
        &self,
        conversation: Option<&Conversation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let chrome_height = CHANNEL_HEADER_HEIGHT
            + CHANNEL_TABS_HEIGHT
            + if self.has_bookmarks_bar() {
                CHANNEL_BOOKMARKS_HEIGHT
            } else {
                px(0.)
            };
        let column = v_flex().size_full().child(
            self.channel_chrome.clone().cached(
                gpui::StyleRefinement::default()
                    .flex_none()
                    .w_full()
                    .h(chrome_height),
            ),
        );
        match &self.tab {
            ConversationTab::Home => {
                let view = self.app_home_view(window, cx);
                column.child(div().flex_1().min_h_0().child(view))
            }
            // The Pins tab keeps the transcript under it; its panel is the right column.
            ConversationTab::Messages | ConversationTab::Pins => {
                let outbox_strip = crate::outbox::inline_outbox_strip(
                    &self.ws.outbox,
                    &self.channel,
                    None,
                    crate::outbox::OutboxActions {
                        on_retry: {
                            let this = cx.weak_entity();
                            Rc::new(move |id, _window, cx| {
                                let _ = this.update(cx, |app, _| {
                                    app.bridge.send(MessagingCommand::RetryOutboxItem(id));
                                });
                            })
                        },
                        on_discard: {
                            let this = cx.weak_entity();
                            Rc::new(move |id, _window, cx| {
                                let _ = this.update(cx, |app, _| {
                                    app.bridge.send(MessagingCommand::DiscardOutboxItem(id));
                                });
                            })
                        },
                    },
                    "channel",
                    cx,
                );
                let column = column
                    .children(self.app_dm_banner(conversation, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(media_pane(self.messages.clone(), cx)),
                    )
                    .children(outbox_strip);
                // In a public channel the user is not in, Slack's Join card takes the
                // composer's place.
                match conversation.filter(|c| joinable(c)) {
                    Some(joinable) => column.child(self.join_card(joinable, cx)),
                    None => column
                        .children(self.dnd_banner(conversation, cx))
                        .children(self.scheduled_banner(cx))
                        .child(crate::composer::cached_composer(
                            self.composer.clone(),
                            window,
                            cx,
                        )),
                }
            }
            ConversationTab::Canvas => {
                let view = self.render_canvas_tab(conversation, cx);
                column.child(div().flex_1().min_h_0().child(view))
            }
            ConversationTab::List => {
                let view = self.render_list_tab(cx);
                column.child(div().flex_1().min_h_0().child(view))
            }
            ConversationTab::Files => {
                // The sample workspace lists its messages' files, newest first.
                let sample_files: Loaded<File>;
                let files = if self.fixtures.sample {
                    let history = self.fixtures.messages.get(&self.channel);
                    sample_files = Ok(history
                        .into_iter()
                        .flat_map(|history| history.iter().rev())
                        .flat_map(|message| message.files.iter().cloned())
                        .collect());
                    Some(&sample_files)
                } else {
                    self.ws.files.get(&self.channel)
                };
                let this_pdf = cx.weak_entity();
                let label = self
                    .fixtures
                    .conversation(&self.channel)
                    .map(|c| self.fixtures.conversation_label(c))
                    .unwrap_or_default();
                let open_pdf: tab_views::FileOpenPdfFn = Rc::new(move |file, window, cx| {
                    let _ = this_pdf.update(cx, |app, cx| {
                        app.open_pdf_viewer(&file, label.clone(), window, cx);
                    });
                });
                let view = tab_views::files_view_for_channel(
                    format!("{}:{}", self.workspace_epoch, self.channel),
                    &self.fixtures,
                    files,
                    Some(&open_pdf),
                    cx,
                );
                column.child(div().flex_1().min_h_0().child(view))
            }
            ConversationTab::Folder { bookmark_id, .. } => {
                let bookmarks = self.ws.bookmarks.get(&self.channel);
                let (on_add, on_remove): (
                    Option<tab_views::BookmarkAddFn>,
                    Option<tab_views::BookmarkRemoveFn>,
                ) = if !self.fixtures.sample {
                    let this_add = cx.weak_entity();
                    let folder_for_add = bookmark_id.clone();
                    let ch_for_add = self.channel.clone();
                    let add_fn: tab_views::BookmarkAddFn = Rc::new(move |window, cx| {
                        let this_cb = this_add.clone();
                        let folder_cb = folder_for_add.clone();
                        let ch_cb = ch_for_add.clone();
                        bookmarks::open_add_dialog(window, cx, move |title, url, cx| {
                            let _ = this_cb.update(cx, |app, _| {
                                app.bridge.send(MessagingCommand::AddBookmarkInFolder {
                                    channel: ch_cb.clone(),
                                    title,
                                    url,
                                    parent_id: folder_cb.clone(),
                                });
                            });
                        });
                    });
                    let this_rm = cx.weak_entity();
                    let ch_for_rm = self.channel.clone();
                    let rm_fn: tab_views::BookmarkRemoveFn = Rc::new(move |bm_id, cx| {
                        let _ = this_rm.update(cx, |app, _| {
                            app.bridge.send(MessagingCommand::RemoveBookmark {
                                channel: ch_for_rm.clone(),
                                bookmark_id: bm_id,
                            });
                        });
                    });
                    (Some(add_fn), Some(rm_fn))
                } else {
                    (None, None)
                };
                let view = tab_views::folder_view_for_channel(
                    format!("{}:{}", self.workspace_epoch, self.channel),
                    bookmark_id,
                    bookmarks,
                    on_add,
                    on_remove,
                    cx,
                );
                column.child(div().flex_1().min_h_0().child(view))
            }
        }
    }

    /// Default width of the Activity feed pane while a conversation is split beside it: about half
    /// of the content left after the rail (and the side panel, when open), as Slack splits the page.
    fn activity_split_feed_width(window: &Window, side_panel_open: bool) -> Pixels {
        let mut content = window.viewport_size().width - px(crate::sidebar::TAB_RAIL_WIDTH);
        if side_panel_open {
            content -= FLEXPANE_WIDTH;
        }
        (content * 0.5).max(px(320.)).min(px(1200.))
    }

    fn pins_kit(&self, cx: &mut Context<Self>) -> Entity<crate::blockkit::BlockKitState> {
        let owner = cx.entity_id();
        let epoch = self.workspace_epoch;
        if let Some((kit, stale)) = cx.try_global::<PinsBlockKitGlobal>().and_then(|store| {
            store
                .entries
                .get(&owner)
                .map(|entry| (entry.kit.clone(), entry.epoch != epoch))
        }) {
            if stale {
                kit.update(cx, |state, cx| {
                    *state = crate::blockkit::BlockKitState::default();
                    cx.notify();
                });
                if let Some(entry) = cx
                    .default_global::<PinsBlockKitGlobal>()
                    .entries
                    .get_mut(&owner)
                {
                    entry.epoch = epoch;
                }
            }
            return kit;
        }
        let kit = cx.new(|_| crate::blockkit::BlockKitState::default());
        let observe = cx.observe(&kit, |_, _, cx| cx.notify());
        cx.on_release(move |_: &mut Self, cx| {
            if cx.try_global::<PinsBlockKitGlobal>().is_some() {
                cx.global_mut::<PinsBlockKitGlobal>().entries.remove(&owner);
            }
        })
        .detach();
        cx.default_global::<PinsBlockKitGlobal>().entries.insert(
            owner,
            PinsKitEntry {
                epoch,
                kit: kit.clone(),
                _observe: observe,
            },
        );
        kit
    }

    fn reset_pins_kit_if_stale(&self, cx: &mut Context<Self>) {
        let owner = cx.entity_id();
        let epoch = self.workspace_epoch;
        if let Some(kit) = cx
            .try_global::<PinsBlockKitGlobal>()
            .and_then(|store| store.entries.get(&owner))
            .filter(|entry| entry.epoch != epoch)
            .map(|entry| entry.kit.clone())
        {
            kit.update(cx, |state, cx| {
                *state = crate::blockkit::BlockKitState::default();
                cx.notify();
            });
            if let Some(entry) = cx
                .default_global::<PinsBlockKitGlobal>()
                .entries
                .get_mut(&owner)
            {
                entry.epoch = epoch;
            }
        }
    }

    pub(super) fn set_pins_block_suggestions(
        &self,
        key: String,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let owner = cx.entity_id();
        if let Some(kit) = cx
            .try_global::<PinsBlockKitGlobal>()
            .and_then(|store| store.entries.get(&owner))
            .filter(|entry| entry.epoch == self.workspace_epoch)
            .map(|entry| entry.kit.clone())
        {
            kit.update(cx, |state, cx| {
                state.set_suggestions(key, options);
                cx.notify();
            });
        }
    }

    pub(super) fn set_pins_call_info(
        &self,
        call_id: String,
        call_info: slackless_core::api::CallInfo,
        cx: &mut Context<Self>,
    ) {
        let owner = cx.entity_id();
        if let Some(kit) = cx
            .try_global::<PinsBlockKitGlobal>()
            .and_then(|store| store.entries.get(&owner))
            .filter(|entry| entry.epoch == self.workspace_epoch)
            .map(|entry| entry.kit.clone())
        {
            kit.update(cx, |state, cx| {
                state.set_call_info(call_id, call_info);
                cx.notify();
            });
        }
    }

    fn send_live_block_suggestions(
        &self,
        key: String,
        req: &crate::messages::MessageBlockSuggestions,
    ) {
        if let Some(legacy) = &req.request.legacy_attachment {
            self.bridge.send(CollabCommand::AttachmentSuggestions {
                key,
                service_id: req.bot.clone(),
                payload: slackless_core::api::AttachmentSuggestionPayload {
                    channel: req.channel.clone(),
                    message_ts: req.message_ts.clone(),
                    attachment_id: legacy.attachment_id.clone(),
                    callback_id: legacy.callback_id.clone(),
                    is_ephemeral: req.is_ephemeral,
                    name: req.request.action_id.clone(),
                    value: req.request.value.clone(),
                },
            });
        } else {
            let team = req.team.clone().unwrap_or_else(|| self.workspace_team_id());
            self.bridge.send(CollabCommand::BlockSuggestions {
                key,
                bot: req.bot.clone(),
                app_id: req.app_id.clone(),
                team,
                action_id: req.request.action_id.clone(),
                block_id: req.request.block_id.clone(),
                value: req.request.value.clone(),
                container: slackless_core::api::ActionContainer {
                    channel: req.channel.clone(),
                    message_ts: req.message_ts.clone(),
                    attachment_id: req.request.attachment,
                    is_ephemeral: req.is_ephemeral,
                    view_id: None,
                },
            });
        }
    }

    fn workflow_details_handler(
        &self,
        cx: &Context<Self>,
    ) -> crate::blockkit::WorkflowDetailsHandler {
        let weak = cx.weak_entity();
        Rc::new(move |req, window, cx| {
            let _ = weak.update(cx, |app, cx| {
                app.open_workflow_details(req, window, cx);
            });
        })
    }

    fn call_refresh_handler(&self, cx: &Context<Self>) -> crate::blockkit::CallRefreshHandler {
        let weak = cx.weak_entity();
        Rc::new(move |call_id, cx| {
            let _ = weak.update(cx, |app, _| {
                if !app.fixtures.sample {
                    app.bridge.send(CollabCommand::FetchCallInfo { call_id });
                }
            });
        })
    }

    fn ensure_unreads_block_kit_handlers(&self, cx: &mut Context<Self>) {
        if self.unreads.read(cx).has_block_kit_handlers() {
            return;
        }
        let weak = cx.weak_entity();
        let on_suggest: crate::messages::MessageSuggestHandler = Rc::new(move |req, cx| {
            let _ = weak.update(cx, |app, cx| {
                if app.fixtures.sample {
                    let options =
                        crate::app::dialogs::sample_external_suggestions(&req.request.value);
                    app.unreads.update(cx, |view, cx| {
                        view.set_block_suggestions(req.request.key.clone(), options, cx);
                    });
                } else {
                    app.send_live_block_suggestions(format!("unreads-{}", req.request.key), &req);
                }
            });
        });
        let on_wf = self.workflow_details_handler(cx);
        let on_call = self.call_refresh_handler(cx);
        self.unreads.update(cx, |view, _| {
            view.set_block_suggestions_handler(on_suggest);
            view.set_workflow_details_handler(on_wf);
            view.set_call_refresh_handler(on_call);
        });
    }

    fn ensure_threads_block_kit_handlers(&self, cx: &mut Context<Self>) {
        if self.threads.read(cx).has_block_kit_handlers() {
            return;
        }
        let weak = cx.weak_entity();
        let on_suggest: crate::messages::MessageSuggestHandler = Rc::new(move |req, cx| {
            let _ = weak.update(cx, |app, cx| {
                if app.fixtures.sample {
                    let options =
                        crate::app::dialogs::sample_external_suggestions(&req.request.value);
                    app.threads.update(cx, |view, cx| {
                        view.set_block_suggestions(req.request.key.clone(), options, cx);
                    });
                } else {
                    app.send_live_block_suggestions(format!("threads-{}", req.request.key), &req);
                }
            });
        });
        let on_wf = self.workflow_details_handler(cx);
        let on_call = self.call_refresh_handler(cx);
        self.threads.update(cx, |view, _| {
            view.set_block_suggestions_handler(on_suggest);
            view.set_workflow_details_handler(on_wf);
            view.set_call_refresh_handler(on_call);
        });
    }

    fn ensure_search_block_kit_handlers(&self, cx: &mut Context<Self>) {
        if self
            .results
            .read(cx)
            .has_block_kit_handlers(self.results.entity_id(), cx)
        {
            return;
        }
        let weak = cx.weak_entity();
        let on_suggest: crate::messages::MessageSuggestHandler = Rc::new(move |req, cx| {
            let _ = weak.update(cx, |app, cx| {
                if app.fixtures.sample {
                    let options =
                        crate::app::dialogs::sample_external_suggestions(&req.request.value);
                    app.results.update(cx, |view, cx| {
                        view.set_block_suggestions(req.request.key.clone(), options, cx);
                    });
                } else {
                    app.send_live_block_suggestions(format!("search-{}", req.request.key), &req);
                }
            });
        });
        let on_wf = self.workflow_details_handler(cx);
        let on_call = self.call_refresh_handler(cx);
        self.results.update(cx, |view, cx| {
            view.set_block_suggestions_handler(on_suggest, cx);
            view.set_workflow_details_handler(on_wf, cx);
            view.set_call_refresh_handler(on_call, cx);
        });
    }

    fn render_main_column(
        &self,
        conversation: Option<&Conversation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let page = |pane: AnyElement| v_flex().size_full().child(pane);
        let body = match self.page {
            MainPage::CatchUp => page(cached_pane(self.catchup.clone())),
            MainPage::Search => {
                self.ensure_search_block_kit_handlers(cx);
                page(media_pane(self.results.clone(), cx))
            }
            MainPage::Drafts => page(cached_pane(self.drafts.clone())),
            MainPage::Later => page(cached_pane(self.later.clone())),
            MainPage::Threads => {
                self.ensure_threads_block_kit_handlers(cx);
                page(media_pane(self.threads.clone(), cx))
            }
            MainPage::Unreads => {
                self.ensure_unreads_block_kit_handlers(cx);
                page(media_pane(self.unreads.clone(), cx))
            }
            MainPage::Huddles => page(cached_pane(self.huddles.clone())),
            MainPage::Directory => page(cached_pane(self.directory.clone())),
            MainPage::Tools => page(cached_pane(self.tools_page.clone())),
            MainPage::Compose => page(cached_pane(self.compose.clone())),
            MainPage::Activity => match self.activity_split {
                ActivitySplit::Closed => page(cached_pane(self.activity.clone())),
                ActivitySplit::Channel | ActivitySplit::Thread => {
                    let divider = cx.theme().border;
                    let right_pane: AnyElement = match self.activity_split {
                        ActivitySplit::Channel => div()
                            .size_full()
                            .debug_selector(|| "activity-split-conversation".to_owned())
                            .border_l_1()
                            .border_color(divider)
                            .child(self.render_channel_column(conversation, window, cx))
                            .into_any_element(),
                        ActivitySplit::Thread => crate::messages::with_selection_pane(
                            self.side_selection_pane,
                            div()
                                .size_full()
                                .debug_selector(|| "activity-split-thread".to_owned())
                                .border_l_1()
                                .border_color(divider)
                                .child(media_pane(self.thread.clone(), cx)),
                        )
                        .into_any_element(),
                        ActivitySplit::Closed => unreachable!(),
                    };
                    let feed_pane: AnyElement = {
                        let feed = div()
                            .size_full()
                            .debug_selector(|| "activity-split-feed".to_owned())
                            .child(cached_pane(self.activity.clone()));
                        if self.activity_split == ActivitySplit::Thread {
                            // Keep `main_selection_pane` a sibling of `side_selection_pane`
                            // (the outer wrapper skips `with_selection_pane` when
                            // `activity_split_thread_open()` is true) so capture-phase clicks in
                            // the split thread never trigger two nested panes.
                            crate::messages::with_selection_pane(self.main_selection_pane, feed)
                                .into_any_element()
                        } else {
                            feed.into_any_element()
                        }
                    };
                    let split = h_resizable("activity-split")
                        .with_handle_appearance(Rc::new(
                            |_: &gpui_kit::base::ResizeHandleContext,
                             _: &mut Window,
                             _: &mut gpui::App| {
                                Some(div().into_any_element())
                            },
                        ))
                        .child(
                            resizable_panel()
                                .size(Self::activity_split_feed_width(
                                    window,
                                    self.right_pane.is_open(),
                                ))
                                .size_range(px(320.)..px(1200.))
                                .child(feed_pane),
                        )
                        .child(resizable_panel().child(right_pane));
                    div()
                        .size_full()
                        .debug_selector(|| "activity-split".to_owned())
                        .child(split)
                }
            },
            MainPage::Files => page(cached_pane(self.files_page.clone())),
            MainPage::Channel => {
                if self.sidebar.read(cx).active_nav() == NavItem::Files {
                    page(cached_pane(self.files_page.clone()))
                } else {
                    self.render_channel_column(conversation, window, cx)
                }
            }
        };
        v_flex()
            .size_full()
            .children(self.update_banner(cx))
            .children(self.connection_banner(cx))
            .children(self.failed_mutations_banner(cx))
            .child(div().flex_1().min_h_0().w_full().child(body))
    }

    fn render_side_panel(
        &self,
        dark: bool,
        outline: Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let background = cx.theme().background;
        let side_pane = self.side_selection_pane;
        let wrap = |pane: AnyElement| {
            crate::messages::with_selection_pane(
                side_pane,
                div()
                    .size_full()
                    .when(dark, |pane| pane.border_l_1().border_color(outline))
                    // Unrounded, borderless opaque fill so GPUI Metal submits the side panel
                    // to `draw_opaque_quads` for Early-Z culling even when the inner view
                    // carries a left border.
                    .child(
                        div()
                            .debug_selector(|| "side-panel-opaque-bg".to_owned())
                            .size_full()
                            .bg(background)
                            .child(pane),
                    ),
            )
            .into_any_element()
        };
        match self.right_pane {
            RightPane::None => None,
            RightPane::Profile { .. } => Some(wrap(cached_pane(self.profile.clone()))),
            RightPane::Thread if !self.activity_split_thread_open() => {
                Some(wrap(media_pane(self.thread.clone(), cx)))
            }
            RightPane::Thread => None,
            RightPane::Pins => {
                let title = self
                    .fixtures
                    .conversation(&self.channel)
                    .map(|c| self.fixtures.conversation_label(c))
                    .unwrap_or_else(|| self.channel.to_string());
                let this = cx.weak_entity();
                let close = move |_: &mut Window, cx: &mut gpui::App| {
                    this.update(cx, |app, cx| {
                        app.set_right_pane(RightPane::None, cx);
                        cx.notify();
                    })
                    .ok();
                };
                let sample_pins: Loaded<Message>;
                let pinned = if self.fixtures.sample {
                    sample_pins = Ok(pins::pinned(&self.fixtures, &self.channel)
                        .into_iter()
                        .cloned()
                        .collect());
                    Some(&sample_pins)
                } else {
                    self.ws.pins.get(&self.channel)
                };
                let this_action = cx.weak_entity();
                let pin_channel = self.channel.clone();
                let on_action: pins::PinActionHandler =
                    Rc::new(move |message, action, window, cx| {
                        this_action
                            .update(cx, |app, cx| {
                                app.handle_message_action(
                                    MessageTarget {
                                        surface: MessageSurface::Pins,
                                        channel: pin_channel.clone(),
                                        thread_ts: None,
                                    },
                                    message,
                                    action,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    });
                let this_link = cx.weak_entity();
                let on_link: crate::messages::LinkHandler = Rc::new(move |target, window, cx| {
                    this_link
                        .update(cx, |app, cx| {
                            app.open_link(target, window, cx);
                        })
                        .ok();
                });
                let pins_kit = self.pins_kit(cx);
                pins::prepare_pin_inputs(&pins_kit, pinned, window, cx);
                let this_suggest = cx.weak_entity();
                let pins_kit_for_suggest = pins_kit.clone();
                let on_suggest: crate::messages::MessageSuggestHandler = Rc::new(move |req, cx| {
                    let _ = this_suggest.update(cx, |app, cx| {
                        if app.fixtures.sample {
                            let options = crate::app::dialogs::sample_external_suggestions(
                                &req.request.value,
                            );
                            pins_kit_for_suggest.update(cx, |kit, cx| {
                                kit.set_suggestions(req.request.key.clone(), options);
                                cx.notify();
                            });
                        } else {
                            app.send_live_block_suggestions(
                                format!("pins-{}", req.request.key),
                                &req,
                            );
                        }
                    });
                });
                let on_wf = self.workflow_details_handler(cx);
                let on_call = self.call_refresh_handler(cx);
                let panel = pins::pins_panel_with_kit(
                    &self.fixtures,
                    &self.channel,
                    pinned,
                    &title,
                    close,
                    Some(on_action),
                    Some(on_link),
                    pins::PinsBlockKit {
                        kit: Some(&pins_kit),
                        on_suggest: Some(on_suggest),
                        on_workflow_details: Some(on_wf),
                        on_call_refresh: Some(on_call),
                    },
                    cx,
                );
                Some(wrap(panel.into_any_element()))
            }
        }
    }

    /// Handle `menu_bar::CloseWindow` (Cmd+W / File -> Close Window): hide on platforms that
    /// keep the app alive in the Dock/tray, otherwise tear down any active huddle, quit cleanly,
    /// and remove the main window (matching `window.on_window_should_close` in `bootstrap.rs`).
    pub(super) fn handle_close_window_with_platform(
        &mut self,
        is_mac: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if super::bootstrap::should_hide_main_window_on_close(
            is_mac,
            self.os.supports_status_bar(),
            self.preferences.read(cx).settings().close_to_tray,
        ) {
            #[cfg(test)]
            if cx.try_global::<tests::CloseWindowQuitHook>().is_none() {
                cx.hide();
            }
            #[cfg(not(test))]
            cx.hide();
        } else {
            if self.huddle_session.is_some() {
                self.leave_huddle(cx);
            }
            #[cfg(test)]
            if let Some(hook) = cx.try_global::<tests::CloseWindowQuitHook>() {
                hook.0.set(true);
            } else {
                cx.quit();
            }
            #[cfg(not(test))]
            cx.quit();
            window.remove_window();
        }
    }

    fn bind_root_actions(&self, root: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        root.on_action(
            cx.listener(|this, _: &QuickSwitch, window, cx| this.open_switcher(window, cx)),
        )
        .on_action(cx.listener(|this, _: &OpenPreferences, window, cx| {
            this.open_preferences(None, window, cx);
        }))
        .on_action(
            cx.listener(|this, _: &crate::menu_bar::CheckForUpdates, _, cx| {
                this.check_for_updates(true, cx);
            }),
        )
        .when(
            !matches!(
                self.update_state,
                crate::updater::UpdateState::Downloading(_)
            ),
            |root| {
                root.on_action(
                    cx.listener(|this, _: &crate::menu_bar::DownloadUpdate, _, cx| {
                        if !matches!(
                            this.update_state,
                            crate::updater::UpdateState::Downloading(_)
                        ) {
                            this.install_available_update(cx);
                        }
                    }),
                )
            },
        )
        .on_action(
            cx.listener(|this, _: &crate::menu_bar::CloseWindow, window, cx| {
                this.handle_close_window_with_platform(cx.platform_info().is_mac(), window, cx);
            }),
        )
        .on_action(
            cx.listener(|this, _: &ShowShortcuts, window, cx| this.open_shortcuts(window, cx)),
        )
        .on_action(
            cx.listener(|this, _: &OpenDms, window, cx| this.show_nav(NavItem::Dms, window, cx)),
        )
        .on_action(cx.listener(|this, _: &OpenActivity, window, cx| {
            this.show_nav(NavItem::Activity, window, cx)
        }))
        .on_action(cx.listener(|this, _: &OpenDrafts, _, cx| this.open_drafts(cx)))
        .on_action(cx.listener(|this, _: &OpenCatchUp, window, cx| this.open_catchup(window, cx)))
        .on_action(
            cx.listener(|this, _: &OpenChannelBrowser, window, cx| this.open_browser(window, cx)),
        )
        .on_action(
            cx.listener(|this, _: &OpenDownloads, window, cx| this.open_downloads(window, cx)),
        )
        .on_action(
            cx.listener(|this, _: &SetStatus, window, cx| this.open_status_picker(window, cx)),
        )
        .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
            this.search.read(cx).focus_handle(cx).focus(window, cx);
            this.open_search_menu(cx);
        }))
        // Only with somewhere to go, so the menu bar greys out Back / Forward as Slack's does.
        .when(!self.back.is_empty(), |root| {
            root.on_action(
                cx.listener(|this, _: &NavigateBack, window, cx| this.go_back(window, cx)),
            )
        })
        .when(!self.forward.is_empty(), |root| {
            root.on_action(
                cx.listener(|this, _: &NavigateForward, window, cx| this.go_forward(window, cx)),
            )
        })
        .on_action(cx.listener(|this, switch: &SwitchWorkspace, window, cx| {
            this.switch_workspace_at(switch.0, window, cx)
        }))
        .on_action(cx.listener(|this, tab: &SelectConversationTab, _, cx| {
            this.select_conversation_tab(tab.0, cx)
        }))
        .on_action(
            cx.listener(|this, _: &NextWorkspace, window, cx| {
                this.step_workspace(true, window, cx)
            }),
        )
        .on_action(cx.listener(|this, _: &PreviousWorkspace, window, cx| {
            this.step_workspace(false, window, cx)
        }))
        .on_action(
            cx.listener(|this, _: &NewMessage, window, cx| this.open_compose("", window, cx)),
        )
        .on_action(cx.listener(|this, _: &OpenThreads, _, cx| this.open_threads(cx)))
        .on_action(cx.listener(|this, _: &OpenUnreads, window, cx| this.open_unreads(window, cx)))
        .on_action(cx.listener(|this, _: &OpenLater, _, cx| this.open_later(cx)))
        .on_action(cx.listener(|this, _: &OpenFiles, _, cx| this.open_files(cx)))
        .on_action(cx.listener(|this, _: &OpenPeople, _, cx| this.open_directory(cx)))
        .on_action(cx.listener(|this, _: &OpenOwnProfile, _, cx| {
            this.open_profile(this.fixtures.self_user.clone(), cx)
        }))
        .on_action(cx.listener(|this, open: &OpenRecent, _, cx| this.select(open.0.clone(), cx)))
        .on_action(cx.listener(|this, sign_out: &SignOut, _, cx| {
            if let Some(&ix) = this.rail.get(sign_out.0) {
                this.sign_out(ix, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &PreviousConversation, _, cx| {
            this.step_conversation(false, false, cx)
        }))
        .on_action(
            cx.listener(|this, _: &NextConversation, _, cx| {
                this.step_conversation(true, false, cx)
            }),
        )
        .on_action(
            cx.listener(|this, _: &PreviousUnread, _, cx| this.step_conversation(false, true, cx)),
        )
        .on_action(
            cx.listener(|this, _: &NextUnread, _, cx| this.step_conversation(true, true, cx)),
        )
        .on_action(cx.listener(|this, _: &MarkConversationRead, window, cx| {
            if !window.has_active_dialog(cx) {
                if this.page == MainPage::Drafts {
                    if !this.search_menu_open
                        && this.picker.is_none()
                        && this.remind_menu.is_none()
                        && this.image_viewer.is_none()
                        && !this.user_menu_open
                    {
                        this.close_full_column_views(cx);
                        this.sync_window_title(cx);
                        cx.notify();
                    }
                } else {
                    this.mark_open_read(cx);
                }
            }
        }))
        // A focused field passes Esc on when it has nothing to close (the composer's menu,
        // extra cursors): that marks the conversation read too, as in Slack, and Esc still
        // reaches the listeners outside the root (an open dialog's).
        .on_action(cx.listener(|this, _: &InputEscape, window, cx| {
            if !window.has_active_dialog(cx) {
                this.mark_open_read(cx);
            }
            cx.propagate();
        }))
        // Slack's one-key message shortcuts (E, Delete, T/Right, F, P, A, U, M, R), all
        // through the transcript's shared [`MessageAction`] handlers.
        .on_action(cx.listener(|this, _: &FocusEditMessage, window, cx| {
            this.focus_message(MessageAction::Edit, window, cx)
        }))
        .on_action(cx.listener(|this, _: &FocusDeleteMessage, window, cx| {
            this.focus_message(MessageAction::Delete, window, cx)
        }))
        .on_action(cx.listener(|this, _: &FocusReplyInThread, window, cx| {
            this.focus_message(MessageAction::ReplyInThread, window, cx)
        }))
        .on_action(cx.listener(|this, _: &FocusForwardMessage, window, cx| {
            this.focus_message(MessageAction::Forward, window, cx)
        }))
        .on_action(cx.listener(|this, _: &FocusTogglePin, window, cx| {
            this.focus_message(MessageAction::TogglePin, window, cx)
        }))
        .on_action(cx.listener(|this, _: &FocusSaveMessage, window, cx| {
            this.focus_message(MessageAction::SaveForLater, window, cx)
        }))
        .on_action(cx.listener(|this, _: &FocusMarkMessageUnread, window, cx| {
            this.focus_message(MessageAction::MarkUnread, window, cx)
        }))
        .on_action(
            cx.listener(|this, _: &FocusRemindMe, window, cx| this.open_remind_menu(window, cx)),
        )
        .on_action(cx.listener(|this, _: &FocusReact, window, cx| {
            this.focus_message(
                MessageAction::PickReaction(window.mouse_position()),
                window,
                cx,
            )
        }))
        .on_action(
            cx.listener(|this, _: &MarkAllRead, window, cx| this.request_mark_all_read(window, cx)),
        )
        .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.step_zoom(Some(1), cx)))
        .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.step_zoom(Some(-1), cx)))
        .on_action(cx.listener(|this, _: &ActualSize, _, cx| this.step_zoom(None, cx)))
        .on_action(cx.listener(|this, _: &SearchConversation, window, cx| {
            this.search_in_conversation(window, cx)
        }))
        .on_action(cx.listener(|this, _: &ToggleWorkspaceRail, window, cx| {
            this.toggle_workspace_rail(window, cx)
        }))
        .on_action(cx.listener(|this, _: &ToggleRightPane, _, cx| this.toggle_right_pane(cx)))
        .on_action(cx.listener(|this, _: &JumpToUnread, _, cx| this.jump_to_unread(cx)))
        .on_action(cx.listener(|this, _: &OpenHome, _, cx| this.open_home(cx)))
        .on_action(cx.listener(|this, _: &CreateChannelAction, window, cx| {
            this.open_create_channel(window, cx)
        }))
        .on_action(cx.listener(|this, _: &PopOutConversation, window, cx| {
            if this.page == MainPage::Activity && !this.activity_split.is_open() {
                this.pop_out_activity(window, cx);
            } else if this.activity_split_thread_open()
                && let Some((ch, thread_ts)) = this.thread.read(cx).open_thread()
            {
                this.pop_out_thread(ch, thread_ts, window, cx);
            } else {
                let ch = this.channel.clone();
                this.pop_out_conversation(ch, window, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &UnsendLastMessage, window, cx| {
            this.unsend_last_message(window, cx);
        }))
        .on_action(cx.listener(|this, _: &NextNavTab, _, cx| {
            this.sidebar.update(cx, |s, cx| s.cycle_nav(true, cx));
        }))
        .on_action(cx.listener(|this, _: &PrevNavTab, _, cx| {
            this.sidebar.update(cx, |s, cx| s.cycle_nav(false, cx));
        }))
        .on_action(cx.listener(|this, _: &FocusNextPane, window, cx| {
            this.cycle_pane_focus(true, window, cx);
        }))
        .on_action(cx.listener(|this, _: &FocusPrevPane, window, cx| {
            this.cycle_pane_focus(false, window, cx);
        }))
        .on_action(cx.listener(|this, _: &BrowseUp, _, cx| {
            if this.image_viewer.is_some() {
                return;
            }
            if this.page == MainPage::Activity {
                this.activity.update(cx, |a, cx| a.step(false, cx));
            } else if this.page == MainPage::Drafts {
                this.drafts.update(cx, |d, cx| d.step(false, cx));
            } else if this.showing_transcript() {
                this.messages.update(cx, |m, cx| m.step_focus(false, cx));
            }
        }))
        .on_action(cx.listener(|this, _: &BrowseDown, _, cx| {
            if this.image_viewer.is_some() {
                return;
            }
            if this.page == MainPage::Activity {
                this.activity.update(cx, |a, cx| a.step(true, cx));
            } else if this.page == MainPage::Drafts {
                this.drafts.update(cx, |d, cx| d.step(true, cx));
            } else if this.showing_transcript() {
                this.messages.update(cx, |m, cx| m.step_focus(true, cx));
            }
        }))
        .on_action(cx.listener(|this, _: &BrowseOpen, window, cx| {
            if this.image_viewer.is_some() {
                return;
            }
            if this.page == MainPage::Activity {
                this.activity.update(cx, |a, cx| a.open_selected(cx));
            } else if this.page == MainPage::Drafts {
                this.drafts.update(cx, |d, cx| d.open_selected(cx));
            } else if this.showing_transcript() {
                this.focus_message(MessageAction::ReplyInThread, window, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &ExitThread, window, cx| {
            if this.image_viewer.is_some() {
                return;
            }
            if this.activity_split_thread_open() {
                this.close_activity_split_in(window, cx);
            } else if this.right_pane.is_thread() {
                this.close_thread(cx);
                this.focus.focus(window, cx);
                cx.notify();
            }
        }))
        .on_action(cx.listener(|this, _: &JumpToOldest, _, cx| {
            if this.image_viewer.is_some() {
                return;
            }
            if this.showing_transcript() {
                this.messages
                    .update(cx, |m, cx| m.jump(crate::messages::Jump::Beginning, cx));
            }
        }))
        .on_action(cx.listener(|this, _: &JumpToNewest, _, cx| {
            if this.image_viewer.is_some() {
                return;
            }
            if this.showing_transcript() {
                this.messages
                    .update(cx, |m, cx| m.jump(crate::messages::Jump::Recent, cx));
            }
        }))
        .on_action(cx.listener(|this, _: &NextSection, _, cx| {
            if let Some(next) = this.sidebar.read(cx).step_section(&this.channel, true) {
                this.select(next, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &PrevSection, _, cx| {
            if let Some(prev) = this.sidebar.read(cx).step_section(&this.channel, false) {
                this.select(prev, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &ToggleHuddleMute, _, cx| {
            this.toggle_huddle_mute(cx);
        }))
        .on_action(cx.listener(|this, _: &CrossWorkspaceSummary, window, cx| {
            let _ = this.announce_cross_workspace_summary(window, cx);
        }))
        .on_action(cx.listener(|this, _: &ReplayFocusedMessage, window, cx| {
            let _ = this.replay_focused_message(window, cx);
        }))
    }

    fn render_overlays(
        &self,
        root: Stateful<Div>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        root.when(self.user_menu_open, |root| {
            root.child(
                div()
                    .id("user-menu-scrim")
                    .debug_selector(|| "user-menu-scrim".to_owned())
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.user_menu_open = false;
                        this.user_menu.update(cx, |menu, cx| menu.closed(cx));
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("user-menu")
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .absolute()
                    // Where Slack drops it: beside the tab rail's avatar.
                    .bottom(px(24.))
                    .left(px(124.))
                    .child(self.user_menu.clone()),
            )
        })
        .when_some(
            self.picker.as_ref().map(|(_, position)| *position),
            |root, position| {
                // Grow away from the nearest window edges: up from low clicks (composer),
                // leftwards from clicks on the right (hover bars).
                let viewport = window.viewport_size();
                let anchor = match (
                    position.y > viewport.height / 2.,
                    position.x > viewport.width / 2.,
                ) {
                    (true, true) => Anchor::BottomRight,
                    (true, false) => Anchor::BottomLeft,
                    (false, true) => Anchor::TopRight,
                    (false, false) => Anchor::TopLeft,
                };
                root.child(
                    div()
                        .id("emoji-picker-scrim")
                        .debug_selector(|| "emoji-picker-scrim".to_owned())
                        .occlude()
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .on_click(cx.listener(|this, _, window, cx| this.close_picker(window, cx))),
                )
                .child(deferred(
                    anchored()
                        .position(position)
                        .anchor(anchor)
                        .snap_to_window_with_margin(Edges::all(px(8.)))
                        .child(
                            div()
                                .id("emoji-picker-overlay")
                                .occlude()
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .child(self.emoji_picker.clone()),
                        ),
                ))
            },
        )
        .when_some(
            self.remind_menu
                .as_ref()
                .map(|(menu, position, _)| (menu.clone(), *position)),
            |root, (menu, position)| {
                // Slack drops the reminder menu beside the message; the mouse is the
                // nearest fixed point the focused message has.
                root.child(deferred(
                    anchored()
                        .position(position)
                        .anchor(Anchor::TopLeft)
                        .snap_to_window_with_margin(Edges::all(px(8.)))
                        .child(
                            div()
                                .id("remind-menu-overlay")
                                .debug_selector(|| "remind-menu-overlay".to_owned())
                                .occlude()
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .child(menu),
                        ),
                ))
            },
        )
        .when_some(self.profile_hover.card.clone(), |root, trigger| {
            // Slack's member hover card, anchored at its trigger: above one in the
            // lower half of the viewport, below one in the upper half.
            let this = cx.weak_entity();
            let user = trigger.user.clone();
            let actions = hover_card::CardActions {
                open_profile: {
                    let this = this.clone();
                    Rc::new(move |_window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            app.close_hover_card(cx);
                            app.open_profile(user.clone(), cx);
                        });
                    })
                },
                message: {
                    let (this, user) = (this.clone(), trigger.user.clone());
                    Rc::new(move |window, cx| {
                        let _ = this.update(cx, |app, cx| app.message_user(&user, window, cx));
                    })
                },
                set_status: {
                    let this = this.clone();
                    Rc::new(move |window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            app.close_hover_card(cx);
                            app.open_status_picker(window, cx);
                        });
                    })
                },
                hovered: {
                    let this = this.clone();
                    Rc::new(move |inside, _window, cx| {
                        let _ = this.update(cx, |app, cx| app.hover_card_hovered(inside, cx));
                    })
                },
                dismiss: {
                    let this = this.clone();
                    Rc::new(move |_window, cx| {
                        let _ = this.update(cx, |app, cx| app.close_hover_card(cx));
                    })
                },
            };
            let (anchor, position) =
                hover_card::anchor_for(&trigger.anchor, window.viewport_size());
            root.child(deferred(
                anchored()
                    .position(position)
                    .anchor(anchor)
                    .snap_to_window_with_margin(Edges::all(px(8.)))
                    .child(hover_card::card(
                        &self.fixtures,
                        &self.ws.self_state,
                        &trigger.user,
                        &actions,
                        cx,
                    )),
            ))
        })
        .when_some(self.link_hover.card.clone(), |root, trigger| {
            let this = cx.entity().downgrade();
            let actions = hover_card::LinkCardActions {
                open: {
                    let (this, url, handler) =
                        (this.clone(), trigger.url.clone(), trigger.handler.clone());
                    Rc::new(move |window, cx| {
                        let _ = this.update(cx, |app, cx| app.close_link_hover_card(cx));
                        if let Some(handler) = handler.as_ref() {
                            handler(LinkTarget::Url(url.clone()), window, cx);
                        } else {
                            let _ = this.update(cx, |app, cx| {
                                app.open_link(LinkTarget::Url(url.clone()), window, cx);
                            });
                        }
                    })
                },
                copy: {
                    let (this, url) = (this.clone(), trigger.url.clone());
                    Rc::new(move |window, cx| {
                        let _ = this.update(cx, |app, cx| app.close_link_hover_card(cx));
                        actions::copy_url(url.as_ref(), window, cx);
                    })
                },
                hovered: {
                    let this = this.clone();
                    Rc::new(move |inside, _window, cx| {
                        let _ = this.update(cx, |app, cx| app.link_hover_card_hovered(inside, cx));
                    })
                },
                dismiss: {
                    let this = this.clone();
                    Rc::new(move |_window, cx| {
                        let _ = this.update(cx, |app, cx| app.close_link_hover_card(cx));
                    })
                },
            };
            let (anchor, position) = hover_card::link_anchor_for(&trigger.anchor);
            root.child(deferred(
                anchored()
                    .position(position)
                    .anchor(anchor)
                    .snap_to_window_with_margin(Edges::all(px(8.)))
                    .child(hover_card::link_card(&trigger.url, &actions, cx)),
            ))
        })
        .when(self.search_menu_open, |root| {
            let bounds = self.search_menu.read(cx).pill_bounds();
            root.when_some(
                (bounds.size.width > px(0.)).then_some(bounds),
                |root, bounds| {
                    // Slack's search panel: hangs over the pill from its top-left
                    // corner, just as wide, above every pane. A press outside it (and
                    // outside the pill) folds it.
                    root.child(deferred(
                        anchored()
                            .position(bounds.origin)
                            .anchor(Anchor::TopLeft)
                            .snap_to_window_with_margin(Edges::all(px(8.)))
                            .child(
                                div()
                                    .id("search-menu-overlay")
                                    .occlude()
                                    .on_scroll(|_, _, cx| cx.stop_propagation())
                                    .w(bounds.size.width)
                                    .on_mouse_down_out(cx.listener(
                                        |this, event: &MouseDownEvent, window, cx| {
                                            if !this
                                                .search_menu
                                                .read(cx)
                                                .pill_bounds()
                                                .contains(&event.position)
                                            {
                                                this.close_search_menu(window, cx);
                                            }
                                        },
                                    ))
                                    .child(self.search_menu.clone()),
                            ),
                    ))
                },
            )
        })
        .when_some(
            crate::media::active_pip_video(
                self.image_viewer.is_some(),
                window.window_handle().window_id(),
                cx,
            ),
            |root, pip| {
                let chrome = crate::theme::viewer_chrome();
                let fg = crate::theme::media_overlay_foreground();
                let bottom_offset = if self.huddle_dock.is_some() {
                    px(84.)
                } else {
                    px(18.)
                };
                let fid = pip.meta.file_id.clone();
                let fid_play = fid.clone();
                let fid_mute = fid.clone();
                let fid_scrub = fid.clone();
                let fid_expand = fid.clone();
                let expand_meta = pip.meta.clone();
                let expand_meta_stage = pip.meta.clone();
                let fid_expand_stage = fid.clone();
                let jump_target = pip.meta.channel.clone().zip(pip.meta.message_ts.clone());
                let jump_target_btn = jump_target.clone();
                let poster = pip
                    .meta
                    .poster_url
                    .clone()
                    .map(|u| gpui::ImageSource::from(SharedString::from(u)));
                let dur = pip.snapshot.duration_secs;
                let pos = pip.snapshot.position_secs;
                let progress = crate::media::progress_fraction(pos, dur);
                let time_label = if dur > 0.0 {
                    format!(
                        "{} / {}",
                        crate::media::format_video_time(pos),
                        crate::media::format_video_time(dur)
                    )
                } else {
                    crate::media::format_video_time(pos)
                };
                let playing = pip.snapshot.playing;
                let muted = pip.snapshot.muted;
                let loading = pip.snapshot.loading;
                let (pip_w, pip_stage_h) =
                    crate::media::pip_stage_dimensions(pip.snapshot.width, pip.snapshot.height);
                let title = SharedString::from(pip.meta.title.clone());

                root.child(
                    v_flex()
                        .id("video-pip-dock")
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .absolute()
                        .right(px(18.))
                        .bottom(bottom_offset)
                        .w(px(pip_w))
                        .rounded_lg()
                        .overflow_hidden()
                        .bg(chrome.panel)
                        .border_1()
                        .border_color(chrome.border)
                        .shadow(vec![shadow(8., 0.35, 24.)])
                        // Header bar: title (click jumps to message when known) + Expand + Close.
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .px_2()
                                .py_1()
                                .bg(chrome.glass)
                                .border_b_1()
                                .border_color(chrome.border)
                                .child(
                                    h_flex()
                                        .id("video-pip-title")
                                        .debug_selector(|| "video-pip-title".to_owned())
                                        .flex_1()
                                        .min_w_0()
                                        .items_center()
                                        .gap_1()
                                        .when(jump_target.is_some(), |el| {
                                            el.cursor_pointer()
                                                .hover(move |h| h.text_color(chrome.text))
                                        })
                                        .child(
                                            Icon::new(IconName::Video)
                                                .size(px(12.))
                                                .text_color(chrome.text_muted),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(chrome.text)
                                                .child(title),
                                        )
                                        .when_some(jump_target, |el, (ch, ts)| {
                                            el.on_click(cx.listener(move |this, _, _, cx| {
                                                this.close_full_column_views(cx);
                                                this.select(ch.clone(), cx);
                                                this.messages
                                                    .update(cx, |list, cx| list.reveal(&ts, cx));
                                            }))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .flex_none()
                                        .items_center()
                                        .gap_0p5()
                                        .when_some(jump_target_btn, |row, (ch, ts)| {
                                            row.child(
                                                div()
                                                    .id("video-pip-jump")
                                                    .debug_selector(|| "video-pip-jump".to_owned())
                                                    .size(px(22.))
                                                    .rounded_sm()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .cursor_pointer()
                                                    .hover(move |b| b.bg(chrome.button_hover))
                                                    .child(
                                                        Icon::new(IconName::ArrowUpRight)
                                                            .size(px(12.))
                                                            .text_color(chrome.text_muted),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.close_full_column_views(cx);
                                                            this.select(ch.clone(), cx);
                                                            this.messages.update(cx, |list, cx| {
                                                                list.reveal(&ts, cx)
                                                            });
                                                        },
                                                    )),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("video-pip-expand")
                                                .debug_selector(|| "video-pip-expand".to_owned())
                                                .size(px(22.))
                                                .rounded_sm()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .hover(move |b| b.bg(chrome.button_hover))
                                                .child(
                                                    Icon::new(IconName::Maximize2)
                                                        .size(px(12.))
                                                        .text_color(chrome.text),
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        crate::media::stop_inline_video_for_expand(
                                                            &fid_expand,
                                                            window,
                                                            cx,
                                                        );
                                                        let viewer_img =
                                                            ViewerImage::from_inline_video_meta(
                                                                &this.fixtures,
                                                                &expand_meta,
                                                            );
                                                        let ch = expand_meta
                                                            .channel
                                                            .clone()
                                                            .unwrap_or_else(|| {
                                                                this.channel.clone()
                                                            });
                                                        this.open_image_viewer(
                                                            ch,
                                                            Rc::new(vec![viewer_img]),
                                                            0,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .id("video-pip-close")
                                                .debug_selector(|| "video-pip-close".to_owned())
                                                .size(px(22.))
                                                .rounded_sm()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .hover(move |b| b.bg(chrome.button_hover))
                                                .child(
                                                    Icon::new(IconName::X)
                                                        .size(px(12.))
                                                        .text_color(chrome.text_muted),
                                                )
                                                .on_click(|_, window, cx| {
                                                    crate::media::stop_active_inline_video(
                                                        window, cx,
                                                    );
                                                }),
                                        ),
                                ),
                        )
                        // Video surface stage: clicking expands cleanly into ImageViewer.
                        .child(
                            div()
                                .id("video-pip-stage")
                                .debug_selector(|| "video-pip-stage".to_owned())
                                .relative()
                                .w_full()
                                .h(px(pip_stage_h))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    crate::media::stop_inline_video_for_expand(
                                        &fid_expand_stage,
                                        window,
                                        cx,
                                    );
                                    let viewer_img = ViewerImage::from_inline_video_meta(
                                        &this.fixtures,
                                        &expand_meta_stage,
                                    );
                                    let ch = expand_meta_stage
                                        .channel
                                        .clone()
                                        .unwrap_or_else(|| this.channel.clone());
                                    this.open_image_viewer(
                                        ch,
                                        Rc::new(vec![viewer_img]),
                                        0,
                                        window,
                                        cx,
                                    );
                                }))
                                .child(crate::media::render_video_surface(
                                    pip.snapshot.surface,
                                    poster,
                                    px(0.),
                                ))
                                .when(loading, |stage| {
                                    stage.child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded_full()
                                                    .bg(chrome.glass)
                                                    .border_1()
                                                    .border_color(chrome.border)
                                                    .text_xs()
                                                    .text_color(fg)
                                                    .child("Loading\u{2026}"),
                                            ),
                                    )
                                }),
                        )
                        // Compact bottom transport bar: play/pause, scrub bar, time, mute.
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .px_2()
                                .py_1()
                                .bg(chrome.glass)
                                .border_t_1()
                                .border_color(chrome.border)
                                .child(
                                    div()
                                        .id("video-pip-play")
                                        .debug_selector(|| "video-pip-play".to_owned())
                                        .size(px(24.))
                                        .flex_none()
                                        .rounded_sm()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(move |b| b.bg(chrome.button_hover))
                                        .child(
                                            Icon::new(if playing {
                                                IconName::Pause
                                            } else {
                                                IconName::Play
                                            })
                                            .size(px(13.))
                                            .text_color(fg),
                                        )
                                        .on_click(move |_, window, cx| {
                                            crate::media::toggle_inline_video_pause(
                                                &fid_play, window, cx,
                                            );
                                        }),
                                )
                                .child(crate::media::video_scrub_bar(
                                    SharedString::from("video-pip-scrub"),
                                    progress,
                                    dur,
                                    chrome.border,
                                    fg,
                                    move |secs, window, cx| {
                                        crate::media::seek_inline_video(
                                            &fid_scrub, secs, window, cx,
                                        );
                                    },
                                ))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(chrome.text_muted)
                                        .child(time_label),
                                )
                                .child(
                                    div()
                                        .id("video-pip-mute")
                                        .debug_selector(|| "video-pip-mute".to_owned())
                                        .size(px(24.))
                                        .flex_none()
                                        .rounded_sm()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(move |b| b.bg(chrome.button_hover))
                                        .child(
                                            Icon::new(if muted {
                                                IconName::VolumeX
                                            } else {
                                                IconName::Volume2
                                            })
                                            .size(px(13.))
                                            .text_color(fg),
                                        )
                                        .on_click(move |_, window, cx| {
                                            crate::media::toggle_inline_video_mute(
                                                &fid_mute, window, cx,
                                            );
                                        }),
                                ),
                        ),
                )
            },
        )
        .when_some(self.image_viewer.clone(), |root, viewer| {
            // Slack's image viewer: an opaque gray surface covering the window below
            // the title bar; the panel itself renders the viewer.
            root.child(
                div()
                    .id("image-viewer-overlay")
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .absolute()
                    .top(px(40.))
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(viewer),
            )
        })
        .child({
            let perf_app = cx.weak_entity();
            canvas(
                |_, _, _| {},
                move |_, (), _, cx| {
                    crate::perf::finish_frame_paint(|| {
                        let Some(app) = perf_app.upgrade() else {
                            return String::new();
                        };
                        let app = app.read(cx);
                        match app.thread.read(cx).open_thread() {
                            Some((_, thread_ts)) => {
                                format!("channel={} thread_ts={thread_ts}", app.channel)
                            }
                            None => format!("channel={}", app.channel),
                        }
                    });
                },
            )
            .absolute()
            .size_0()
        })
    }
}

impl Render for App {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::begin_frame_render();
        let page = self.page;
        let right_pane = self.right_pane;
        let _perf = crate::perf::RenderTimer::start("App", move || {
            format!("page={page:?} right={right_pane:?}")
        });
        let media_image_cache = {
            let epoch = self.workspace_epoch;
            if let Some(existing) = cx.try_global::<WorkspaceImageCache>() {
                let cache = existing.cache.clone();
                if existing.epoch != epoch {
                    cache.update(cx, |c, cx| c.clear(Some(window), cx));
                    crate::files::clear_snippet_store(cx);
                    cx.global_mut::<WorkspaceImageCache>().epoch = epoch;
                    crate::media::set_default_image_cache(cache.clone(), cx);
                }
                cache
            } else {
                let cache = crate::media::BoundedImageCache::new(
                    crate::media::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                    cx,
                );
                cx.set_global(WorkspaceImageCache {
                    epoch,
                    cache: cache.clone(),
                });
                crate::media::set_default_image_cache(cache.clone(), cx);
                cache
            }
        };
        self.reset_pins_kit_if_stale(cx);
        if self.page != self.window_title_page {
            self.window_title_page = self.page;
            self.sync_window_title_in(window);
        }
        // Leaving Activity unmounts its FocusHandle; hand stranded focus back to the app root so
        // shell shortcuts keep dispatching.
        if self.page != MainPage::Activity
            && self
                .activity
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx)
        {
            self.focus.focus(window, cx);
        }
        // Owned color copies: `cx.theme()` borrows `cx`, so nothing may outlive the
        // statement that reads it across the `cx.listener` calls in the helpers below.
        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        // The chrome (and its corner glow) is painted once here; the title bar and rail are
        // transparent over it.
        let chrome = cx.theme().title_bar;
        let (glow_side, glow) = crate::theme::chrome_glow(cx);

        self.sync_chrome_sidebar(cx);
        let title_bar = self.top_bar.clone().cached(
            gpui::StyleRefinement::default()
                .flex_none()
                .w_full()
                .h(px(40.)),
        );
        let main_column = {
            let conversation = self.fixtures.conversation(&self.channel);
            self.render_main_column(conversation, window, cx)
        };

        // Slack's DM list is wider than its channel sidebar, and each keeps the width it is
        // dragged to: one resizable layout (and so one remembered width) per destination.
        // The Activity page replaces the sidebar's list column.
        let nav = self.sidebar.read(cx).active_nav();
        let (layout, sidebar_width) = match nav {
            NavItem::Dms => ("workspace-dms", DM_LIST_WIDTH),
            NavItem::Activity => ("workspace-activity", SIDEBAR_WIDTH),
            _ => ("workspace", SIDEBAR_WIDTH),
        };
        let dark = cx.theme().mode.is_dark();
        let outline = cx.theme().sidebar_border;
        let side_panel_el = self.render_side_panel(dark, outline, window, cx);
        let side_panel = side_panel_el.is_some();
        // Like Slack, opening the thread / profile / pins panel narrows the conversation,
        // never the sidebar, and resizing the window only resizes the conversation: the
        // sidebar and the side panel are fixed at the widths Slack gives them.
        // Slack draws its own dividers (hairlines in dark mode, shadows in light), so the kit's
        // handle lines stay unpainted; the handles still resize.
        let mut panels = h_resizable(layout).with_handle_appearance(Rc::new(
            |_: &gpui_kit::base::ResizeHandleContext, _: &mut Window, _: &mut gpui::App| {
                Some(div().into_any_element())
            },
        ));
        if nav != NavItem::Activity {
            panels = panels.child(
                resizable_panel()
                    .size(sidebar_width)
                    .size_range(px(288.)..px(728.))
                    .fixed()
                    .child(cached_pane(self.sidebar.clone())),
            );
        }
        // Keep `main_column_body` unrounded and borderless so GPUI Metal submits it to
        // `draw_opaque_quads` and Early-Z culls `chrome_glow` behind the entire main column;
        // the outer workspace panel's `corner_cap`s round the right corners cleanly.
        let main_column_body = div()
            .debug_selector(|| "main-column-opaque-bg".to_owned())
            .relative()
            .size_full()
            .bg(background)
            .on_drop::<gpui::ExternalPaths>(cx.listener(
                |this, paths: &gpui::ExternalPaths, _, cx| {
                    if !paths.paths().is_empty() {
                        this.composer.update(cx, |composer, cx| {
                            composer.attach_paths(paths.paths().to_vec(), cx);
                        });
                    }
                },
            ))
            .drag_over::<gpui::ExternalPaths>(|style, _, _, cx| {
                style.border_2().border_color(cx.theme().link)
            })
            .child(main_column)
            // Light Slack's side panel casts its shadow over the conversation's edge.
            .when(!dark && side_panel, |column| {
                column.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(16.))
                        .bg(crate::theme::panel_shadow_edge()),
                )
            });
        // When `ActivitySplit::Thread` is open, `render_main_column` mounts `main_selection_pane`
        // and `side_selection_pane` as siblings inside the split instead of nesting them here.
        let main_column_el: AnyElement = if self.activity_split_thread_open() {
            main_column_body.into_any_element()
        } else {
            crate::messages::with_selection_pane(self.main_selection_pane, main_column_body)
                .into_any_element()
        };
        let mut panels = panels.child(resizable_panel().child(main_column_el));
        if let Some(pane) = side_panel_el {
            panels = panels.child(
                resizable_panel()
                    .size(FLEXPANE_WIDTH)
                    .size_range(px(340.)..px(720.))
                    .fixed()
                    .child(pane),
            );
        }

        let switcher = self.workspace_switcher.clone().cached(
            gpui::StyleRefinement::default()
                .flex_none()
                .w(px(crate::sidebar::SWITCHER_WIDTH))
                .h_full(),
        );
        let rail = self.tab_rail.clone().cached(
            gpui::StyleRefinement::default()
                .flex_none()
                .w(px(crate::sidebar::TAB_RAIL_WIDTH))
                .h_full(),
        );

        let root = v_flex()
            .id("root")
            .key_context("App")
            .track_focus(&self.focus);
        let root = self
            .bind_root_actions(root, cx)
            .relative()
            .size_full()
            .bg(chrome)
            .text_color(foreground)
            // Window-level capture for hardware mouse Back/Forward buttons (buttons 3 & 4 and
            // swipe-ended events). Registered via `window.on_mouse_event` rather than an element
            // hitbox so it works unconditionally even over `.occlude()` overlays or dialogs.
            .child({
                let nav_app = cx.weak_entity();
                canvas(
                    |_, window, cx| {
                        crate::perf::begin_frame_prepaint();
                        crate::media::inline_video_begin_paint(window, cx)
                    },
                    move |_, paint_epoch, window, cx| {
                        crate::media::inline_video_finish_paint(paint_epoch, window, cx);
                        let nav_app = nav_app.clone();
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            match event.button {
                                MouseButton::Navigate(NavigationDirection::Back) => {
                                    let _ = nav_app.update(cx, |app, cx| app.go_back(window, cx));
                                    cx.stop_propagation();
                                }
                                MouseButton::Navigate(NavigationDirection::Forward) => {
                                    let _ =
                                        nav_app.update(cx, |app, cx| app.go_forward(window, cx));
                                    cx.stop_propagation();
                                }
                                _ => {}
                            }
                        });
                    },
                )
                .absolute()
                .size_0()
            })
            .child(div().absolute().top_0().left_0().size(glow_side).bg(glow))
            .child(title_bar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(
                        {
                            let s = self.preferences.read(cx).settings();
                            s.show_workspace_rail && !s.simplified_layout
                        },
                        |row| row.child(switcher),
                    )
                    // Slack's workspace panel: the tab rail and the tab panel (sidebar,
                    // conversation, side panel) in one rounded card inset from the window's
                    // right and bottom edges, crisply outlined without a full-viewport blurred
                    // shadow so light mode never stalls Metal `nextDrawable` during 120Hz scroll.
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .mr_1()
                            .mb_1()
                            .rounded(px(PANEL_RADIUS))
                            .when(!dark, |panel| panel.border_1().border_color(outline))
                            .child(rail)
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .rounded_tr(px(PANEL_RADIUS))
                                    .rounded_br(px(PANEL_RADIUS))
                                    .overflow_hidden()
                                    .when(dark, |panel| panel.border_1().border_color(outline))
                                    .child(panels)
                                    .when_some(self.huddle_invite.clone(), |panel, banner| {
                                        panel.child(
                                            div()
                                                .id("huddle-invite-float")
                                                .occlude()
                                                .absolute()
                                                .top_4()
                                                .right_4()
                                                .child(banner),
                                        )
                                    })
                                    // Always cap the right corners over the square opaque main
                                    // column or side panel so GPUI's rectangular clip keeps crisp
                                    // rounded workspace corners while preserving Early-Z culling.
                                    .children(corner_cap(true, chrome, dark.then_some(outline)))
                                    .children(corner_cap(false, chrome, dark.then_some(outline))),
                            ),
                    ),
            )
            // Official Slack full-width bottom huddle strip spanning across the main window.
            .when_some(self.huddle_dock.clone(), |root, dock| {
                root.child(div().flex_none().w_full().px_1().pb_1().child(dock))
            });
        crate::perf::capture_scroll_activity(
            div()
                .image_cache(media_image_cache)
                .size_full()
                .child(self.render_overlays(root, window, cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui::{self, Bounds, TestAppContext, VisualTestContext};
    use std::cell::{Cell, RefCell};

    /// Intercepts `cx.quit()` inside headless `TestAppContext`, where `TestPlatform::quit` panics
    /// with `not implemented`.
    pub(super) struct CloseWindowQuitHook(pub(super) Rc<Cell<bool>>);
    impl gpui::Global for CloseWindowQuitHook {}

    /// A pane wrapped so a test can count how often GPUI rebuilt its subtree: the host caches
    /// this view (through [`cached_pane`], as the root does) and the real pane renders inside it,
    /// so `renders` is exactly the number of frames the pane's subtree was laid out again.
    struct Counted<V: Render> {
        pane: Entity<V>,
        renders: Rc<Cell<u32>>,
        bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    }

    impl<V: Render> Counted<V> {
        fn new(pane: Entity<V>, cx: &mut gpui::App) -> Entity<Self> {
            cx.new(|_| Self {
                pane,
                renders: Rc::default(),
                bounds: Rc::default(),
            })
        }

        fn renders(&self) -> u32 {
            self.renders.get()
        }

        fn bounds(&self) -> Bounds<Pixels> {
            self.bounds.borrow().expect("the pane painted")
        }
    }

    impl<V: Render> Render for Counted<V> {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let bounds = self.bounds.clone();
            div().size_full().relative().child(self.pane.clone()).child(
                canvas(
                    move |painted, _, _| *bounds.borrow_mut() = Some(painted),
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
        }
    }

    /// The root's pane composition in miniature: the inline-video paint bookkeeping the root
    /// keeps, the sidebar in its resizable panel and the transcript in the column the composer
    /// would sit under.
    struct Layout {
        sidebar: Entity<Counted<crate::sidebar::Sidebar>>,
        messages: Entity<Counted<crate::messages::MessageList>>,
        channel: ChannelId,
    }

    impl Render for Layout {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let panels = h_resizable("layout")
                .child(
                    resizable_panel()
                        .size(SIDEBAR_WIDTH)
                        .size_range(px(288.)..px(728.))
                        .fixed()
                        .child(cached_pane(self.sidebar.clone())),
                )
                .child(
                    resizable_panel().child(
                        v_flex()
                            .size_full()
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .child(media_pane(self.messages.clone(), cx)),
                            )
                            .child(div().flex_none().h(px(80.)).child("composer")),
                    ),
                );
            div()
                .relative()
                .size_full()
                .child(
                    canvas(
                        |_, window, cx| crate::media::inline_video_begin_paint(window, cx),
                        |_, epoch, window, cx| {
                            crate::media::inline_video_finish_paint(epoch, window, cx)
                        },
                    )
                    .absolute()
                    .size_0(),
                )
                .child(panels)
        }
    }

    #[gpui::test]
    fn cached_panes_rerender_only_when_their_own_data_changes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let channel = fixtures.channels[0].id.clone();
        let selected = fixtures.channels[1].id.clone();
        let ch = channel.clone();
        let (layout, cx) = cx.add_window_view(|window, cx| {
            let sidebar = crate::sidebar::Sidebar::new(fixtures.clone(), selected, window, cx);
            let messages =
                crate::messages::MessageList::new(fixtures.clone(), ch.clone(), window, cx);
            let sidebar = Counted::new(sidebar, cx);
            let messages = Counted::new(messages, cx);
            Layout {
                sidebar,
                messages,
                channel: ch,
            }
        });
        let (sidebar, messages) =
            layout.read_with(cx, |l, _| (l.sidebar.clone(), l.messages.clone()));
        let draw = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            })
        };
        let counts = |cx: &mut VisualTestContext| {
            (
                sidebar.read_with(cx, |s, _| s.renders()),
                messages.read_with(cx, |m, _| m.renders()),
            )
        };

        // Both panes paint once and fill the space the root gives them.
        draw(cx);
        assert_eq!(counts(cx), (1, 1));
        let sidebar_bounds = sidebar.read_with(cx, |s, _| s.bounds());
        let message_bounds = messages.read_with(cx, |m, _| m.bounds());
        assert_eq!(sidebar_bounds.size.width, SIDEBAR_WIDTH);
        assert!(sidebar_bounds.size.height > px(0.));
        assert_eq!(message_bounds.origin.x, SIDEBAR_WIDTH);
        assert!(message_bounds.size.height > px(0.));

        // A frame nothing caused (a hover elsewhere, a clock tick) reuses both subtrees.
        layout.update(cx, |_, cx| cx.notify());
        draw(cx);
        assert_eq!(counts(cx), (1, 1));

        // A message arriving rebuilds the transcript, not the sidebar.
        let ts = Ts::from("1700000500.000100");
        let channel = layout.read_with(cx, |l, _| l.channel.clone());
        messages
            .read_with(cx, |m, _| m.pane.clone())
            .update(cx, |list, cx| {
                list.append(
                    channel,
                    Message {
                        ts,
                        user: Some(fixtures.self_user.clone()),
                        text: "cached?".to_owned(),
                        ..Default::default()
                    },
                    cx,
                )
            });
        draw(cx);
        assert_eq!(counts(cx), (1, 2));

        // A sidebar count changing rebuilds the sidebar, not the transcript.
        sidebar
            .read_with(cx, |s, _| s.pane.clone())
            .update(cx, |s, cx| s.set_draft_count(3, cx));
        draw(cx);
        assert_eq!(counts(cx), (2, 2));

        // While a clip is loaded the panes that can show its card render with every frame: the
        // card shows each new frame and its viewport probe decides the mini-player. The
        // sidebar stays cached.
        cx.update(|_, cx| {
            crate::media::seed_inline_video_for_test(
                crate::media::InlineVideoMeta {
                    file_id: "F_CACHED".into(),
                    ..Default::default()
                },
                true,
                true,
                cx,
            )
        });
        draw(cx);
        draw(cx);
        assert_eq!(counts(cx), (2, 4));

        // Once it stops, the transcript is cached again.
        cx.update(crate::media::stop_active_inline_video);
        draw(cx);
        let settled = counts(cx);
        draw(cx);
        assert_eq!(counts(cx), settled);
    }

    #[gpui::test]
    fn cached_chrome_views_skip_rerender_on_message_list_scroll_and_invalidate_on_own_changes(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = mounted
            .borrow_mut()
            .take()
            .expect("the root view mounted App");
        vcx.run_until_parked();

        let draw = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };
        let counts = |vcx: &mut VisualTestContext| {
            vcx.read(|cx| {
                let a = app.read(cx);
                (
                    a.top_bar.read(cx).renders(),
                    a.tab_rail.read(cx).renders(),
                    a.workspace_switcher.read(cx).renders(),
                    a.channel_chrome.read(cx).renders(),
                )
            })
        };

        // Settle initial two-pass scroll-handle measurement so every view starts clean.
        draw(vcx);
        draw(vcx);
        vcx.run_until_parked();
        draw(vcx);
        let base = counts(vcx);
        assert!(
            base.0 > 0 && base.1 > 0 && base.2 > 0 && base.3 > 0,
            "all four chrome views must render initially: {base:?}"
        );

        // 1. Notifying MessageList (simulating scroll ticks) causes 0 re-renders of all 4
        //    cached chrome views.
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let messages = app.read(cx).messages.clone();
                messages.update(cx, |_, cx| cx.notify());
                let _ = window.draw(cx);
            });
        }
        assert_eq!(
            counts(vcx),
            base,
            "MessageList scroll ticks must cause 0 re-renders of TopBarView, TabRailView, WorkspaceSwitcherView, and ChannelChromeView"
        );

        // 2. Updating the search input invalidates TopBarView only.
        let before = counts(vcx);
        vcx.update(|window, cx| {
            let search = app.read(cx).search.clone();
            search.update(cx, |input, cx| input.set_value("deploy", window, cx));
            let _ = window.draw(cx);
        });
        let after = counts(vcx);
        assert!(
            after.0 > before.0,
            "search input update must re-render TopBarView: before={before:?} after={after:?}"
        );
        assert_eq!(
            (after.1, after.2, after.3),
            (before.1, before.2, before.3),
            "search input update must not re-render rail or channel chrome: before={before:?} after={after:?}"
        );

        // 3. Notifying preferences directly invalidates TopBarView only; enabling
        //    `stealth_mode` re-renders TopBarView and paints the stealth pill.
        let before = counts(vcx);
        vcx.update(|window, cx| {
            let prefs = app.read(cx).preferences.clone();
            prefs.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
        });
        let after = counts(vcx);
        assert!(
            after.0 > before.0,
            "preferences notify must re-render TopBarView: before={before:?} after={after:?}"
        );
        assert_eq!(
            (after.1, after.2, after.3),
            (before.1, before.2, before.3),
            "preferences notify must not re-render rail or channel chrome: before={before:?} after={after:?}"
        );

        let before = counts(vcx);
        vcx.update(|window, cx| {
            let prefs = app.read(cx).preferences.clone();
            prefs.update(cx, |p, cx| p.set_stealth_mode(true, cx));
            let _ = window.draw(cx);
        });
        let after = counts(vcx);
        assert!(
            after.0 > before.0,
            "stealth_mode toggle must re-render TopBarView: before={before:?} after={after:?}"
        );
        assert!(
            vcx.debug_bounds("stealth-mode-pill").is_some(),
            "TopBarView must render stealth-mode-pill once stealth_mode is enabled"
        );

        // 4. Updating Sidebar (star toggle) invalidates TabRailView, WorkspaceSwitcherView,
        //    and ChannelChromeView without re-rendering TopBarView.
        let before = counts(vcx);
        vcx.update(|window, cx| {
            let (sidebar, ch) = {
                let a = app.read(cx);
                (a.sidebar.clone(), a.channel.clone())
            };
            sidebar.update(cx, |s, cx| s.toggle_star(ch, cx));
            let _ = window.draw(cx);
        });
        let after = counts(vcx);
        assert_eq!(
            after.0, before.0,
            "sidebar star toggle must not re-render TopBarView: before={before:?} after={after:?}"
        );
        assert!(
            after.1 > before.1 && after.2 > before.2 && after.3 > before.3,
            "sidebar star toggle must re-render TabRailView, WorkspaceSwitcherView, and ChannelChromeView: before={before:?} after={after:?}"
        );

        // 5. Updating App directly invalidates TopBarView and ChannelChromeView without
        //    re-rendering TabRailView or WorkspaceSwitcherView.
        let before = counts(vcx);
        vcx.update(|window, cx| {
            app.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
        });
        let after = counts(vcx);
        assert!(
            after.0 > before.0 && after.3 > before.3,
            "App notify must re-render TopBarView and ChannelChromeView: before={before:?} after={after:?}"
        );
        assert_eq!(
            (after.1, after.2),
            (before.1, before.2),
            "App notify must not re-render TabRailView or WorkspaceSwitcherView: before={before:?} after={after:?}"
        );

        // 6. Switching workspaces re-binds sidebar observers to the incoming workspace's Sidebar.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| a.switch_workspace(1, window, cx));
            let _ = window.draw(cx);
        });
        draw(vcx);
        let before = counts(vcx);
        vcx.update(|window, cx| {
            let (sidebar, ch) = {
                let a = app.read(cx);
                (a.sidebar.clone(), a.channel.clone())
            };
            sidebar.update(cx, |s, cx| s.toggle_star(ch, cx));
            let _ = window.draw(cx);
        });
        let after = counts(vcx);
        assert!(
            after.1 > before.1 && after.2 > before.2 && after.3 > before.3,
            "after workspace switch, new Sidebar updates must invalidate rail and channel chrome: before={before:?} after={after:?}"
        );
    }

    #[gpui::test]
    fn early_z_opaque_quads_cover_main_column_side_panel_and_sidebar(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let fx = crate::fixtures::load();
        let (thread_ch, thread_root) = fx
            .threads
            .keys()
            .next()
            .cloned()
            .expect("fixture workspace must contain a thread");
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = mounted
            .borrow_mut()
            .take()
            .expect("the root view mounted App");
        vcx.run_until_parked();
        vcx.simulate_resize(gpui::size(px(1440.), px(900.)));

        let modes = [
            ("Light + None", SlackTheme::Light, RightPane::None),
            ("Light + Thread", SlackTheme::Light, RightPane::Thread),
            ("Dark + None", SlackTheme::Dark, RightPane::None),
            ("Dark + Thread", SlackTheme::Dark, RightPane::Thread),
        ];

        for (label, theme_mode, pane) in modes {
            vcx.update(|window, cx| {
                theme::activate(theme_mode, cx);
                app.update(cx, |a, cx| match pane {
                    RightPane::None => {
                        a.set_right_pane(RightPane::None, cx);
                        cx.notify();
                    }
                    RightPane::Thread => {
                        a.open_thread(thread_ch.clone(), thread_root.clone(), cx);
                    }
                    other => {
                        a.set_right_pane(other, cx);
                        cx.notify();
                    }
                });
                window.refresh();
                let _ = window.draw(cx);
            });

            let (scale, quads) =
                vcx.update(|window, _| (window.scale_factor(), window.painted_quads()));
            let mut selectors = vec!["main-column-opaque-bg", "sidebar-opaque-bg"];
            if pane.is_open() {
                selectors.push("side-panel-opaque-bg");
            }

            for selector in selectors {
                let bounds = vcx
                    .debug_bounds(selector)
                    .unwrap_or_else(|| panic!("{selector} must be painted in {label}"));
                assert!(
                    bounds.size.width > px(0.) && bounds.size.height > px(0.),
                    "{selector} must have non-zero bounds in {label}: {bounds:?}"
                );
                let expected = bounds.scale(scale);
                let has_early_z_quad = quads.iter().any(|q| {
                    let opaque = q.background.as_solid().is_some_and(|c| c.a >= 1.0);
                    let unrounded = q.corner_radii.top_left.as_f32() == 0.0
                        && q.corner_radii.top_right.as_f32() == 0.0
                        && q.corner_radii.bottom_right.as_f32() == 0.0
                        && q.corner_radii.bottom_left.as_f32() == 0.0;
                    let borderless = q.border_widths.top.as_f32() == 0.0
                        && q.border_widths.right.as_f32() == 0.0
                        && q.border_widths.bottom.as_f32() == 0.0
                        && q.border_widths.left.as_f32() == 0.0;
                    if !(opaque && unrounded && borderless) {
                        return false;
                    }
                    let visible = q.bounds.intersect(&q.content_mask.bounds);
                    (visible.left().as_f32() - expected.left().as_f32()).abs() <= 1.0
                        && (visible.top().as_f32() - expected.top().as_f32()).abs() <= 1.0
                        && (visible.right().as_f32() - expected.right().as_f32()).abs() <= 1.0
                        && (visible.bottom().as_f32() - expected.bottom().as_f32()).abs() <= 1.0
                });
                assert!(
                    has_early_z_quad,
                    "{selector} in {label} must have an opaque, unrounded, borderless Early-Z quad matching scaled bounds {expected:?}"
                );
            }
        }
    }

    /// What a frame of the real root costs over the sample workspace: one drawn because the
    /// root was notified (a click or a hover outside the panes), and the media tick frames
    /// while a clip plays, a full refresh against a root notification. Run with
    /// `cargo test -p slackless-gui benchmark_root_frame -- --ignored --nocapture`.
    #[gpui::test]
    #[ignore = "benchmark: prints frame durations"]
    fn benchmark_root_frame_durations(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = mounted
            .borrow_mut()
            .take()
            .expect("the root view mounted App");
        cx.run_until_parked();
        const FRAMES: u32 = 200;
        let measure = |cx: &mut VisualTestContext, label: &str, refresh: bool| {
            let mut frames: Vec<Duration> = (0..FRAMES)
                .map(|_| {
                    cx.update(|window, cx| {
                        if refresh {
                            window.refresh();
                        } else {
                            app.update(cx, |_, cx| cx.notify());
                        }
                        let start = Instant::now();
                        let _ = window.draw(cx);
                        start.elapsed()
                    })
                })
                .collect();
            frames.sort_unstable();
            let mean = frames.iter().sum::<Duration>() / FRAMES;
            eprintln!(
                "frame duration {label}: mean {mean:?}, median {:?}",
                frames[frames.len() / 2]
            );
        };
        measure(cx, "warm-up", true);
        measure(cx, "root notified, no clip", false);
        cx.update(|_, cx| {
            crate::media::seed_inline_video_for_test(
                crate::media::InlineVideoMeta {
                    file_id: "F_BENCH".into(),
                    ..Default::default()
                },
                false,
                true,
                cx,
            )
        });
        measure(cx, "clip loaded, window refreshed (the old tick)", true);
        measure(cx, "clip loaded, root notified (the new tick)", false);
    }

    #[gpui::test]
    fn global_banners_render_across_non_channel_views(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = mounted
            .borrow_mut()
            .take()
            .expect("the root view mounted App");
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.update_state = crate::updater::UpdateState::Checking;
                a.ws.connection = Some(slackless_core::rtm::ConnectionState::Reconnecting {
                    attempt: 2,
                    delay: Duration::from_secs(3),
                    reason: "socket closed".into(),
                });
                a.ws.failed_mutations = vec![slackless_core::FailedMutation {
                    id: 7,
                    summary: "Send message".into(),
                    error: "rate_limited".into(),
                }];
                cx.notify();
            });
        });

        let cases = [
            (
                "Activity (Closed)",
                MainPage::Activity,
                ActivitySplit::Closed,
            ),
            (
                "Activity (Channel split)",
                MainPage::Activity,
                ActivitySplit::Channel,
            ),
            (
                "Activity (Thread split)",
                MainPage::Activity,
                ActivitySplit::Thread,
            ),
            ("Search", MainPage::Search, ActivitySplit::Closed),
            ("Unreads", MainPage::Unreads, ActivitySplit::Closed),
            ("Channel", MainPage::Channel, ActivitySplit::Closed),
        ];
        for (label, page, split) in cases {
            vcx.update(|window, cx| {
                app.update(cx, |a, cx| {
                    a.page = page;
                    a.activity_split = split;
                    cx.notify();
                });
                let _ = window.draw(cx);
            });
            for selector in [
                "update-banner-checking",
                "connection-banner",
                "failed-mutations-banner",
            ] {
                let bounds = vcx
                    .debug_bounds(selector)
                    .unwrap_or_else(|| panic!("{selector} must render on {label}"));
                assert!(
                    bounds.size.width > px(0.) && bounds.size.height > px(0.),
                    "{selector} must have non-zero bounds on {label}: {bounds:?}"
                );
            }
        }
    }

    #[gpui::test]
    fn close_window_non_hide_tears_down_huddle_quits_and_removes_window(cx: &mut TestAppContext) {
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{TeamId, User};
        use std::sync::Mutex;

        let quit_fired = Rc::new(Cell::new(false));
        let quit_hook = quit_fired.clone();
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            cx.set_global(CloseWindowQuitHook(quit_hook));
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let team_id = TeamId::from("T0CLOSE");
        let ch = ChannelId::from("C0CLOSE");
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "Close Co".into(),
                    domain: "closeco".into(),
                    ..Default::default()
                },
            )
            .expect("upsert team");
        store
            .upsert_conversation(
                &team_id,
                &Conversation {
                    id: ch.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("upsert channel");
        store
            .upsert_users(
                &team_id,
                &[User {
                    id: UserId::from("U0ME"),
                    name: "me".into(),
                    real_name: Some("Me".into()),
                    ..Default::default()
                }],
            )
            .expect("upsert users");
        let shared: SharedStore = Arc::new(Mutex::new(store));
        let session = Session {
            team_id,
            user_id: UserId::from("U0ME"),
            workspace_url: "https://closeco.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, core) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = mounted
            .borrow_mut()
            .take()
            .expect("the root view mounted App");
        vcx.run_until_parked();
        let _ = core.drain_commands();

        let win_handle = vcx.update(|window, _| window.window_handle());

        // Seed an active huddle and disable close_to_tray.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.close_to_tray = false;
                    prefs.load_settings(s, window, cx);
                });
                a.huddle_owner = Some(0);
                a.huddle_session = Some(slackless_core::huddle::HuddleSessionSnapshot {
                    phase: slackless_core::huddle::HuddlePhase::Connected,
                    channel: ch.clone(),
                    call_id: "R0CLOSE".into(),
                    ..Default::default()
                });
            });
        });

        // 1. Hide path (macOS): must keep the huddle alive, skip quit, and keep the window open.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.handle_close_window_with_platform(true, window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(!quit_fired.get(), "hide path must not call cx.quit()");
        assert!(
            core.drain_commands().is_empty(),
            "hide path must not leave an active huddle"
        );
        vcx.read(|cx| {
            assert!(app.read(cx).huddle_session.is_some());
            assert!(cx.windows().contains(&win_handle));
        });

        // 2. Non-hide path (non-macOS with close_to_tray = false): must leave the active huddle,
        //    call cx.quit(), and remove the main window.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.handle_close_window_with_platform(false, window, cx);
            });
        });
        vcx.run_until_parked();
        let _ = vcx;

        assert!(
            quit_fired.get(),
            "CloseWindow non-hide path must call cx.quit()"
        );
        let cmds = core.drain_commands();
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, Command::Huddle(HuddleCommand::Leave))),
            "CloseWindow non-hide path must send HuddleCommand::Leave for active huddle, got {cmds:?}"
        );
        assert!(
            cx.update(|cx| app.read(cx).huddle_session.is_none()),
            "CloseWindow non-hide path must clear huddle_session"
        );
        assert!(
            !cx.update(|cx| cx.windows().contains(&win_handle)),
            "CloseWindow non-hide path must remove the main window"
        );
    }

    #[gpui::test]
    fn drafts_root_keybindings_navigate_open_and_close(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let ch0 = fixtures.channels[0].id.clone();
        let ch1 = fixtures.channels[1].id.clone();
        let ch2 = fixtures.channels[2].id.clone();
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(fixtures, CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            gpui_kit::base::Root::new(app, window, cx)
        });
        let app = mounted
            .borrow_mut()
            .take()
            .expect("the root view mounted App");
        vcx.run_until_parked();

        // Seed drafts on ch2 (row 1) and ch1 (row 0) while viewing ch0, then open Drafts.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.select(ch0.clone(), cx);
                a.drafts.update(cx, |d, cx| {
                    d.set_draft(
                        Entry {
                            id: None,
                            workspace: 0,
                            channel: ch2.clone(),
                            thread_ts: None,
                            label: "# second".into(),
                            text: "draft for ch2".into(),
                            at: 100,
                        },
                        cx,
                    );
                    d.set_draft(
                        Entry {
                            id: None,
                            workspace: 0,
                            channel: ch1.clone(),
                            thread_ts: None,
                            label: "# first".into(),
                            text: "draft for ch1".into(),
                            at: 200,
                        },
                        cx,
                    );
                });
                a.open_drafts(cx);
            });
            let _ = window.draw(cx);
        });

        vcx.read(|cx| {
            assert_eq!(app.read(cx).page, MainPage::Drafts);
            assert_eq!(app.read(cx).drafts.read(cx).selected_index(), None);
        });

        // Root `BrowseDown` / `BrowseUp` steer DraftsView selection while App owns focus.
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(app.read(cx).drafts.read(cx).selected_index(), Some(0)));

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(app.read(cx).drafts.read(cx).selected_index(), Some(1)));

        vcx.simulate_keystrokes("up");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(app.read(cx).drafts.read(cx).selected_index(), Some(0)));

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(app.read(cx).drafts.read(cx).selected_index(), Some(1)));

        // Root `BrowseOpen` (Enter) opens row 1 (ch2) and returns to MainPage::Channel.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert_eq!(a.channel, ch2);
        });

        // Re-open Drafts with ch2 marked unread; root Escape closes Drafts without marking ch2 read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.apply_local_mark_unread(&ch2, Ts::from("0"), cx);
                a.open_drafts(cx);
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Drafts);
            assert!(a.ws.explicit_unread.contains(&ch2));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert_eq!(a.channel, ch2);
            assert!(
                a.ws.explicit_unread.contains(&ch2),
                "Escape while viewing Drafts must close Drafts without marking the underlying channel read"
            );
        });

        // Pressing Escape again now that the channel transcript is visible marks ch2 read.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert!(
                !app.read(cx).ws.explicit_unread.contains(&ch2),
                "Escape on MainPage::Channel should still mark the open conversation read"
            );
        });
    }

    #[gpui::test]
    fn pins_block_kit_global_isolates_multiple_apps_resets_per_epoch_and_cleans_up_on_release(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let fixtures_a = Arc::new(crate::fixtures::load());
        let fixtures_b = Arc::new(crate::fixtures::load());

        let mounted_a = Rc::new(RefCell::new(None));
        let slot_a = mounted_a.clone();
        let (root_a, win_a) = {
            let (root, vcx) = cx.add_window_view(move |window, cx| {
                let app = App::new(fixtures_a, CoreBridge::offline(), window, cx);
                *slot_a.borrow_mut() = Some(app.clone());
                gpui_kit::base::Root::new(app, window, cx)
            });
            let win = vcx.update(|window, _| window.window_handle());
            (root, win)
        };
        let app_a = mounted_a.borrow_mut().take().expect("window A mounted App");
        let id_a = app_a.entity_id();

        let mounted_b = Rc::new(RefCell::new(None));
        let slot_b = mounted_b.clone();
        let (_root_b, _win_b) = {
            let (root, vcx) = cx.add_window_view(move |window, cx| {
                let app = App::new(fixtures_b, CoreBridge::offline(), window, cx);
                *slot_b.borrow_mut() = Some(app.clone());
                gpui_kit::base::Root::new(app, window, cx)
            });
            let win = vcx.update(|window, _| window.window_handle());
            (root, win)
        };
        let app_b = mounted_b.borrow_mut().take().expect("window B mounted App");
        let id_b = app_b.entity_id();
        assert_ne!(id_a, id_b);

        // 1. Both Apps get distinct BlockKitState entries without clobbering each other.
        let (kit_a, kit_b) = cx.update(|cx| {
            let ka = app_a.update(cx, |a, cx| a.pins_kit(cx));
            let kb = app_b.update(cx, |b, cx| b.pins_kit(cx));
            (ka, kb)
        });
        assert_ne!(kit_a.entity_id(), kit_b.entity_id());
        cx.read(|cx| {
            let store = cx
                .try_global::<PinsBlockKitGlobal>()
                .expect("PinsBlockKitGlobal initialized");
            assert!(store.entries.contains_key(&id_a));
            assert!(store.entries.contains_key(&id_b));
        });

        // 2. Mutations on App A and App B remain strictly isolated.
        cx.update(|cx| {
            app_a.update(cx, |a, cx| {
                a.set_pins_call_info(
                    "R0A".into(),
                    slackless_core::api::CallInfo {
                        id: "R0A".into(),
                        title: Some("App A Call".into()),
                        ..Default::default()
                    },
                    cx,
                );
            });
            app_b.update(cx, |b, cx| {
                b.set_pins_call_info(
                    "R0B".into(),
                    slackless_core::api::CallInfo {
                        id: "R0B".into(),
                        title: Some("App B Call".into()),
                        ..Default::default()
                    },
                    cx,
                );
            });
        });
        cx.read(|cx| {
            assert!(kit_a.read(cx).call_info("R0A").is_some());
            assert!(kit_a.read(cx).call_info("R0B").is_none());
            assert!(kit_b.read(cx).call_info("R0B").is_some());
            assert!(kit_b.read(cx).call_info("R0A").is_none());
        });

        // 3. Advancing workspace_epoch on App A resets App A's kit on render without touching App B.
        cx.update(|cx| {
            app_a.update(cx, |a, cx| {
                a.workspace_epoch = a.workspace_epoch.wrapping_add(1);
                cx.notify();
            });
        });
        let _ = cx.update_window(win_a, |_, window, cx| {
            let _ = window.draw(cx);
        });
        cx.read(|cx| {
            assert!(
                kit_a.read(cx).call_info("R0A").is_none(),
                "workspace_epoch advance on App A must clear App A's pins BlockKitState"
            );
            assert!(
                kit_b.read(cx).call_info("R0B").is_some(),
                "workspace_epoch advance on App A must NOT affect App B's pins BlockKitState"
            );
        });

        // 4. Releasing App A cleans up its PinsBlockKitGlobal entry via on_release while keeping App B.
        let _ = cx.update_window(win_a, |_, window, _| {
            window.remove_window();
        });
        drop(root_a);
        drop(app_a);
        cx.update(|_| {});
        cx.run_until_parked();
        cx.read(|cx| {
            let store = cx
                .try_global::<PinsBlockKitGlobal>()
                .expect("PinsBlockKitGlobal still present for App B");
            assert!(
                !store.entries.contains_key(&id_a),
                "releasing App A must remove its PinsBlockKitGlobal entry"
            );
            assert!(
                store.entries.contains_key(&id_b),
                "releasing App A must keep App B's PinsBlockKitGlobal entry"
            );
            assert!(kit_b.read(cx).call_info("R0B").is_some());
        });
    }
}
