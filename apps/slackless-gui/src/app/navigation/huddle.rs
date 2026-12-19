//! Native huddle lifecycle, dock/floating panel, audio/video toggles, and invites.

use super::super::*;

impl App {
    /// Whether the workspace running the current huddle (or the active workspace when none runs)
    /// is a local fixture/sample workspace.
    pub(in crate::app) fn huddle_owner_is_sample(&self, cx: &gpui_kit::gpui::App) -> bool {
        if let Some(state) = &self.huddle_state {
            return state.read(cx).fixtures().sample;
        }
        self.huddle_owner
            .and_then(|owner| self.workspace_fixtures(owner))
            .map_or(self.fixtures.sample, |f| f.sample)
    }

    /// Update `self_in_huddle` on the active sidebar and every parked workspace sidebar so the
    /// rail headphones badge stays consistent across workspace switches.
    fn sync_all_sidebars_in_huddle(&self, in_huddle: bool, cx: &mut Context<Self>) {
        self.sidebar
            .update(cx, |s, cx| s.set_self_in_huddle(in_huddle, cx));
        for slot in &self.slots {
            if let Some(parked) = &slot.parked {
                parked
                    .views
                    .sidebar
                    .update(cx, |s, cx| s.set_self_in_huddle(in_huddle, cx));
            }
        }
    }

    /// Send a huddle command to the core of the workspace running the huddle (the shown one
    /// while none runs).
    pub(in crate::app) fn send_huddle(&self, command: impl Into<Command>) {
        let owner = self.huddle_owner.unwrap_or(self.workspace);
        if let Some(bridge) = self.workspace_bridge(owner) {
            bridge.send(command);
        }
    }

    /// Who is in which huddle in the workspace in slot `ix`, as its core last reported.
    pub(in crate::app) fn huddle_rooms(&self, ix: usize) -> &HashMap<ChannelId, Vec<UserId>> {
        if ix == self.workspace {
            &self.ws.active_huddles
        } else {
            &self.slots[ix].state.active_huddles
        }
    }

    /// Slack's huddle link for the open conversation (its web client runs the call).
    pub(in crate::app) fn huddle_link(&self) -> String {
        crate::huddle_video::huddle_browser_url(&self.fixtures, &self.channel, None)
    }

    /// The header's huddle button: [`Self::start_huddle_in`] the open conversation.
    pub(in crate::app) fn start_huddle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_huddle_in(self.channel.clone(), window, cx);
    }

    /// Toggle the sample huddle dock in sample mode, or start / join a native Chime audio
    /// huddle in `channel` in live workspaces (with a confirmation warning on channels with
    /// 150+ members, `F-COLLAB-055`).
    pub(in crate::app) fn start_huddle_in(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_fixture_huddle_channel = self.fixtures.sample
            && huddle_state::fixture_huddle(&self.fixtures).is_some_and(|h| h.channel == channel);
        if is_fixture_huddle_channel {
            let active_here = self
                .huddle_session
                .as_ref()
                .is_some_and(|s| s.channel == channel);
            if !active_here {
                let settings = self.preferences.read(cx).settings();
                let huddle_link =
                    crate::huddle_video::huddle_browser_url(&self.fixtures, &channel, None);
                let snap = slackless_core::huddle::HuddleSessionSnapshot {
                    phase: slackless_core::huddle::HuddlePhase::Connected,
                    channel,
                    call_id: "R0SAMPLE".to_owned(),
                    muted: settings.huddle_join_muted,
                    blur_background: settings.huddle_blur_background,
                    started_at_secs: crate::drafts::now_secs(),
                    huddle_link: Some(huddle_link),
                    input_device: settings.huddle_input_device.clone(),
                    output_device: settings.huddle_output_device.clone(),
                    aec: settings.huddle_aec,
                    ns: settings.huddle_ns,
                    agc: settings.huddle_agc,
                    ..Default::default()
                };
                self.mount_huddle_dock(self.workspace, snap, window, cx);
            } else {
                self.clear_huddle_dock(cx);
            }
            cx.notify();
            return;
        }
        // Already in a huddle in this channel in the current workspace: pop out the huddle window.
        if self.huddle_owner == Some(self.workspace)
            && self
                .huddle_session
                .as_ref()
                .is_some_and(|s| s.channel == channel)
        {
            self.pop_out_huddle(window, cx);
            return;
        }
        let member_count = self
            .ws
            .member_counts
            .get(&channel)
            .copied()
            .or_else(|| {
                self.fixtures
                    .conversation(&channel)
                    .and_then(|c| c.num_members)
            })
            .unwrap_or(0);
        let is_channel = self.fixtures.conversation(&channel).is_some_and(|c| {
            matches!(
                c.kind(),
                ConversationKind::PublicChannel | ConversationKind::PrivateChannel
            )
        });
        if is_channel && member_count >= 150 {
            let label = self.label(&channel);
            let origin_ws = self.workspace;
            let origin_epoch = self.workspace_epoch;
            let this = cx.weak_entity();
            crate::ui::ConfirmDialog::new(
                format!("Start a huddle in {label}?"),
                format!(
                    "This channel has {member_count} members. Starting a huddle may notify everyone in {label}."
                ),
                "Start huddle",
            )
            .width(px(440.))
            .open(window, cx, move |window, cx| {
                let _ = this.update(cx, |app, cx| {
                    if app.workspace != origin_ws || app.workspace_epoch != origin_epoch {
                        return;
                    }
                    app.join_huddle_in(channel.clone(), window, cx);
                });
            });
        } else {
            self.join_huddle_in(channel, window, cx);
        }
    }

    /// A huddle link, in a message or from the OS (`slack://huddle?...`): asks before joining,
    /// then joins as the huddle button does ([`Self::start_huddle_in`]), so the large-channel
    /// warning and Preferences' Join muted apply.
    pub(in crate::app) fn ask_to_join_huddle(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Already in it: show it, as the huddle button does.
        if self.huddle_owner == Some(self.workspace)
            && self
                .huddle_session
                .as_ref()
                .is_some_and(|s| s.channel == channel)
        {
            self.pop_out_huddle(window, cx);
            return;
        }
        let label = self.label(&channel);
        let origin_ws = self.workspace;
        let origin_epoch = self.workspace_epoch;
        let mic = if self.preferences.read(cx).settings().huddle_join_muted {
            "muted"
        } else {
            "on"
        };
        let this = cx.weak_entity();
        crate::ui::ConfirmDialog::new(
            format!("Join huddle in {label}?"),
            format!("You'll join with your microphone {mic}."),
            "Join huddle",
        )
        .width(px(440.))
        .open(window, cx, move |window, cx| {
            let _ = this.update(cx, |app, cx| {
                if app.workspace != origin_ws || app.workspace_epoch != origin_epoch {
                    return;
                }
                app.start_huddle_in(channel.clone(), window, cx);
            });
        });
    }

    /// Join or start a native Chime audio huddle in `channel`.
    pub(in crate::app) fn join_huddle_in(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_huddle_invite(cx);
        self.huddle_leaving_call = None;
        // One huddle at a time, as in Slack: one running in another workspace ends first.
        if self
            .huddle_owner
            .is_some_and(|owner| owner != self.workspace)
            && !self.huddle_owner_is_sample(cx)
        {
            self.send_huddle(HuddleCommand::Leave);
        }
        let (audio, captions_enabled, auto_open_window) = {
            let settings = self.preferences.read(cx).settings();
            (
                slackless_core::huddle::HuddleAudioConfig {
                    muted: settings.huddle_join_muted,
                    input_device: settings.huddle_input_device.clone(),
                    output_device: settings.huddle_output_device.clone(),
                    camera_device: settings.huddle_camera_device,
                    blur_background: settings.huddle_blur_background,
                    aec: settings.huddle_aec,
                    ns: settings.huddle_ns,
                    agc: settings.huddle_agc,
                    transcription_provider: settings.transcription_provider(),
                    trace_path: None,
                },
                settings.huddle_auto_captions,
                settings.huddle_auto_open_window,
            )
        };
        let initial = slackless_core::huddle::HuddleSessionSnapshot {
            phase: if self.fixtures.sample {
                slackless_core::huddle::HuddlePhase::Connected
            } else {
                slackless_core::huddle::HuddlePhase::Joining
            },
            channel: channel.clone(),
            muted: audio.muted,
            blur_background: audio.blur_background,
            captions_enabled,
            started_at_secs: crate::drafts::now_secs(),
            input_device: audio.input_device.clone(),
            output_device: audio.output_device.clone(),
            aec: audio.aec,
            ns: audio.ns,
            agc: audio.agc,
            ..Default::default()
        };
        self.mount_huddle_dock(self.workspace, initial, window, cx);
        if self.fixtures.sample {
            self.play_huddle_chime(slackless_core::huddle::HuddleChime::Join, cx);
        } else {
            self.send_huddle(HuddleCommand::Join {
                channel: channel.clone(),
                audio,
            });
        }
        if auto_open_window {
            self.pop_out_huddle(window, cx);
        }
        cx.notify();
    }

    /// Mount the dock for `snap`, the huddle the workspace in slot `owner` runs.
    pub(in crate::app) fn mount_huddle_dock(
        &mut self,
        owner: usize,
        snap: slackless_core::huddle::HuddleSessionSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Clean up any previous huddle dock / floating panel / overlay / solo-music timer before
        // replacing `huddle_state`, e.g. when hopping directly from one channel's huddle to another.
        // The previous huddle's pop-out stays open saying it ended, and Pop Out opens a new one.
        self.close_huddle_floating_panel(cx);
        self.huddle_popout = WindowSlot::Closed;
        self.huddle_alone_music_task = None;
        if let Some(prev_state) = &self.huddle_state {
            prev_state.update(cx, |s, cx| s.clear_video_frames(cx));
        }
        let fixtures = (self.workspace_fixtures(owner)).unwrap_or_else(|| self.fixtures.clone());
        let participants = self
            .huddle_rooms(owner)
            .get(&snap.channel)
            .cloned()
            .or_else(|| {
                fixtures.sample.then(|| {
                    fixtures
                        .people()
                        .map(|u| u.id.clone())
                        .filter(|id| *id != fixtures.self_user)
                        .take(3)
                        .collect()
                })
            })
            .unwrap_or_default();
        self.huddle_owner = Some(owner);
        self.huddle_session = Some(snap.clone());
        let state = HuddleState::new(fixtures, snap, participants, cx);
        let state_sub = cx.subscribe_in(
            &state,
            window,
            |this: &mut App, _, event: &HuddleStateEvent, window, cx| match event {
                HuddleStateEvent::ToggleMute => this.toggle_huddle_mute(cx),
                HuddleStateEvent::ToggleCamera => this.toggle_huddle_camera(cx),
                HuddleStateEvent::ToggleScreenShare => this.toggle_huddle_screen_share(window, cx),
                HuddleStateEvent::OpenFloatingPanel => this.open_huddle_floating_panel(window, cx),
                HuddleStateEvent::CloseFloatingPanel => this.close_huddle_floating_panel(cx),
                HuddleStateEvent::SendDraw(msg) => {
                    if !this.huddle_owner_is_sample(cx) {
                        this.send_huddle(HuddleControlCommand::SendDraw(msg.clone()));
                    }
                }
                HuddleStateEvent::OpenAudioSettings => {
                    this.open_preferences(Some(Section::AudioVideo), window, cx);
                }
                HuddleStateEvent::Leave => this.leave_huddle(cx),
            },
        );
        let dock = crate::huddle_dock::HuddleDock::new(state.clone(), cx);
        let dock_sub = cx.subscribe_in(
            &dock,
            window,
            |this: &mut App, _, event: &crate::huddle_dock::HuddleDockEvent, window, cx| match event
            {
                crate::huddle_dock::HuddleDockEvent::ToggleMute => this.toggle_huddle_mute(cx),
                crate::huddle_dock::HuddleDockEvent::ToggleCamera => this.toggle_huddle_camera(cx),
                crate::huddle_dock::HuddleDockEvent::ToggleScreenShare => {
                    this.toggle_huddle_screen_share(window, cx);
                }
                crate::huddle_dock::HuddleDockEvent::Leave => this.leave_huddle(cx),
                crate::huddle_dock::HuddleDockEvent::PopOut => this.pop_out_huddle(window, cx),
                crate::huddle_dock::HuddleDockEvent::OpenFloatingPanel => {
                    this.open_huddle_floating_panel(window, cx);
                }
                crate::huddle_dock::HuddleDockEvent::JumpToChannel(ch) => {
                    this.show_huddle_workspace(window, cx);
                    this.select(ch.clone(), cx);
                }
                crate::huddle_dock::HuddleDockEvent::OpenThread => {
                    this.show_huddle_workspace(window, cx);
                    this.toggle_huddle_thread(cx);
                }
                crate::huddle_dock::HuddleDockEvent::OpenCanvas(fid) => {
                    this.show_huddle_workspace(window, cx);
                    this.open_huddle_canvas(fid.clone(), cx);
                }
                crate::huddle_dock::HuddleDockEvent::CopyLink(ch) => {
                    this.copy_huddle_link(ch.clone(), window, cx);
                }
                crate::huddle_dock::HuddleDockEvent::OpenBrowser(url) => cx.open_url(url),
                crate::huddle_dock::HuddleDockEvent::RetryJoin(ch) => {
                    this.show_huddle_workspace(window, cx);
                    this.join_huddle_in(ch.clone(), window, cx);
                }
                crate::huddle_dock::HuddleDockEvent::OpenAudioSettings => {
                    this.open_preferences(Some(Section::AudioVideo), window, cx);
                }
                crate::huddle_dock::HuddleDockEvent::SwitchInputDevice(input) => {
                    let output = this
                        .huddle_session
                        .as_ref()
                        .and_then(|s| s.output_device.clone());
                    this.send_huddle(HuddleControlCommand::SetAudioDevices {
                        input: input.clone(),
                        output,
                    });
                }
                crate::huddle_dock::HuddleDockEvent::SwitchOutputDevice(output) => {
                    let input = this
                        .huddle_session
                        .as_ref()
                        .and_then(|s| s.input_device.clone());
                    this.send_huddle(HuddleControlCommand::SetAudioDevices {
                        input,
                        output: output.clone(),
                    });
                }
            },
        );
        self.huddle_state = Some(state);
        self._huddle_state_sub = Some(state_sub);
        self.huddle_dock = Some(dock);
        self._huddle_dock_sub = Some(dock_sub);
        self.sync_all_sidebars_in_huddle(true, cx);
    }

    pub(in crate::app) fn play_huddle_chime(
        &self,
        chime: slackless_core::huddle::HuddleChime,
        cx: &gpui_kit::gpui::App,
    ) {
        #[cfg(test)]
        {
            let _ = (chime, cx);
        }
        #[cfg(not(test))]
        {
            let settings = self.preferences.read(cx).settings();
            if settings.mute_sounds || !settings.huddle_sounds {
                return;
            }
            let output = self
                .huddle_session
                .as_ref()
                .and_then(|s| s.output_device.clone())
                .or_else(|| settings.huddle_output_device.clone());
            std::thread::spawn(move || {
                let _ = slackless_core::huddle::play_huddle_chime(chime, output.as_deref());
            });
        }
    }

    /// Arm Official Slack's 60-second solo-huddle lounge music timer (`huddles_play_music_timeout`).
    /// Starts Smooth Jazz (`waiting_muzak-9187b04.mp3`) if the user stays alone for 60 seconds,
    /// and cancels automatically if another participant joins or the user leaves the huddle.
    pub(in crate::app) fn arm_huddle_alone_music(
        &mut self,
        channel: ChannelId,
        cx: &mut Context<Self>,
    ) {
        if self.huddle_owner_is_sample(cx)
            || !self.preferences.read(cx).settings().huddle_music_when_alone
        {
            self.huddle_alone_music_task = None;
            return;
        }
        if self.huddle_alone_music_task.is_some() {
            return;
        }
        self.huddle_alone_music_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(60))
                .await;
            let _ = this.update(cx, |app, cx| {
                app.huddle_alone_music_task = None;
                let settings = app.preferences.read(cx).settings();
                if !settings.huddle_music_when_alone || settings.mute_sounds {
                    return;
                }
                let Some(snap) = app.huddle_session.as_ref() else {
                    return;
                };
                if snap.channel != channel
                    || snap.phase != slackless_core::huddle::HuddlePhase::Connected
                    || snap.jukebox_song.is_some()
                {
                    return;
                }
                let peer_count = (app.huddle_owner).map_or(0, |owner| {
                    app.huddle_rooms(owner).get(&channel).map_or(0, Vec::len)
                });
                if peer_count <= 1 {
                    app.send_huddle(HuddleControlCommand::SetJukebox(Some("jazz".to_owned())));
                }
            });
        }));
    }

    pub(in crate::app) fn open_huddle_floating_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_window_slot(
            "huddle floating controls",
            |app| &mut app.huddle_floating_panel,
            window,
            cx,
            |app, window, cx| {
                let state = app.huddle_state.as_ref()?.downgrade();
                let display_id = window.display(cx).map(|d| d.id());
                Some(crate::popout::open_huddle_floating_panel(
                    state, display_id, cx,
                ))
            },
        );
    }

    pub(in crate::app) fn close_huddle_floating_panel(&mut self, cx: &mut Context<Self>) {
        if let WindowSlot::Open(handle) = mem::take(&mut self.huddle_floating_panel) {
            let _ = handle.update(cx, |_, win, _| win.remove_window());
        }
    }

    pub(in crate::app) fn clear_huddle_dock(&mut self, cx: &mut Context<Self>) {
        self.close_huddle_floating_panel(cx);
        self.huddle_popout = WindowSlot::Closed;
        self.huddle_alone_music_task = None;
        if let Some(state) = &self.huddle_state {
            state.update(cx, |s, cx| s.clear_video_frames(cx));
        }
        self.huddle_session = None;
        self.huddle_owner = None;
        self.huddle_state = None;
        self._huddle_state_sub = None;
        self.huddle_dock = None;
        self._huddle_dock_sub = None;
        self.sync_all_sidebars_in_huddle(false, cx);
    }

    pub(in crate::app) fn leave_huddle(&mut self, cx: &mut Context<Self>) {
        let was_active = self.huddle_session.is_some();
        if was_active && let Some(owner) = self.huddle_owner {
            let call_id = self
                .huddle_session
                .as_ref()
                .map(|s| s.call_id.clone())
                .unwrap_or_default();
            self.huddle_leaving_call = Some((owner, call_id));
        }
        if !self.huddle_owner_is_sample(cx) {
            self.send_huddle(HuddleCommand::Leave);
        }
        self.clear_huddle_dock(cx);
        if was_active {
            self.play_huddle_chime(slackless_core::huddle::HuddleChime::Leave, cx);
        }
        cx.notify();
    }

    pub(in crate::app) fn toggle_huddle_mute(&mut self, cx: &mut Context<Self>) {
        let is_sample = self.huddle_owner_is_sample(cx);
        let live_muted = self
            .huddle_state
            .as_ref()
            .map(|state| state.read(cx).session().muted);
        let Some(snap) = self.huddle_session.as_mut() else {
            return;
        };
        let next = !live_muted.unwrap_or(snap.muted);
        snap.muted = next;
        if let Some(state) = &self.huddle_state {
            state.update(cx, |s, cx| s.set_muted_local(next, cx));
        }
        if !is_sample {
            self.send_huddle(HuddleControlCommand::SetMuted(next));
        }
        cx.notify();
    }

    pub(in crate::app) fn toggle_huddle_camera(&mut self, cx: &mut Context<Self>) {
        let is_sample = self.huddle_owner_is_sample(cx);
        let camera_device = self.preferences.read(cx).settings().huddle_camera_device;
        let live_state = self.huddle_state.as_ref().map(|state| {
            let s = state.read(cx).session();
            (s.video, s.blur_background)
        });
        let Some(snap) = self.huddle_session.as_mut() else {
            return;
        };
        let (video_now, blur_background) = live_state.unwrap_or((snap.video, snap.blur_background));
        let next = !video_now;
        snap.video = next;
        snap.blur_background = blur_background;
        if let Some(state) = &self.huddle_state {
            state.update(cx, |s, cx| {
                s.set_blur_local(blur_background, cx);
                s.set_camera_local(next, cx);
            });
        }
        if !is_sample {
            self.send_huddle(HuddleControlCommand::SetCamera {
                enabled: next,
                device_index: camera_device,
                blur: blur_background,
            });
        }
        cx.notify();
    }

    pub(in crate::app) fn toggle_huddle_screen_share(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_sample = self.huddle_owner_is_sample(cx);
        let is_sharing = self
            .huddle_state
            .as_ref()
            .map(|state| state.read(cx).session().sharing)
            .unwrap_or_else(|| self.huddle_session.as_ref().is_some_and(|s| s.sharing));
        if is_sharing {
            if let Some(snap) = self.huddle_session.as_mut() {
                snap.sharing = false;
                snap.share_source_id = None;
            }
            if let Some(state) = &self.huddle_state {
                state.update(cx, |s, cx| s.set_sharing_local(None, cx));
            }
            if !is_sample {
                self.send_huddle(HuddleControlCommand::SetScreenShare {
                    source_id: None,
                    share_audio: false,
                });
            }
            cx.notify();
        } else {
            // Open the full Huddle Window so the user can pick a monitor or window to share.
            self.pop_out_huddle(window, cx);
        }
    }

    pub(in crate::app) fn copy_huddle_link(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.huddle_owner_is_sample(cx) {
            let fixtures = self
                .huddle_owner
                .and_then(|owner| self.workspace_fixtures(owner))
                .unwrap_or_else(|| self.fixtures.clone());
            let url = crate::huddle_video::huddle_browser_url(&fixtures, &channel, None);
            cx.write_to_clipboard(ClipboardItem::new_string(url));
            notify("Huddle link copied", String::new(), window, cx);
        } else {
            self.send_huddle(HuddleCommand::GetLink { channel });
        }
    }

    pub(in crate::app) fn open_huddle_canvas(&mut self, file_id: String, cx: &mut Context<Self>) {
        if self
            .huddle_owner
            .is_none_or(|owner| owner == self.workspace)
            && let Some(ch) = self.huddle_session.as_ref().map(|s| s.channel.clone())
            && !ch.as_str().is_empty()
            && (self.channel != ch || self.page != MainPage::Channel)
        {
            self.select(ch, cx);
        }
        let already_cached = matches!(self.ws.canvases.get(&file_id), Some(Ok(_)));
        self.open_live_canvas(file_id.clone(), cx);
        // Collaborative huddle notes canvases change during the call: refresh even when cached
        // (keeping the cached document visible while the update fetches).
        if already_cached && !self.fixtures.sample {
            self.bridge.send(CollabCommand::LoadCanvas { file_id });
        }
    }

    /// Callback for a popped-out huddle window's "Open huddle canvas" action: brings the main
    /// window forward, switches to the pinned workspace `owner` (aborting if it was signed out),
    /// and opens the huddle's canvas there.
    pub(in crate::app) fn popout_open_canvas_handler(
        &self,
        owner: usize,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> crate::popout::CanvasOpenHandler {
        let this = cx.weak_entity();
        let main_window = window.window_handle();
        Rc::new(move |fid, cx| {
            cx.activate(true);
            let _ = main_window.update(cx, |_, window, cx| {
                window.activate_window();
                let _ = this.update(cx, |app, cx| {
                    app.switch_workspace(owner, window, cx);
                    if app.workspace != owner {
                        return;
                    }
                    app.open_huddle_canvas(fid, cx);
                });
            });
        })
    }

    pub(in crate::app) fn pop_out_huddle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_window_slot(
            "huddle pop-out",
            |app| &mut app.huddle_popout,
            window,
            cx,
            Self::open_huddle_popout,
        );
    }

    fn open_huddle_popout(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Task<anyhow::Result<gpui::AnyWindowHandle>>> {
        let state = self.huddle_state.as_ref()?;
        let ch = state.read(cx).session().channel.clone();
        // The window talks to the workspace running the huddle, whichever one is shown.
        let owner = self.huddle_owner.unwrap_or(self.workspace);
        let bridge = self.workspace_bridge(owner).unwrap_or(&self.bridge);
        let fixtures = (self.workspace_fixtures(owner)).unwrap_or_else(|| self.fixtures.clone());
        let label = (fixtures.conversation(&ch))
            .map_or_else(|| ch.to_string(), |c| fixtures.conversation_label(c));
        let title = format!("Huddle — {label}");
        let on_jump = self.popout_jump_handler(owner, window, cx);
        let on_open_canvas = self.popout_open_canvas_handler(owner, window, cx);
        let display_id = window.display(cx).map(|d| d.id());
        Some(crate::popout::open_popout(
            crate::popout::PopoutRequest {
                kind: crate::popout::PopoutKind::Huddle {
                    source: state.downgrade(),
                    on_jump,
                    on_open_canvas,
                },
                title,
                store: bridge.read_store_clone(),
                team: bridge.team_id().cloned(),
                send: bridge.forwarder(),
                fixtures,
                later_sync: Some((self.later.downgrade(), owner)),
                display_id,
            },
            cx,
        ))
    }

    /// Accept a ringing huddle invite from workspace slot `owner`, aborting if the target
    /// workspace was signed out or evicted before the user clicked Join.
    pub(in crate::app) fn accept_huddle_invite(
        &mut self,
        owner: usize,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_huddle_invite(cx);
        self.switch_workspace(owner, window, cx);
        if self.workspace != owner {
            return;
        }
        self.select(channel.clone(), cx);
        self.join_huddle_in(channel, window, cx);
    }

    /// Ring for a huddle invite from the workspace in slot `from`: accepting joins there,
    /// declining answers its core.
    pub(in crate::app) fn show_huddle_invite(
        &mut self,
        from: usize,
        invite: crate::huddle_invite::PendingHuddleInvite,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let call_id = invite.call_id.clone();
        let channel = invite.channel.clone();
        let fixtures = (self.workspace_fixtures(from)).unwrap_or_else(|| self.fixtures.clone());
        let banner = crate::huddle_invite::HuddleInviteBanner::new(fixtures, invite, cx);
        let decl_ch = channel.clone();
        let decl_call = call_id.clone();
        let sub = cx.subscribe_in(
            &banner,
            window,
            move |this: &mut App,
                  _,
                  event: &crate::huddle_invite::HuddleInviteEvent,
                  window,
                  cx| {
                match event {
                    crate::huddle_invite::HuddleInviteEvent::Accept(ch) => {
                        this.accept_huddle_invite(from, ch.clone(), window, cx);
                    }
                    crate::huddle_invite::HuddleInviteEvent::Decline => {
                        this.dismiss_huddle_invite(cx);
                        let is_sample = this
                            .workspace_fixtures(from)
                            .map_or(this.fixtures.sample, |f| f.sample);
                        if !is_sample && let Some(bridge) = this.workspace_bridge(from) {
                            bridge.send(HuddleCommand::DeclineInvite {
                                channel: decl_ch.clone(),
                                call_id: decl_call.clone(),
                            });
                        }
                    }
                }
            },
        );
        self.huddle_invite = Some(banner);
        self.huddle_invite_owner = Some(from);
        self._huddle_invite_sub = Some(sub);
        // Play initial ringtone + repeat every 3 seconds until accepted, declined, or expired.
        // Stored as owned tasks so duplicate invites replace and cancel prior timers cleanly.
        self.play_huddle_chime(slackless_core::huddle::HuddleChime::InviteRing, cx);
        let ring_ch = channel.clone();
        let ring_call = call_id.clone();
        self.huddle_invite_ring_task = Some(cx.spawn(async move |this, cx| {
            for _ in 0..14 {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let still_ringing = this
                    .update(cx, |app, cx| {
                        let same = app.huddle_invite.as_ref().is_some_and(|b| {
                            let inv = b.read(cx).invite();
                            inv.channel == ring_ch && inv.call_id == ring_call
                        });
                        if same {
                            app.play_huddle_chime(
                                slackless_core::huddle::HuddleChime::InviteRing,
                                cx,
                            );
                        }
                        same
                    })
                    .unwrap_or(false);
                if !still_ringing {
                    break;
                }
            }
        }));
        // Auto-dismiss unanswered invite after 45 seconds.
        self.huddle_invite_expire_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(45))
                .await;
            let _ = this.update(cx, |app, cx| {
                let still_same = app.huddle_invite.as_ref().is_some_and(|b| {
                    let inv = b.read(cx).invite();
                    inv.channel == channel && inv.call_id == call_id
                });
                if still_same {
                    app.dismiss_huddle_invite(cx);
                }
            });
        }));
        cx.notify();
    }

    pub(in crate::app) fn dismiss_huddle_invite(&mut self, cx: &mut Context<Self>) {
        self.huddle_invite_owner = None;
        self.huddle_invite_ring_task = None;
        self.huddle_invite_expire_task = None;
        if self.huddle_invite.take().is_some() {
            self._huddle_invite_sub = None;
            cx.notify();
        }
    }
    /// The Huddles page: the bundled sample huddle, or the stored `huddle_thread` trails live.
    pub(in crate::app) fn open_huddles(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Huddles, cx);
        self.show_huddles(cx);
    }

    pub(in crate::app) fn show_huddles(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        let fixtures = self.fixtures.clone();
        if let Some(store) = self.bridge.read_store_clone() {
            // Live mode: keep cached rows visible while refreshing from SQLite.
            self.huddles
                .update(cx, |view, cx| view.begin_live_load(fixtures, cx));
            let team = self.team().id.clone();
            let epoch = self.workspace_epoch;
            cx.spawn(async move |this, cx| {
                let huddles = cx
                    .background_executor()
                    .spawn(async move {
                        let Ok(store) = store.lock() else {
                            return Vec::new();
                        };
                        huddles::store_huddles(&store, &team)
                    })
                    .await;
                this.update(cx, |app, cx| {
                    if app.workspace_epoch != epoch {
                        return;
                    }
                    app.huddles
                        .update(cx, |view, cx| view.set_huddles(huddles, cx));
                })
            })
            .detach();
        } else {
            self.huddles
                .update(cx, |view, cx| view.show_local(&fixtures, cx));
        }
        self.close_full_column_views(cx);
        self.page = MainPage::Huddles;
        self.sidebar.update(cx, |s, cx| {
            s.set_home_page(Some(crate::sidebar::HomePage::Huddles), cx)
        });
        cx.notify();
    }
    pub(in crate::app) fn huddle_here(&self) -> bool {
        huddle_state::fixture_huddle(&self.fixtures).is_some_and(|h| h.channel == self.channel)
            || self.ws.active_huddles.contains_key(&self.channel)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Mutex;

    use gpui_kit::base::Root;
    use slackless_core::auth::Session;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};
    use slackless_core::store::Store;
    use slackless_core::types::TeamId;

    use super::*;

    fn mount_offline_app(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Root>, Entity<App>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App initialized");
        vcx.run_until_parked();
        (root, app, vcx)
    }

    #[::gpui::test]
    fn open_huddle_canvas_closes_full_column_views_and_opens_canvas_tab(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_root, app, vcx) = mount_offline_app(cx);
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.open_huddles(cx);
                assert_eq!(app.page, MainPage::Huddles);

                app.open_huddle_canvas("F0CANVAS".to_owned(), cx);
                assert_eq!(
                    app.page,
                    MainPage::Channel,
                    "open_huddle_canvas must close full-column views like MainPage::Huddles"
                );
                assert_eq!(app.tab, ConversationTab::Canvas);
                assert_eq!(app.ws.active_canvas.as_deref(), Some("F0CANVAS"));
            });
        });
    }

    #[::gpui::test]
    fn toggle_huddle_camera_preserves_in_huddle_blur_and_toggle_screen_share_stops_local_share(
        cx: &mut gpui::TestAppContext,
    ) {
        // 1. Sample mode: HuddleState local blur and screen-share mutations stay authoritative.
        let (_root, app, vcx) = mount_offline_app(cx);
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.preferences.update(cx, |prefs, cx| {
                    let mut settings = prefs.settings().clone();
                    settings.huddle_blur_background = false;
                    prefs.load_settings(settings, window, cx);
                });
                let snap = HuddleSessionSnapshot {
                    phase: HuddlePhase::Connected,
                    channel: ChannelId::from("C0GENERAL"),
                    call_id: "R0SAMPLE".to_owned(),
                    blur_background: false,
                    ..Default::default()
                };
                app.mount_huddle_dock(0, snap, window, cx);
                let state = app.huddle_state.clone().expect("huddle_state mounted");

                // Enable blur in-huddle (Preferences still has huddle_blur_background == false).
                state.update(cx, |s, cx| s.set_blur_local(true, cx));
                app.toggle_huddle_camera(cx);
                assert!(
                    state.read(cx).session().video,
                    "camera must turn on when toggled"
                );
                assert!(
                    state.read(cx).session().blur_background,
                    "toggle_huddle_camera must preserve in-huddle blur toggle"
                );
                assert!(
                    app.huddle_session
                        .as_ref()
                        .is_some_and(|s| s.video && s.blur_background),
                    "app.huddle_session must stay synced with live HuddleState"
                );

                // Start screen share locally on HuddleState (simulating popout share picker in sample mode).
                state.update(cx, |s, cx| {
                    s.set_sharing_local(Some("monitor:1".to_owned()), cx)
                });
                assert!(state.read(cx).session().sharing);
                app.toggle_huddle_screen_share(window, cx);
                assert!(
                    !state.read(cx).session().sharing,
                    "toggle_huddle_screen_share must stop sharing after set_sharing_local(Some(..))"
                );
                assert!(state.read(cx).session().share_source_id.is_none());
            });
        });

        // 2. Live bridge: SetCamera command carries the in-huddle blur state rather than Preferences.
        let (bridge, core) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let tid = TeamId::from("T0LIVE_CAM");
            store
                .upsert_team(
                    &tid,
                    &Team {
                        id: tid.clone(),
                        name: "CamCo".into(),
                        domain: "camco".into(),
                        ..Default::default()
                    },
                )
                .expect("team");
            store
                .upsert_conversation(
                    &tid,
                    &Conversation {
                        id: ChannelId::from("C0CAM"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("channel");
            let session = Session {
                team_id: tid,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://camco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
        });
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root2, vcx2) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let live_app = slot.borrow_mut().take().expect("live App");
        let _ = core.drain_commands();

        vcx2.update(|window, cx| {
            live_app.update(cx, |app, cx| {
                app.preferences.update(cx, |prefs, cx| {
                    let mut settings = prefs.settings().clone();
                    settings.huddle_blur_background = false;
                    prefs.load_settings(settings, window, cx);
                });
                let snap = HuddleSessionSnapshot {
                    phase: HuddlePhase::Connected,
                    channel: ChannelId::from("C0CAM"),
                    call_id: "R0LIVE".to_owned(),
                    blur_background: false,
                    ..Default::default()
                };
                app.mount_huddle_dock(0, snap, window, cx);
                let state = app.huddle_state.clone().expect("live huddle_state");
                state.update(cx, |s, cx| s.set_blur_local(true, cx));
                app.toggle_huddle_camera(cx);
            });
        });

        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Huddle(HuddleCommand::Control(HuddleControlCommand::SetCamera {
                    enabled: true,
                    blur: true,
                    ..
                }))
            )),
            "SetCamera must send live in-huddle blur=true instead of Preferences default: {cmds:?}"
        );
    }

    #[::gpui::test]
    fn popout_open_canvas_ignores_signed_out_workspace_and_refreshes_cached_canvas(
        cx: &mut gpui::TestAppContext,
    ) {
        let (bridge, core) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let tid = TeamId::from("T0LIVE_CANV");
            store
                .upsert_team(
                    &tid,
                    &Team {
                        id: tid.clone(),
                        name: "CanvCo".into(),
                        domain: "canvco".into(),
                        ..Default::default()
                    },
                )
                .expect("team");
            store
                .upsert_conversation(
                    &tid,
                    &Conversation {
                        id: ChannelId::from("C0CANV"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("channel");
            let session = Session {
                team_id: tid,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://canvco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
        });
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("live App");
        vcx.run_until_parked();

        let (bad_open, good_open) = vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let doc = slackless_core::domain::canvas_doc::CanvasDoc::from_markdown(
                    "Notes".into(),
                    "Live".into(),
                    "# Notes",
                );
                app.ws.canvases.insert("F0CACHED".to_owned(), Ok(doc));
                app.open_huddles(cx);
                let snap = HuddleSessionSnapshot {
                    phase: HuddlePhase::Connected,
                    channel: ChannelId::from("C0CANV"),
                    call_id: "R0CANV".to_owned(),
                    ..Default::default()
                };
                app.mount_huddle_dock(0, snap, window, cx);
                (
                    app.popout_open_canvas_handler(99, window, cx),
                    app.popout_open_canvas_handler(app.workspace, window, cx),
                )
            })
        });
        let _ = core.drain_commands();

        // 1. Stale popout pinned to a signed-out workspace must not touch the active workspace or
        // send its foreign canvas file_id to the active workspace's bridge.
        cx.update(|cx| {
            bad_open("F0FOREIGN".to_owned(), cx);
        });
        let bad_cmds = core.drain_commands();
        assert!(
            !bad_cmds
                .iter()
                .any(|c| matches!(c, Command::Collab(CollabCommand::LoadCanvas { .. }))),
            "signed-out popout canvas handler must not emit LoadCanvas on active bridge: {bad_cmds:?}"
        );
        cx.update(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Huddles);
            assert_ne!(a.ws.active_canvas.as_deref(), Some("F0FOREIGN"));
        });

        // 2. Live owner popout leaves MainPage::Huddles, opens Canvas tab, and refreshes even
        // when the canvas document was already cached.
        cx.update(|cx| {
            good_open("F0CACHED".to_owned(), cx);
        });
        let good_cmds = core.drain_commands();
        assert!(
            good_cmds.iter().any(|c| matches!(
                c,
                Command::Collab(CollabCommand::LoadCanvas { file_id }) if file_id == "F0CACHED"
            )),
            "open_huddle_canvas must refresh already-cached huddle canvas: {good_cmds:?}"
        );
        cx.update(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert_eq!(a.tab, ConversationTab::Canvas);
            assert_eq!(a.ws.active_canvas.as_deref(), Some("F0CACHED"));
        });
    }
}
