//! Huddle-specific `CoreBridge` event handling: low-frequency lifecycle/control [`HuddleEvent`]s
//! and high-frequency [`HuddleMediaEvent`]s drained on their own bounded coalescing lane.

use super::super::*;

impl App {
    /// Show the workspace running the huddle: what its dock opens (its channel, its thread, its
    /// notes canvas) belongs there.
    pub(in crate::app) fn show_huddle_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(owner) = self.huddle_owner {
            self.switch_workspace(owner, window, cx);
        }
    }

    pub(in crate::app) fn on_huddle_media_event(
        &mut self,
        from: usize,
        event: &HuddleMediaEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.huddle_owner != Some(from) {
            return;
        }
        let Some(state) = self.huddle_state.clone() else {
            return;
        };
        match event {
            HuddleMediaEvent::AudioLevels(levels) => {
                state.update(cx, |s, cx| s.update_levels(levels.clone(), cx));
            }
            HuddleMediaEvent::VideoFrame { tile, frame } => {
                state.update(cx, |s, cx| s.update_video_frame(tile.clone(), frame, cx));
            }
            HuddleMediaEvent::VideoTileClosed(tile) => {
                state.update(cx, |s, cx| s.close_video_tile(tile, cx));
            }
        }
    }

    /// A huddle event from the core of the workspace in slot `from`. Session events count only
    /// from the workspace running the huddle (any workspace's starts one while none runs);
    /// room updates, invites and links come from every workspace.
    pub(in crate::app) fn on_huddle_core_event(
        &mut self,
        from: usize,
        event: &HuddleEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let runs_huddle = self.huddle_owner.is_none_or(|owner| owner == from);
        match event {
            HuddleEvent::Updated {
                channel,
                participants,
                ended,
                topic,
                background_id,
                thread_root_ts,
            } => {
                // A background chosen before you joined, or by someone else, shows once Slack's
                // catalogue names its image: ask for it once.
                if background_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
                    && !cx.has_global::<crate::huddle_state::HuddleBackgrounds>()
                    && !cx.has_global::<crate::huddle_state::HuddleBackgroundsRequested>()
                    && let Some(bridge) = self.workspace_bridge(from)
                {
                    bridge.send(slackless_core::WorkspaceCommand::LoadHuddleBackgrounds);
                    cx.set_global(crate::huddle_state::HuddleBackgroundsRequested);
                }
                // The sending workspace's sidebar shows who is in its huddles.
                let (rooms, sidebar) = if from == self.workspace {
                    (&mut self.ws.active_huddles, Some(self.sidebar.clone()))
                } else if let Some(slot) = self.slots.get_mut(from) {
                    let sidebar = slot.parked.as_ref().map(|p| p.views.sidebar.clone());
                    (&mut slot.state.active_huddles, sidebar)
                } else {
                    return;
                };
                let prev_participants = rooms.get(channel).cloned().unwrap_or_default();
                if *ended {
                    rooms.remove(channel);
                } else {
                    rooms.insert(channel.clone(), participants.clone());
                }
                let huddles = rooms.clone();
                if let Some(sidebar) = sidebar {
                    sidebar.update(cx, |sidebar, cx| sidebar.set_huddles(huddles, cx));
                }
                if self.huddle_owner == Some(from)
                    && let Some(state) = self.huddle_state.clone()
                    && state.read(cx).session().channel == *channel
                {
                    let self_uid = state.read(cx).fixtures().self_user.clone();
                    let new_peers = if *ended {
                        &[][..]
                    } else {
                        participants.as_slice()
                    };
                    let remote_joined = new_peers
                        .iter()
                        .any(|u| *u != self_uid && !prev_participants.contains(u));
                    let remote_left = prev_participants
                        .iter()
                        .any(|u| *u != self_uid && !new_peers.contains(u));
                    if remote_joined {
                        self.play_huddle_chime(slackless_core::huddle::HuddleChime::PeerJoin, cx);
                    } else if remote_left {
                        self.play_huddle_chime(slackless_core::huddle::HuddleChime::PeerLeave, cx);
                    }

                    let alone_music = self.preferences.read(cx).settings().huddle_music_when_alone;
                    let playing_jukebox = state.read(cx).session().jukebox_song.is_some();
                    if !*ended && participants.len() > 1 {
                        self.huddle_alone_music_task = None;
                        if alone_music && playing_jukebox {
                            self.send_huddle(HuddleControlCommand::SetJukebox(None));
                        }
                    } else if !*ended
                        && participants.len() <= 1
                        && state.read(cx).session().phase
                            == slackless_core::huddle::HuddlePhase::Connected
                    {
                        self.arm_huddle_alone_music(channel.clone(), cx);
                    }
                    state.update(cx, |s, cx| {
                        s.set_participants(
                            if *ended {
                                Vec::new()
                            } else {
                                participants.clone()
                            },
                            cx,
                        );
                        s.apply_room_meta(
                            topic.clone(),
                            background_id.clone(),
                            thread_root_ts.clone(),
                            cx,
                        );
                    });
                }
                cx.notify();
            }
            HuddleEvent::SessionChanged(snap) => {
                let snap = (**snap).clone();
                if snap.phase == slackless_core::huddle::HuddlePhase::Idle {
                    let was_leaving = self.huddle_leaving_call.as_ref().is_some_and(|(w, cid)| {
                        *w == from
                            && (cid.is_empty() || snap.call_id.is_empty() || cid == &snap.call_id)
                    });
                    if was_leaving {
                        self.huddle_leaving_call = None;
                    }
                    if !runs_huddle {
                        return;
                    }
                    if let Some(cur) = self.huddle_session.as_ref() {
                        let channel_mismatch =
                            !snap.channel.as_str().is_empty() && cur.channel != snap.channel;
                        let call_mismatch = !snap.call_id.is_empty() && cur.call_id != snap.call_id;
                        if channel_mismatch || call_mismatch {
                            return;
                        }
                    }
                    let prev_phase = self.huddle_session.as_ref().map(|s| s.phase);
                    if prev_phase.is_some() && !was_leaving {
                        self.play_huddle_chime(slackless_core::huddle::HuddleChime::Leave, cx);
                    }
                    self.clear_huddle_dock(cx);
                    cx.notify();
                    return;
                }
                if !runs_huddle {
                    return;
                }
                let stale_leaving = self
                    .huddle_leaving_call
                    .as_ref()
                    .is_some_and(|(w, cid)| *w == from && (cid.is_empty() || cid == &snap.call_id));
                if stale_leaving
                    || (snap.phase == slackless_core::huddle::HuddlePhase::Leaving
                        && self.huddle_state.is_none())
                {
                    return;
                }
                let prev_phase = self.huddle_session.as_ref().map(|s| s.phase);
                let newly_connected = snap.phase == slackless_core::huddle::HuddlePhase::Connected
                    && matches!(
                        prev_phase,
                        None | Some(
                            slackless_core::huddle::HuddlePhase::Joining
                                | slackless_core::huddle::HuddlePhase::Connecting
                        )
                    );
                self.huddle_session = Some(snap.clone());
                if let Some(state) = self.huddle_state.clone() {
                    state.update(cx, |s, cx| s.update_session(snap.clone(), cx));
                } else {
                    self.mount_huddle_dock(from, snap.clone(), window, cx);
                }
                if newly_connected {
                    self.play_huddle_chime(slackless_core::huddle::HuddleChime::Join, cx);
                    let is_sample = self.huddle_owner_is_sample(cx);
                    let settings = self.preferences.read(cx).settings();
                    if settings.huddle_auto_captions
                        && !settings.transcription_provider().is_local()
                        && !snap.captions_enabled
                        && !is_sample
                    {
                        self.send_huddle(HuddleCommand::SetCaptions(true));
                    }
                    let peer_count =
                        (self.huddle_rooms(from).get(&snap.channel)).map_or(0, Vec::len);
                    if settings.huddle_music_when_alone
                        && peer_count <= 1
                        && snap.jukebox_song.is_none()
                        && !is_sample
                    {
                        self.arm_huddle_alone_music(snap.channel.clone(), cx);
                    }
                }
                cx.notify();
            }
            HuddleEvent::Data(ev) => {
                if runs_huddle && let Some(state) = self.huddle_state.clone() {
                    let show_reactions = self
                        .preferences
                        .read(cx)
                        .settings()
                        .huddle_reaction_animations;
                    if show_reactions
                        || !matches!(ev, slackless_core::huddle::HuddleDataEvent::Reaction { .. })
                    {
                        state.update(cx, |s, cx| s.apply_data_event(ev, cx));
                    }
                }
            }
            HuddleEvent::Invite {
                channel,
                inviter,
                call_id,
            } => {
                let (notify_huddle_invites, allow_os_notification) = {
                    let settings = self.preferences.read(cx).settings();
                    (
                        settings.notify_huddle_invites,
                        settings.desktop_notifications && settings.notifications_allowed_now(),
                    )
                };
                if notify_huddle_invites {
                    self.show_huddle_invite(
                        from,
                        crate::huddle_invite::PendingHuddleInvite {
                            channel: channel.clone(),
                            inviter: inviter.clone(),
                            call_id: call_id.clone(),
                        },
                        window,
                        cx,
                    );
                    let quiet = self
                        .self_state(from)
                        .is_some_and(|state| state.paused() || state.focused());
                    if allow_os_notification && !quiet {
                        let fixtures = (self.workspace_fixtures(from))
                            .unwrap_or_else(|| self.fixtures.clone());
                        let sender = fixtures.user_name(inviter).to_owned();
                        let tag = format!("huddle-invite:{from}:{}:{}", channel.as_str(), call_id);
                        self.system_notification_with_sound(
                            from,
                            &tag,
                            "Incoming huddle",
                            &format!("{sender} invited you to a huddle"),
                            true,
                            false,
                            None,
                            cx,
                        );
                    }
                }
            }
            HuddleEvent::InviteCancelled { channel, .. } => {
                let same_workspace = self.huddle_invite_owner == Some(from);
                let should_dismiss = same_workspace
                    && self.huddle_invite.as_ref().is_some_and(|b| {
                        channel.is_none() || channel.as_ref() == Some(&b.read(cx).invite().channel)
                    });
                if should_dismiss {
                    self.dismiss_huddle_invite(cx);
                }
            }
            HuddleEvent::LinkLoaded { url, .. } => {
                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                notify("Huddle link copied", url.clone(), window, cx);
            }
            HuddleEvent::VideoTileClosed(tile) => {
                if runs_huddle && let Some(state) = self.huddle_state.clone() {
                    state.update(cx, |s, cx| s.close_video_tile(tile, cx));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui_kit::base::Root;
    use slackless_core::huddle::{HuddlePhase, HuddleSessionSnapshot};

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
    fn huddle_invite_respects_desktop_notifications_and_dnd_and_tags_workspace(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_root, app, vcx) = mount_offline_app(cx);
        let invite_disabled = HuddleEvent::Invite {
            channel: ChannelId::from("C0GENERAL"),
            inviter: UserId::from("U0ALICE"),
            call_id: "R0OFF".to_owned(),
        };
        let invite_dnd = HuddleEvent::Invite {
            channel: ChannelId::from("C0GENERAL"),
            inviter: UserId::from("U0ALICE"),
            call_id: "R0DND".to_owned(),
        };
        let invite_ok = HuddleEvent::Invite {
            channel: ChannelId::from("C0GENERAL"),
            inviter: UserId::from("U0ALICE"),
            call_id: "R0OK".to_owned(),
        };

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                // 1. desktop_notifications == false suppresses OS notification.
                app.preferences.update(cx, |prefs, cx| {
                    let mut settings = prefs.settings().clone();
                    settings.notify_huddle_invites = true;
                    settings.desktop_notifications = false;
                    settings.schedule_enabled = false;
                    prefs.load_settings(settings, window, cx);
                });
                app.on_huddle_core_event(0, &invite_disabled, window, cx);
                assert!(
                    app.recent_notified_tags.is_empty(),
                    "OS notification must be suppressed when desktop_notifications is false"
                );
                assert!(
                    app.huddle_invite.is_some(),
                    "in-app invite banner still rings when notify_huddle_invites is true"
                );

                // 2. DND / paused notifications suppresses OS notification even with desktop_notifications on.
                app.preferences.update(cx, |prefs, cx| {
                    let mut settings = prefs.settings().clone();
                    settings.desktop_notifications = true;
                    prefs.load_settings(settings, window, cx);
                });
                app.ws.self_state.paused_until = Some(crate::messages::now_secs() + 3_600);
                app.on_huddle_core_event(0, &invite_dnd, window, cx);
                assert!(
                    app.recent_notified_tags.is_empty(),
                    "OS notification must be suppressed while notifications are paused (DND)"
                );

                // 3. Enabled and not quiet posts OS notification with workspace-scoped tag.
                app.ws.self_state.paused_until = None;
                app.ws.self_state.focus_until = None;
                app.on_huddle_core_event(0, &invite_ok, window, cx);
                assert!(
                    app.recent_notified_tags
                        .iter()
                        .any(|(tag, _)| tag == "huddle-invite:0:C0GENERAL:R0OK"),
                    "expected workspace-scoped tag huddle-invite:0:C0GENERAL:R0OK, got: {:?}",
                    app.recent_notified_tags
                );
            });
        });
    }

    #[::gpui::test]
    fn stale_idle_session_event_does_not_tear_down_newly_joined_huddle(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_root, app, vcx) = mount_offline_app(cx);
        let random = ChannelId::from("C0RANDOM");
        let general = ChannelId::from("C0GENERAL");

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let active_snap = HuddleSessionSnapshot {
                    phase: HuddlePhase::Connected,
                    channel: random.clone(),
                    call_id: "R0B".to_owned(),
                    ..Default::default()
                };
                app.mount_huddle_dock(0, active_snap, window, cx);
                assert!(app.huddle_session.is_some());
                assert!(app.huddle_dock.is_some());

                // Stale Idle from previous channel (#general / R0A) must be ignored.
                let stale_other_channel =
                    HuddleEvent::SessionChanged(Box::new(HuddleSessionSnapshot {
                        phase: HuddlePhase::Idle,
                        channel: general.clone(),
                        call_id: "R0A".to_owned(),
                        ..Default::default()
                    }));
                app.on_huddle_core_event(0, &stale_other_channel, window, cx);
                assert_eq!(
                    app.huddle_session.as_ref().map(|s| &s.channel),
                    Some(&random),
                    "stale Idle for #general/R0A must leave #random huddle dock intact"
                );
                assert!(app.huddle_dock.is_some());

                // Stale Idle on same channel with older call_id must also be ignored.
                let stale_other_call =
                    HuddleEvent::SessionChanged(Box::new(HuddleSessionSnapshot {
                        phase: HuddlePhase::Idle,
                        channel: random.clone(),
                        call_id: "R0A".to_owned(),
                        ..Default::default()
                    }));
                app.on_huddle_core_event(0, &stale_other_call, window, cx);
                assert!(
                    app.huddle_dock.is_some(),
                    "stale Idle with mismatched call_id must leave active huddle dock intact"
                );

                // Matching Idle for #random / R0B tears down cleanly.
                let current_idle = HuddleEvent::SessionChanged(Box::new(HuddleSessionSnapshot {
                    phase: HuddlePhase::Idle,
                    channel: random.clone(),
                    call_id: "R0B".to_owned(),
                    ..Default::default()
                }));
                app.on_huddle_core_event(0, &current_idle, window, cx);
                assert!(
                    app.huddle_session.is_none() && app.huddle_dock.is_none(),
                    "matching Idle must tear down the active huddle dock"
                );

                // Fast same-channel rejoin mounts a Joining snapshot with an empty call_id.
                // A delayed Idle for the previous call ("R0A") on the same channel must NOT tear it down.
                let rejoining_snap = HuddleSessionSnapshot {
                    phase: HuddlePhase::Joining,
                    channel: general.clone(),
                    call_id: String::new(),
                    ..Default::default()
                };
                app.mount_huddle_dock(0, rejoining_snap, window, cx);
                app.on_huddle_core_event(0, &stale_other_channel, window, cx);
                assert_eq!(
                    app.huddle_session.as_ref().map(|s| s.phase),
                    Some(HuddlePhase::Joining),
                    "stale Idle with previous call_id must leave same-channel Joining huddle intact"
                );
                assert!(app.huddle_dock.is_some());

                // Legitimate cancellation of an in-flight Joining attempt emits Idle with an
                // empty call_id and must tear down the dock.
                let cancel_joining_idle =
                    HuddleEvent::SessionChanged(Box::new(HuddleSessionSnapshot {
                        phase: HuddlePhase::Idle,
                        channel: general.clone(),
                        call_id: String::new(),
                        ..Default::default()
                    }));
                app.on_huddle_core_event(0, &cancel_joining_idle, window, cx);
                assert!(
                    app.huddle_session.is_none() && app.huddle_dock.is_none(),
                    "legitimate cancel Idle with empty call_id must tear down in-flight Joining huddle"
                );
            });
        });
    }
}
