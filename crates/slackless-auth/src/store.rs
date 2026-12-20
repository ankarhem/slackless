//! Multi-workspace session persistence: a JSON file under the OS config dir, with the secret
//! fields mirrored into the macOS Keychain when it is available.
//!
//! On macOS the on-disk JSON holds only the non-secret metadata (`workspace_url`, `team_id`,
//! `user_id`); the `xoxc` token and `d` cookie live in the login Keychain, keyed by `team_id`
//! ([`crate::keychain`]). On every other platform (and whenever the Keychain is disabled) the
//! full record, secrets included, is written to disk.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use slackless_types::TeamId;

use crate::error::{AuthError, Result};
use crate::keychain::{KeychainBackend, SecurityKeychain};
use crate::private_file::{lock_private_file, replace_private_file};
use crate::session::Session;

/// Durable store for one-or-more [`Session`]s.
#[derive(Debug, Clone)]
pub struct SessionStore {
    path: PathBuf,
    use_keychain: bool,
    keychain: Arc<dyn KeychainBackend>,
}

impl SessionStore {
    /// The store at the default location: `<config dir>/slackless/sessions.json`
    /// (`~/Library/Application Support/slackless/...` on macOS). Secrets are mirrored to the
    /// Keychain on macOS.
    pub fn new() -> Result<Self> {
        let dir = slackless_paths::config_dir().ok_or(AuthError::NoConfigDir)?;
        let keychain = Arc::new(SecurityKeychain);
        Ok(Self {
            path: dir.join("sessions.json"),
            use_keychain: keychain.is_available(),
            keychain,
        })
    }

    /// A store backed by `path`, with no Keychain mirroring (full records go to disk): how tests
    /// seed a session file for another process.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            use_keychain: false,
            keychain: Arc::new(SecurityKeychain),
        }
    }

    /// A store backed by `path` and an injected Keychain implementation (for tests).
    #[cfg(test)]
    fn with_keychain(path: impl Into<PathBuf>, keychain: Arc<dyn KeychainBackend>) -> Self {
        Self {
            path: path.into(),
            use_keychain: true,
            keychain,
        }
    }

    /// The backing file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads every stored session, newest write wins. Missing file yields an empty list.
    pub fn load(&self) -> Result<Vec<Session>> {
        let mut sessions = self.read_file()?;
        for session in &mut sessions {
            self.hydrate(session)?;
        }
        Ok(sessions)
    }

    /// The sessions on disk, with whatever secrets the file itself carries.
    fn read_file(&self) -> Result<Vec<Session>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Fills a file-blanked session's secrets from its Keychain item, if there is one.
    fn hydrate(&self, session: &mut Session) -> Result<()> {
        if self.use_keychain
            && !session.has_secrets()
            && let Some((xoxc, d)) = self
                .keychain
                .get(session.team_id.as_str())?
                .map(|blob| decode_secret(&blob))
                .transpose()?
        {
            session.xoxc_token = xoxc;
            session.d_cookie = d;
        }
        Ok(())
    }

    /// Replaces the stored set with `sessions`, writing atomically. On macOS the secrets go to
    /// the Keychain (skipping workspaces whose Keychain entry is already identical), are blanked
    /// on disk, and Keychain entries for workspaces no longer in `sessions` are deleted.
    pub fn save(&self, sessions: &[Session]) -> Result<()> {
        let _lock = lock_private_file(&self.path)?;
        let removed_teams: BTreeSet<TeamId> = if self.use_keychain {
            let previous = match self.read_file() {
                Ok(prev) => prev,
                Err(err) => {
                    tracing::warn!(
                        path = %self.path.display(),
                        error = %err,
                        "ignoring unreadable previous sessions file during save"
                    );
                    Vec::new()
                }
            };
            let next_teams: BTreeSet<&TeamId> = sessions.iter().map(|s| &s.team_id).collect();
            previous
                .into_iter()
                .map(|s| s.team_id)
                .filter(|team_id| !next_teams.contains(team_id))
                .collect()
        } else {
            BTreeSet::new()
        };

        if self.use_keychain {
            for s in sessions {
                if !s.has_secrets() {
                    continue;
                }
                let encoded = encode_secret(s);
                let unchanged = self
                    .keychain
                    .get(s.team_id.as_str())?
                    .is_some_and(|blob| blob == encoded);
                if !unchanged {
                    self.keychain.set(s.team_id.as_str(), &encoded)?;
                }
            }
        }

        self.write_sessions_file(sessions)?;

        for team_id in removed_teams {
            if let Err(err) = self.keychain.delete(team_id.as_str()) {
                tracing::warn!(
                    team_id = %team_id,
                    error = %err,
                    "failed to delete removed workspace secret from keychain"
                );
            }
        }

        Ok(())
    }

    fn write_sessions_file(&self, sessions: &[Session]) -> Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }

        let on_disk: Vec<Session> = if self.use_keychain {
            sessions
                .iter()
                .map(|s| Session {
                    xoxc_token: String::new(),
                    d_cookie: String::new(),
                    ..s.clone()
                })
                .collect()
        } else {
            sessions.to_vec()
        };

        let json = serde_json::to_vec_pretty(&on_disk)?;
        replace_private_file(&self.path, &json)?;
        Ok(())
    }

    /// If Keychain mirroring is enabled and any remaining session still carries plaintext
    /// secrets on disk (e.g. from a file-only migration), preserve them in Keychain before
    /// `write_sessions_file` blanks on-disk secrets.
    fn migrate_plaintext_secrets_to_keychain(
        &self,
        sessions: &[Session],
        skip_team: Option<&TeamId>,
    ) -> Result<()> {
        if !self.use_keychain {
            return Ok(());
        }
        for other in sessions {
            if skip_team.is_some_and(|skip| other.team_id == *skip) || !other.has_secrets() {
                continue;
            }
            let encoded = encode_secret(other);
            let unchanged = self
                .keychain
                .get(other.team_id.as_str())?
                .is_some_and(|blob| blob == encoded);
            if !unchanged {
                self.keychain.set(other.team_id.as_str(), &encoded)?;
            }
        }
        Ok(())
    }
}

impl SessionStore {
    /// Inserts or replaces the session for its `team_id` without rewriting unrelated workspaces'
    /// Keychain items.
    pub fn upsert(&self, session: Session) -> Result<()> {
        let _lock = lock_private_file(&self.path)?;
        let mut sessions = self.read_file()?;
        self.migrate_plaintext_secrets_to_keychain(
            &sessions,
            session.has_secrets().then_some(&session.team_id),
        )?;
        let secrets_changed = match sessions.iter_mut().find(|s| s.team_id == session.team_id) {
            Some(existing) => {
                let mut updated = session.clone();
                if !updated.has_secrets() {
                    updated.xoxc_token = std::mem::take(&mut existing.xoxc_token);
                    updated.d_cookie = std::mem::take(&mut existing.d_cookie);
                }
                *existing = updated;
                self.use_keychain
                    && session.has_secrets()
                    && self
                        .keychain
                        .get(session.team_id.as_str())?
                        .is_none_or(|blob| blob != encode_secret(&session))
            }
            None => {
                sessions.push(session.clone());
                true
            }
        };
        if self.use_keychain && secrets_changed && session.has_secrets() {
            self.keychain
                .set(session.team_id.as_str(), &encode_secret(&session))?;
        }
        self.write_sessions_file(&sessions)
    }

    /// The stored session for `team_id`, if any.
    pub fn get(&self, team_id: &TeamId) -> Result<Option<Session>> {
        let mut found = self
            .read_file()?
            .into_iter()
            .find(|s| &s.team_id == team_id);
        if let Some(session) = found.as_mut() {
            self.hydrate(session)?;
        }
        Ok(found)
    }

    /// Removes the session for `team_id`. Returns whether one was present.
    pub fn remove(&self, team_id: &TeamId) -> Result<bool> {
        let _lock = lock_private_file(&self.path)?;
        let mut sessions = self.read_file()?;
        let before = sessions.len();
        sessions.retain(|s| &s.team_id != team_id);
        let removed = sessions.len() != before;
        if removed {
            self.migrate_plaintext_secrets_to_keychain(&sessions, None)?;
            if self.use_keychain {
                self.keychain.delete(team_id.as_str())?;
            }
            self.write_sessions_file(&sessions)?;
        }
        Ok(removed)
    }
}

/// A session's secret half as one Keychain blob stores it: `{"xoxc":...,"d":...}`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Secret {
    xoxc: String,
    d: String,
}

fn encode_secret(session: &Session) -> String {
    serde_json::to_string(&Secret {
        xoxc: session.xoxc_token.clone(),
        d: session.d_cookie.clone(),
    })
    .expect("two strings always serialize")
}

fn decode_secret(blob: &str) -> Result<(String, String)> {
    let secret: Secret = serde_json::from_str(blob)?;
    Ok((secret.xoxc, secret.d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::MockKeychain;

    fn store() -> (tempfile::TempDir, SessionStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_path(dir.path().join("sessions.json"));
        (dir, store)
    }

    #[test]
    fn empty_when_missing() {
        let (_d, store) = store();
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn upsert_get_and_multi_workspace() {
        let (_d, store) = store();
        store
            .upsert(Session::new(
                "https://a.slack.com/",
                "T1",
                "xoxc-a",
                "xoxd-a",
                "U1",
            ))
            .unwrap();
        store
            .upsert(Session::new(
                "https://b.slack.com/",
                "T2",
                "xoxc-b",
                "xoxd-b",
                "U2",
            ))
            .unwrap();
        assert_eq!(store.load().unwrap().len(), 2);

        // Upsert on the same team replaces rather than duplicates.
        store
            .upsert(Session::new(
                "https://a.slack.com/",
                "T1",
                "xoxc-a2",
                "xoxd-a2",
                "U1",
            ))
            .unwrap();
        let got = store.get(&TeamId::from("T1")).unwrap().unwrap();
        assert_eq!(got.xoxc_token, "xoxc-a2");
        assert_eq!(store.load().unwrap().len(), 2);
    }

    #[test]
    fn remove_reports_presence() {
        let (_d, store) = store();
        store
            .upsert(Session::new("https://a.slack.com/", "T1", "x", "y", "U1"))
            .unwrap();
        assert!(store.remove(&TeamId::from("T1")).unwrap());
        assert!(!store.remove(&TeamId::from("T1")).unwrap());
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn disk_only_store_keeps_secrets_on_disk() {
        let (_d, store) = store();
        store
            .upsert(Session::new(
                "https://a.slack.com/",
                "T1",
                "xoxc-a",
                "xoxd-a",
                "U1",
            ))
            .unwrap();
        let raw = std::fs::read_to_string(store.path()).unwrap();
        assert!(
            raw.contains("xoxc-a"),
            "disk store should retain secrets: {raw}"
        );
    }

    #[test]
    fn keychain_save_blanks_disk_load_hydrates_tolerates_not_found_and_remove_deletes_first() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockKeychain::default());
        let store = SessionStore::with_keychain(dir.path().join("sessions.json"), mock.clone());

        let s1 = Session::new(
            "https://a.slack.com/",
            "T1",
            "xoxc-secret1",
            "xoxd-cookie1",
            "U1",
        );
        let s2 = Session::new(
            "https://b.slack.com/",
            "T2",
            "xoxc-secret2",
            "xoxd-cookie2",
            "U2",
        );
        store.save(&[s1.clone(), s2.clone()]).unwrap();

        // Secrets must be blanked in the JSON file on disk.
        let raw = std::fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains("xoxc-secret1"), "token leaked to disk: {raw}");
        assert!(
            !raw.contains("xoxd-cookie1"),
            "cookie leaked to disk: {raw}"
        );
        assert!(raw.contains("\"T1\""));

        // `load()` hydrates blanked sessions from the keychain.
        let loaded = store.load().unwrap();
        assert_eq!(loaded, vec![s1.clone(), s2.clone()]);

        // Simulate ITEM_NOT_FOUND (`Ok(None)`) for T1: load succeeds without error, leaving T1 blank.
        mock.remove_entry("T1");
        let loaded_missing = store.load().unwrap();
        assert!(!loaded_missing[0].has_secrets());
        assert_eq!(loaded_missing[1], s2);

        // If keychain delete fails during remove(), disk file is untouched (delete happens before save).
        mock.fail_delete
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            store.remove(&TeamId::from("T2")),
            Err(AuthError::Keychain(_))
        ));
        assert!(
            std::fs::read_to_string(store.path())
                .unwrap()
                .contains("\"T2\"")
        );

        // Re-enable delete: remove() deletes keychain entry without rewriting remaining workspaces.
        mock.fail_delete
            .store(false, std::sync::atomic::Ordering::Relaxed);
        mock.clear_ops();
        assert!(store.remove(&TeamId::from("T2")).unwrap());
        let ops = mock.ops();
        assert!(
            ops.iter().any(|o| o == "del:T2"),
            "del:T2 recorded: {ops:?}"
        );
        assert!(
            !ops.iter().any(|o| o.starts_with("set:")),
            "remove must not rewrite remaining workspaces' keychain entries: {ops:?}"
        );
        assert!(!mock.contains("T2"));
        assert!(
            !std::fs::read_to_string(store.path())
                .unwrap()
                .contains("\"T2\"")
        );
    }

    #[test]
    fn save_and_upsert_skip_unchanged_keychain_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockKeychain::default());
        let store = SessionStore::with_keychain(dir.path().join("sessions.json"), mock.clone());

        let s1 = Session::new("https://a.slack.com/", "T1", "xoxc-1", "xoxd-1", "U1");
        let s2 = Session::new("https://b.slack.com/", "T2", "xoxc-2", "xoxd-2", "U2");
        store.save(&[s1.clone(), s2.clone()]).unwrap();

        // Saving again with only T2 modified must not call `set` on T1.
        mock.clear_ops();
        let s2_updated = Session::new("https://b.slack.com/", "T2", "xoxc-2-new", "xoxd-2", "U2");
        store.save(&[s1.clone(), s2_updated.clone()]).unwrap();
        let save_ops = mock.ops();
        assert!(
            save_ops.iter().any(|o| o == "set:T2"),
            "changed T2 should be written: {save_ops:?}"
        );
        assert!(
            !save_ops.iter().any(|o| o == "set:T1"),
            "unchanged T1 must not be rewritten: {save_ops:?}"
        );

        // Upserting T2 with identical secrets (e.g. metadata update) writes zero keychain entries.
        mock.clear_ops();
        let s2_meta = Session::new("https://b.slack.com/", "T2", "xoxc-2-new", "xoxd-2", "U2B");
        store.upsert(s2_meta.clone()).unwrap();
        let upsert_ops = mock.ops();
        assert!(
            !upsert_ops.iter().any(|o| o.starts_with("set:")),
            "unchanged secrets on upsert must not rewrite keychain: {upsert_ops:?}"
        );

        // A targeted read touches only its own workspace's Keychain item, not every session's.
        mock.clear_ops();
        assert_eq!(store.get(&TeamId::from("T2")).unwrap(), Some(s2_meta));
        assert_eq!(mock.ops(), vec!["get:T2".to_owned()]);
    }

    #[test]
    fn creates_nested_dirs_sets_0600_perms_and_errors_on_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("deep/nested/dir/sessions.json");
        let store = SessionStore::with_path(&nested);
        store
            .save(&[Session::new("https://a.slack.com/", "T1", "x", "y", "U1")])
            .unwrap();
        assert!(nested.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "session file must be owner-only 0600");
        }

        std::fs::write(&nested, "{corrupt json").unwrap();
        assert!(matches!(store.load(), Err(AuthError::Json(_))));
    }

    #[test]
    fn concurrent_saves_and_loads_leave_valid_json_and_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let store = SessionStore::with_path(&path);

        std::thread::scope(|scope| {
            for thread_id in 0..8usize {
                let store = store.clone();
                scope.spawn(move || {
                    for round in 0..20usize {
                        let session = Session::new(
                            format!("https://team-{thread_id}.slack.com/"),
                            format!("T{thread_id}{round:02}"),
                            format!("xoxc-{thread_id}-{round}"),
                            format!("xoxd-{thread_id}-{round}"),
                            format!("U{thread_id}"),
                        );
                        store
                            .save(&[session])
                            .expect("concurrent save must succeed");
                        let loaded = store.load().expect("concurrent load must succeed");
                        assert_eq!(loaded.len(), 1);
                        assert!(loaded[0].team_id.as_str().starts_with('T'));
                    }
                });
            }
        });

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            entries.iter().any(|e| e == "sessions.json")
                && !entries.iter().any(|e| e.ends_with(".tmp")),
            "no leftover .tmp files expected, found: {entries:?}"
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: Vec<Session> = serde_json::from_str(&raw).expect("valid JSON on disk");
        assert_eq!(parsed.len(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "session file must remain owner-only 0600");
        }
    }

    #[test]
    fn failed_rename_removes_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // Make target path a directory so renaming the temp file onto it fails.
        let target_as_dir = dir.path().join("sessions.json");
        std::fs::create_dir(&target_as_dir).unwrap();
        let store = SessionStore::with_path(&target_as_dir);

        let res = store.save(&[Session::new("https://a.slack.com/", "T1", "x", "y", "U1")]);
        assert!(res.is_err(), "rename onto directory must fail");

        let leftover_tmps: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "temp file must be cleaned up on failure, found: {leftover_tmps:?}"
        );
    }

    #[test]
    fn concurrent_upserts_preserve_all_workspaces_and_migrate_plaintext_secrets_to_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");

        // 1. Concurrent upserts of distinct workspaces must not lose updates under file locking.
        let store = SessionStore::with_path(&path);
        std::thread::scope(|scope| {
            for i in 0..8usize {
                let store = store.clone();
                scope.spawn(move || {
                    store
                        .upsert(Session::new(
                            format!("https://team-{i}.slack.com/"),
                            format!("T{i}"),
                            format!("xoxc-{i}"),
                            format!("xoxd-{i}"),
                            format!("U{i}"),
                        ))
                        .expect("locked upsert succeeds");
                });
            }
        });
        let loaded = store.load().expect("load after concurrent upserts");
        assert_eq!(loaded.len(), 8, "all 8 concurrent upserts must survive");

        // 2. Switching to Keychain mode and upserting T9 must migrate T0..T7 secrets to Keychain
        //    before blanking them on disk.
        let kc = Arc::new(MockKeychain::default());
        let kc_store = SessionStore::with_keychain(&path, kc);
        kc_store
            .upsert(Session::new(
                "https://team-9.slack.com/",
                "T9",
                "xoxc-9",
                "xoxd-9",
                "U9",
            ))
            .expect("keychain upsert succeeds");
        let hydrated = kc_store.load().expect("load hydrated");
        assert_eq!(hydrated.len(), 9);
        for s in &hydrated {
            assert!(
                s.has_secrets(),
                "migrated session {} must retain secrets in Keychain",
                s.team_id
            );
        }
    }

    /// Plaintext secrets still on disk were written after a Keychain item that differs from them,
    /// so moving them into the Keychain replaces that item.
    #[test]
    fn migrating_plaintext_secrets_replaces_a_stale_keychain_item() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        SessionStore::with_path(&path)
            .upsert(Session::new(
                "https://a.slack.com/",
                "TA",
                "xoxc-new",
                "xoxd-new",
                "UA",
            ))
            .unwrap();
        let kc = Arc::new(MockKeychain::default());
        let stale = Session::new("https://a.slack.com/", "TA", "xoxc-old", "xoxd-old", "UA");
        kc.set("TA", &encode_secret(&stale)).unwrap();

        let store = SessionStore::with_keychain(&path, kc);
        store
            .upsert(Session::new(
                "https://b.slack.com/",
                "TB",
                "xoxc-b",
                "xoxd-b",
                "UB",
            ))
            .unwrap();

        let a = store.get(&TeamId::from("TA")).unwrap().unwrap();
        assert_eq!(
            (a.xoxc_token.as_str(), a.d_cookie.as_str()),
            ("xoxc-new", "xoxd-new")
        );
    }

    #[test]
    fn remove_migrates_unrelated_plaintext_secrets_to_keychain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sessions.json");

        // Legacy file-only store writes plaintext secrets for both T1 and T2 on disk.
        let file_store = SessionStore::with_path(&path);
        file_store
            .save(&[
                Session::new("https://a.slack.com/", "T1", "xoxc-1", "xoxd-1", "U1"),
                Session::new("https://b.slack.com/", "T2", "xoxc-2", "xoxd-2", "U2"),
            ])
            .expect("save plaintext sessions");

        // Switching to Keychain mode and removing T1 must preserve T2's secrets in Keychain
        // before blanking on-disk secrets.
        let kc = Arc::new(MockKeychain::default());
        let kc_store = SessionStore::with_keychain(&path, kc);
        assert!(kc_store.remove(&TeamId::from("T1")).expect("remove T1"));

        let remaining = kc_store
            .get(&TeamId::from("T2"))
            .expect("get T2")
            .expect("T2 still present");
        assert_eq!(remaining.xoxc_token, "xoxc-2");
        assert_eq!(remaining.d_cookie, "xoxd-2");
    }

    /// A sessions file that isn't there yet means no sessions; one that can't be read is an error,
    /// never an empty list that would silently sign every workspace out.
    #[test]
    fn a_missing_sessions_file_is_empty_but_an_unreadable_one_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = SessionStore::with_path(dir.path().join("sessions.json"));
        assert!(missing.load().expect("a missing file").is_empty());
        assert!(
            SessionStore::with_path(dir.path()).load().is_err(),
            "a directory can't be read as the sessions file"
        );
    }

    #[test]
    fn write_sessions_file_handles_empty_parent_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("sub").join("sessions.json");
        let store = SessionStore::with_path(&nested);
        store
            .save(&[Session::new(
                "https://a.slack.com/",
                "T1",
                "xoxc-1",
                "xoxd-1",
                "U1",
            )])
            .expect("nested save succeeds");
        // Verify our parent-dir filter skips empty parent for bare relative filenames.
        assert!(
            Path::new("sessions.json")
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .is_none()
        );
    }

    #[test]
    fn upsert_without_secrets_preserves_legacy_plaintext_secrets_in_keychain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sessions.json");

        // Seed plaintext secrets for T1 on disk.
        let file_store = SessionStore::with_path(&path);
        file_store
            .save(&[Session::new(
                "https://a.slack.com/",
                "T1",
                "xoxc-legacy",
                "xoxd-legacy",
                "U1",
            )])
            .expect("save plaintext");

        // Upserting metadata for T1 with blank secrets in Keychain mode must migrate T1's
        // legacy plaintext secrets into Keychain instead of wiping them.
        let kc = Arc::new(MockKeychain::default());
        let kc_store = SessionStore::with_keychain(&path, kc);
        kc_store
            .upsert(Session::new("https://a.slack.com/", "T1", "", "", "U1_new"))
            .expect("upsert metadata");

        let loaded = kc_store
            .get(&TeamId::from("T1"))
            .expect("get T1")
            .expect("T1 present");
        assert_eq!(loaded.user_id.as_str(), "U1_new");
        assert_eq!(loaded.xoxc_token, "xoxc-legacy");
        assert_eq!(loaded.d_cookie, "xoxd-legacy");
    }

    #[test]
    fn upsert_without_secrets_preserves_secrets_in_file_store() {
        let (_dir, store) = store();
        store
            .upsert(Session::new(
                "https://a.slack.com/",
                "T1",
                "xoxc-secret",
                "xoxd-secret",
                "U1_old",
            ))
            .expect("seed session");

        // Metadata-only upsert (empty xoxc_token and d_cookie) must preserve existing secrets on disk.
        store
            .upsert(Session::new(
                "https://a-renamed.slack.com/",
                "T1",
                "",
                "",
                "U1_new",
            ))
            .expect("metadata-only upsert");

        let loaded = store
            .get(&TeamId::from("T1"))
            .expect("get T1")
            .expect("T1 present");
        assert_eq!(loaded.workspace_url, "https://a-renamed.slack.com/");
        assert_eq!(loaded.user_id.as_str(), "U1_new");
        assert_eq!(loaded.xoxc_token, "xoxc-secret");
        assert_eq!(loaded.d_cookie, "xoxd-secret");

        let raw = std::fs::read_to_string(store.path()).expect("read sessions.json");
        assert!(
            raw.contains("xoxc-secret"),
            "xoxc_token wiped on disk: {raw}"
        );
        assert!(raw.contains("xoxd-secret"), "d_cookie wiped on disk: {raw}");
    }

    #[test]
    fn save_deletes_orphaned_keychain_secrets_for_removed_workspaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mock = Arc::new(MockKeychain::default());
        let store = SessionStore::with_keychain(dir.path().join("sessions.json"), mock.clone());

        let ws_a = Session::new("https://a.slack.com/", "TA", "xoxc-a", "xoxd-a", "UA");
        let ws_b = Session::new("https://b.slack.com/", "TB", "xoxc-b", "xoxd-b", "UB");
        store
            .save(&[ws_a.clone(), ws_b.clone()])
            .expect("initial save");
        assert!(mock.contains("TA"));
        assert!(mock.contains("TB"));

        // Reordering still-present workspaces must not delete any secrets.
        mock.clear_ops();
        store
            .save(&[ws_b.clone(), ws_a.clone()])
            .expect("reorder save");
        let reorder_ops = mock.ops();
        assert!(
            !reorder_ops.iter().any(|o| o.starts_with("del:")),
            "reordering must not delete secrets: {reorder_ops:?}"
        );
        assert!(mock.contains("TA"));
        assert!(mock.contains("TB"));

        // Removing ws_b deletes its keychain secret while keeping ws_a intact and loadable.
        mock.clear_ops();
        store
            .save(std::slice::from_ref(&ws_a))
            .expect("save removing TB");
        let remove_b_ops = mock.ops();
        assert!(
            remove_b_ops.iter().any(|o| o == "del:TB"),
            "removed TB should be deleted from keychain: {remove_b_ops:?}"
        );
        assert!(
            !remove_b_ops.iter().any(|o| o == "del:TA"),
            "retained TA must not be deleted: {remove_b_ops:?}"
        );
        assert!(!mock.contains("TB"));
        assert!(mock.contains("TA"));
        assert_eq!(store.load().expect("load remaining"), vec![ws_a]);

        // Saving an empty slice deletes ws_a's secret too, leaving zero orphaned secrets.
        mock.clear_ops();
        store.save(&[]).expect("save empty");
        let empty_ops = mock.ops();
        assert!(
            empty_ops.iter().any(|o| o == "del:TA"),
            "removed TA should be deleted from keychain: {empty_ops:?}"
        );
        assert!(!mock.contains("TA"));
        assert!(!mock.contains("TB"));
        assert!(store.load().expect("load empty").is_empty());
    }

    #[test]
    fn save_cold_start_and_corrupt_previous_file_succeed_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mock = Arc::new(MockKeychain::default());
        let store = SessionStore::with_keychain(dir.path().join("sessions.json"), mock.clone());
        assert!(!store.path().exists());

        let ws_a = Session::new("https://a.slack.com/", "TA", "xoxc-a", "xoxd-a", "UA");
        store
            .save(std::slice::from_ref(&ws_a))
            .expect("cold-start save");
        assert!(mock.contains("TA"));
        assert!(
            !mock.ops().iter().any(|o| o.starts_with("del:")),
            "cold-start save must not issue deletes: {:?}",
            mock.ops()
        );
        assert_eq!(store.load().expect("load after cold start"), vec![ws_a]);

        // Corrupt previous sessions.json must not prevent save() from replacing it cleanly.
        std::fs::write(store.path(), "{corrupt json").expect("write corrupt sessions file");
        mock.clear_ops();
        let ws_b = Session::new("https://b.slack.com/", "TB", "xoxc-b", "xoxd-b", "UB");
        store
            .save(std::slice::from_ref(&ws_b))
            .expect("save over corrupt file");
        assert!(mock.contains("TB"));
        assert_eq!(store.load().expect("load after repair"), vec![ws_b]);
    }

    #[test]
    fn save_continues_cleanup_when_keychain_delete_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mock = Arc::new(MockKeychain::default());
        let store = SessionStore::with_keychain(dir.path().join("sessions.json"), mock.clone());

        let ws_a = Session::new("https://a.slack.com/", "TA", "xoxc-a", "xoxd-a", "UA");
        let ws_b = Session::new("https://b.slack.com/", "TB", "xoxc-b", "xoxd-b", "UB");
        let ws_c = Session::new("https://c.slack.com/", "TC", "xoxc-c", "xoxd-c", "UC");
        store
            .save(&[ws_a.clone(), ws_b, ws_c])
            .expect("initial save");

        mock.fail_delete
            .store(true, std::sync::atomic::Ordering::Relaxed);
        mock.clear_ops();
        store
            .save(std::slice::from_ref(&ws_a))
            .expect("save should succeed even if orphan cleanup delete fails");

        let ops = mock.ops();
        assert!(
            ops.iter().any(|o| o == "del:TB"),
            "cleanup should attempt del:TB: {ops:?}"
        );
        assert!(
            ops.iter().any(|o| o == "del:TC"),
            "cleanup should continue to del:TC after del:TB fails: {ops:?}"
        );
        assert!(
            !ops.iter().any(|o| o == "del:TA"),
            "retained TA must not be deleted: {ops:?}"
        );
        assert_eq!(store.load().expect("load retained"), vec![ws_a]);
    }
}
