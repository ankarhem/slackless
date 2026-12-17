//! The macOS login Keychain through Apple's `/usr/bin/security` tool: one generic-password item
//! per account under the `slackless` service, each holding an opaque text blob the store that
//! owns the account encodes itself ([`super::SessionStore`] a session's secrets,
//! [`super::SecretStore`] one named secret).
//!
//! The tool is used rather than the Security framework in-process: items it creates trust it
//! (access list and partition list), and it is Apple-signed and never changes, so rebuilt
//! slackless binaries never trigger a Keychain password prompt. A secret never appears on a
//! command line: it reaches the tool as hex on stdin.

use std::fmt;
#[cfg(target_os = "macos")]
use std::io::Write as _;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

use crate::error::{AuthError, Result};

/// Keychain generic-password service every slackless item is stored under.
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "slackless";

/// The tool every Keychain access goes through (see the module docs).
#[cfg(target_os = "macos")]
const SECURITY: &str = "/usr/bin/security";

/// `security find-generic-password` / `delete-generic-password` exit status for a missing item.
#[cfg(any(test, target_os = "macos"))]
const ITEM_NOT_FOUND: i32 = 44;

/// Seam over the OS Keychain so the stores can be tested without touching the login Keychain.
pub(crate) trait KeychainBackend: fmt::Debug + Send + Sync {
    /// Whether this backend is backed by an active OS keyring on the current platform.
    fn is_available(&self) -> bool;
    fn set(&self, account: &str, blob: &str) -> Result<()>;
    fn get(&self, account: &str) -> Result<Option<String>>;
    fn delete(&self, account: &str) -> Result<()>;
}

/// The login Keychain through `/usr/bin/security` on macOS (a no-op elsewhere).
///
/// A test build never uses it: its items are shared by every config directory, so a test could
/// read, overwrite or delete the secrets of the person running it. There the backend reports
/// itself unavailable (stores fall back to their files) and refuses every access.
#[derive(Debug, Default)]
pub(crate) struct SecurityKeychain;

/// Whether this is a test build, which the login Keychain is off limits to (see
/// [`SecurityKeychain`]).
const TEST_BUILD: bool = cfg!(any(test, feature = "test-support"));

fn off_limits() -> AuthError {
    AuthError::Keychain("the login Keychain is off limits to a test build".to_owned())
}

impl KeychainBackend for SecurityKeychain {
    fn is_available(&self) -> bool {
        cfg!(target_os = "macos") && !TEST_BUILD
    }

    fn set(&self, account: &str, blob: &str) -> Result<()> {
        if TEST_BUILD {
            return Err(off_limits());
        }
        keychain_set(account, blob)
    }

    fn get(&self, account: &str) -> Result<Option<String>> {
        if TEST_BUILD {
            return Err(off_limits());
        }
        keychain_get(account)
    }

    fn delete(&self, account: &str) -> Result<()> {
        if TEST_BUILD {
            return Err(off_limits());
        }
        keychain_delete(account)
    }
}

/// A Keychain account has to stay one bare token on a `security` command line, so it can never
/// be read as an option or split into several arguments.
pub(crate) fn validate_account(account: &str) -> Result<&str> {
    if !account.is_empty()
        && account.len() <= 64
        && !account.starts_with('-')
        && account
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Ok(account)
    } else {
        Err(AuthError::Keychain(format!(
            "invalid keychain account name {account:?}"
        )))
    }
}

#[cfg(target_os = "macos")]
fn keychain_set(account: &str, blob: &str) -> Result<()> {
    let account = validate_account(account)?;
    let hex: String = blob.bytes().map(|byte| format!("{byte:02x}")).collect();
    // `-i` reads the command from stdin, keeping the secret off the process list; `-X` is hex.
    let command = format!("add-generic-password -U -s {KEYCHAIN_SERVICE} -a {account} -X {hex}\n");
    let mut child = Command::new(SECURITY)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(command.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    classify_set_status(output.status.code(), &output.stderr)
}

/// `add-generic-password` stored the item only when it exited 0 and printed nothing on stderr;
/// anything else surfaces as [`AuthError::Keychain`].
#[cfg(any(test, target_os = "macos"))]
fn classify_set_status(code: Option<i32>, stderr: &[u8]) -> Result<()> {
    let detail = String::from_utf8_lossy(stderr);
    let detail = detail.trim();
    if code != Some(0) || !detail.is_empty() {
        let msg = if detail.is_empty() {
            format!("add-generic-password failed (exit {code:?})")
        } else {
            detail.to_owned()
        };
        return Err(AuthError::Keychain(msg));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn keychain_get(account: &str) -> Result<Option<String>> {
    let account = validate_account(account)?;
    let output = Command::new(SECURITY)
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a"])
        .arg(account)
        .arg("-w")
        .output()?;
    classify_get_output(output.status.code(), &output.stdout, &output.stderr)
}

/// The item `find-generic-password -w` printed, `None` when it is missing (exit
/// [`ITEM_NOT_FOUND`]), or the tool's error.
#[cfg(any(test, target_os = "macos"))]
fn classify_get_output(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Result<Option<String>> {
    match code {
        Some(0) => {
            let raw = std::str::from_utf8(stdout)
                .map_err(|_| AuthError::Keychain("keychain item is not UTF-8".to_owned()))?
                .trim_ascii_end();
            Ok(Some(decode_keychain_stdout(raw)))
        }
        // Not found is not an error: the caller falls back to whatever is on disk.
        Some(ITEM_NOT_FOUND) => Ok(None),
        _ => Err(AuthError::Keychain(
            String::from_utf8_lossy(stderr).trim().to_owned(),
        )),
    }
}

/// macOS `security find-generic-password -w` prints hex bytes instead of raw text whenever the
/// stored secret contains non-ASCII UTF-8 bytes or control characters. Decode even-length hex
/// payloads back to UTF-8 JSON when they decode cleanly to a JSON object.
#[cfg(any(test, target_os = "macos"))]
fn decode_keychain_stdout(raw: &str) -> String {
    if !raw.starts_with('{')
        && !raw.is_empty()
        && raw.len().is_multiple_of(2)
        && raw.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let mut bytes = Vec::with_capacity(raw.len() / 2);
        let mut valid = true;
        for pair in raw.as_bytes().as_chunks::<2>().0 {
            if let Ok(s) = std::str::from_utf8(pair)
                && let Ok(byte) = u8::from_str_radix(s, 16)
            {
                bytes.push(byte);
            } else {
                valid = false;
                break;
            }
        }
        if valid
            && let Ok(decoded) = String::from_utf8(bytes)
            && decoded.starts_with('{')
        {
            return decoded;
        }
    }
    raw.to_owned()
}

#[cfg(target_os = "macos")]
fn keychain_delete(account: &str) -> Result<()> {
    let account = validate_account(account)?;
    let output = Command::new(SECURITY)
        .args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a"])
        .arg(account)
        .output()?;
    classify_delete_status(output.status.code(), &output.stderr)
}

/// Only exit 0 (deleted) and exit 44 ([`ITEM_NOT_FOUND`], already absent) succeed; locked
/// Keychain or permission errors surface as [`AuthError::Keychain`].
#[cfg(any(test, target_os = "macos"))]
fn classify_delete_status(code: Option<i32>, stderr: &[u8]) -> Result<()> {
    match code {
        Some(0) | Some(ITEM_NOT_FOUND) => Ok(()),
        other => {
            let detail = String::from_utf8_lossy(stderr).trim().to_owned();
            if detail.is_empty() {
                Err(AuthError::Keychain(format!(
                    "delete-generic-password failed (exit {other:?})"
                )))
            } else {
                Err(AuthError::Keychain(detail))
            }
        }
    }
}

// Non-macOS builds never enable Keychain mirroring, but the methods must still resolve.
#[cfg(not(target_os = "macos"))]
fn keychain_set(_account: &str, _blob: &str) -> Result<()> {
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn keychain_get(_account: &str) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
fn keychain_delete(_account: &str) -> Result<()> {
    Ok(())
}

/// In-memory Keychain shared by the stores' tests: records every operation as
/// `"<set|get|del>:<account>"` and can be told to fail deletes.
#[cfg(test)]
pub(crate) struct MockKeychain {
    entries: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    pub ops: std::sync::Mutex<Vec<String>>,
    pub fail_delete: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl Default for MockKeychain {
    fn default() -> Self {
        Self {
            entries: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            ops: std::sync::Mutex::new(Vec::new()),
            fail_delete: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[cfg(test)]
impl fmt::Debug for MockKeychain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockKeychain").finish_non_exhaustive()
    }
}

#[cfg(test)]
impl MockKeychain {
    pub fn ops(&self) -> Vec<String> {
        self.ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn clear_ops(&self) {
        self.ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn remove_entry(&self, account: &str) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account);
    }

    pub fn contains(&self, account: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(account)
    }
}

#[cfg(test)]
impl KeychainBackend for MockKeychain {
    fn is_available(&self) -> bool {
        true
    }

    fn set(&self, account: &str, blob: &str) -> Result<()> {
        let account = validate_account(account)?.to_owned();
        self.ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("set:{account}"));
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(account, blob.to_owned());
        Ok(())
    }

    fn get(&self, account: &str) -> Result<Option<String>> {
        let account = validate_account(account)?.to_owned();
        self.ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("get:{account}"));
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&account)
            .cloned())
    }

    fn delete(&self, account: &str) -> Result<()> {
        let account = validate_account(account)?.to_owned();
        self.ops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("del:{account}"));
        if self.fail_delete.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(AuthError::Keychain("mock delete failure".into()));
        }
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&account);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_names_stay_one_bare_token() {
        for ok in ["T0123ABC", "E999", "ai-summary-api-key", "T1_2.x"] {
            assert_eq!(validate_account(ok).expect("valid account"), ok);
        }
        for bad in [
            "",
            " ",
            "T1 T2",
            "T1\nadd",
            "T1\r",
            "T1\"quote",
            "-T1",
            "-w",
            "bad;rm -rf",
            &"a".repeat(65),
        ] {
            assert!(
                matches!(validate_account(bad), Err(AuthError::Keychain(_))),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn delete_status_allows_zero_and_not_found_but_surfaces_errors() {
        assert!(classify_delete_status(Some(0), b"").is_ok());
        assert!(classify_delete_status(Some(ITEM_NOT_FOUND), b"item not found").is_ok());
        assert!(matches!(
            classify_delete_status(Some(36), b"User interaction is not allowed."),
            Err(AuthError::Keychain(msg)) if msg == "User interaction is not allowed."
        ));
        assert!(matches!(
            classify_delete_status(None, b""),
            Err(AuthError::Keychain(msg)) if msg.contains("None")
        ));
    }

    #[test]
    fn decode_keychain_stdout_decodes_hex_non_ascii_json_and_preserves_plain_json() {
        let plain = r#"{"xoxc":"xoxc-1","d":"xoxd-2"}"#;
        assert_eq!(decode_keychain_stdout(plain), plain);

        let non_ascii = r#"{"value":"sk-héllo-日本語"}"#;
        let hex: String = non_ascii.bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(decode_keychain_stdout(&hex), non_ascii);

        // Plain non-JSON hex-looking secret is left untouched.
        assert_eq!(decode_keychain_stdout("deadbeef"), "deadbeef");
        // An odd length is not hex output, even when its even prefix would decode to JSON.
        assert_eq!(decode_keychain_stdout("7b7d0"), "7b7d0");
    }

    #[test]
    fn set_fails_on_a_nonzero_exit_or_any_stderr() {
        assert!(classify_set_status(Some(0), b"").is_ok());
        assert!(matches!(
            classify_set_status(Some(0), b"User interaction is not allowed.\n"),
            Err(AuthError::Keychain(msg)) if msg == "User interaction is not allowed."
        ));
        assert!(matches!(
            classify_set_status(Some(1), b""),
            Err(AuthError::Keychain(msg)) if msg.contains("exit Some(1)")
        ));
        assert!(matches!(
            classify_set_status(None, b"killed"),
            Err(AuthError::Keychain(msg)) if msg == "killed"
        ));
    }

    #[test]
    fn get_reads_the_item_treats_not_found_as_absent_and_surfaces_errors() {
        assert_eq!(
            classify_get_output(Some(0), b"secret\n", b"").unwrap(),
            Some("secret".to_owned())
        );
        let hex: String = r#"{"value":"é"}"#.bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            classify_get_output(Some(0), hex.as_bytes(), b"").unwrap(),
            Some(r#"{"value":"é"}"#.to_owned())
        );
        assert_eq!(
            classify_get_output(Some(ITEM_NOT_FOUND), b"", b"could not be found").unwrap(),
            None
        );
        assert!(matches!(
            classify_get_output(Some(51), b"", b"denied\n"),
            Err(AuthError::Keychain(msg)) if msg == "denied"
        ));
        assert!(matches!(
            classify_get_output(Some(0), &[0xff, 0xfe], b""),
            Err(AuthError::Keychain(_))
        ));
    }
}
