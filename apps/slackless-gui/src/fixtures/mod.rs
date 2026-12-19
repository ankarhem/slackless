//! The workspace snapshot views render: the bundled sample workspace for fixture mode (no Slack
//! credentials, no network), or the signed-in workspace read from the local store ([`live`]).
//! Both use the real `slackless_types` model, so views render the same either way.

mod model;
mod sample;

pub use model::{BotProfileMap, EmojiImage, Fixtures, PresenceMap, WorkspaceData};
pub use sample::{load, workspace};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{Map, Value};
use slackless_core::api::ConversationCounts;
use slackless_core::auth::Session;
use slackless_core::store::{CustomEmoji, Store};
use slackless_core::types::{ChannelId, Conversation, ConversationKind, Team};

/// Per-section sidebar state, kept as JSON text in the `channel_sections` pref:
/// `"c": "1"` marks a collapsed section.
fn collapsed_sections_from_prefs(prefs: &Value) -> HashSet<String> {
    prefs
        .get("channel_sections")
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|sections| {
            let sections = sections.as_object()?;
            Some(
                sections
                    .iter()
                    .filter(|(_, state)| state.get("c").and_then(Value::as_str) == Some("1"))
                    .map(|(id, _)| id.clone())
                    .collect(),
            )
        })
        .unwrap_or_default()
}

/// Slack's one-click reactions from the user's prefs: none when turned off, the three
/// customized emoji when set, else Slack's defaults.
fn quick_reactions(prefs: &Value) -> Vec<String> {
    // `show_quick_reactions` decides, as the official client shows it on 2026-11-20: with it
    // off (and `user_customized_quick_reactions_display_feature` 2) Slack's hover bar has no
    // one-click reactions, in channels and DMs alike. Absent, they show.
    let shown = prefs.get("show_quick_reactions").and_then(|v| v.as_bool()) != Some(false);
    if !shown {
        return Vec::new();
    }
    let customized = prefs
        .get("user_customized_quick_reactions_has_customized")
        .and_then(|v| v.as_bool())
        == Some(true);
    let custom: Vec<String> = (1..=3)
        .filter_map(|i| {
            prefs
                .get(format!("user_customized_quick_reactions_emoji_{i}").as_str())
                .and_then(|v| v.as_str())
                .map(|name| name.trim_matches(':').to_owned())
        })
        .collect();
    if customized && !custom.is_empty() {
        custom
    } else {
        crate::actions::DEFAULT_QUICK_REACTIONS
            .map(String::from)
            .to_vec()
    }
}

/// Workspace-configured status suggestions from `team.prefs.custom_status_default_suggestions`
/// or `prefs.custom_status_presets` (`F-SHELL-015`). Returns `(emoji_shortcode, text, clear_after_ix)`.
pub fn status_presets_from_prefs(
    team_extra: &Map<String, Value>,
    user_prefs: &Value,
) -> Vec<(String, String, usize)> {
    fn duration_to_clear_ix(secs: Option<i64>) -> usize {
        match secs.unwrap_or(0) {
            s if s <= 0 => 0,
            s if s <= 1_800 => 1,
            s if s <= 3_600 => 2,
            s if s <= 14_400 => 3,
            s if s <= 86_400 => 4,
            _ => 5,
        }
    }
    fn parse_list(val: &Value) -> Vec<(String, String, usize)> {
        let Some(items) = val.as_array() else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|entry| {
                if let Some(arr) = entry.as_array() {
                    let emoji = arr.first()?.as_str()?.trim().trim_matches(':');
                    let text = arr.get(1)?.as_str()?.trim();
                    if text.is_empty() {
                        return None;
                    }
                    let secs = arr.get(2).and_then(Value::as_i64);
                    Some((
                        if emoji.is_empty() {
                            "speech_balloon".to_owned()
                        } else {
                            emoji.to_owned()
                        },
                        text.to_owned(),
                        duration_to_clear_ix(secs),
                    ))
                } else if let Some(obj) = entry.as_object() {
                    let emoji = obj
                        .get("emoji")
                        .or_else(|| obj.get("status_emoji"))
                        .and_then(Value::as_str)
                        .unwrap_or("speech_balloon")
                        .trim()
                        .trim_matches(':');
                    let text = obj
                        .get("text")
                        .or_else(|| obj.get("status_text"))
                        .and_then(Value::as_str)?
                        .trim();
                    if text.is_empty() {
                        return None;
                    }
                    let secs = obj
                        .get("duration")
                        .or_else(|| obj.get("default_duration"))
                        .and_then(Value::as_i64);
                    Some((
                        if emoji.is_empty() {
                            "speech_balloon".to_owned()
                        } else {
                            emoji.to_owned()
                        },
                        text.to_owned(),
                        duration_to_clear_ix(secs),
                    ))
                } else {
                    None
                }
            })
            .collect()
    }
    for candidate in [
        team_extra
            .get("prefs")
            .and_then(|p| p.get("custom_status_default_suggestions")),
        user_prefs.get("custom_status_default_suggestions"),
        user_prefs.get("custom_status_presets"),
    ]
    .into_iter()
    .flatten()
    {
        let parsed = parse_list(candidate);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    Vec::new()
}

/// The signed-in workspace as the local store has it (live mode): its conversations and people.
/// History is not part of the snapshot (the message list loads it per conversation,
/// [`crate::bridge::CoreBridge::history`]); only each DM's latest message rides along, one
/// batched store query feeding the DM list.
pub fn live(
    session: &Session,
    store: &Store,
    counts: &HashMap<ChannelId, ConversationCounts>,
) -> Fixtures {
    let team = &session.team_id;
    let conversations = store.conversations(team).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read conversations from the local store");
        Vec::new()
    });
    let users = store.users(team).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read people from the local store");
        Vec::new()
    });
    // Archived conversations never list; archived channels stay nameable, and archived/closed DMs
    // stay indexed in `hidden_dms` so Search, Catch-Up, Bookmarks, and permalinks still resolve
    // them with names, avatars, and external badges.
    let (archived_all, conversations): (Vec<_>, Vec<_>) = conversations
        .into_iter()
        .map(|mut c| {
            // `client.userBoot` omits read cursors; `client.counts` has them.
            if let Some(read) = counts.get(&c.id).and_then(|n| n.last_read.clone()) {
                c.last_read = Some(read);
            }
            c
        })
        .partition(|c| c.is_archived);
    let (mut hidden_dms, archived): (Vec<_>, Vec<_>) = archived_all
        .into_iter()
        .partition(|c| matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim));
    let (dms, rooms): (Vec<_>, Vec<_>) = conversations
        .into_iter()
        .partition(|c| matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim));
    // Sidebar membership: `client.counts` lists exactly the sidebar's conversations hosted in
    // this workspace; until counts arrive, every stored channel is listed. Membership
    // (`users.conversations`) also covers channels joined since, but over-reports Slack Connect
    // channels the sidebar leaves out, so a shared channel needs counts too - unless another
    // organization hosts it, as it then never appears in this workspace's counts.
    let hosted_elsewhere = |c: &Conversation| c.host_team_id().is_some_and(|host| host != *team);
    let (channels, directory) = rooms.into_iter().partition(|c| {
        counts.is_empty()
            || counts.contains_key(&c.id)
            || (c.is_member && (!c.is_ext_shared || hosted_elsewhere(c)))
    });
    let (dms, closed_dms): (Vec<_>, Vec<_>) = dms.into_iter().partition(|c| {
        c.kind() == ConversationKind::Mpim || c.is_open || counts.contains_key(&c.id)
    });
    hidden_dms.extend(closed_dms);
    // Each DM's latest top-level message in one query: the DM list's previews, stamps and
    // order without loading any history.
    let latest = store
        .latest_messages(
            team,
            &dms.iter().map(|dm| dm.id.clone()).collect::<Vec<_>>(),
        )
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read latest DM messages from the local store");
            HashMap::new()
        })
        .into_iter()
        // Like Slack, a deleted message never previews: the store skips it for the one before.
        .map(|(id, stored)| (id, stored.message))
        .collect();
    let domain = session
        .workspace_url
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .trim_end_matches(".slack.com")
        .to_owned();
    let workspace = store
        .team(team)
        .ok()
        .flatten()
        .filter(|stored| !stored.name.is_empty())
        .unwrap_or_else(|| Team {
            id: team.clone(),
            name: domain.clone(),
            domain,
            ..Default::default()
        });
    // The own team first, then the connected organizations Slack Connect channels resolved
    // (`team.info` records stored beside it). A read failure keeps the own record alone.
    let mut teams = store.teams(team).unwrap_or_default();
    if !teams.iter().any(|stored| stored.id == *team) {
        teams.insert(0, workspace.clone());
    }
    let sections = store.sections(team).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not read sidebar sections from the local store");
        Vec::new()
    });
    let mut custom_emoji = BTreeMap::new();
    let mut custom_emoji_aliases = BTreeMap::new();
    for (name, entry) in store
        .custom_emoji_entries(team, slackless_core::domain::emoji::is_standard_emoji)
        .unwrap_or_default()
    {
        match entry {
            CustomEmoji::Image(url) => {
                custom_emoji.insert(name, EmojiImage::Url(url.into()));
            }
            CustomEmoji::Alias(target) => {
                custom_emoji_aliases.insert(name, target);
            }
        }
    }
    let prefs = store.prefs(team).ok().flatten().unwrap_or_default();
    let frequent_emoji = crate::emoji::frequent_from_prefs(&prefs, |name| {
        custom_emoji.contains_key(name) || custom_emoji_aliases.contains_key(name)
    });
    let collapsed_sections = collapsed_sections_from_prefs(&prefs);
    // Slack's name settings: the user's override (1 on, -1 off), 0 follows the team's.
    let name_setting = |user_override: &str, team_key: &str| match prefs
        .get(user_override)
        .and_then(Value::as_i64)
        .unwrap_or(0)
    {
        1 => true,
        -1 => false,
        _ => team_shows_real_names(&workspace, team_key),
    };
    let real_names = name_setting("display_real_names_override", "display_real_names");
    let real_names_in_mentions = name_setting(
        "mentions_real_names_override",
        "display_real_names_in_mentions",
    );
    let status_presets = status_presets_from_prefs(&workspace.extra, &prefs);
    let cached_bots = store.bot_profiles(team).unwrap_or_default();
    let file_transcripts = store.all_file_transcripts(team).unwrap_or_default();
    let file_transcript_cues = store.all_file_transcript_cues(team).unwrap_or_default();
    Fixtures::from_parts(
        WorkspaceData {
            workspaces: vec![workspace],
            teams,
            self_user: session.user_id.clone(),
            users,
            usergroups: Vec::new(),
            self_usergroups: std::collections::HashSet::new(),
            app_commands: Vec::new(),
            channels,
            dms,
            hidden_dms,
            messages: HashMap::new(),
            latest,
            threads: HashMap::new(),
            directory,
            archived,
            presence: PresenceMap::default(),
            bots: Arc::new(RwLock::new(cached_bots)),
            notify_levels: slackless_core::notify_levels(&prefs),
            activity_settings: slackless_core::activity_settings(&prefs),
            quick_reactions: quick_reactions(&prefs),
            frequent_emoji,
            skin_tone: crate::emoji::skin_tone_from_prefs(&prefs),
            thumbnails: HashMap::new(),
            file_transcripts,
            file_transcript_cues,
            profile_extras: HashMap::new(),
            custom_emoji,
            custom_emoji_aliases,
            block_images: HashMap::new(),
            sample: false,
            sections,
            real_names,
            real_names_in_mentions,
            collapsed_sections,
            palette: crate::theme::palette_from_prefs(&prefs),
            status_presets,
            user_index: OnceLock::new(),
            user_handle_index: OnceLock::new(),
            conv_index: OnceLock::new(),
            team_index: OnceLock::new(),
        },
        counts.clone(),
    )
}

/// A live workspace on its first visit, before [`live`] has read it off the UI thread: the
/// signed-in user and what their stored prefs set (one row; the color theme above all), so
/// the switch paints at once, themed, and the snapshot then fills it in.
pub fn placeholder(
    session: &Session,
    store: &Store,
    counts: &HashMap<ChannelId, ConversationCounts>,
) -> Fixtures {
    let prefs = store
        .prefs(&session.team_id)
        .ok()
        .flatten()
        .unwrap_or_default();
    Fixtures::from_parts(
        WorkspaceData {
            self_user: session.user_id.clone(),
            notify_levels: slackless_core::notify_levels(&prefs),
            activity_settings: slackless_core::activity_settings(&prefs),
            quick_reactions: quick_reactions(&prefs),
            skin_tone: crate::emoji::skin_tone_from_prefs(&prefs),
            collapsed_sections: collapsed_sections_from_prefs(&prefs),
            palette: crate::theme::palette_from_prefs(&prefs),
            ..Default::default()
        },
        counts.clone(),
    )
}

/// The team's default for a Slack name setting (`display_real_names`,
/// `display_real_names_in_mentions`). Slack's client asks only an organization's internal
/// workspaces for it, so a workspace outside an Enterprise Grid defaults to display names
/// whatever its own pref says (read from Slack's client code; seen live on a standalone
/// workspace whose pref is on).
pub(crate) fn team_shows_real_names(team: &Team, team_key: &str) -> bool {
    team.enterprise_id.is_some()
        && (team.extra.get("prefs"))
            .and_then(|prefs| prefs.get(team_key))
            .and_then(|flag| flag.as_bool().or_else(|| flag.as_i64().map(|n| n != 0)))
            .unwrap_or(false)
}

/// The `display_real_names_override` Slack stores for a names choice: 0 where the choice is
/// the team's default, else 1 (full names) or -1 (display names).
pub(crate) fn real_names_override(full_names: bool, team_default: bool) -> i8 {
    match (full_names, team_default) {
        (true, true) | (false, false) => 0,
        (true, false) => 1,
        (false, true) => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slackless_core::types::{FileId, Message, Ts, User, UserId};

    #[test]
    fn the_team_name_default_counts_only_inside_an_organization() {
        let team = |enterprise: Option<&str>, pref: Value| {
            let mut team = Team {
                enterprise_id: enterprise.map(Into::into),
                ..Default::default()
            };
            let prefs = serde_json::json!({ "display_real_names": pref });
            team.extra.insert("prefs".into(), prefs);
            team
        };
        for (enterprise, pref, expected) in [
            (None, Value::Bool(true), false),
            (Some("E1"), Value::Bool(true), true),
            (Some("E1"), Value::from(1), true),
            (Some("E1"), Value::Bool(false), false),
        ] {
            let team = team(enterprise, pref.clone());
            let shown = team_shows_real_names(&team, "display_real_names");
            assert_eq!(shown, expected, "{enterprise:?} {pref}");
        }
        for (full, default, stored) in [
            (true, true, 0),
            (false, false, 0),
            (true, false, 1),
            (false, true, -1),
        ] {
            assert_eq!(
                real_names_override(full, default),
                stored,
                "{full} {default}"
            );
        }
    }

    #[test]
    fn indexed_lookups_plain_text_and_o1_with_counts_work() {
        let fixtures = load();
        assert_eq!(
            fixtures
                .user(&UserId::from("U0ALICE"))
                .map(|u| u.name.as_str()),
            Some("alice")
        );
        assert!(
            fixtures
                .conversation(&ChannelId::from("C0GENERAL"))
                .is_some()
        );
        let sample_msg = Message {
            ts: Ts::from("1700000001.000100"),
            channel: Some(ChannelId::from("C0GENERAL")),
            user: Some(UserId::from("U0ALICE")),
            text: "cc <@U0BOB> and <@U0CARA|cara> :rocket:".into(),
            ..Default::default()
        };
        assert_eq!(
            crate::messages::plain_text(&sample_msg.text, &fixtures),
            "cc @bob and @cara 🚀"
        );
        let updated = fixtures.with_counts(HashMap::from([(
            ChannelId::from("C0GENERAL"),
            ConversationCounts {
                id: ChannelId::from("C0GENERAL"),
                last_read: Some(Ts::from("1700000000.000100")),
                has_unreads: true,
                mention_count: 2,
                latest: None,
                ..Default::default()
            },
        )]));
        // O(1) sharing: `with_counts` reuses the exact same `Arc<WorkspaceData>` & cached indices.
        assert!(Arc::ptr_eq(&fixtures.data, &updated.data));
        assert_eq!(
            updated
                .last_read(&ChannelId::from("C0GENERAL"))
                .map(Ts::as_str),
            Some("1700000000.000100")
        );
        assert_eq!(
            updated
                .counts
                .get(&ChannelId::from("C0GENERAL"))
                .map(|c| c.mention_count),
            Some(2)
        );
    }

    #[test]
    fn with_file_transcript_stores_trims_and_clears_empty() {
        let fixtures = load();
        let fid = slackless_core::types::FileId::from("F_CLIP_1");
        assert_eq!(fixtures.file_transcript(&fid), None);

        let with_tr =
            fixtures.with_file_transcript(fid.clone(), "  hello from the demo clip \n".into());
        assert_eq!(
            with_tr.file_transcript(&fid),
            Some("hello from the demo clip")
        );
        // Original snapshot remains immutable.
        assert_eq!(fixtures.file_transcript(&fid), None);

        // Blank transcript clears the entry cleanly.
        let cleared = with_tr.with_file_transcript(fid.clone(), "   ".into());
        assert_eq!(cleared.file_transcript(&fid), None);
    }

    #[test]
    fn people_and_transcript_updates_share_the_workspace_data() {
        let base = load();
        let alice = UserId::from("U0ALICE");
        let mut away = base.user(&alice).cloned().expect("alice");
        away.profile.status_text = Some("Lunch".into());
        let patched = base.with_users(vec![away]);
        assert!(
            Arc::ptr_eq(&base.data, &patched.data),
            "a status change copies no workspace data"
        );
        let fid = FileId::from("F_CLIP_2");
        let transcribed = patched.with_file_transcript(fid.clone(), "hello".into());
        assert!(
            Arc::ptr_eq(&base.data, &transcribed.data),
            "a transcript copies no workspace data"
        );
        let status = |f: &Fixtures| f.user(&alice).and_then(|u| u.profile.status_text.clone());
        assert_eq!(status(&transcribed).as_deref(), Some("Lunch"));
        assert_eq!(transcribed.file_transcript(&fid), Some("hello"));
        // A stranger joins the people member lists and org lines walk; the updates stay.
        let stranger = User {
            id: UserId::from("U0STRANGER"),
            ..Default::default()
        };
        let met = transcribed.with_users(vec![stranger]);
        assert!(met.users.iter().any(|u| u.id.as_str() == "U0STRANGER"));
        assert_eq!(status(&met).as_deref(), Some("Lunch"));
        assert_eq!(met.file_transcript(&fid), Some("hello"));
    }

    #[test]
    fn slack_connect_helpers_detect_external_users_bots_and_channel_owner() {
        let fixtures = load();
        let partner = fixtures
            .conversation(&ChannelId::from("C0PARTNER"))
            .expect("sample workspace includes C0PARTNER");
        assert!(partner.is_external_connect());
        assert_eq!(
            fixtures
                .channel_owner_team(partner)
                .map(|t| t.name.as_str()),
            Some("Klarna")
        );
        // "Owned by" names another organization only: never your own.
        let foreign = |c: &Conversation| fixtures.foreign_channel_owner(c).map(|t| t.name.clone());
        assert_eq!(foreign(partner).as_deref(), Some("Klarna"));
        let own_hosted = Conversation {
            conversation_host_id: fixtures.own_team_id().cloned(),
            ..partner.clone()
        };
        assert!(fixtures.channel_owner_team(&own_hosted).is_some());
        assert_eq!(foreign(&own_hosted), None);
        let shared_names: Vec<&str> = fixtures
            .shared_teams(partner)
            .into_iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(shared_names, vec!["Klarna"]);

        assert!(fixtures.is_external_user(&UserId::from("U0KLA1")));
        assert_eq!(
            fixtures
                .external_team(&UserId::from("U0KLA1"))
                .map(|t| t.name.as_str()),
            Some("Klarna")
        );
        assert!(!fixtures.is_external_user(&fixtures.self_user));
        // The rail lists every workspace in its own order: whichever tile comes first, people
        // are measured against the snapshot's own team.
        let mut railed = fixtures.with_counts(HashMap::new());
        railed.workspaces.rotate_left(1);
        railed.users.push(User {
            id: UserId::from("U0MATE"),
            team_id: Some("T0ACME".into()),
            ..Default::default()
        });
        assert!(!railed.is_external_user(&UserId::from("U0MATE")));
        assert!(railed.is_external_user(&UserId::from("U0KLA1")));

        let partner_msgs = fixtures
            .messages
            .get(&ChannelId::from("C0PARTNER"))
            .expect("C0PARTNER messages");
        let bot_msg = partner_msgs
            .iter()
            .find(|m| m.bot_id.as_ref().map(|b| b.as_str()) == Some("B0KLARNA"))
            .expect("external bot message in C0PARTNER");
        assert_eq!(
            fixtures.external_bot_team(bot_msg).map(|t| t.name.as_str()),
            Some("Klarna")
        );
    }

    #[test]
    fn mpim_label_falls_back_to_slug_handles_or_group_dm_when_members_empty() {
        use super::model::mpim_slug_handles;
        assert_eq!(
            mpim_slug_handles("mpdm-me--alice--bob-1"),
            vec!["me", "alice", "bob"]
        );
        assert_eq!(mpim_slug_handles("mpdm-a--b"), vec!["a", "b"]);
        assert_eq!(
            mpim_slug_handles("mpdm-john-doe--jane-smith-2"),
            vec!["john-doe", "jane-smith"]
        );
        assert!(mpim_slug_handles("general").is_empty());

        let fixtures = load();
        // Sample workspace's self_user has handle `"jakob"` (or whichever self user is loaded);
        // verify members-empty MPIM resolves known users by handle and excludes self.
        let self_handle = fixtures
            .user(&fixtures.self_user)
            .map(|u| u.name.clone())
            .unwrap_or_default();
        let slug = format!("mpdm-{self_handle}--alice--bob-1");
        let mpim_with_slug = Conversation {
            id: ChannelId::from("G_FALLBACK"),
            name: Some(slug),
            is_mpim: true,
            ..Default::default()
        };
        let label = fixtures.conversation_label(&mpim_with_slug);
        assert!(!label.is_empty());
        assert!(!label.starts_with("mpdm-"), "raw slug leaked: {label}");
        assert!(
            label.contains(fixtures.user_name(&UserId::from("U0ALICE"))),
            "expected alice display name in `{label}`"
        );
        assert!(
            label.contains(fixtures.user_name(&UserId::from("U0BOB"))),
            "expected bob display name in `{label}`"
        );

        let nameless_mpim = Conversation {
            id: ChannelId::from("G_NAMELESS"),
            is_mpim: true,
            ..Default::default()
        };
        assert_eq!(fixtures.conversation_label(&nameless_mpim), "Group DM");
    }

    #[test]
    fn parse_status_presets_handles_array_object_durations_and_precedence() {
        use serde_json::{Map, json};

        // Team prefs array form exercises all 6 duration buckets, empty emoji fallback, and empty text skip.
        let mut team_extra = Map::new();
        team_extra.insert(
            "prefs".into(),
            json!({
                "custom_status_default_suggestions": [
                    [":calendar:", "In a meeting", 0],
                    ["", "Quick sync", 1800],
                    [":bus:", "Commuting", 3600],
                    [":house:", "WFH", 14400],
                    [":palm_tree:", "Out today", 86400],
                    [":airplane:", "Vacation", 172800],
                    [":x:", "   ", 60],
                    42
                ]
            }),
        );
        let parsed = status_presets_from_prefs(&team_extra, &json!({}));
        assert_eq!(
            parsed,
            vec![
                ("calendar".into(), "In a meeting".into(), 0),
                ("speech_balloon".into(), "Quick sync".into(), 1),
                ("bus".into(), "Commuting".into(), 2),
                ("house".into(), "WFH".into(), 3),
                ("palm_tree".into(), "Out today".into(), 4),
                ("airplane".into(), "Vacation".into(), 5),
            ]
        );

        let user_prefs = json!({
            "custom_status_presets": [
                { "emoji": ":rocket:", "text": "Shipping", "duration": 1200 },
                { "status_emoji": "", "status_text": "Heads down", "default_duration": 7200 },
                { "text": "  " }
            ]
        });
        let from_user = status_presets_from_prefs(&Map::new(), &user_prefs);
        assert_eq!(
            from_user,
            vec![
                ("rocket".into(), "Shipping".into(), 1),
                ("speech_balloon".into(), "Heads down".into(), 3),
            ]
        );

        assert!(
            status_presets_from_prefs(&Map::new(), &json!({"custom_status_presets": "bad"}))
                .is_empty()
        );
    }

    #[test]
    fn clearing_file_transcript_clears_landed_and_snapshot_cues() {
        use slackless_core::types::TranscriptCue;

        let cue = TranscriptCue {
            start_secs: 0.0,
            end_secs: 2.5,
            text: "Hello world".into(),
        };

        // 1. Landed transcript with timed cues cleared to empty text drops its cues too.
        let base = load();
        let fid = FileId::from("F_CUES_LANDED");
        let with_cues =
            base.with_file_transcript_cues(fid.clone(), "Hello world".into(), vec![cue.clone()]);
        assert_eq!(with_cues.file_transcript(&fid), Some("Hello world"));
        assert_eq!(
            with_cues.file_transcript_cues(&fid).map(<[_]>::len),
            Some(1)
        );

        let cleared = with_cues.with_file_transcript_cues(fid.clone(), String::new(), vec![]);
        assert_eq!(cleared.file_transcript(&fid), None);
        assert_eq!(cleared.file_transcript_cues(&fid), None);

        // Re-inserting text-only after clearing does not resurrect stale cues.
        let retranscribed = cleared.with_file_transcript_cues(
            fid.clone(),
            "Fresh text without cues".into(),
            vec![],
        );
        assert_eq!(
            retranscribed.file_transcript(&fid),
            Some("Fresh text without cues")
        );
        assert_eq!(retranscribed.file_transcript_cues(&fid), None);

        // 2. Snapshot-backed cues in `WorkspaceData::file_transcript_cues` are also hidden when
        //    the transcript is cleared (including whitespace-only text).
        let mut with_snapshot = load();
        let fid_snap = FileId::from("F_CUES_SNAPSHOT");
        with_snapshot
            .file_transcripts
            .insert(fid_snap.clone(), "Snapshot text".into());
        with_snapshot
            .file_transcript_cues
            .insert(fid_snap.clone(), vec![cue]);
        assert_eq!(
            with_snapshot.file_transcript(&fid_snap),
            Some("Snapshot text")
        );
        assert_eq!(
            with_snapshot
                .file_transcript_cues(&fid_snap)
                .map(<[_]>::len),
            Some(1)
        );

        // Text-only update on an uncleared snapshot-backed transcript preserves snapshot cues.
        let edited_snap = with_snapshot.with_file_transcript_cues(
            fid_snap.clone(),
            "Edited snapshot text".into(),
            vec![],
        );
        assert_eq!(
            edited_snap.file_transcript(&fid_snap),
            Some("Edited snapshot text")
        );
        assert_eq!(
            edited_snap.file_transcript_cues(&fid_snap).map(<[_]>::len),
            Some(1)
        );

        let cleared_snap =
            with_snapshot.with_file_transcript_cues(fid_snap.clone(), "   ".into(), vec![]);
        assert_eq!(cleared_snap.file_transcript(&fid_snap), None);
        assert_eq!(cleared_snap.file_transcript_cues(&fid_snap), None);

        // Re-transcribing a cleared snapshot-backed transcript with text-only does NOT
        // resurrect the deleted snapshot cues.
        let retranscribed_snap = cleared_snap.with_file_transcript_cues(
            fid_snap.clone(),
            "Fresh snapshot text without cues".into(),
            vec![],
        );
        assert_eq!(
            retranscribed_snap.file_transcript(&fid_snap),
            Some("Fresh snapshot text without cues")
        );
        assert_eq!(retranscribed_snap.file_transcript_cues(&fid_snap), None);
    }

    #[test]
    fn live_keeps_closed_and_archived_dms_resolvable_outside_sidebar() {
        use slackless_core::types::{Profile, TeamId};

        let team = TeamId::from("T0LIVE");
        let session = Session::new(
            "https://live.slack.com/",
            team.clone(),
            "xoxc-test",
            "xoxd-test",
            "U0SELF",
        );
        let mut store = Store::open_in_memory().expect("in-memory store");
        let make_user = |id: &str, name: &str, display: &str| User {
            id: UserId::from(id),
            name: name.into(),
            profile: Profile {
                display_name: Some(display.into()),
                ..Default::default()
            },
            ..Default::default()
        };
        for u in [
            make_user("U0SELF", "self", "Sam"),
            make_user("U0ALICE", "alice", "Alice"),
            make_user("U0BOB", "bob", "Bob"),
            make_user("U0CARA", "cara", "Cara"),
        ] {
            store.upsert_user(&team, &u).expect("upsert user");
        }
        let convs = [
            Conversation {
                id: ChannelId::from("D0OPEN"),
                is_im: true,
                is_open: true,
                user: Some(UserId::from("U0ALICE")),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D0CLOSED"),
                is_im: true,
                is_open: false,
                user: Some(UserId::from("U0BOB")),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D0ARCH_IM"),
                is_im: true,
                is_archived: true,
                is_open: false,
                user: Some(UserId::from("U0CARA")),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("G0ARCH_MPIM"),
                is_mpim: true,
                is_archived: true,
                members: vec![
                    UserId::from("U0SELF"),
                    UserId::from("U0ALICE"),
                    UserId::from("U0BOB"),
                ],
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C0ARCH_CH"),
                name: Some("old-project".into()),
                is_archived: true,
                ..Default::default()
            },
        ];
        for conv in &convs {
            store
                .upsert_conversation(&team, conv)
                .expect("upsert conversation");
        }

        let fixtures = live(&session, &store, &HashMap::new());

        // Sidebar DMs contain only the open IM; archived channels contain only the channel.
        let dm_ids: Vec<&str> = fixtures.dms.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(dm_ids, vec!["D0OPEN"]);
        let archived_ids: Vec<&str> = fixtures.archived.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(archived_ids, vec!["C0ARCH_CH"]);

        // Closed and archived DMs still resolve via `conversation()` and format real labels.
        let closed = fixtures
            .conversation(&ChannelId::from("D0CLOSED"))
            .expect("closed IM must be resolvable");
        assert_eq!(fixtures.conversation_label(closed), "Bob");

        let arch_im = fixtures
            .conversation(&ChannelId::from("D0ARCH_IM"))
            .expect("archived IM must be resolvable");
        assert_eq!(fixtures.conversation_label(arch_im), "Cara");

        let arch_mpim = fixtures
            .conversation(&ChannelId::from("G0ARCH_MPIM"))
            .expect("archived MPIM must be resolvable");
        assert_eq!(fixtures.conversation_label(arch_mpim), "Alice, Bob");
    }

    #[test]
    fn is_sidebar_conversation_excludes_hidden_dms_and_archived_channels() {
        use slackless_core::types::{Profile, TeamId};

        let team = TeamId::from("T0SIDEBAR");
        let session = Session::new(
            "https://sidebar.slack.com/",
            team.clone(),
            "xoxc-test",
            "xoxd-test",
            "U0SELF",
        );
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_user(
                &team,
                &User {
                    id: UserId::from("U0ALICE"),
                    name: "alice".into(),
                    profile: Profile {
                        display_name: Some("Alice".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("upsert user");
        let convs = [
            Conversation {
                id: ChannelId::from("C0JOINED"),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C0UNJOINED"),
                name: Some("random".into()),
                is_channel: true,
                is_member: false,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C0ARCHIVED"),
                name: Some("old-room".into()),
                is_channel: true,
                is_archived: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D0OPEN"),
                is_im: true,
                is_open: true,
                user: Some(UserId::from("U0ALICE")),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D0CLOSED"),
                is_im: true,
                is_open: false,
                user: Some(UserId::from("U0ALICE")),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D0ARCH_IM"),
                is_im: true,
                is_archived: true,
                is_open: false,
                user: Some(UserId::from("U0ALICE")),
                ..Default::default()
            },
        ];
        for conv in &convs {
            store
                .upsert_conversation(&team, conv)
                .expect("upsert conversation");
        }

        // Supply a count for C0JOINED so unjoined channels partition into `directory`.
        let mut counts = HashMap::new();
        counts.insert(ChannelId::from("C0JOINED"), ConversationCounts::default());
        let fixtures = live(&session, &store, &counts);

        // Joined channels and open DMs are sidebar conversations.
        assert!(fixtures.is_sidebar_conversation(&ChannelId::from("C0JOINED")));
        assert!(fixtures.is_sidebar_conversation(&ChannelId::from("D0OPEN")));

        // Closed/archived DMs (`hidden_dms`), unjoined `directory`, `archived` channels, and
        // unknown IDs are NOT sidebar conversations (even though known ones resolve via `conversation`).
        for non_sidebar in ["D0CLOSED", "D0ARCH_IM", "C0UNJOINED", "C0ARCHIVED"] {
            let id = ChannelId::from(non_sidebar);
            assert!(
                fixtures.conversation(&id).is_some(),
                "{non_sidebar} should remain resolvable via conversation()"
            );
            assert!(
                !fixtures.is_sidebar_conversation(&id),
                "{non_sidebar} must not be reported as a sidebar conversation"
            );
        }
        assert!(!fixtures.is_sidebar_conversation(&ChannelId::from("C0UNKNOWN")));
    }

    #[test]
    fn sample_workspace_switches_own_team_to_selected_workspace() {
        use slackless_core::types::TeamId;

        let ws0 = workspace(0);
        assert_eq!(
            ws0.own_team().expect("ws0 own team").id,
            TeamId::from("T0ACME")
        );

        let ws1 = workspace(1);
        let own1 = ws1.own_team().expect("ws1 own team");
        assert_eq!(own1.id, TeamId::from("T0SIDE"));
        assert_eq!(own1.name, "Side Project");
        assert_eq!(own1.domain, "side");

        // Rail still lists both workspaces in display order and resolves T0ACME by ID.
        let rail_ids: Vec<&str> = ws1
            .rail_workspaces()
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(rail_ids, vec!["T0ACME", "T0SIDE"]);
        assert!(ws1.workspace_by_id(&TeamId::from("T0ACME")).is_some());
    }

    #[test]
    fn placeholder_populates_collapsed_sections_from_stored_prefs() {
        use slackless_core::types::TeamId;

        let team = TeamId::from("T0PLACEHOLDER");
        let session = Session::new(
            "https://placeholder.slack.com/",
            team.clone(),
            "xoxc-test",
            "xoxd-test",
            "U0SELF",
        );
        let mut store = Store::open_in_memory().expect("in-memory store");
        let prefs = serde_json::json!({
            "channel_sections": r#"{"S_COLLAPSED":{"c":"1"},"S_OPEN":{"c":"0"}}"#,
        });
        store.replace_prefs(&team, &prefs).expect("replace prefs");

        let ph = placeholder(&session, &store, &HashMap::new());
        assert_eq!(
            ph.collapsed_sections,
            HashSet::from(["S_COLLAPSED".to_owned()])
        );
    }
}
