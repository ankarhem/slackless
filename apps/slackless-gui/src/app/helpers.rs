//! Pure stateless helpers: permalink/tag parsing, emoticons, link safety, and demo data.

use super::*;

/// The conversation a workspace opens on: its first DM, else its first channel.
/// The conversation to open: the one most recently read in Slack (live), else the first DM or
/// channel.
/// The in-app target of a Slack permalink (`https://<team>.slack.com/archives/...`).
pub(super) struct Permalink {
    pub(super) channel: ChannelId,
    /// The message the link points at (the `p<ts>` path segment).
    pub(super) ts: Ts,
    /// The thread the link opens into, when it is a thread link (`?thread_ts=`).
    pub(super) thread_ts: Option<Ts>,
}

/// Parse a Slack permalink; `None` for anything else (or a malformed one).
pub(super) fn parse_permalink(url: &str) -> Option<Permalink> {
    let without_fragment = url.trim().split('#').next().unwrap_or("");
    let (base, query) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));
    let (scheme, rest) = base.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let mut path = rest.split('/');
    let host = path.next()?;
    if host.starts_with('.')
        || host.contains('@')
        || host.contains(':')
        || host.eq_ignore_ascii_case("slack.com")
        || !slackless_core::types::net::is_trusted_slack_host(host)
    {
        return None;
    }
    if path.next()? != "archives" {
        return None;
    }
    let channel = path.next()?.trim();
    if channel.is_empty() {
        return None;
    }
    let ts = ts_from_permalink(path.next()?.trim())?;
    let mut permalink = Permalink {
        channel: ChannelId::from(channel),
        ts,
        thread_ts: None,
    };
    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "thread_ts" => permalink.thread_ts = Some(Ts::new(value)),
            // A thread link's channel rides the `cid` query parameter (DMs).
            "cid" => permalink.channel = ChannelId::from(value),
            _ => {}
        }
    }
    Some(permalink)
}

/// `p1234567890123456` back to Slack's `ts` (`1234567890.123456`): the permalink form drops
/// the dot before the six-digit fraction.
pub(super) fn ts_from_permalink(digits: &str) -> Option<Ts> {
    let digits = digits.strip_prefix('p')?;
    if digits.len() < 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (secs, fraction) = digits.split_at(digits.len() - 6);
    Some(Ts::new(format!("{secs}.{fraction}")))
}

pub(super) fn first_conversation(fixtures: &Fixtures) -> ChannelId {
    let last_read = fixtures
        .counts
        .values()
        .filter(|counts| counts.last_read.is_some() && fixtures.conversation(&counts.id).is_some())
        .max_by(|a, b| a.last_read.cmp(&b.last_read));
    last_read
        .map(|counts| counts.id.clone())
        .or_else(|| {
            fixtures
                .dms
                .first()
                .or(fixtures.channels.first())
                .map(|c| c.id.clone())
        })
        .unwrap_or_default()
}

/// Whether a `ConversationCounts` entry represents a DM or group DM (MPIM) from counts data alone.
pub(super) fn is_dm_count(entry: &ConversationCounts) -> bool {
    entry.dm_count > 0 || entry.id.as_str().starts_with('D')
}

/// Derive a workspace switcher tile's badge from a background workspace's `client.counts`
/// and Activity unread count (`F-CORE-006`). Mirrors `Sidebar::badge_count`
/// (`activity_unread + dm_unreads`) so channel `@mentions` (already counted in
/// `activity_unread`) are never double-counted across workspace switches.
#[cfg(test)]
pub(super) fn workspace_badge_from_counts(
    counts: &HashMap<ChannelId, ConversationCounts>,
    activity_unread: u32,
) -> WorkspaceBadge {
    workspace_badge_from_counts_with(
        counts,
        activity_unread,
        |_, entry| is_dm_count(entry),
        |_| false,
    )
}

/// Same as [`workspace_badge_from_counts`], using `is_dm` to classify conversations (for
/// example from `WorkspaceState::dm_channels` and parked fixtures) and `is_muted` to suppress
/// muted conversations without mentions (matching `Sidebar::unread_in`).
pub(super) fn workspace_badge_from_counts_with(
    counts: &HashMap<ChannelId, ConversationCounts>,
    activity_unread: u32,
    is_dm: impl Fn(&ChannelId, &ConversationCounts) -> bool,
    is_muted: impl Fn(&ChannelId) -> bool,
) -> WorkspaceBadge {
    let mut mentions = activity_unread;
    let mut has_unreads = activity_unread > 0;
    for (id, entry) in counts {
        if is_muted(id) && entry.effective_mentions() == 0 {
            continue;
        }
        if entry.is_unread() {
            has_unreads = true;
        }
        if is_dm(id, entry) {
            let dm_unreads = entry.effective_mentions().max(u32::from(entry.is_unread()));
            mentions = mentions.saturating_add(dm_unreads);
        }
    }
    WorkspaceBadge {
        mentions,
        has_unreads,
    }
}

/// Whether a system notification tag is a Daily Catch-Up reminder (`catchup:<YYYY-MM-DD>`).
pub(super) fn is_catchup_notification_tag(tag: &str) -> bool {
    tag.strip_prefix("catchup:")
        .is_some_and(|rest| !rest.trim().is_empty())
}

/// Decoded target of a clicked OS system notification (`F-SHELL-171`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NotificationTarget {
    Message {
        workspace: Option<usize>,
        channel: ChannelId,
        ts: Ts,
        thread_ts: Option<Ts>,
    },
    Later {
        workspace: Option<usize>,
        channel: ChannelId,
        ts: Ts,
    },
    HuddleInvite {
        workspace: Option<usize>,
        channel: ChannelId,
        #[allow(dead_code)]
        call_id: String,
    },
}

/// Build a workspace-scoped notification tag for a message or thread reply
/// (`ws:<workspace_index>:msg:<channel>:<ts>[:<thread_ts>]`), shared across foreground and
/// background dispatch so cross-workspace Slack Connect channels never collide and workspace
/// switches never double-notify.
pub(super) fn message_notification_tag(
    ws_index: usize,
    channel: &ChannelId,
    ts: &Ts,
    thread_ts: Option<&Ts>,
) -> String {
    match thread_ts.filter(|t| !t.as_str().is_empty() && *t != ts) {
        Some(root) => format!("ws:{ws_index}:msg:{channel}:{ts}:{root}"),
        None => format!("ws:{ws_index}:msg:{channel}:{ts}"),
    }
}

/// Whether a message subtype is a thread reply broadcast to the main channel timeline
/// (`thread_broadcast` or legacy `reply_broadcast`).
pub(super) fn is_thread_broadcast(subtype: Option<&slackless_core::types::MessageSubtype>) -> bool {
    matches!(
        subtype,
        Some(
            slackless_core::types::MessageSubtype::ThreadBroadcast
                | slackless_core::types::MessageSubtype::ReplyBroadcast
        )
    )
}

/// Decode a system notification tag (`ws:<workspace_index>:msg:<channel>:<ts>[:<thread_ts>]`,
/// legacy `msg:<channel>:<ts>[:<thread_ts>]`,
/// legacy `bg:<workspace_index>:<channel>:<ts>[:<thread_ts>]`,
/// `later:<workspace_index>:<channel>:<ts>`, legacy `later:<channel>:<ts>`,
/// `huddle-invite:<workspace_index>:<channel>:<call_id>`, or legacy
/// `huddle-invite:<channel>:<call_id>`) (`F-SHELL-171`).
pub(super) fn parse_notification_target(tag: &str) -> Option<NotificationTarget> {
    if let Some(rest) = tag.strip_prefix("ws:") {
        let mut parts = rest.split(':');
        let ws_str = parts.next()?;
        let ws: usize = ws_str.parse().ok()?;
        if parts.next()? != "msg" {
            return None;
        }
        let channel = parts.next()?;
        let ts = parts.next()?;
        let thread_ts = match (parts.next(), parts.next()) {
            (None, None) => None,
            (Some(root), None) if !root.is_empty() => Some(Ts::from(root)),
            _ => return None,
        };
        return (!channel.is_empty() && !ts.is_empty()).then(|| NotificationTarget::Message {
            workspace: Some(ws),
            channel: ChannelId::from(channel),
            ts: Ts::from(ts),
            thread_ts,
        });
    }
    if let Some(rest) = tag.strip_prefix("huddle-invite:") {
        let mut parts = rest.splitn(3, ':');
        let first = parts.next()?;
        let second = parts.next()?;
        return match parts.next() {
            Some(third) => {
                let ws: usize = first.parse().ok()?;
                (!second.is_empty() && !third.is_empty()).then(|| {
                    NotificationTarget::HuddleInvite {
                        workspace: Some(ws),
                        channel: ChannelId::from(second),
                        call_id: third.to_owned(),
                    }
                })
            }
            None => (!first.is_empty() && !second.is_empty()).then(|| {
                NotificationTarget::HuddleInvite {
                    workspace: None,
                    channel: ChannelId::from(first),
                    call_id: second.to_owned(),
                }
            }),
        };
    }
    if let Some(rest) = tag.strip_prefix("later:") {
        let mut parts = rest.split(':');
        let first = parts.next()?;
        let second = parts.next()?;
        return match (parts.next(), parts.next()) {
            (Some(third), None) => {
                let ws: usize = first.parse().ok()?;
                (!second.is_empty() && !third.is_empty()).then(|| NotificationTarget::Later {
                    workspace: Some(ws),
                    channel: ChannelId::from(second),
                    ts: Ts::from(third),
                })
            }
            (None, None) => {
                (!first.is_empty() && !second.is_empty()).then(|| NotificationTarget::Later {
                    workspace: None,
                    channel: ChannelId::from(first),
                    ts: Ts::from(second),
                })
            }
            _ => None,
        };
    }
    if let Some(rest) = tag.strip_prefix("bg:") {
        let mut parts = rest.split(':');
        let ws_str = parts.next()?;
        let ws: usize = ws_str.parse().ok()?;
        let channel = parts.next()?;
        let ts = parts.next()?;
        let thread_ts = match (parts.next(), parts.next()) {
            (None, None) => None,
            (Some(root), None) if !root.is_empty() => Some(Ts::from(root)),
            _ => return None,
        };
        return (!channel.is_empty() && !ts.is_empty()).then(|| NotificationTarget::Message {
            workspace: Some(ws),
            channel: ChannelId::from(channel),
            ts: Ts::from(ts),
            thread_ts,
        });
    }
    if let Some(rest) = tag.strip_prefix("msg:") {
        let mut parts = rest.split(':');
        let channel = parts.next()?;
        let ts = parts.next()?;
        let thread_ts = match (parts.next(), parts.next()) {
            (None, None) => None,
            (Some(root), None) if !root.is_empty() => Some(Ts::from(root)),
            _ => return None,
        };
        return (!channel.is_empty() && !ts.is_empty()).then(|| NotificationTarget::Message {
            workspace: None,
            channel: ChannelId::from(channel),
            ts: Ts::from(ts),
            thread_ts,
        });
    }
    None
}

/// Decode a system notification tag (`msg:<channel>:<ts>` or `later:<channel>:<ts>`).
#[cfg(test)]
pub(super) fn parse_notification_tag(tag: &str) -> Option<(ChannelId, Ts)> {
    let rest = tag
        .strip_prefix("msg:")
        .or_else(|| tag.strip_prefix("later:"))?;
    let (channel, ts) = rest.split_once(':')?;
    (!channel.is_empty() && !ts.is_empty()).then(|| (ChannelId::from(channel), Ts::from(ts)))
}

/// First `@here` / `@channel` / `@everyone` broadcast inside `content`, if any.
pub(super) fn broadcast_kind(content: &MessageContent) -> Option<BroadcastRange> {
    fn scan_elements(elements: &[RichTextElement]) -> Option<BroadcastRange> {
        elements.iter().find_map(|el| match el {
            RichTextElement::Broadcast(b) => Some(b.range.clone()),
            _ => None,
        })
    }
    fn scan_containers(containers: &[RichTextContainer]) -> Option<BroadcastRange> {
        containers.iter().find_map(|c| match c {
            RichTextContainer::Section(s) => scan_elements(&s.elements),
            RichTextContainer::Header(h) => scan_elements(&h.elements),
            RichTextContainer::Quote(q) => scan_elements(&q.elements),
            RichTextContainer::List(l) => scan_containers(&l.elements),
            RichTextContainer::Preformatted(_)
            | RichTextContainer::Divider(_)
            | RichTextContainer::Unknown { .. } => None,
        })
    }
    content.blocks.iter().find_map(|block| match block {
        Block::RichText(rt) => scan_containers(&rt.elements),
        Block::Unknown { .. } => None,
    })
}

/// Drop a failed lazy tab load so its tab shows loading again while it is re-requested.
pub(super) fn forget_failure<T>(loaded: &mut ChannelCache<Loaded<T>>, channel: &ChannelId) {
    if loaded.get(channel).is_some_and(Result::is_err) {
        loaded.remove(channel);
    }
}

/// Howard Hinnant's `civil_from_days`: convert days since 1970-01-01 into `(year, month, day)`.
#[cfg(test)]
pub(super) fn civil_from_days(days: i64) -> (i32, u32, u32) {
    slackless_core::types::time::civil_from_days(days)
}

/// Heuristic for external link warning (`Preferences -> Advanced -> Warn me about potentially
/// malicious links`): flags non-HTTPS links, credentialed URLs (`user@host`), punycode IDN
/// hosts (`xn--`), or raw IPv4 hosts.
pub(super) fn is_suspicious_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") {
        return true;
    }
    let Some(rest) = lower.strip_prefix("https://") else {
        return !lower.starts_with("mailto:");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return true;
    }
    let host = authority.split(':').next().unwrap_or("");
    if host.contains("xn--") {
        return true;
    }
    !host.is_empty() && host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Enable or disable Launch at login through [`slackless_platform::LaunchAtLogin`].
/// No-op during tests or on platforms without a backend yet.
pub(super) fn sync_launch_at_login(enabled: bool) {
    #[cfg(not(test))]
    {
        use slackless_platform::LaunchAtLogin as _;
        slackless_platform::current().set_launch_at_login(enabled);
    }
    #[cfg(test)]
    let _ = enabled;
}

/// Whether `text` (Slack's mrkdwn) is for `me`: it mentions them (`<@U…>`), broadcasts
/// (`@here`, `@channel`, `@everyone`), or holds one of the comma-separated notification
/// `keywords` (case-insensitive).
#[cfg(test)]
pub(super) fn mentions_me(text: &str, me: &UserId, keywords: &str) -> bool {
    mentions_me_for_notifications(text, me, &HashSet::new(), keywords, true)
}

/// Notification-policy variant of [`mentions_me`]: matches direct `<@U…>`, member usergroups
/// (`<!subteam^S…>`), comma-separated `keywords` (case-insensitive), and — only when
/// `include_channel_mentions` is true — channel-wide broadcasts (`<!here>`, `<!channel>`,
/// `<!everyone>`).
pub(super) fn mentions_me_for_notifications(
    text: &str,
    me: &UserId,
    self_usergroups: &HashSet<slackless_core::types::UsergroupId>,
    keywords: &str,
    include_channel_mentions: bool,
) -> bool {
    let mention = format!("<@{me}");
    let tagged = text
        .match_indices(&mention)
        .any(|(at, _)| matches!(text[at + mention.len()..].chars().next(), Some('>' | '|')));
    if tagged {
        return true;
    }
    if include_channel_mentions
        && ["<!here", "<!channel", "<!everyone"].iter().any(|b| {
            text.match_indices(b)
                .any(|(at, _)| matches!(text[at + b.len()..].chars().next(), Some('>' | '|')))
        })
    {
        return true;
    }
    if !self_usergroups.is_empty() && text.contains("<!subteam^") {
        let subteam_tagged = self_usergroups.iter().any(|ug| {
            let token = format!("<!subteam^{ug}");
            text.match_indices(&token)
                .any(|(at, _)| matches!(text[at + token.len()..].chars().next(), Some('>' | '|')))
        });
        if subteam_tagged {
            return true;
        }
    }
    let lower = text.to_lowercase();
    (keywords.split(',').map(str::trim))
        .filter(|keyword| !keyword.is_empty())
        .any(|keyword| lower.contains(&keyword.to_lowercase()))
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(in crate::app) struct TestRecordingPlatform {
    pub(in crate::app) announced: Arc<std::sync::Mutex<Vec<String>>>,
    pub(in crate::app) notified: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

#[cfg(test)]
impl platform::Notifier for TestRecordingPlatform {
    fn notify(&self, title: &str, body: &str) {
        self.notified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((title.to_owned(), body.to_owned()));
    }
}

#[cfg(test)]
impl platform::BadgeSetter for TestRecordingPlatform {
    fn set_badge(&self, _label: Option<&str>) {}
}

#[cfg(test)]
impl platform::IconSetter for TestRecordingPlatform {
    fn set_icon(&self, _png: &[u8]) {}
}

#[cfg(test)]
impl platform::AboutPanel for TestRecordingPlatform {
    fn show_about(&self) {}
}

#[cfg(test)]
impl platform::FullScreenItem for TestRecordingPlatform {
    fn drop_system_full_screen_item(&self) {}
}

#[cfg(test)]
impl platform::SoundPlayer for TestRecordingPlatform {
    fn play_sound(&self, _data: &[u8]) {}
}

#[cfg(test)]
impl platform::StatusBarItem for TestRecordingPlatform {
    fn update_status_bar(&self, _icon_png: Option<&[u8]>, _state: &platform::StatusBarState) {}
    fn take_status_bar_action(&self) -> Option<platform::StatusBarAction> {
        None
    }
}

#[cfg(test)]
impl platform::AttentionRequester for TestRecordingPlatform {
    fn request_attention(&self, _critical: bool) {}
}

#[cfg(test)]
impl platform::SpellChecker for TestRecordingPlatform {
    fn check_spelling(&self, _text: &str, _language: Option<&str>) -> Vec<platform::Misspelling> {
        Vec::new()
    }
    fn spelling_guesses(&self, _word: &str, _language: Option<&str>) -> Vec<String> {
        Vec::new()
    }
    fn learn_word(&self, _word: &str) {}
}

#[cfg(test)]
impl platform::ShellOpener for TestRecordingPlatform {
    fn open_file(&self, _path: &std::path::Path) -> Result<(), String> {
        Ok(())
    }
    fn reveal_in_file_manager(&self, _path: &std::path::Path) -> Result<(), String> {
        Ok(())
    }
    fn open_url_in_browser(&self, _url: &str, _browser: platform::BrowserApp) -> bool {
        false
    }
}

#[cfg(test)]
impl platform::LaunchAtLogin for TestRecordingPlatform {
    fn set_launch_at_login(&self, _enabled: bool) {}
}

#[cfg(test)]
impl platform::CalendarProvider for TestRecordingPlatform {
    fn is_calendar_busy(&self) -> Option<bool> {
        None
    }
}

#[cfg(test)]
impl platform::SpeechAnnouncer for TestRecordingPlatform {
    fn announce(&self, text: &str) {
        self.announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text.to_owned());
    }
}

#[cfg(test)]
mod notification_tag_tests {
    use super::{
        NotificationTarget, civil_from_days, is_catchup_notification_tag, is_suspicious_url,
        parse_notification_target,
    };
    use crate::composer::convert_emoticons;
    use crate::messages::parse_local_schedule;
    use slackless_core::types::{ChannelId, Ts};

    #[test]
    fn parses_foreground_and_background_workspace_notification_tags() {
        assert_eq!(
            parse_notification_target("bg:2:C0ABC:1700000001.000100"),
            Some(NotificationTarget::Message {
                workspace: Some(2),
                channel: ChannelId::from("C0ABC"),
                ts: Ts::from("1700000001.000100"),
                thread_ts: None,
            })
        );
        assert_eq!(
            parse_notification_target("bg:1:C1:1700.002:1700.001"),
            Some(NotificationTarget::Message {
                workspace: Some(1),
                channel: ChannelId::from("C1"),
                ts: Ts::from("1700.002"),
                thread_ts: Some(Ts::from("1700.001")),
            })
        );
        assert_eq!(
            parse_notification_target("msg:D0XYZ:1700000002.000200"),
            Some(NotificationTarget::Message {
                workspace: None,
                channel: ChannelId::from("D0XYZ"),
                ts: Ts::from("1700000002.000200"),
                thread_ts: None,
            })
        );
        assert_eq!(
            parse_notification_target("msg:C1:1700.002:1700.001"),
            Some(NotificationTarget::Message {
                workspace: None,
                channel: ChannelId::from("C1"),
                ts: Ts::from("1700.002"),
                thread_ts: Some(Ts::from("1700.001")),
            })
        );
        assert_eq!(
            parse_notification_target("later:1:C_WS1:1700000003.000300"),
            Some(NotificationTarget::Later {
                workspace: Some(1),
                channel: ChannelId::from("C_WS1"),
                ts: Ts::from("1700000003.000300"),
            })
        );
        assert_eq!(
            parse_notification_target("later:1:F0123:file"),
            Some(NotificationTarget::Later {
                workspace: Some(1),
                channel: ChannelId::from("F0123"),
                ts: Ts::from("file"),
            })
        );
        assert_eq!(
            parse_notification_target("later:C0ENG:1700000003.000300"),
            Some(NotificationTarget::Later {
                workspace: None,
                channel: ChannelId::from("C0ENG"),
                ts: Ts::from("1700000003.000300"),
            })
        );
        assert_eq!(
            parse_notification_target("huddle-invite:1:C0ENG:R0CALL1"),
            Some(NotificationTarget::HuddleInvite {
                workspace: Some(1),
                channel: ChannelId::from("C0ENG"),
                call_id: "R0CALL1".to_owned(),
            })
        );
        assert_eq!(
            parse_notification_target("huddle-invite:C0ENG:R0CALL1"),
            Some(NotificationTarget::HuddleInvite {
                workspace: None,
                channel: ChannelId::from("C0ENG"),
                call_id: "R0CALL1".to_owned(),
            })
        );
        assert_eq!(
            parse_notification_target("huddle-invite:bad:C0ENG:R0CALL1"),
            None
        );
        assert_eq!(parse_notification_target("huddle-invite:1::R0CALL1"), None);
        assert_eq!(parse_notification_target("huddle-invite:1:C0ENG:"), None);
        assert_eq!(parse_notification_target("huddle-invite:C0ENG:"), None);
        assert_eq!(parse_notification_target("huddle-invite:onlyone"), None);
        assert_eq!(parse_notification_target("bg:bad:C0:1.0"), None);
        assert_eq!(parse_notification_target("bg:1:C1:1700.002:"), None);
        assert_eq!(parse_notification_target("msg:C1:1700.002:"), None);
        assert_eq!(
            parse_notification_target("msg:C1:1700.002:1700.001:extra"),
            None
        );
        assert_eq!(parse_notification_target("later:bad:C1:1700.003"), None);
        assert_eq!(parse_notification_target("later:1::1700.003"), None);
        assert_eq!(parse_notification_target("later:1:C1:"), None);
        assert_eq!(parse_notification_target("later:C1:"), None);
        assert_eq!(parse_notification_target("later:onlyone"), None);
        assert!(is_catchup_notification_tag("catchup:2026-11-26"));
        assert!(!is_catchup_notification_tag("catchup:"));
        assert!(!is_catchup_notification_tag("msg:C0:1.0"));
    }

    #[test]
    fn workspace_badge_from_counts_mirrors_sidebar_without_double_counting_channel_mentions() {
        use super::{is_dm_count, workspace_badge_from_counts, workspace_badge_from_counts_with};
        use crate::sidebar::WorkspaceBadge;
        use slackless_core::api::{ClientCounts, ConversationCounts};
        use std::collections::{HashMap, HashSet};

        // Channel @mentions are already included in `activity_unread` and must not be added twice.
        let mut counts = HashMap::new();
        counts.insert(
            ChannelId::from("C0ENG"),
            ConversationCounts {
                id: ChannelId::from("C0ENG"),
                has_unreads: true,
                mention_count: 2,
                ..Default::default()
            },
        );
        assert_eq!(
            workspace_badge_from_counts(&counts, 2),
            WorkspaceBadge {
                mentions: 2,
                has_unreads: true,
            }
        );

        // DMs (`D...`) and MPIMs (`C...` recorded in `WorkspaceState::dm_channels`) add on top of
        // `activity_unread` without stamping `ConversationCounts::extra`.
        let mut ws = crate::app::WorkspaceState::default();
        ws.fold_counts(&ClientCounts {
            channels: vec![ConversationCounts {
                id: ChannelId::from("C0ENG"),
                has_unreads: true,
                mention_count: 2,
                ..Default::default()
            }],
            ims: vec![ConversationCounts {
                id: ChannelId::from("D0ALICE"),
                has_unreads: true,
                dm_count: 2,
                ..Default::default()
            }],
            mpims: vec![ConversationCounts {
                id: ChannelId::from("C0MPIM"),
                has_unreads: true,
                mention_count: 1,
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(ws.dm_channels.contains(&ChannelId::from("D0ALICE")));
        assert!(ws.dm_channels.contains(&ChannelId::from("C0MPIM")));
        assert!(!ws.dm_channels.contains(&ChannelId::from("C0ENG")));
        assert!(
            ws.counts
                .get(&ChannelId::from("C0MPIM"))
                .expect("mpim count")
                .extra
                .is_empty(),
            "folding counts must not mutate ConversationCounts::extra"
        );
        assert_eq!(
            workspace_badge_from_counts_with(
                &ws.counts,
                1,
                |id, entry| ws.dm_channels.contains(id) || is_dm_count(entry),
                |_| false,
            ),
            WorkspaceBadge {
                mentions: 4,
                has_unreads: true,
            }
        );

        // Muted channels and muted DMs without mentions must not flip `has_unreads` or bump
        // `mentions`; muted entries WITH mentions still surface (matching `Sidebar::unread_in`).
        let mut muted_counts = HashMap::new();
        muted_counts.insert(
            ChannelId::from("C0MUTED_CH"),
            ConversationCounts {
                id: ChannelId::from("C0MUTED_CH"),
                has_unreads: true,
                mention_count: 0,
                ..Default::default()
            },
        );
        muted_counts.insert(
            ChannelId::from("D0MUTED_DM"),
            ConversationCounts {
                id: ChannelId::from("D0MUTED_DM"),
                has_unreads: true,
                mention_count: 0,
                dm_count: 0,
                ..Default::default()
            },
        );
        let muted: HashSet<ChannelId> = [
            ChannelId::from("C0MUTED_CH"),
            ChannelId::from("D0MUTED_DM"),
            ChannelId::from("C0MUTED_MPIM"),
        ]
        .into_iter()
        .collect();
        let dm_channels: HashSet<ChannelId> = [
            ChannelId::from("D0MUTED_DM"),
            ChannelId::from("C0MUTED_MPIM"),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            workspace_badge_from_counts_with(
                &muted_counts,
                0,
                |id, entry| dm_channels.contains(id) || is_dm_count(entry),
                |id| muted.contains(id),
            ),
            WorkspaceBadge {
                mentions: 0,
                has_unreads: false,
            }
        );

        // Muted MPIM with a mention still surfaces its mention count and `has_unreads`.
        muted_counts.insert(
            ChannelId::from("C0MUTED_MPIM"),
            ConversationCounts {
                id: ChannelId::from("C0MUTED_MPIM"),
                has_unreads: true,
                mention_count: 2,
                ..Default::default()
            },
        );
        assert_eq!(
            workspace_badge_from_counts_with(
                &muted_counts,
                0,
                |id, entry| dm_channels.contains(id) || is_dm_count(entry),
                |id| muted.contains(id),
            ),
            WorkspaceBadge {
                mentions: 2,
                has_unreads: true,
            }
        );

        // Empty counts still preserve non-zero `activity_unread`.
        let empty = HashMap::new();
        assert_eq!(
            workspace_badge_from_counts(&empty, 3),
            WorkspaceBadge {
                mentions: 3,
                has_unreads: true,
            }
        );
    }

    #[test]
    fn is_suspicious_url_flags_insecure_and_deceptive_urls() {
        // Non-HTTPS & dangerous schemes
        assert!(is_suspicious_url("http://example.com"));
        assert!(is_suspicious_url("HTTP://EXAMPLE.COM/path"));
        assert!(is_suspicious_url("javascript:alert(1)"));
        assert!(is_suspicious_url("file:///etc/passwd"));
        assert!(is_suspicious_url("ftp://files.example.com/a"));
        assert!(is_suspicious_url("data:text/html,<h1>hi</h1>"));

        // Credentialed authority (phishing user@host)
        assert!(is_suspicious_url("https://slack.com@evil.example/login"));
        assert!(is_suspicious_url("https://user:pass@example.com"));

        // Punycode IDN homographs
        assert!(is_suspicious_url("https://xn--80ak6aa92e.com/signin"));
        assert!(is_suspicious_url("https://sub.XN--p1ai/path"));

        // Raw IPv4 hosts (with or without port/path)
        assert!(is_suspicious_url("https://127.0.0.1"));
        assert!(is_suspicious_url("https://192.168.1.10:8443/admin"));
        assert!(is_suspicious_url("https://10.0.0.1/path?x=1"));

        // Clean HTTPS domains, ports, queries with `@`, and mailto:
        assert!(!is_suspicious_url("https://example.com"));
        assert!(!is_suspicious_url(
            "  https://docs.slack.com:443/reference?email=a@b.com  "
        ));
        assert!(!is_suspicious_url(
            "https://sub.domain.co.uk/path#user@frag"
        ));
        assert!(!is_suspicious_url("mailto:alice@example.com"));
        assert!(!is_suspicious_url("MAILTO:bob@example.com"));
    }

    #[test]
    fn convert_emoticons_handles_all_twelve_boundaries_and_code_spans() {
        let cases = [
            (":-)", ":slightly_smiling_face:"),
            (":)", ":slightly_smiling_face:"),
            (":-D", ":smiley:"),
            (":D", ":smiley:"),
            (":-(", ":disappointed:"),
            (":(", ":disappointed:"),
            (";-)", ":wink:"),
            (";)", ":wink:"),
            (":-P", ":stuck_out_tongue:"),
            (":P", ":stuck_out_tongue:"),
            ("<3", ":heart:"),
            (":/", ":confused:"),
        ];
        for (raw, expected) in cases {
            assert_eq!(convert_emoticons(raw), expected, "bare {raw}");
            assert_eq!(
                convert_emoticons(&format!("hi {raw}!")),
                format!("hi {expected}!"),
                "punctuated {raw}"
            );
            assert_eq!(
                convert_emoticons(&format!("({raw}.")),
                format!("({expected}."),
                "after paren {raw}"
            );
        }

        // Boundary rules: mid-word or URLs must NOT convert.
        assert_eq!(convert_emoticons("a:)"), "a:)");
        assert_eq!(convert_emoticons(":)x"), ":)x");
        assert_eq!(
            convert_emoticons("https://example.com"),
            "https://example.com"
        );
        assert_eq!(convert_emoticons("foo<3bar"), "foo<3bar");
        assert_eq!(convert_emoticons("a:/b"), "a:/b");

        // Inline code and fenced code blocks are skipped, and conversion resumes afterward.
        assert_eq!(
            convert_emoticons("hi `:)` and :)"),
            "hi `:)` and :slightly_smiling_face:"
        );
        assert_eq!(
            convert_emoticons("before :)\n```\n:) <3 :D\n```\nafter ;)!"),
            "before :slightly_smiling_face:\n```\n:) <3 :D\n```\nafter :wink:!"
        );
    }

    #[test]
    fn civil_from_days_handles_epoch_leap_years_and_negative_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(11_017), (2000, 3, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(19_783), (2024, 3, 1));
        // 2100 is not a leap year (divisible by 100, not 400): 2099-12-31 -> +59 days = 2100-02-28, +60 = 2100-03-01.
        assert_eq!(civil_from_days(47_540), (2100, 2, 28));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
    }

    #[test]
    fn parse_local_schedule_validates_bounds_and_rejects_past_or_malformed() {
        // Far-future valid date & time succeeds.
        let future = parse_local_schedule("2099-06-15", "14:30");
        assert!(future.is_some());
        assert!(parse_local_schedule("2099-02-28", "00:00").is_some());
        assert!(parse_local_schedule("2096-02-29", "23:59").is_some());

        // Invalid times
        assert_eq!(parse_local_schedule("2099-06-15", "24:00"), None);
        assert_eq!(parse_local_schedule("2099-06-15", "12:60"), None);
        assert_eq!(parse_local_schedule("2099-06-15", "-1:00"), None);
        assert_eq!(parse_local_schedule("2099-06-15", "12:-5"), None);
        assert_eq!(parse_local_schedule("2099-06-15", "noon"), None);
        assert_eq!(parse_local_schedule("2099-06-15", "12"), None);

        // Invalid / malformed dates
        assert_eq!(parse_local_schedule("not-a-date", "12:00"), None);
        assert_eq!(parse_local_schedule("2099-13-01", "12:00"), None);
        assert_eq!(parse_local_schedule("2099-02-29", "12:00"), None);

        // Past timestamps (<= now + 30) are rejected.
        assert_eq!(parse_local_schedule("2020-01-01", "12:00"), None);
        let now = crate::drafts::now_secs() as i64 + crate::messages::local_offset_now();
        let (y, m, d) = civil_from_days(now.div_euclid(86_400));
        let secs = now.rem_euclid(86_400);
        let date = format!("{y:04}-{m:02}-{d:02}");
        let time = format!("{:02}:{:02}", secs / 3_600, (secs % 3_600) / 60);
        assert_eq!(
            parse_local_schedule(&date, &time),
            None,
            "current minute is <= now + 30 and must be rejected"
        );
    }

    #[test]
    fn parse_permalink_strips_fragments_ignores_empty_cid_and_rejects_malformed_hosts() {
        use super::parse_permalink;

        // Fragment after path segment and after query string must be stripped.
        let frag_path =
            parse_permalink("https://acme.slack.com/archives/C0ENG/p1760000000123456#section")
                .expect("permalink with path fragment");
        assert_eq!(frag_path.channel, ChannelId::from("C0ENG"));
        assert_eq!(frag_path.ts, Ts::from("1760000000.123456"));
        assert_eq!(frag_path.thread_ts, None);

        let frag_query = parse_permalink(
            "https://acme.slack.com/archives/C0ENG/p1760000000123456?thread_ts=1760000000.000100&cid=D0DM#reply",
        )
        .expect("permalink with query fragment");
        assert_eq!(frag_query.channel, ChannelId::from("D0DM"));
        assert_eq!(frag_query.ts, Ts::from("1760000000.123456"));
        assert_eq!(frag_query.thread_ts, Some(Ts::from("1760000000.000100")));

        // Empty `cid=` and `thread_ts=` must NOT clobber path channel or emit empty Ts.
        let empty_params = parse_permalink(
            "https://acme.slack.com/archives/C0ENG/p1760000000123456?cid=&thread_ts=",
        )
        .expect("permalink with empty cid and thread_ts");
        assert_eq!(empty_params.channel, ChannelId::from("C0ENG"));
        assert_eq!(empty_params.thread_ts, None);

        // Uppercase host/scheme accepted.
        let upper = parse_permalink("HTTPS://ACME.SLACK.COM/archives/C0ENG/p1760000000123456")
            .expect("uppercase permalink host");
        assert_eq!(upper.channel, ChannelId::from("C0ENG"));

        // Malformed / untrusted / channel-only URLs rejected.
        for bad in [
            "https://.slack.com/archives/C0ENG/p1760000000123456",
            "https://..slack.com/archives/C0ENG/p1760000000123456",
            "https://user@acme.slack.com/archives/C0ENG/p1760000000123456",
            "https://slack.com/archives/C0ENG/p1760000000123456",
            "https://evilslack.com/archives/C0ENG/p1760000000123456",
            "https://acme.slack.com/archives/C0ENG",
        ] {
            assert!(
                parse_permalink(bad).is_none(),
                "expected None for malformed/non-message permalink: {bad}"
            );
        }
    }

    #[test]
    fn workspace_scoped_message_tags_mentions_policy_and_thread_broadcast_helper() {
        use super::{is_thread_broadcast, mentions_me_for_notifications, message_notification_tag};
        use slackless_core::types::{MessageSubtype, UserId, UsergroupId};
        use std::collections::HashSet;

        // 1. Workspace-scoped message tags format and round-trip cleanly.
        let ch = ChannelId::from("C0CONNECT");
        let ts = Ts::from("1700000001.000100");
        let root = Ts::from("1700000000.000100");
        let plain_tag = message_notification_tag(0, &ch, &ts, None);
        assert_eq!(plain_tag, "ws:0:msg:C0CONNECT:1700000001.000100");
        assert_eq!(
            parse_notification_target(&plain_tag),
            Some(NotificationTarget::Message {
                workspace: Some(0),
                channel: ch.clone(),
                ts: ts.clone(),
                thread_ts: None,
            })
        );
        let reply_tag = message_notification_tag(2, &ch, &ts, Some(&root));
        assert_eq!(
            reply_tag,
            "ws:2:msg:C0CONNECT:1700000001.000100:1700000000.000100"
        );
        assert_eq!(
            parse_notification_target(&reply_tag),
            Some(NotificationTarget::Message {
                workspace: Some(2),
                channel: ch.clone(),
                ts: ts.clone(),
                thread_ts: Some(root),
            })
        );
        // Self-root (`thread_ts == ts`) collapses to non-reply tag.
        assert_eq!(
            message_notification_tag(1, &ch, &ts, Some(&ts)),
            "ws:1:msg:C0CONNECT:1700000001.000100"
        );
        for bad in [
            "ws:bad:msg:C0:1.0",
            "ws:0:other:C0:1.0",
            "ws:0:msg::1.0",
            "ws:0:msg:C0:",
            "ws:0:msg:C0:1.0:",
            "ws:0:msg:C0:1.0:0.9:extra",
        ] {
            assert_eq!(parse_notification_target(bad), None, "malformed tag {bad}");
        }

        // 2. `mentions_me_for_notifications` honors `include_channel_mentions` while preserving
        //    direct `<@self>`, self usergroups, and keywords.
        let me = UserId::from("U0ME");
        let ugs: HashSet<UsergroupId> = [UsergroupId::from("S0ENG")].into_iter().collect();
        for broadcast in [
            "<!here> standup",
            "<!here|here> standup",
            "<!channel> deploy",
            "<!everyone> all hands",
        ] {
            assert!(
                mentions_me_for_notifications(broadcast, &me, &ugs, "", true),
                "{broadcast} must match when include_channel_mentions=true"
            );
            assert!(
                !mentions_me_for_notifications(broadcast, &me, &ugs, "", false),
                "{broadcast} must be suppressed when include_channel_mentions=false"
            );
        }
        assert!(mentions_me_for_notifications(
            "hi <@U0ME> check this",
            &me,
            &ugs,
            "",
            false
        ));
        assert!(mentions_me_for_notifications(
            "paging <!subteam^S0ENG|@eng> now",
            &me,
            &ugs,
            "",
            false
        ));
        assert!(!mentions_me_for_notifications(
            "paging <!subteam^S0OTHER|@design> now",
            &me,
            &ugs,
            "",
            false
        ));
        assert!(mentions_me_for_notifications(
            "prod incident escalated",
            &me,
            &ugs,
            "deploy, incident",
            false
        ));

        // 3. `is_thread_broadcast` matches both `ThreadBroadcast` and `ReplyBroadcast`.
        assert!(is_thread_broadcast(Some(&MessageSubtype::ThreadBroadcast)));
        assert!(is_thread_broadcast(Some(&MessageSubtype::ReplyBroadcast)));
        assert!(!is_thread_broadcast(None));
        assert!(!is_thread_broadcast(Some(&MessageSubtype::ChannelJoin)));
    }
}
