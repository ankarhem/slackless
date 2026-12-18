//! Per-conversation notification levels, as Slack's header bell offers them, read from and
//! written into the `all_notifications_prefs` pref: a JSON object stored as a JSON string,
//! `{"channels": {"C123": {"desktop": "mention", "muted": true, …}}, "global": {…}}`.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::types::ChannelId;

const KEY: &str = "all_notifications_prefs";

/// The bell menu's choices: "All new posts", "Just mentions", "Mute and hide".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyLevel {
    Everything,
    Mentions,
    Muted,
}

impl NotifyLevel {
    /// The `users.prefs.setNotifications` writes (`name`, `value`) that select this level.
    pub(crate) fn writes(self) -> &'static [(&'static str, &'static str)] {
        match self {
            NotifyLevel::Everything => &[("muted", "false"), ("desktop", "everything")],
            NotifyLevel::Mentions => &[("muted", "false"), ("desktop", "mention")],
            NotifyLevel::Muted => &[("muted", "true")],
        }
    }

    fn of(entry: &Value) -> Self {
        if entry.get("muted").and_then(Value::as_bool).unwrap_or(false) {
            NotifyLevel::Muted
        } else if entry.get("desktop").and_then(Value::as_str) == Some("mention") {
            NotifyLevel::Mentions
        } else {
            NotifyLevel::Everything
        }
    }
}

/// Every conversation whose level is not the default ("All new posts").
pub fn notify_levels(prefs: &Value) -> HashMap<ChannelId, NotifyLevel> {
    let Some(all) = parsed(prefs) else {
        return HashMap::new();
    };
    all.get("channels")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(id, entry)| (ChannelId::from(id.as_str()), NotifyLevel::of(entry)))
        .filter(|(_, level)| *level != NotifyLevel::Everything)
        .collect()
}

/// Mirror a level Slack accepted into `prefs`, so the next snapshot shows it.
pub(crate) fn set_notify_level(prefs: &mut Value, channel: &ChannelId, level: NotifyLevel) {
    let mut all = parsed(prefs)
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    if !all["channels"].is_object() {
        all["channels"] = Value::Object(Map::new());
    }
    let entry = &mut all["channels"][channel.as_str()];
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    for &(name, value) in level.writes() {
        entry[name] = match value {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            text => Value::from(text),
        };
    }
    if !prefs.is_object() {
        *prefs = Value::Object(Map::new());
    }
    prefs[KEY] = Value::String(all.to_string());
}

/// Preferences controlling what appears in Slack's Activity feed (`What to show in Activity`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivitySettings {
    /// Show DMs and group DMs (`!prefs.activity_dms_opt_out`, default `true`).
    pub show_dms: bool,
    /// Show channels set to "All new posts" (`all_notifications_prefs.global.global_channels_in_activity`, default `false`).
    pub show_all_new_posts_channels: bool,
    /// Show reminders from to-dos (`all_notifications_prefs.global.global_reminders_in_activity`, default `true`).
    pub show_reminders: bool,
}

impl Default for ActivitySettings {
    fn default() -> Self {
        Self {
            show_dms: true,
            show_all_new_posts_channels: false,
            show_reminders: true,
        }
    }
}

/// Read Slack's Activity feed visibility settings from stored `userBoot.prefs`.
pub fn activity_settings(prefs: &Value) -> ActivitySettings {
    let show_dms = !prefs
        .get("activity_dms_opt_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let global = parsed(prefs).and_then(|all| all.get("global").cloned());
    let show_all_new_posts_channels = global
        .as_ref()
        .and_then(|g| g.get("global_channels_in_activity"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let show_reminders = global
        .as_ref()
        .and_then(|g| g.get("global_reminders_in_activity"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    ActivitySettings {
        show_dms,
        show_all_new_posts_channels,
        show_reminders,
    }
}

/// Mirror a global notification preference written via `users.prefs.setNotifications` (`global=true`)
/// into `prefs["all_notifications_prefs"].global`, so the next snapshot sees it immediately.
pub(crate) fn set_global_notification_pref(prefs: &mut Value, name: &str, value: &str) {
    let mut all = parsed(prefs)
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    if !all["global"].is_object() {
        all["global"] = Value::Object(Map::new());
    }
    let typed = serde_json::from_str::<Value>(value)
        .ok()
        .filter(|parsed| parsed.is_boolean() || parsed.is_number())
        .unwrap_or_else(|| Value::String(value.to_owned()));
    all["global"][name] = typed;
    if !prefs.is_object() {
        *prefs = Value::Object(Map::new());
    }
    prefs[KEY] = Value::String(all.to_string());
}

fn parsed(prefs: &Value) -> Option<Value> {
    serde_json::from_str(prefs.get(KEY)?.as_str()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prefs(channels: Value) -> Value {
        json!({ KEY: json!({ "channels": channels, "global": {} }).to_string() })
    }

    #[test]
    fn reads_only_non_default_levels() {
        let prefs = prefs(json!({
            "C1": { "desktop": "everything", "muted": true },
            "C2": { "desktop": "mention", "muted": false },
            "C3": { "desktop": "everything", "muted": false },
        }));
        let levels = notify_levels(&prefs);
        assert_eq!(levels.len(), 2);
        assert_eq!(levels[&ChannelId::from("C1")], NotifyLevel::Muted);
        assert_eq!(levels[&ChannelId::from("C2")], NotifyLevel::Mentions);
    }

    #[test]
    fn set_level_round_trips_and_keeps_other_fields() {
        let mut prefs = prefs(json!({ "C1": { "desktop": "mention", "mobile": "mentions_dms" } }));
        set_notify_level(&mut prefs, &ChannelId::from("C1"), NotifyLevel::Muted);
        set_notify_level(&mut prefs, &ChannelId::from("C2"), NotifyLevel::Mentions);
        let levels = notify_levels(&prefs);
        assert_eq!(levels[&ChannelId::from("C1")], NotifyLevel::Muted);
        assert_eq!(levels[&ChannelId::from("C2")], NotifyLevel::Mentions);
        let all = parsed(&prefs).expect("still a JSON string");
        assert_eq!(all["channels"]["C1"]["mobile"], "mentions_dms");

        set_notify_level(&mut prefs, &ChannelId::from("C1"), NotifyLevel::Everything);
        assert!(!notify_levels(&prefs).contains_key(&ChannelId::from("C1")));
    }

    #[test]
    fn activity_settings_defaults_and_global_pref_round_trip() {
        assert_eq!(activity_settings(&json!({})), ActivitySettings::default());

        let mut prefs = json!({
            "activity_dms_opt_out": false,
            KEY: json!({
                "channels": { "C1": { "muted": true } },
                "global": {
                    "global_desktop": "everything",
                    "global_channels_in_activity": false,
                }
            }).to_string()
        });
        assert_eq!(
            activity_settings(&prefs),
            ActivitySettings {
                show_dms: true,
                show_all_new_posts_channels: false,
                show_reminders: true,
            }
        );

        set_global_notification_pref(&mut prefs, "global_channels_in_activity", "true");
        set_global_notification_pref(&mut prefs, "global_reminders_in_activity", "false");
        prefs["activity_dms_opt_out"] = json!(true);
        assert_eq!(
            activity_settings(&prefs),
            ActivitySettings {
                show_dms: false,
                show_all_new_posts_channels: true,
                show_reminders: false,
            }
        );
        // Existing channels & other global keys survive intact.
        assert_eq!(
            notify_levels(&prefs)[&ChannelId::from("C1")],
            NotifyLevel::Muted
        );
        let all = parsed(&prefs).expect("valid JSON string");
        assert_eq!(all["global"]["global_desktop"], "everything");

        // Malformed / non-object prefs fall back safely and can be initialized.
        let mut malformed = json!("not-an-object");
        assert_eq!(activity_settings(&malformed), ActivitySettings::default());
        set_global_notification_pref(&mut malformed, "global_channels_in_activity", "true");
        assert!(activity_settings(&malformed).show_all_new_posts_channels);

        let mut broken_inner = json!({ KEY: "{bad json" });
        assert_eq!(
            activity_settings(&broken_inner),
            ActivitySettings::default()
        );
        set_global_notification_pref(&mut broken_inner, "global_reminders_in_activity", "false");
        assert!(!activity_settings(&broken_inner).show_reminders);
    }

    #[test]
    fn set_level_on_missing_prefs_creates_them() {
        let mut prefs = Value::Null;
        set_notify_level(&mut prefs, &ChannelId::from("C9"), NotifyLevel::Mentions);
        assert_eq!(
            notify_levels(&prefs)[&ChannelId::from("C9")],
            NotifyLevel::Mentions
        );
    }

    #[test]
    fn malformed_json_and_non_object_prefs_are_handled_safely() {
        for bad in [
            Value::Null,
            json!("not-an-object"),
            json!({ KEY: "{not-valid-json" }),
            json!({ KEY: "[]" }),
            json!({ KEY: 42 }),
            json!({ KEY: "{\"channels\": 42}" }),
        ] {
            assert!(notify_levels(&bad).is_empty());
        }

        for mut bad in [
            json!("not-an-object"),
            json!({ KEY: "{broken" }),
            json!({ KEY: "[]" }),
            json!({ KEY: "{\"channels\": [1, 2]}" }),
        ] {
            set_notify_level(&mut bad, &ChannelId::from("C7"), NotifyLevel::Muted);
            assert_eq!(
                notify_levels(&bad)[&ChannelId::from("C7")],
                NotifyLevel::Muted
            );
        }
    }

    #[test]
    fn muted_to_mentions_clears_muted_flag() {
        let mut prefs = prefs(json!({}));
        set_notify_level(&mut prefs, &ChannelId::from("C1"), NotifyLevel::Muted);
        assert_eq!(
            notify_levels(&prefs)[&ChannelId::from("C1")],
            NotifyLevel::Muted
        );
        let all = parsed(&prefs).unwrap();
        assert_eq!(all["channels"]["C1"]["muted"], json!(true));

        set_notify_level(&mut prefs, &ChannelId::from("C1"), NotifyLevel::Mentions);
        assert_eq!(
            notify_levels(&prefs)[&ChannelId::from("C1")],
            NotifyLevel::Mentions
        );
        let all = parsed(&prefs).unwrap();
        assert_eq!(all["channels"]["C1"]["muted"], json!(false));
        assert_eq!(all["channels"]["C1"]["desktop"], json!("mention"));
    }
}
