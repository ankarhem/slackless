//! Message links, deep links, external URL allowlist, focus mode, and calendar sync.

use super::super::*;

/// Outcome of resolving a deep link's target workspace.
enum DeepLinkWorkspace {
    /// Target workspace is active and hydrated (or sample mode), ready for immediate navigation.
    Ready,
    /// Target workspace is an unvisited live placeholder awaiting its initial snapshot;
    /// the deep link was queued in `ws.pending_deep_link` and must not fall through.
    Deferred,
    /// Target workspace is not signed in (user already notified).
    Missing,
}

impl App {
    /// A link in message text was activated. Slack resolves its own targets in-app:
    /// profiles, channels and threads open their panes, and Slack permalinks open the
    /// conversation (or thread) instead of the browser; everything else is a web URL.
    pub(in crate::app) fn open_link(
        &mut self,
        target: LinkTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            LinkTarget::Profile(user) => self.open_profile(user, cx),
            LinkTarget::Channel(channel) if self.fixtures.conversation(&channel).is_some() => {
                self.select(channel, cx);
            }
            LinkTarget::Thread { channel, thread_ts }
                if self.fixtures.conversation(&channel).is_some() =>
            {
                self.open_thread(channel, thread_ts, cx);
            }
            LinkTarget::EditHistory { channel, ts } if !ts.as_str().is_empty() => {
                let channel = if channel.as_str().is_empty() {
                    self.channel.clone()
                } else {
                    channel
                };
                self.open_revision_history(channel, ts, window, cx);
            }
            LinkTarget::Url(url) => {
                if self.handle_deep_link(url.as_ref(), window, cx) {
                    return;
                }
                if is_workflow_trigger_url(url.as_ref()) {
                    if self.fixtures.sample {
                        notify(
                            "Workflow trigger",
                            format!("Triggered {}", url.as_ref()),
                            window,
                            cx,
                        );
                    } else {
                        self.bridge.send(CollabCommand::TripWorkflowTrigger {
                            url: url.to_string(),
                            context: crate::blockkit::serde_json::json!({
                                "location": "link",
                                "channel_id": self.channel.as_str(),
                            }),
                        });
                    }
                    return;
                }
                match parse_permalink(&url) {
                    Some(permalink) if self.fixtures.conversation(&permalink.channel).is_some() => {
                        self.select(permalink.channel.clone(), cx);
                        match permalink.thread_ts {
                            // A reply's link opens its thread scrolled to the reply, as in Slack.
                            Some(thread_ts) => {
                                self.open_thread(permalink.channel.clone(), thread_ts, cx);
                                self.thread
                                    .update(cx, |panel, cx| panel.reveal(permalink.ts, cx));
                            }
                            None => {
                                self.messages
                                    .update(cx, |list, cx| list.reveal(&permalink.ts, cx));
                            }
                        }
                    }
                    _ => self.open_external_url(url.as_ref(), window, cx),
                }
            }
            // An in-app target this workspace does not know: nothing to open.
            LinkTarget::Channel(_) | LinkTarget::Thread { .. } | LinkTarget::EditHistory { .. } => {
            }
        }
    }

    /// Open an external browser URL, prompting first when the URL scheme is outside
    /// `Settings.protocol_allowlist` (`F-SHELL-193`) or when `Settings.warn_external` is enabled
    /// and the URL looks suspicious (non-HTTPS, punycode `xn--`, credential `@`, or IP host).
    pub(in crate::app) fn open_external_url(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.preferences.read(cx).settings();
        let browser_choice = settings.open_links;
        let blocked_scheme = !crate::zoom::is_protocol_allowed(url, &settings.protocol_allowlist);
        let warn = blocked_scheme || (settings.warn_external && is_suspicious_url(url));
        if !warn {
            launch_external_url(url, browser_choice, cx);
            return;
        }
        let target = url.to_owned();
        let prompt_msg = if blocked_scheme {
            "This link uses a URL protocol outside your allowed protocol list (Preferences \u{2192} Advanced). Verify the destination before opening it:"
        } else {
            "This link uses an unencrypted or unusual address. Verify the destination before opening it:"
        };
        let shown = target.clone();
        crate::ui::ConfirmDialog::new("Open external link?", prompt_msg, "Open link")
            .width(px(460.))
            .extra(move |cx| {
                div()
                    .p_2()
                    .rounded_md()
                    .bg(cx.theme().secondary)
                    .text_xs()
                    .child(shown.clone())
                    .into_any_element()
            })
            .open(window, cx, move |_, cx| {
                launch_external_url(&target, browser_choice, cx);
            });
    }

    /// Route a `slack://`, `https://app.slack.com/client/...`, or `https://*.slack.com/archives/...`
    /// deep link into the matching workspace, conversation, thread, message, file, or user profile
    /// (`F-SHELL-182..187`). Returns `true` when the URL was handled in-app (including when a clear
    /// "Workspace not signed in" toast was surfaced for an unrecognized target workspace, or when
    /// the target live workspace is an unvisited placeholder awaiting its initial snapshot).
    pub fn handle_deep_link(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.handle_deep_link_inner(url, true, window, cx)
    }

    /// Replay a deferred deep link once its target live workspace snapshot has hydrated. Never
    /// re-defers, preventing any re-queue loop if the target genuinely does not exist.
    pub(in crate::app) fn replay_pending_deep_link(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.handle_deep_link_inner(url, false, window, cx)
    }

    fn handle_deep_link_inner(
        &mut self,
        url: &str,
        allow_defer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use slackless_platform::{DeepLink, SlackLinkKind, parse_deep_link};
        let Ok(link) = parse_deep_link(url) else {
            return false;
        };
        let defer_url = allow_defer.then_some(url);
        match link {
            DeepLink::Slack(slack) => match slack.kind {
                SlackLinkKind::Team { team_id } => {
                    self.resolve_deep_link_workspace(Some(&team_id), None, None, None, window, cx);
                    true
                }
                SlackLinkKind::Channel {
                    channel_id,
                    team_id,
                    message_ts,
                    thread_ts,
                } => {
                    let ch = ChannelId::from(channel_id.as_str());
                    if !matches!(
                        self.resolve_deep_link_workspace(
                            team_id.as_deref(),
                            None,
                            Some(&ch),
                            defer_url,
                            window,
                            cx,
                        ),
                        DeepLinkWorkspace::Ready
                    ) {
                        return true;
                    }
                    self.open_slack_channel_link(
                        &channel_id,
                        thread_ts.map(Ts::new),
                        message_ts.map(Ts::new),
                        window,
                        cx,
                    )
                }
                SlackLinkKind::User { user_id, team_id } => {
                    let domain = slack.extra.get("workspace_domain").map(String::as_str);
                    if !matches!(
                        self.resolve_deep_link_workspace(
                            team_id.as_deref(),
                            domain,
                            None,
                            defer_url,
                            window,
                            cx,
                        ),
                        DeepLinkWorkspace::Ready
                    ) {
                        return true;
                    }
                    let uid = UserId::from(user_id.as_str());
                    self.open_profile(uid, cx);
                    true
                }
                SlackLinkKind::File { file_id, team_id } => {
                    if !matches!(
                        self.resolve_deep_link_workspace(
                            team_id.as_deref(),
                            None,
                            None,
                            defer_url,
                            window,
                            cx,
                        ),
                        DeepLinkWorkspace::Ready
                    ) {
                        return true;
                    }
                    self.navigate_file_target(&file_id, window, cx);
                    true
                }
                SlackLinkKind::Open { team_id, target_id } => {
                    let ch_hint = target_id
                        .as_deref()
                        .filter(|t| {
                            !t.starts_with('U') && !t.starts_with('W') && !t.starts_with('F')
                        })
                        .map(ChannelId::from);
                    let open_defer = target_id.is_some().then_some(()).and(defer_url);
                    if !matches!(
                        self.resolve_deep_link_workspace(
                            team_id.as_deref(),
                            None,
                            ch_hint.as_ref(),
                            open_defer,
                            window,
                            cx,
                        ),
                        DeepLinkWorkspace::Ready
                    ) {
                        return true;
                    }
                    if let Some(target) = target_id {
                        if target.starts_with('U') || target.starts_with('W') {
                            self.open_profile(UserId::from(target.as_str()), cx);
                            return true;
                        }
                        if target.starts_with('F') {
                            self.navigate_file_target(&target, window, cx);
                            return true;
                        }
                        let extra_thread = slack
                            .extra
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("thread_ts"))
                            .and_then(|(_, v)| normalize_slack_ts(v))
                            .map(Ts::new);
                        let extra_msg = slack
                            .extra
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("message"))
                            .and_then(|(_, v)| normalize_slack_ts(v))
                            .map(Ts::new);
                        return self.open_slack_channel_link(
                            &target,
                            extra_thread,
                            extra_msg,
                            window,
                            cx,
                        );
                    }
                    if team_id.is_some() {
                        return true;
                    }
                    notify(
                        "Slack link could not be opened",
                        "This Slack link did not specify a workspace or conversation.",
                        window,
                        cx,
                    );
                    true
                }
            },
            DeepLink::WebClient(web) => {
                let ch_opt = web.channel_id.as_deref().map(ChannelId::from);
                let web_defer = ch_opt.is_some().then_some(()).and(defer_url);
                if !matches!(
                    self.resolve_deep_link_workspace(
                        web.team_id.as_deref(),
                        web.workspace_domain.as_deref(),
                        ch_opt.as_ref(),
                        web_defer,
                        window,
                        cx,
                    ),
                    DeepLinkWorkspace::Ready
                ) {
                    return true;
                }
                let Some(ch) = ch_opt else {
                    return web.team_id.is_some() || web.workspace_domain.is_some();
                };
                self.navigate_channel_target(
                    ch,
                    web.thread_ts.map(Ts::new),
                    web.message_ts.map(Ts::new),
                    cx,
                )
            }
            DeepLink::Huddle {
                team_id,
                channel_id,
                ..
            } => {
                let ch = ChannelId::from(channel_id.as_str());
                if !matches!(
                    self.resolve_deep_link_workspace(
                        team_id.as_deref(),
                        None,
                        Some(&ch),
                        defer_url,
                        window,
                        cx,
                    ),
                    DeepLinkWorkspace::Ready
                ) {
                    return true;
                }
                if self.fixtures.conversation(&ch).is_none() {
                    notify(
                        "Conversation not found",
                        format!("{channel_id} isn't a conversation in this workspace."),
                        window,
                        cx,
                    );
                    return true;
                }
                self.select(ch.clone(), cx);
                self.ask_to_join_huddle(ch, window, cx);
                true
            }
            DeepLink::AppHome {
                team_id,
                workspace_domain,
                app_id,
                tab,
                ..
            } => {
                if !matches!(
                    self.resolve_deep_link_workspace(
                        team_id.as_deref(),
                        workspace_domain.as_deref(),
                        None,
                        defer_url,
                        window,
                        cx,
                    ),
                    DeepLinkWorkspace::Ready
                ) {
                    return true;
                }
                let target_tab = if tab.as_deref() == Some("messages") {
                    ConversationTab::Messages
                } else {
                    ConversationTab::Home
                };
                if let Some(dm) = self.fixtures.dms.iter().find(|c| {
                    c.user
                        .as_ref()
                        .is_some_and(|u| u.as_str() == app_id.as_str())
                        || c.id.as_str() == app_id.as_str()
                }) {
                    let ch = dm.id.clone();
                    self.select(ch, cx);
                    self.select_tab(target_tab, cx);
                    return true;
                }
                if !self.fixtures.sample {
                    let resolved_team = team_id.unwrap_or_else(|| self.team().id.to_string());
                    self.bridge.send(CollabCommand::OpenAppHome {
                        app_id,
                        team_id: resolved_team,
                    });
                }
                true
            }
            DeepLink::Other { .. } => false,
        }
    }

    /// Resolve the target workspace for a deep link by `team_id` or `<domain>.slack.com` subdomain.
    /// Switches to the matching workspace when signed in; defers when the target is an unvisited
    /// live placeholder awaiting its initial snapshot; returns [`DeepLinkWorkspace::Missing`] and
    /// surfaces a clear toast when the target workspace is not signed in.
    fn resolve_deep_link_workspace(
        &mut self,
        team_id: Option<&str>,
        workspace_domain: Option<&str>,
        fallback_channel: Option<&ChannelId>,
        defer_url: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DeepLinkWorkspace {
        if let Some(tid) = team_id {
            let idx = (self.slots.iter())
                .position(|slot| slot.team.id.as_str().eq_ignore_ascii_case(tid));
            if let Some(ix) = idx {
                if ix != self.workspace {
                    self.switch_workspace(ix, window, cx);
                }
                if let Some(url) = defer_url
                    && !self.fixtures.sample
                    && self.fixtures.channels.is_empty()
                    && self.fixtures.dms.is_empty()
                {
                    self.ws.pending_deep_link = Some(url.to_owned());
                    return DeepLinkWorkspace::Deferred;
                }
                return DeepLinkWorkspace::Ready;
            }
            notify(
                "Workspace not signed in",
                format!("Sign in to workspace {tid} to open this Slack link."),
                window,
                cx,
            );
            return DeepLinkWorkspace::Missing;
        }
        if let Some(domain) = workspace_domain {
            let idx = self.slots.iter().position(|slot| {
                !slot.team.domain.is_empty() && slot.team.domain.eq_ignore_ascii_case(domain)
            });
            if let Some(ix) = idx {
                if ix != self.workspace {
                    self.switch_workspace(ix, window, cx);
                }
                if let Some(url) = defer_url
                    && !self.fixtures.sample
                    && self.fixtures.channels.is_empty()
                    && self.fixtures.dms.is_empty()
                {
                    self.ws.pending_deep_link = Some(url.to_owned());
                    return DeepLinkWorkspace::Deferred;
                }
                return DeepLinkWorkspace::Ready;
            }
            // If no workspace domain matched, still allow permalinks whose channel exists in the
            // active workspace (e.g. fixture/offline mode or workspaces with unpopulated domains).
            if fallback_channel.is_some_and(|ch| self.fixtures.conversation(ch).is_some()) {
                return DeepLinkWorkspace::Ready;
            }
            notify(
                "Workspace not signed in",
                format!("Sign in to {domain}.slack.com to open this Slack link."),
                window,
                cx,
            );
            return DeepLinkWorkspace::Missing;
        }
        if let Some(url) = defer_url
            && !self.fixtures.sample
            && self.fixtures.channels.is_empty()
            && self.fixtures.dms.is_empty()
            && matches!(self.ws.reload, Some(Reload::Full))
        {
            self.ws.pending_deep_link = Some(url.to_owned());
            return DeepLinkWorkspace::Deferred;
        }
        DeepLinkWorkspace::Ready
    }

    /// Select `channel` and jump to an exact thread reply, thread root, or message timestamp.
    /// Open the conversation a `slack://` link points at: by id, or by name ("general") as some
    /// links carry. One this workspace does not know gets a notice; the link counts as handled
    /// either way, since a `slack://` link handed to the OS opens the official Slack app.
    fn open_slack_channel_link(
        &mut self,
        target: &str,
        thread_ts: Option<Ts>,
        message_ts: Option<Ts>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut channel = ChannelId::from(target);
        if self.fixtures.conversation(&channel).is_none()
            && let Some(named) = self.fixtures.channel_named(target)
        {
            channel = named.id.clone();
        }
        if !self.navigate_channel_target(channel, thread_ts, message_ts, cx) {
            notify(
                "Conversation not found",
                format!("{target} isn't a conversation in this workspace."),
                window,
                cx,
            );
        }
        true
    }

    fn navigate_channel_target(
        &mut self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        message_ts: Option<Ts>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.fixtures.conversation(&channel).is_none() {
            return false;
        }
        self.select(channel.clone(), cx);
        match (thread_ts, message_ts) {
            (Some(t_ts), Some(m_ts)) => {
                self.open_thread(channel, t_ts, cx);
                self.thread.update(cx, |panel, cx| panel.reveal(m_ts, cx));
            }
            (Some(t_ts), None) => {
                self.open_thread(channel, t_ts.clone(), cx);
                self.thread.update(cx, |panel, cx| panel.reveal(t_ts, cx));
            }
            (None, Some(m_ts)) => {
                self.messages.update(cx, |list, cx| list.reveal(&m_ts, cx));
            }
            (None, None) => {}
        }
        true
    }

    /// Jump to the message carrying `file_id` in the active workspace, or open the Files page.
    fn navigate_file_target(&mut self, file_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut channel_hit: Option<(ChannelId, Ts)> = None;
        for (ch, msgs) in &self.fixtures.messages {
            if let Some(msg) = msgs
                .iter()
                .find(|m| m.files.iter().any(|f| f.id.as_str() == file_id))
            {
                channel_hit = Some((ch.clone(), msg.ts.clone()));
                break;
            }
        }
        if let Some((ch, ts)) = channel_hit {
            let _ = self.navigate_channel_target(ch, None, Some(ts), cx);
            return;
        }
        let mut thread_hit: Option<(ChannelId, Ts, Ts)> = None;
        for ((ch, root_ts), replies) in &self.fixtures.threads {
            if let Some(msg) = replies
                .iter()
                .find(|m| m.files.iter().any(|f| f.id.as_str() == file_id))
            {
                thread_hit = Some((ch.clone(), root_ts.clone(), msg.ts.clone()));
                break;
            }
        }
        if let Some((ch, root_ts, msg_ts)) = thread_hit {
            let _ = self.navigate_channel_target(ch, Some(root_ts), Some(msg_ts), cx);
            return;
        }
        self.open_files(cx);
        notify(
            "Opened Files",
            format!("Looking up file {file_id} in the active workspace."),
            window,
            cx,
        );
    }

    /// Slack's focus mode (the rail's moon): on with Slack's default "Don't turn off", or off.
    /// Syncs DND snooze & automatic focus status with Slack in live mode (`F-SHELL-036`).
    pub(in crate::app) fn toggle_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preset = (!self.ws.self_state.focused()).then_some(FOCUS_UNTIL_OFF);
        self.set_focus(preset, cx);
        self.apply_preferences(window, cx);
    }

    /// The 10-second poll, in every workspace: focus mode or a status ran out, a scheduled
    /// status is due, and Slack's snooze is renewed while a pause outlasts it.
    pub(in crate::app) fn expire_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pause_on_status = self.pause_on_status(cx);
        let now = crate::messages::now_secs();
        let offset = crate::messages::local_offset_now();
        for ix in 0..self.slots.len() {
            let Some(state) = self.self_state_mut(ix) else {
                continue;
            };
            let (out, activated) = state.tick(pause_on_status, now, offset);
            self.deliver_self(ix, out, cx);
            if ix == self.workspace
                && let Some(activated) = activated
            {
                let emoji = activated
                    .resolve_emoji(&self.fixtures)
                    .text(activated.emoji.as_str());
                notify(
                    "Scheduled status active",
                    format!("{emoji} {}", activated.text),
                    window,
                    cx,
                );
            }
        }
    }

    /// Send a presence `tickle` to every signed-in live workspace (active + parked slots) the
    /// user is not manually away in, so none silently goes auto-away while the app is in use.
    fn broadcast_tickle(&self, reason: slackless_core::rtm::TickleReason) {
        if !self.fixtures.sample && !self.ws.self_state.away {
            self.bridge.send(WorkspaceCommand::Tickle {
                reason: reason.clone(),
            });
        }
        for slot in &self.slots {
            if let Some(bridge) = &slot.bridge
                && !slot.state.self_state.away
            {
                bridge.send(WorkspaceCommand::Tickle {
                    reason: reason.clone(),
                });
            }
        }
    }

    /// Whether the user is manually away in every workspace, so no keep-alive is due.
    fn away_everywhere(&self) -> bool {
        self.ws.self_state.away
            && self
                .slots
                .iter()
                .filter(|slot| slot.bridge.is_some())
                .all(|slot| slot.state.self_state.away)
    }

    /// Record explicit user activity (window focus / input) and emit a throttled websocket
    /// `tickle` frame across all live workspaces when active (`F-SHELL-026`).
    pub(in crate::app) fn note_presence_activity(
        &mut self,
        reason: slackless_core::rtm::TickleReason,
    ) {
        let away = self.away_everywhere();
        if let Some(reason) =
            self.idle_presence
                .on_activity(std::time::Instant::now(), away, reason)
        {
            self.broadcast_tickle(reason);
        }
    }

    /// Periodic automatic presence keep-alive driven by the 10s timer (`F-SHELL-026`): checks the
    /// OS HID idle clock and sends `tickle(polling)` every 4 minutes while active, pausing once
    /// OS idle exceeds Slack's 10-minute auto-away threshold.
    pub(in crate::app) fn poll_idle_presence(&mut self) {
        let idle_secs = slackless_platform::system_idle_seconds();
        let away = self.away_everywhere();
        if let Some(reason) = self
            .idle_presence
            .on_poll(std::time::Instant::now(), away, idle_secs)
        {
            self.broadcast_tickle(reason);
        }
    }

    /// Opt-in native macOS Calendar busy-event status sync (`F-SHELL-024`): probes Calendar.app
    /// once per minute off the UI thread when `Settings.calendar_status_sync` is enabled, setting
    /// `:spiral_calendar_pad:` `"In a meeting"` in every workspace while a non-all-day event is
    /// active and clearing it once the meeting ends (never overwriting a status the user set, or
    /// focus mode).
    pub(in crate::app) fn poll_calendar_status(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pause_on_status = self.pause_on_status(cx);
        let enabled = self.preferences.read(cx).settings().calendar_status_sync;
        if !enabled {
            let now = crate::messages::now_secs();
            self.for_each_self(cx, |state| state.calendar_off(pause_on_status, now));
            return;
        }
        let tick = self.calendar_sync_ticks;
        self.calendar_sync_ticks = self.calendar_sync_ticks.wrapping_add(1);
        // Probe immediately on first enabled tick, then once every 60s (6 × 10s).
        if !tick.is_multiple_of(6) {
            return;
        }
        use slackless_platform::CalendarProvider as _;
        if !slackless_platform::current().is_calendar_supported() {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let busy = cx
                .background_executor()
                .spawn(async move { slackless_platform::current().is_calendar_busy() })
                .await;
            let Some(is_busy) = busy else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if !app.preferences.read(cx).settings().calendar_status_sync {
                    return;
                }
                let pause_on_status = app.pause_on_status(cx);
                let now = crate::messages::now_secs();
                app.for_each_self(cx, |state| state.calendar(is_busy, pause_on_status, now));
            });
        })
        .detach();
    }
}

/// Open `url` in the browser selected in Preferences -> Advanced (`OPEN_LINKS`). Falls back to
/// the system default handler when unsupported or on launch errors.
/// [`App::open_external_url`] already applied the protocol allowlist (its scheme is allowed, or
/// the user chose Open link), so this goes past `open_url`'s own check.
fn launch_external_url(url: &str, browser_choice: usize, cx: &mut gpui::App) {
    use slackless_platform::ShellOpener as _;
    if let Some(browser) = crate::preferences::browser_choice_app(browser_choice)
        && slackless_platform::current().open_url_in_browser(url, browser)
    {
        return;
    }
    crate::zoom::open_trusted_url(url, cx);
}

/// Normalize a Slack message or thread timestamp from dotted (`1700000001.234567`),
/// permalink (`p1700000001234567` / `P1700000001234567`), or bare numeric (`1700000001234567`)
/// form. Returns `None` for empty or malformed values.
fn normalize_slack_ts(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 40 {
        return None;
    }
    if let Some(digits) = s.strip_prefix(['p', 'P']) {
        if digits.len() > 6 && digits.bytes().all(|b| b.is_ascii_digit()) {
            let split = digits.len() - 6;
            return Some(format!("{}.{}", &digits[..split], &digits[split..]));
        }
        return None;
    }
    if let Some((secs, frac)) = s.split_once('.') {
        if !secs.is_empty()
            && !frac.is_empty()
            && secs.bytes().all(|b| b.is_ascii_digit())
            && frac.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("{secs}.{frac}"));
        }
        return None;
    }
    if s.len() > 6 && s.bytes().all(|b| b.is_ascii_digit()) {
        let split = s.len() - 6;
        return Some(format!("{}.{}", &s[..split], &s[split..]));
    }
    None
}

/// Whether `url` is a Slack Workflow Builder link trigger (`https://slack.com/shortcuts/Ft...`,
/// `F-COLLAB-319`, `F-COLLAB-376`).
pub(in crate::app) fn is_workflow_trigger_url(url: &str) -> bool {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let Some((authority, path_and_more)) = rest.split_once('/') else {
        return false;
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.contains('?')
        || authority.contains('#')
        || authority
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((h, "443")) => h,
        Some(_) => return false,
        None => authority,
    };
    if host.starts_with('.') || !slackless_core::types::net::is_trusted_slack_host(host) {
        return false;
    }
    let path = path_and_more.split(['?', '#']).next().unwrap_or("");
    let mut segs = path.split('/');
    let Some(first) = segs.next() else {
        return false;
    };
    let Some(id) = segs.next() else {
        return false;
    };
    first == "shortcuts"
        && id.strip_prefix("Ft").is_some_and(|rest_id| {
            !rest_id.is_empty()
                && rest_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::{is_workflow_trigger_url, normalize_slack_ts};

    #[test]
    fn is_workflow_trigger_url_matches_slack_shortcuts_ft_only() {
        assert!(is_workflow_trigger_url(
            "https://slack.com/shortcuts/Ft0123ABC"
        ));
        assert!(is_workflow_trigger_url(
            "https://acme.slack.com/shortcuts/Ft999/run"
        ));
        assert!(is_workflow_trigger_url(
            "https://SLACK.COM/shortcuts/Ft0123ABC"
        ));
        assert!(is_workflow_trigger_url(
            "HTTPS://ACME.SLACK.COM/shortcuts/Ft0123ABC?source=link#go"
        ));
        assert!(is_workflow_trigger_url(
            "https://slack.com:443/shortcuts/Ft0123ABC"
        ));

        // Reject insecure scheme, lookalike/credentialed/malformed hosts, wrong path, or empty Ft ID.
        assert!(!is_workflow_trigger_url(
            "http://slack.com/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url(
            "https://evilslack.com/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url(
            "https://user@acme.slack.com/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url(
            "https://user:pass@slack.com/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url(
            "https://.slack.com/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url(
            "https://a..slack.com/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url(
            "https://slack.com:8443/shortcuts/Ft0123ABC"
        ));
        assert!(!is_workflow_trigger_url("https://slack.com/shortcuts/Ft"));
        assert!(!is_workflow_trigger_url("https://slack.com/shortcuts/Ft/"));
        assert!(!is_workflow_trigger_url(
            "https://slack.com/shortcuts/Ft?x=1"
        ));
        assert!(!is_workflow_trigger_url(
            "https://slack.com/shortcuts/Ft#frag"
        ));
        assert!(!is_workflow_trigger_url(
            "https://slack.com/shortcuts/Ab0123"
        ));
        assert!(!is_workflow_trigger_url(
            "https://acme.slack.com/archives/C0ENG/p1234567890123456"
        ));
        assert!(!is_workflow_trigger_url("https://slack.com"));
    }

    #[test]
    fn normalize_slack_ts_handles_dotted_permalink_and_rejects_empty_or_bad() {
        assert_eq!(
            normalize_slack_ts("1700000001.234567").as_deref(),
            Some("1700000001.234567")
        );
        assert_eq!(
            normalize_slack_ts("p1700000001234567").as_deref(),
            Some("1700000001.234567")
        );
        assert_eq!(
            normalize_slack_ts("P1700000001234567").as_deref(),
            Some("1700000001.234567")
        );
        assert_eq!(
            normalize_slack_ts("1700000001234567").as_deref(),
            Some("1700000001.234567")
        );
        assert_eq!(normalize_slack_ts(""), None);
        assert_eq!(normalize_slack_ts("   "), None);
        assert_eq!(normalize_slack_ts("p123456"), None);
        assert_eq!(normalize_slack_ts("1700.abc"), None);
        assert_eq!(normalize_slack_ts("not-a-ts"), None);
    }

    #[gpui::test]
    fn deep_link_handles_unknown_huddle_bare_open_app_redirect_domain_and_open_ts(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{App, ChannelId, CoreBridge, LinkTarget, fixtures};
        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        cx.run_until_parked();

        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                // Bug 17: unknown-channel huddle and bare slack://open show a toast and return true.
                let before_huddle = window.notifications(cx).len();
                assert!(
                    app.handle_deep_link("slack://huddle?id=C_UNKNOWN", window, cx),
                    "unknown-channel huddle must be handled in-app instead of leaking slack:// externally"
                );
                assert!(
                    window.notifications(cx).len() > before_huddle,
                    "unknown-channel huddle must surface a toast notification"
                );

                let before_open = window.notifications(cx).len();
                assert!(
                    app.handle_deep_link("slack://open", window, cx),
                    "bare slack://open must be handled in-app instead of leaking slack:// externally"
                );
                assert!(
                    window.notifications(cx).len() > before_open,
                    "bare slack://open must surface a toast notification"
                );

                // Bug 16: app_redirect?app=... preserves workspace_domain; unknown domain surfaces toast & returns true.
                let before_app = window.notifications(cx).len();
                assert!(
                    app.handle_deep_link(
                        "https://unknown-ws.slack.com/app_redirect?app=A123",
                        window,
                        cx,
                    ),
                    "app_redirect with unrecognized workspace_domain must be handled in-app"
                );
                assert!(
                    window.notifications(cx).len() > before_app,
                    "app_redirect with unrecognized workspace_domain must notify workspace not signed in"
                );

                // Bug 15: slack://open normalizes p<digits> message ts and ignores empty thread_ts=.
                assert!(app.handle_deep_link(
                    "slack://open?id=C0ENG&message=p1700000001234567&thread_ts=",
                    window,
                    cx,
                ));
                assert_eq!(app.channel, ChannelId::from("C0ENG"));
                assert!(
                    app.thread.read(cx).open_thread().is_none(),
                    "empty thread_ts= on slack://open must not open a bogus empty thread"
                );

                // Channel-only archive link opens channel without needing a message ts.
                let prev = app.channel.clone();
                let other = app
                    .fixtures
                    .channels
                    .iter()
                    .find(|c| c.id != prev)
                    .map(|c| c.id.clone())
                    .expect("sample has at least two channels");
                let url = format!("https://acme.slack.com/archives/{}", other.as_str());
                app.open_link(LinkTarget::Url(url.into()), window, cx);
                assert_eq!(app.channel, other);
            });
        });
    }

    #[gpui::test]
    fn deep_link_to_unvisited_live_workspace_defers_until_snapshot_hydrates_and_never_loops(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{App, ChannelId, CoreBridge, RELOAD_DEBOUNCE};
        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::SharedStore;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Conversation, Team, TeamId, UserId};
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_bridge =
            |tid: &str, domain: &str, channels: &[(&str, &str)], cx: &mut gpui::App| {
                let mut store = Store::open_in_memory().expect("in-memory store");
                let team_id = TeamId::from(tid);
                let team = Team {
                    id: team_id.clone(),
                    name: domain.to_owned(),
                    domain: domain.to_owned(),
                    ..Default::default()
                };
                store.upsert_team(&team_id, &team).expect("upsert team");
                for &(cid, cname) in channels {
                    store
                        .upsert_conversation(
                            &team_id,
                            &Conversation {
                                id: ChannelId::from(cid),
                                name: Some(cname.to_owned()),
                                is_channel: true,
                                is_member: true,
                                ..Default::default()
                            },
                        )
                        .expect("upsert channel");
                }
                let shared: SharedStore = Arc::new(Mutex::new(store));
                let session = Session {
                    team_id,
                    user_id: UserId::from("U0ME"),
                    workspace_url: format!("https://{domain}.slack.com"),
                    xoxc_token: "xoxc-test".into(),
                    d_cookie: "xoxd-test".into(),
                };
                (CoreBridge::test_harness(session, shared, cx).0, team)
            };

        let ((b0, t0), (b1, t1), (b2, t2), (b3, t3)) = cx.update(|cx| {
            (
                make_bridge("T0ALPHA", "alpha", &[("C0GEN", "general")], cx),
                make_bridge(
                    "T1BETA",
                    "beta",
                    &[("C1GEN", "general"), ("C1TARGET", "releases")],
                    cx,
                ),
                make_bridge("T2GAMMA", "gamma", &[("C2REAL", "general")], cx),
                make_bridge("T3DELTA", "delta", &[("C3TARGET", "ops")], cx),
            )
        });
        let mut fx0 = b0.snapshot(&HashMap::new()).expect("snapshot ws0");
        fx0.set_rail_workspaces(vec![t0, t1, t2, t3]);
        let fx0 = Arc::new(fx0);
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(fx0, vec![b0, b1, b2, b3], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // 1. Deep link targeting unvisited live workspace 1 (by domain) queues pending_deep_link
        //    instead of falling through or toasting "Conversation not found", then navigates
        //    cleanly once reload_snapshot hydrates.
        let url_beta = "https://beta.slack.com/archives/C1TARGET/p1700000001000100";
        vcx.update(|window, cx| {
            let before_notifs = window.notifications(cx).len();
            app.update(cx, |a, cx| {
                assert!(
                    a.handle_deep_link(url_beta, window, cx),
                    "deep link to unvisited live workspace must be handled in-app"
                );
                assert_eq!(a.workspace, 1);
                assert!(a.fixtures.channels.is_empty() && a.fixtures.dms.is_empty());
                assert_eq!(a.ws.pending_deep_link.as_deref(), Some(url_beta));
            });
            assert_eq!(
                window.notifications(cx).len(),
                before_notifs,
                "deferring on placeholder workspace must not toast 'Conversation not found'"
            );
        });
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.workspace, 1);
            assert_eq!(a.ws.pending_deep_link, None);
            assert_eq!(
                a.channel,
                ChannelId::from("C1TARGET"),
                "replayed deep link must navigate to the target channel once hydrated"
            );
        });

        // 2. Deep link targeting a non-existent channel in unvisited workspace 2 replays ONCE
        //    after hydration, surfaces "Conversation not found", and never re-queues.
        let url_missing = "slack://channel?team=T2GAMMA&id=C2MISSING";
        let notifs_before_missing = vcx.update(|window, cx| {
            let before = window.notifications(cx).len();
            app.update(cx, |a, cx| {
                assert!(a.handle_deep_link(url_missing, window, cx));
                assert_eq!(a.workspace, 2);
                assert_eq!(a.ws.pending_deep_link.as_deref(), Some(url_missing));
            });
            assert_eq!(window.notifications(cx).len(), before);
            before
        });
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            assert_eq!(a.workspace, 2);
            assert_eq!(
                a.ws.pending_deep_link, None,
                "missing target after hydration must never re-queue"
            );
            assert!(
                window.notifications(cx).len() > notifs_before_missing,
                "missing target after hydration must surface 'Conversation not found'"
            );
        });

        // 3. Manual workspace switch before hydration clears pending_deep_link cleanly.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                assert!(
                    a.handle_deep_link("slack://channel?team=T3DELTA&id=C3TARGET", window, cx,)
                );
                assert_eq!(a.workspace, 3);
                assert!(a.ws.pending_deep_link.is_some());
                a.switch_workspace(0, window, cx);
                assert_eq!(a.workspace, 0);
                assert_eq!(a.ws.pending_deep_link, None);
                assert_eq!(a.slots[3].state.pending_deep_link, None);
            });
        });
    }
}
