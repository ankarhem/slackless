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

/// Derive a workspace switcher tile's badge from a background workspace's `client.counts`
/// and Activity unread count (`F-CORE-006`).
pub(super) fn workspace_badge_from_counts(
    counts: &HashMap<ChannelId, ConversationCounts>,
    activity_unread: u32,
) -> WorkspaceBadge {
    let mut mentions = activity_unread;
    let mut has_unreads = activity_unread > 0;
    for entry in counts.values() {
        mentions = mentions.saturating_add(entry.effective_mentions());
        if entry.is_unread() {
            has_unreads = true;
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
    },
    HuddleInvite {
        workspace: Option<usize>,
        channel: ChannelId,
        #[allow(dead_code)]
        call_id: String,
    },
}

/// Decode a system notification tag (`msg:<channel>:<ts>`, `later:<channel>:<ts>`,
/// `bg:<workspace_index>:<channel>:<ts>`, `huddle-invite:<workspace_index>:<channel>:<call_id>`,
/// or legacy `huddle-invite:<channel>:<call_id>`) (`F-SHELL-171`).
pub(super) fn parse_notification_target(tag: &str) -> Option<NotificationTarget> {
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
    if let Some(rest) = tag.strip_prefix("bg:") {
        let (ws_str, tail) = rest.split_once(':')?;
        let ws: usize = ws_str.parse().ok()?;
        let (channel, ts) = tail.split_once(':')?;
        return (!channel.is_empty() && !ts.is_empty()).then(|| NotificationTarget::Message {
            workspace: Some(ws),
            channel: ChannelId::from(channel),
            ts: Ts::from(ts),
        });
    }
    let (channel, ts) = parse_notification_tag(tag)?;
    Some(NotificationTarget::Message {
        workspace: None,
        channel,
        ts,
    })
}

/// Decode a system notification tag (`msg:<channel>:<ts>` or `later:<channel>:<ts>`).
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
pub(super) fn mentions_me(text: &str, me: &UserId, keywords: &str) -> bool {
    let mention = format!("<@{me}");
    let tagged = text
        .match_indices(&mention)
        .any(|(at, _)| matches!(text[at + mention.len()..].chars().next(), Some('>' | '|')));
    if tagged
        || ["<!here", "<!channel", "<!everyone"]
            .iter()
            .any(|b| text.contains(b))
    {
        return true;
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
            })
        );
        assert_eq!(
            parse_notification_target("msg:D0XYZ:1700000002.000200"),
            Some(NotificationTarget::Message {
                workspace: None,
                channel: ChannelId::from("D0XYZ"),
                ts: Ts::from("1700000002.000200"),
            })
        );
        assert_eq!(
            parse_notification_target("later:C0ENG:1700000003.000300"),
            Some(NotificationTarget::Message {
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
        assert!(is_catchup_notification_tag("catchup:2026-11-26"));
        assert!(!is_catchup_notification_tag("catchup:"));
        assert!(!is_catchup_notification_tag("msg:C0:1.0"));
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
}
