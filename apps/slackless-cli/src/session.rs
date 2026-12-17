//! Session resolution: which workspace and stored credentials the CLI acts with.

use std::sync::OnceLock;

use slackless_core::auth::{Session, SessionStore};
use slackless_core::types::{TeamId, UserId};

use crate::archive::{self, Archive};

/// No stored session (or one without secrets): writes are unavailable until sign-in.
#[derive(Debug)]
pub struct NotSignedIn;

impl std::fmt::Display for NotSignedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not signed in: no stored session with credentials; run `slackless auth login`")
    }
}

/// Whether `id` is a plain workspace (team) id. It names `<data>/<id>.sqlite`, so path
/// separators, dots, spaces, and reserved sibling database stems (like `semantic_index`) are
/// refused.
pub(crate) fn is_valid_workspace_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.eq_ignore_ascii_case(slackless_core::paths::SEMANTIC_INDEX_STEM)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A workspace id from user input (`--workspace`, an MCP argument), trimmed and validated.
pub(crate) fn validate_workspace_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if is_valid_workspace_id(trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err(format!(
            "invalid `workspace` '{trimmed}': must contain only ASCII letters, digits, '_', or '-'"
        ))
    }
}

/// Points this test binary's archives at a throwaway directory: a test's session must never
/// create archives in the person's real data folder.
#[cfg(test)]
fn isolate_test_data_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("slackless-cli-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test data dir");
        slackless_paths::pin_data_dir(dir);
    });
}

/// One invocation's output mode, validated `--workspace`, and stored sessions. The sessions are
/// read at most once, and only by commands that need them: every read spawns
/// `/usr/bin/security` for each session whose secrets live in the Keychain.
pub(crate) struct Ctx {
    pub(crate) json: bool,
    flag: Option<String>,
    sessions: OnceLock<Vec<Session>>,
    workspace: OnceLock<Option<TeamId>>,
}

impl Ctx {
    /// `flag` is the `--workspace` value, already validated.
    pub(crate) fn new(json: bool, flag: Option<String>) -> Self {
        #[cfg(test)]
        isolate_test_data_dir();
        Self {
            json,
            flag,
            #[cfg(test)]
            sessions: OnceLock::from(Vec::new()),
            #[cfg(not(test))]
            sessions: OnceLock::new(),
            workspace: OnceLock::new(),
        }
    }

    /// Test constructor seeding in-memory sessions so live commands never read the user's Keychain.
    #[cfg(test)]
    pub(crate) fn with_sessions(json: bool, flag: Option<String>, sessions: Vec<Session>) -> Self {
        isolate_test_data_dir();
        Self {
            sessions: OnceLock::from(sessions),
            ..Self::new(json, flag)
        }
    }

    /// The `--workspace` flag.
    pub(crate) fn flag(&self) -> Option<&str> {
        self.flag.as_deref()
    }

    /// Every stored session, read on first use; an unreadable store counts as signed out.
    pub(crate) fn sessions(&self) -> &[Session] {
        self.sessions.get_or_init(|| {
            SessionStore::new()
                .and_then(|store| store.load())
                .unwrap_or_default()
        })
    }

    /// The workspace local commands read: `--workspace`, else the first stored session's, else
    /// the only archive on disk. `None` means nothing is known; local commands then report empty
    /// results instead of guessing among several archives.
    pub(crate) fn workspace(&self) -> Option<&TeamId> {
        self.workspace
            .get_or_init(|| {
                if let Some(flag) = self.flag() {
                    return Some(TeamId::from(flag));
                }
                let sessions = self.sessions();
                if !sessions.is_empty() {
                    return resolve_workspace_from(None, sessions, &[]);
                }
                resolve_workspace_from(None, sessions, &archive::stored_team_ids())
            })
            .as_ref()
    }
}

pub(crate) fn resolve_workspace_from(
    flag: Option<&str>,
    sessions: &[Session],
    archive_ids: &[TeamId],
) -> Option<TeamId> {
    if let Some(flag) = flag {
        return Some(TeamId::from(flag));
    }
    if let Some(session) = sessions.first() {
        return Some(session.team_id.clone());
    }
    (archive_ids.len() == 1).then(|| archive_ids[0].clone())
}

/// The session live commands act with: the flagged workspace's, else the first stored one.
pub(crate) fn resolve_session_from(
    flag: Option<&str>,
    sessions: &[Session],
) -> Result<Session, NotSignedIn> {
    let session = match flag {
        Some(flag) => sessions
            .iter()
            .find(|session| session.team_id.as_str() == flag),
        None => sessions.first(),
    };
    match session {
        Some(session) if session.has_secrets() => Ok(session.clone()),
        _ => Err(NotSignedIn),
    }
}

/// One stored session plus its archive summary, for `auth status`.
pub struct StatusEntry {
    pub team_id: TeamId,
    pub workspace_url: String,
    pub user_id: UserId,
    pub has_secrets: bool,
    pub archive_path: String,
    pub archive_exists: bool,
    pub messages: u64,
}

/// Every stored session with its local archive summary; empty when nothing is stored.
pub fn status_entries(sessions: &[Session]) -> Vec<StatusEntry> {
    sessions
        .iter()
        .map(|session| {
            let path = archive::store_path(&session.team_id);
            let archive_exists = path.as_ref().is_some_and(|path| path.is_file());
            let messages = archive_exists
                .then(|| Archive::open(&session.team_id).ok().flatten())
                .flatten()
                .and_then(|archive| archive.message_count(&session.team_id).ok())
                .unwrap_or(0);
            StatusEntry {
                team_id: session.team_id.clone(),
                workspace_url: session.workspace_url.clone(),
                user_id: session.user_id.clone(),
                has_secrets: session.has_secrets(),
                archive_path: path.as_ref().map_or_else(
                    || "(no home directory)".to_owned(),
                    |path| path.display().to_string(),
                ),
                archive_exists,
                messages,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(team: &str, token: &str, cookie: &str) -> Session {
        Session::new(
            format!("https://{team}.slack.com/"),
            team,
            token,
            cookie,
            "U1",
        )
    }

    #[test]
    fn resolve_workspace_from_precedence() {
        let s1 = session("T_S1", "xoxc-1", "xoxd-1");
        let s2 = session("T_S2", "xoxc-2", "xoxd-2");
        let a1 = TeamId::from("T_A1");
        let a2 = TeamId::from("T_A2");

        // Flag always wins.
        assert_eq!(
            resolve_workspace_from(
                Some("T_FLAG"),
                std::slice::from_ref(&s1),
                std::slice::from_ref(&a1),
            ),
            Some(TeamId::from("T_FLAG"))
        );
        // Without flag, first stored session wins over archives.
        assert_eq!(
            resolve_workspace_from(None, &[s1.clone(), s2], std::slice::from_ref(&a1)),
            Some(TeamId::from("T_S1"))
        );
        // With no sessions and exactly one archive, picks that archive.
        assert_eq!(
            resolve_workspace_from(None, &[], std::slice::from_ref(&a1)),
            Some(TeamId::from("T_A1"))
        );
        // With no sessions and 0 or >=2 archives, returns None rather than guessing.
        assert_eq!(resolve_workspace_from(None, &[], &[]), None);
        assert_eq!(resolve_workspace_from(None, &[], &[a1, a2]), None);
    }

    #[test]
    fn resolve_session_from_matches_flag_and_requires_secrets() {
        let s1 = session("T1", "xoxc-1", "xoxd-1");
        let s2 = session("T2", "xoxc-2", "xoxd-2");
        let no_token = session("T3", "", "xoxd-3");
        let no_cookie = session("T4", "xoxc-4", "");

        // No flag picks first session when it has secrets.
        assert_eq!(
            resolve_session_from(None, &[s1.clone(), s2.clone()])
                .unwrap()
                .team_id,
            TeamId::from("T1")
        );
        // Flag picks matching session.
        assert_eq!(
            resolve_session_from(Some("T2"), &[s1.clone(), s2.clone()])
                .unwrap()
                .team_id,
            TeamId::from("T2")
        );
        // Unknown flag fails.
        assert!(resolve_session_from(Some("T_NOPE"), std::slice::from_ref(&s1)).is_err());
        // Empty sessions fails.
        assert!(resolve_session_from(None, &[]).is_err());
        // Missing token or cookie is rejected even when matched.
        assert!(resolve_session_from(Some("T3"), &[s1.clone(), no_token.clone()]).is_err());
        assert!(resolve_session_from(Some("T4"), &[s1.clone(), no_cookie]).is_err());
        // If first session lacks secrets and no flag is set, fails.
        assert!(resolve_session_from(None, &[no_token, s1]).is_err());

        assert!(NotSignedIn.to_string().contains("slackless auth login"));
    }

    #[test]
    fn validate_workspace_id_rejects_reserved_semantic_index_stem() {
        assert!(validate_workspace_id("T0ACME").is_ok());
        assert!(validate_workspace_id("semantic_index").is_err());
        assert!(validate_workspace_id("SEMANTIC_INDEX").is_err());
        assert!(!is_valid_workspace_id("semantic_index"));
    }

    #[test]
    fn status_entries_summarizes_sessions_with_and_without_secrets() {
        let _ctx = Ctx::new(true, None);
        assert!(status_entries(&[]).is_empty());

        let with_secrets = session("T_AUTH1", "xoxc-1", "xoxd-1");
        let missing_secrets = session("T_AUTH2", "", "xoxd-2");
        let entries = status_entries(&[with_secrets, missing_secrets]);
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].team_id, TeamId::from("T_AUTH1"));
        assert_eq!(entries[0].workspace_url, "https://T_AUTH1.slack.com/");
        assert_eq!(entries[0].user_id, UserId::from("U1"));
        assert!(entries[0].has_secrets);
        assert!(entries[0].archive_path.ends_with("T_AUTH1.sqlite"));
        assert!(!entries[0].archive_exists);
        assert_eq!(entries[0].messages, 0);

        assert_eq!(entries[1].team_id, TeamId::from("T_AUTH2"));
        assert!(!entries[1].has_secrets);
        assert!(entries[1].archive_path.ends_with("T_AUTH2.sqlite"));
    }
}
