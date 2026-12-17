//! End-to-end process integration tests spawning the real compiled `slackless` CLI binary
//! against an isolated temporary SQLite archive (`SLACKLESS_DATA_DIR`).
//!
//! Covers:
//! - Archive CLI JSON/Markdown output contracts and non-zero structured error envelopes.
//! - Live stdio MCP JSON-RPC protocol (`initialize`, `tools/list`, `tools/call`, `resources/list`)
//!   including `--read-only` write-tool enforcement.
//! - Live commands against a local wiremock Slack API, signed in with fake credentials.

#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use slackless_core::auth::{Session, SessionStore};
use slackless_core::store::Store;
use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, User, UserId};
use wiremock::matchers::{body_string_contains, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

struct TempArchiveDir {
    path: PathBuf,
}

impl TempArchiveDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "slackless-cli-e2e-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("data")).unwrap();
        Self { path }
    }

    /// `SLACKLESS_DATA_DIR` of every spawned binary: archives live at `<data>/<TEAM_ID>.sqlite`.
    fn data(&self) -> PathBuf {
        self.path.join("data")
    }

    fn seed_workspace(&self, team_id: &str) {
        let db = self.data().join(format!("{team_id}.sqlite"));
        let mut store = Store::open(&db).unwrap();
        let ws = TeamId::from(team_id);
        store
            .upsert_team(
                &ws,
                &Team {
                    id: ws.clone(),
                    name: "CLI Test Corp".into(),
                    domain: "clitest".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_users(
                &ws,
                &[
                    User {
                        id: UserId::from("U0ALICE"),
                        name: "alice".into(),
                        real_name: Some("Alice Eng".into()),
                        ..Default::default()
                    },
                    User {
                        id: UserId::from("U0BOB"),
                        name: "bob".into(),
                        real_name: Some("Bob Ops".into()),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ChannelId::from("C0ENG"),
                    name: Some("engineering".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &ChannelId::from("C0ENG"),
                &Message {
                    ts: Ts::from("1700000100.000100"),
                    user: Some(UserId::from("U0ALICE")),
                    text: "Deploying release v2.4 to production".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &ChannelId::from("C0ENG"),
                &Message {
                    ts: Ts::from("1700000150.000100"),
                    user: Some(UserId::from("U0BOB")),
                    text: "Canary metrics look healthy".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &ChannelId::from("C0ENG"),
                &Message {
                    ts: Ts::from("1700000200.000100"),
                    user: Some(UserId::from("U0BOB")),
                    text: "Thread reply confirmed".into(),
                    thread_ts: Some(Ts::from("1700000100.000100")),
                    ..Default::default()
                },
            )
            .unwrap();
    }
}

impl Drop for TempArchiveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn cli(dir: &TempArchiveDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_slackless"));
    // `SLACKLESS_CONFIG_DIR` locates the stored sessions; `HOME` and `TMPDIR` are the temp dir
    // too, so no test reads the sessions or prunes the temp media of the machine running it.
    cmd.env("SLACKLESS_DATA_DIR", dir.data())
        .env("SLACKLESS_CONFIG_DIR", dir.path.join("config"))
        .env("HOME", &dir.path)
        .env("TMPDIR", &dir.path)
        .env_remove("XDG_CONFIG_HOME");
    cmd
}

/// Signs the isolated config directory in to `team_id` with fake credentials whose API base is `server`,
/// so live commands run their real code paths without reaching Slack.
fn sign_in(dir: &TempArchiveDir, team_id: &str, server: &MockServer) {
    SessionStore::with_path(dir.path.join("config").join("sessions.json"))
        .save(&[Session::new(
            server.uri(),
            team_id,
            "xoxc-e2e",
            "xoxd-e2e",
            "U0E2E",
        )])
        .unwrap();
}

/// Runs `slackless --json <args>` with empty stdin: the exit code and the one JSON value printed.
fn run_json(dir: &TempArchiveDir, args: &[&str]) -> (Option<i32>, Value) {
    let out = cli(dir)
        .arg("--json")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!(
            "{args:?}: stdout is not one JSON value ({err}): {stdout:?}; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code(), json)
}

/// Arguments the CLI refuses with `invalid_args` (exit 1) before it opens an archive, reads
/// stored sessions, or talks to Slack.
#[test]
fn invalid_arguments_fail_locally_with_invalid_args() {
    let dir = TempArchiveDir::new("invalid-args");
    let clip = dir.path.join("clip.wav");
    std::fs::write(&clip, b"RIFF").unwrap();
    let clip = clip.to_str().unwrap();
    for args in [
        // `--workspace` names `<data>/<TEAM_ID>.sqlite`: `../escape` would create, then
        // vacuum, a database outside the data dir.
        vec![
            "--workspace",
            "../escape",
            "transcribe",
            "F0X",
            "--file",
            clip,
        ],
        vec!["--workspace", "../escape", "vacuum"],
        vec!["--workspace", "", "stats"],
        // A blank message body (`-` reads the empty stdin) would make Slack answer `no_text`
        // after a round trip.
        vec!["send", "C0X", "-"],
        vec!["reply", "C0X", "1700000000.000100", " "],
    ] {
        let (code, json) = run_json(&dir, &args);
        assert_eq!(
            (code, &json["error"]),
            (Some(1), &json!("invalid_args")),
            "{args:?}: {json}"
        );
        assert!(json["message"].is_string(), "{args:?}: {json}");
    }
    assert!(
        !dir.path.join("escape.sqlite").exists(),
        "a path-like --workspace created a database outside the data dir"
    );
}

/// With nothing to act on, reads succeed with empty results while archive actions fail with the
/// error envelope: `ok: false` always comes with exit 1, `error`, and `message`.
#[test]
fn soft_empty_reads_succeed_and_archive_actions_fail_with_the_error_envelope() {
    let dir = TempArchiveDir::new("soft-empty");
    let backup = dir.path.join("backup.sqlite");
    let backup = backup.to_str().unwrap();
    // No stored session and no archive: no workspace is known. `T0NONE` has no archive.
    for (args, error) in [
        (vec!["read", "C0X"], None),
        (vec!["stats"], None),
        (vec!["archive", "status"], None),
        (vec!["vacuum"], Some("no_workspace")),
        (vec!["archive", "check"], Some("no_workspace")),
        (vec!["archive", "backup", backup], Some("no_workspace")),
        (vec!["summarize", "C0X"], Some("no_workspace")),
        (vec!["summarize", "--catchup"], Some("no_workspace")),
        (vec!["--workspace", "T0NONE", "vacuum"], Some("no_archive")),
        (
            vec!["--workspace", "T0NONE", "archive", "check"],
            Some("no_archive"),
        ),
        (
            vec!["--workspace", "T0NONE", "archive", "backup", backup],
            Some("no_archive"),
        ),
        (
            vec!["--workspace", "T0NONE", "summarize", "C0X"],
            Some("no_archive"),
        ),
    ] {
        let (code, json) = run_json(&dir, &args);
        match error {
            None => assert!(
                code == Some(0) && json["ok"] != false,
                "{args:?}: exit {code:?}: {json}"
            ),
            Some(error) => {
                assert_eq!(
                    (code, &json["ok"], &json["error"]),
                    (Some(1), &json!(false), &json!(error)),
                    "{args:?}: {json}"
                );
                assert!(json["message"].is_string(), "{args:?}: {json}");
            }
        }
    }
}

#[test]
fn cli_archive_commands_json_contract_export_and_error_envelopes() {
    let dir = TempArchiveDir::new("archive");
    dir.seed_workspace("T0CLI");

    // 1. `channels --json` lists seeded channel with stable fields.
    let out = cli(&dir)
        .args(["--json", "--workspace", "T0CLI", "channels"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "channels failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let channels: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(channels["count"], 1);
    let arr = channels["channels"]
        .as_array()
        .expect("channels JSON array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "C0ENG");
    assert_eq!(arr[0]["name"], "engineering");

    // 2. `read C0ENG --json` returns messages in chronological order with resolved user names.
    let out = cli(&dir)
        .args(["--json", "--workspace", "T0CLI", "read", "C0ENG"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let read_env: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(read_env["count"], 2);
    let arr = read_env["messages"]
        .as_array()
        .expect("read messages array");
    assert_eq!(arr.len(), 2);
    assert!(arr.iter().any(|m| {
        m["text"]
            .as_str()
            .is_some_and(|t| t.contains("Deploying release v2.4"))
    }));

    // 3. `search Deploying --json` hits FTS5 index over the seeded archive.
    let out = cli(&dir)
        .args(["--json", "--workspace", "T0CLI", "search", "Deploying"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let hits: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits["count"], 1);
    assert_eq!(hits["messages"][0]["ts"], "1700000100.000100");

    // 4. `stats --json` reports accurate counts.
    let out = cli(&dir)
        .args(["--json", "--workspace", "T0CLI", "stats"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["messages"], 3);
    assert_eq!(stats["conversations"], 1);
    assert_eq!(stats["users"], 2);

    // 5. `export C0ENG --format md` produces markdown containing both authors & bodies.
    let out = cli(&dir)
        .args(["--workspace", "T0CLI", "export", "C0ENG", "--format", "md"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let md = String::from_utf8(out.stdout).unwrap();
    assert!(md.contains("Deploying release v2.4"));
    assert!(md.contains("Canary metrics look healthy"));

    // 6. Invalid `--since` under `--json` exits non-zero with structured `{"ok": false, ...}`.
    let out = cli(&dir)
        .args([
            "--json",
            "--workspace",
            "T0CLI",
            "read",
            "C0ENG",
            "--since",
            "not-a-date",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err["ok"], false);
    assert!(err["error"].is_string());
    assert!(err["message"].is_string());
}

fn mcp_rpc(stdin: &mut impl Write, stdout: &mut impl BufRead, req: &Value) -> Value {
    writeln!(stdin, "{req}").unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(!line.is_empty(), "MCP server closed stdout unexpectedly");
    serde_json::from_str(&line)
        .unwrap_or_else(|e| panic!("invalid JSON-RPC response {line:?}: {e}"))
}

/// Spawns `slackless mcp <args>` (stderr captured) and completes the `initialize` handshake.
fn start_mcp(dir: &TempArchiveDir, args: &[&str]) -> (Child, ChildStdin, BufReader<ChildStdout>) {
    let mut child = cli(dir)
        .arg("mcp")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. JSON-RPC `initialize`.
    let init = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "e2e-test", "version": "1.0.0" }
            }
        }),
    );
    assert_eq!(init["id"], 1);
    assert!(
        init["result"]["serverInfo"]["name"].is_string(),
        "unexpected initialize result: {init}"
    );

    // 2. Send `notifications/initialized` (no response expected).
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    )
    .unwrap();
    stdin.flush().unwrap();
    (child, stdin, stdout)
}

#[test]
fn mcp_stdio_server_handshake_tools_resources_and_read_only_enforcement() {
    let dir = TempArchiveDir::new("mcp");
    dir.seed_workspace("T0MCP");
    let (mut child, mut stdin, mut stdout) = start_mcp(&dir, &["--read-only"]);

    // 3. `tools/list`: read tools present, mutating tools MUST be absent in `--read-only` mode.
    let list = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let tools = list["result"]["tools"]
        .as_array()
        .expect("tools array in tools/list");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names.contains(&"list_workspaces"), "names={names:?}");
    assert!(names.contains(&"list_channels"), "names={names:?}");
    assert!(names.contains(&"search_messages"), "names={names:?}");
    assert!(names.contains(&"read_channel"), "names={names:?}");
    assert!(
        !names.contains(&"send_message")
            && !names.contains(&"reply_thread")
            && !names.contains(&"add_reaction"),
        "--read-only must hide write tools: {names:?}"
    );

    // 4. `tools/call` -> `list_workspaces` returns our isolated `T0MCP`.
    let ws_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "list_workspaces", "arguments": {} }
        }),
    );
    let ws_text = ws_call["result"]["content"][0]["text"]
        .as_str()
        .expect("list_workspaces text payload");
    assert!(ws_text.contains("T0MCP"), "got: {ws_text}");

    // 5. `tools/call` -> `search_messages` finds our seeded message over stdio MCP.
    let search_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "search_messages",
                "arguments": { "workspace": "T0MCP", "query": "Canary" }
            }
        }),
    );
    let search_text = search_call["result"]["content"][0]["text"]
        .as_str()
        .expect("search_messages text payload");
    assert!(
        search_text.contains("Canary metrics look healthy"),
        "got: {search_text}"
    );

    // 6. Calling a mutating tool directly under `--read-only` MUST be refused.
    let write_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "send_message",
                "arguments": { "workspace": "T0MCP", "channel": "C0ENG", "text": "blocked" }
            }
        }),
    );
    let refused = write_call.get("error").is_some()
        || write_call["result"]["isError"].as_bool() == Some(true);
    assert!(
        refused,
        "--read-only must refuse direct send_message call: {write_call}"
    );

    // 7. Additional read-only MCP tools: `list_channels`, `read_channel`, `read_thread`,
    // `export_conversation`, `get_catchup_summary`, `list_transcripts`.
    let ch_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "list_channels", "arguments": { "workspace": "T0MCP" } }
        }),
    );
    assert!(
        ch_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("C0ENG")
    );

    let read_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "read_channel",
                "arguments": { "workspace": "T0MCP", "channel": "C0ENG" }
            }
        }),
    );
    assert!(
        read_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Deploying release v2.4")
    );

    let thread_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "read_thread",
                "arguments": {
                    "workspace": "T0MCP",
                    "channel": "C0ENG",
                    "thread_ts": "1700000100.000100"
                }
            }
        }),
    );
    assert!(
        thread_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Thread reply confirmed")
    );

    let exp_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "export_conversation",
                "arguments": { "workspace": "T0MCP", "channel": "C0ENG", "format": "markdown" }
            }
        }),
    );
    assert!(
        exp_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Deploying release v2.4")
    );

    let catchup_call = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "get_catchup_summary", "arguments": { "workspace": "T0MCP" } }
        }),
    );
    assert!(catchup_call["result"]["content"][0]["text"].is_string());

    // 8. `resources/list` responds cleanly.
    let res_list = mcp_rpc(
        &mut stdin,
        &mut stdout,
        &json!({ "jsonrpc": "2.0", "id": 11, "method": "resources/list", "params": {} }),
    );
    assert!(
        res_list["result"]["resources"].is_array(),
        "resources/list should return array: {res_list}"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "MCP server did not exit cleanly on EOF: {status}"
    );
}
/// Live reads and sends mirror what Slack returned into the local archive. When that write
/// fails, the command still answers, and the failure is reported on stderr (never on stdout,
/// which carries the JSON or the MCP protocol).
#[tokio::test]
async fn live_commands_report_local_mirror_failures_on_stderr() {
    let dir = TempArchiveDir::new("mirror");
    let server = MockServer::start().await;
    let root = json!({"type": "message", "user": "U0E2E", "text": "live root",
        "ts": "1700000100.000100", "thread_ts": "1700000100.000100"});
    for (method, body) in [
        (
            "conversations.history",
            json!({"ok": true, "messages": [root], "has_more": false}),
        ),
        (
            "conversations.replies",
            json!({"ok": true, "messages": [root], "has_more": false}),
        ),
        (
            "chat.postMessage",
            json!({"ok": true, "channel": "C0LIVE", "ts": "1700000200.000100",
                "message": {"type": "message", "user": "U0E2E", "text": "sent", "ts": "1700000200.000100"}}),
        ),
        (
            "chat.delete",
            json!({"ok": true, "channel": "C0LIVE", "ts": "1700000200.000100"}),
        ),
    ] {
        Mock::given(path(format!("/api/{method}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    sign_in(&dir, "T0LIVE", &server);
    // A directory where the archive file belongs: opening it for writing fails.
    std::fs::create_dir_all(dir.data().join("T0LIVE.sqlite")).unwrap();

    let out = cli(&dir)
        .args(["--json", "thread", "C0LIVE", "1700000100.000100", "--live"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "thread --live failed: {stderr}");
    let thread: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(thread["count"], 1);
    assert!(
        stderr.contains("could not mirror"),
        "thread --live: {stderr:?}"
    );

    let (child, mut stdin, mut stdout) = start_mcp(&dir, &[]);
    for (id, name, arguments) in [
        (
            2,
            "read_channel",
            json!({"channel": "C0LIVE", "live": true}),
        ),
        (
            3,
            "read_thread",
            json!({"channel": "C0LIVE", "thread_ts": "1700000100.000100", "live": true}),
        ),
        (
            4,
            "send_message",
            json!({"channel": "C0LIVE", "text": "sent"}),
        ),
    ] {
        let call = mcp_rpc(
            &mut stdin,
            &mut stdout,
            &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}),
        );
        assert!(
            call["result"]["isError"] != true && call["result"]["content"][0]["text"].is_string(),
            "{name}: {call}"
        );
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("could not mirror").count(),
        2,
        "MCP live reads: {stderr:?}"
    );
    assert!(
        stderr.contains("could not record the echo"),
        "MCP send_message: {stderr:?}"
    );

    // An archive file that does not open is reported, not taken for "no archive yet".
    std::fs::remove_dir(dir.data().join("T0LIVE.sqlite")).unwrap();
    std::fs::write(dir.data().join("T0LIVE.sqlite"), b"not a sqlite database").unwrap();
    let out = cli(&dir)
        .args(["--json", "delete", "C0LIVE", "1700000200.000100"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "delete failed: {stderr}");
    assert!(
        stderr.contains("could not open the local archive"),
        "delete: {stderr:?}"
    );
}

/// `backfill` runs the core history walk: a channel whose history is already inside a stored
/// synced span costs one request to refresh, instead of walking every page again.
#[tokio::test]
async fn backfill_skips_pages_inside_a_synced_span() {
    let dir = TempArchiveDir::new("backfill");
    dir.seed_workspace("T0BF");
    {
        let mut store = Store::open(dir.data().join("T0BF.sqlite")).unwrap();
        slackless_core::write_synced_spans(
            &mut store,
            &TeamId::from("T0BF"),
            &HashMap::from([(
                ChannelId::from("C0ENG"),
                slackless_core::Synced::from(slackless_core::HistorySpan {
                    newest: Ts::from("1700000200.000100"),
                    oldest: Ts::from("1700000100.000100"),
                    complete: true,
                }),
            )]),
        )
        .unwrap();
    }
    let server = MockServer::start().await;
    // Slack keeps offering an older page; the walk must stop at the first one, which overlaps.
    Mock::given(path("/api/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": true,
            "response_metadata": {"next_cursor": "older"},
            "messages": [
                {"type": "message", "user": "U0BOB", "text": "newest", "ts": "1700000200.000100"},
                {"type": "message", "user": "U0ALICE", "text": "known", "ts": "1700000150.000100"}
            ]
        })))
        .mount(&server)
        .await;
    sign_in(&dir, "T0BF", &server);

    let (code, json) = run_json(&dir, &["backfill", "C0ENG", "--pages", "0"]);
    assert_eq!(code, Some(0), "{json}");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "a channel inside a complete synced span is refreshed with one page, got {} requests",
        requests.len()
    );
    assert_eq!(json["channels"][0]["pages"], 1, "{json}");
    assert_eq!(json["channels"][0]["reached_end"], true, "{json}");
}

/// `backfill --all --threads` walks every member channel sequentially, fetches thread replies,
/// marks empty channels as `reached_end: true`, skips non-auth Slack channel errors cleanly,
/// and updates `archive status`.
#[tokio::test]
async fn backfill_all_walks_channels_with_threads_marks_empty_complete_and_skips_channel_error() {
    let dir = TempArchiveDir::new("backfill-all");
    dir.seed_workspace("T0BFALL");
    {
        let mut store = Store::open(dir.data().join("T0BFALL.sqlite")).unwrap();
        let ws = TeamId::from("T0BFALL");
        store
            .upsert_conversations(
                &ws,
                &[
                    Conversation {
                        id: ChannelId::from("C0EMPTY"),
                        name: Some("empty".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                    Conversation {
                        id: ChannelId::from("C0ERR"),
                        name: Some("inaccessible".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
    }

    let server = MockServer::start().await;
    Mock::given(path("/api/conversations.history"))
        .and(body_string_contains("channel=C0ENG"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": false,
            "messages": [
                {
                    "type": "message",
                    "user": "U0ALICE",
                    "text": "thread root",
                    "ts": "1700000300.000100",
                    "reply_count": 2
                },
                {
                    "type": "message",
                    "user": "U0BOB",
                    "text": "plain msg",
                    "ts": "1700000250.000100"
                }
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/api/conversations.replies"))
        .and(body_string_contains("channel=C0ENG"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": false,
            "messages": [
                {
                    "type": "message",
                    "user": "U0ALICE",
                    "text": "thread root",
                    "ts": "1700000300.000100",
                    "reply_count": 2
                },
                {
                    "type": "message",
                    "user": "U0BOB",
                    "text": "first reply",
                    "ts": "1700000301.000100",
                    "thread_ts": "1700000300.000100"
                },
                {
                    "type": "message",
                    "user": "U0ALICE",
                    "text": "second reply",
                    "ts": "1700000302.000100",
                    "thread_ts": "1700000300.000100"
                }
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/api/conversations.history"))
        .and(body_string_contains("channel=C0EMPTY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": false,
            "messages": []
        })))
        .mount(&server)
        .await;
    Mock::given(path("/api/conversations.history"))
        .and(body_string_contains("channel=C0ERR"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "not_in_channel"
        })))
        .mount(&server)
        .await;
    // A team whose search Slack refuses: the backfill stands, the sweep is skipped.
    Mock::given(path("/api/search.modules.messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": false,
            "error": "team_is_restricted"
        })))
        .mount(&server)
        .await;
    sign_in(&dir, "T0BFALL", &server);

    let (code, json) = run_json(&dir, &["backfill", "--all", "--threads", "--pages", "0"]);
    assert_eq!(code, Some(0), "{json}");
    assert_eq!(json["ok"], true, "{json}");
    assert_eq!(json["channels_count"], 2, "{json}");
    assert_eq!(json["completed_channels"], 2, "{json}");
    assert_eq!(json["threads"], 1, "{json}");
    assert_eq!(json["replies"], 2, "{json}");
    let channels = json["channels"].as_array().unwrap();
    let eng = channels
        .iter()
        .find(|c| c["channel"] == "C0ENG")
        .expect("C0ENG summary");
    assert_eq!(eng["reached_end"], true, "{eng}");
    assert_eq!(eng["threads"], 1, "{eng}");
    assert_eq!(eng["replies"], 2, "{eng}");
    let empty = channels
        .iter()
        .find(|c| c["channel"] == "C0EMPTY")
        .expect("C0EMPTY summary");
    assert_eq!(
        empty["reached_end"], true,
        "empty channel must report reached_end=true: {empty}"
    );
    assert_eq!(empty["pages"], 1, "{empty}");

    // Verify replies actually landed in SQLite and persisted span marks threads_complete=true.
    let store = Store::open(dir.data().join("T0BFALL.sqlite")).unwrap();
    let replies = store
        .thread_replies(
            &TeamId::from("T0BFALL"),
            &ChannelId::from("C0ENG"),
            &Ts::from("1700000300.000100"),
        )
        .unwrap();
    assert_eq!(replies.len(), 3, "root + 2 replies stored in SQLite");
    let spans = slackless_core::read_synced_spans(&store, &TeamId::from("T0BFALL")).unwrap();
    assert!(
        spans[&ChannelId::from("C0ENG")].threads_complete(),
        "backfill --threads must persist threads_complete=true"
    );
    assert!(
        spans[&ChannelId::from("C0EMPTY")].threads_complete(),
        "an empty conversation is archived completely"
    );
    let skipped = json["reply_sweep"]["skipped"].as_str().unwrap_or_default();
    assert!(skipped.contains("team_is_restricted"), "{json}");
}

/// `backfill --threads --pages N` stopping before the beginning leaves the reply sweep alone: the
/// walk it cut short vouches for nothing, and a sweep would reach past what it was asked to fetch.
#[tokio::test]
async fn backfill_threads_with_a_page_limit_does_not_sweep_a_walk_it_cut_short() {
    let dir = TempArchiveDir::new("backfill-cut");
    dir.seed_workspace("T0CUT");
    let server = MockServer::start().await;
    Mock::given(path("/api/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": true,
            "response_metadata": { "next_cursor": "page-2" },
            "messages": [{ "type": "message", "user": "U0BOB", "text": "newest", "ts": "1700000400.000100" }]
        })))
        .mount(&server)
        .await;
    sign_in(&dir, "T0CUT", &server);

    let (code, json) = run_json(&dir, &["backfill", "C0LONG", "--threads", "--pages", "1"]);
    assert_eq!(code, Some(0), "{json}");
    assert_eq!(json["channels"][0]["reached_end"], false, "{json}");
    assert!(json["reply_sweep"].is_null(), "{json}");
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|r| !r.url.path().contains("search")),
        "a cut-short walk is not swept"
    );
}

/// `backfill <channel> --threads` sweeps a reply posted to a thread an earlier run walked: the
/// history and its threads are complete, so only Slack's search can find the reply.
#[tokio::test]
async fn backfill_threads_sweeps_a_reply_posted_to_an_old_thread() {
    let dir = TempArchiveDir::new("backfill-sweep");
    dir.seed_workspace("T0SWEEP");
    let ws = TeamId::from("T0SWEEP");
    let ch = ChannelId::from("C0ENG");
    let root = Ts::from("1700000300.000100");
    let late = Ts::from("1700000302.000100");
    let message = |ts: &str, thread: bool, reply_count: Option<u32>| Message {
        ts: Ts::from(ts),
        thread_ts: thread.then(|| root.clone()),
        reply_count,
        text: format!("message {ts}"),
        ..Default::default()
    };
    {
        let mut store = Store::open(dir.data().join("T0SWEEP.sqlite")).unwrap();
        store
            .upsert_conversations(
                &ws,
                &[Conversation {
                    id: ch.clone(),
                    name: Some("eng".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                }],
            )
            .unwrap();
        for m in [
            message("1700000300.000100", true, Some(1)),
            message("1700000301.000100", true, None),
        ] {
            store.upsert_message(&ws, &ch, &m).unwrap();
        }
        let mut walked = slackless_core::Synced::from(slackless_core::HistorySpan {
            newest: root.clone(),
            oldest: root.clone(),
            complete: true,
        });
        walked.threads = walked.history.clone();
        walked.swept = Some(1_700_000_000);
        slackless_core::write_synced_spans(&mut store, &ws, &HashMap::from([(ch.clone(), walked)]))
            .unwrap();
    }

    let server = MockServer::start().await;
    let wire = |m: &Message| serde_json::to_value(m).unwrap();
    Mock::given(path("/api/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": false,
            "messages": [wire(&message("1700000300.000100", true, Some(2)))]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/api/search.modules.messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "pagination": { "total_count": 1, "page": 1, "page_count": 1 },
            "items": [{
                "channel": { "id": "C0ENG", "name": "eng" },
                "messages": [wire(&message("1700000302.000100", true, None))]
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/api/conversations.replies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "has_more": false,
            "messages": [
                wire(&message("1700000300.000100", true, Some(2))),
                wire(&message("1700000301.000100", true, None)),
                wire(&message("1700000302.000100", true, None)),
            ]
        })))
        .mount(&server)
        .await;
    sign_in(&dir, "T0SWEEP", &server);

    let (code, json) = run_json(&dir, &["backfill", "C0ENG", "--threads", "--pages", "0"]);
    assert_eq!(code, Some(0), "{json}");
    assert_eq!(json["reply_sweep"]["threads"], 1, "{json}");
    assert_eq!(json["reply_sweep"]["since"], 1_700_000_000, "{json}");

    let store = Store::open(dir.data().join("T0SWEEP.sqlite")).unwrap();
    assert!(
        store.has_message(&ws, &ch, &late).unwrap(),
        "the late reply is archived"
    );
    let spans = slackless_core::read_synced_spans(&store, &ws).unwrap();
    assert!(
        spans[&ch].swept.is_some_and(|at| at > 1_700_000_000),
        "the sweep records itself: {:?}",
        spans[&ch]
    );
}

#[test]
fn archive_browse_maintenance_search_and_huddle_commands_emit_expected_outputs() {
    let dir = TempArchiveDir::new("browse-maint");
    dir.seed_workspace("T0CLI");
    let ws = TeamId::from("T0CLI");
    let ch = ChannelId::from("C0ENG");
    let dm = ChannelId::from("D0BOB");
    let ts_root = Ts::from("1700000100.000100");
    {
        let mut store = Store::open(dir.data().join("T0CLI.sqlite")).unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: dm.clone(),
                    is_im: true,
                    is_open: true,
                    user: Some(UserId::from("U0BOB")),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &dm,
                &Message {
                    ts: Ts::from("1700000150.000100"),
                    user: Some(UserId::from("U0BOB")),
                    text: "DM ping about deployment".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        // Reply + revision history + huddle transcript segment so threads, revisions, digest,
        // catchup, and huddle transcripts all return non-empty payloads.
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: Ts::from("1700000105.000100"),
                    thread_ts: Some(ts_root.clone()),
                    user: Some(UserId::from("U0BOB")),
                    text: "Thread reply confirmed".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: ts_root.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: "Updated canary release note".into(),
                    reply_count: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .insert_huddle_transcript_segment(
                &ws,
                &slackless_core::store::NewHuddleTranscriptSegment {
                    channel: &ch,
                    call_id: "R0CLI1",
                    thread_root_ts: None,
                    speaker_id: Some(&UserId::from("U0ALICE")),
                    lang: Some("en"),
                    source: "parakeet-v3",
                    text: "Canary rollout looks green.",
                    at_ms: 1_700_000_200_000,
                },
            )
            .unwrap();
    }

    let backup_path = dir.path.join("backup.sqlite");
    let export_path = dir.path.join("search_export.md");
    let backup_str = backup_path.to_str().unwrap();
    let export_str = export_path.to_str().unwrap();

    // Table-driven JSON contract check across local browse, maintenance, search, and transcript commands.
    let cases: &[(&[&str], &str)] = &[
        (&["dms"], "dms"),
        (&["users"], "users"),
        (&["threads"], "threads"),
        (&["revisions", "C0ENG", "1700000100.000100"], "revisions"),
        (&["digest", "--since", "2020-01-01"], "conversations"),
        (
            &["digest", "--since", "2020-01-01", "--all-workspaces"],
            "conversations",
        ),
        (&["catchup", "--since", "2020-01-01"], "workspaces"),
        (&["stats"], "messages"),
        (&["vacuum"], "after_bytes"),
        (&["archive", "check"], "ok"),
        (&["archive", "status"], "channels"),
        (&["archive", "backup", backup_str], "output"),
        (&["thread", "C0ENG", "1700000100.000100"], "messages"),
        (
            &[
                "search",
                "canary",
                "--all-workspaces",
                "--format",
                "md",
                "--out",
                export_str,
            ],
            "path",
        ),
        (&["huddle", "transcripts"], "sessions"),
        (
            &["huddle", "transcripts", "--call-id", "R0CLI1"],
            "segments",
        ),
    ];
    for &(args, expected_key) in cases {
        let (code, val) = run_json(&dir, args);
        assert_eq!(code, Some(0), "{args:?} failed: {val}");
        assert!(
            val.get(expected_key).is_some(),
            "{args:?} missing key {expected_key:?} in {val}"
        );
    }
    assert!(
        backup_path.exists(),
        "archive backup must write backup file"
    );
    let md = std::fs::read_to_string(&export_path).expect("search --export must write markdown");
    assert!(
        md.contains("canary") || md.contains("Canary"),
        "export missing match: {md}"
    );

    // Human output formatting check across key browse/maintenance commands.
    for args in [
        &["dms"][..],
        &["users"][..],
        &["threads"][..],
        &["revisions", "C0ENG", "1700000100.000100"][..],
        &["stats"][..],
        &["archive", "status"][..],
        &["huddle", "transcripts", "--call-id", "R0CLI1"][..],
    ] {
        let out = cli(&dir).args(args).stdin(Stdio::null()).output().unwrap();
        assert!(
            out.status.success(),
            "human {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.stdout.is_empty(),
            "human {args:?} produced empty stdout"
        );
    }
}

/// Covers CLI dispatch routing, missing-archive stderr hints, search/read/export flags,
/// multi-workspace catch-up formatting, signed-out subcommand guards, and offline archive commands.
#[test]
fn cli_dispatch_hints_exports_catchup_and_offline_guards() {
    let dir = TempArchiveDir::new("dispatch-guards");
    dir.seed_workspace("T0A");
    dir.seed_workspace("T0B");

    // Add a deleted message and a fresh message to T0A, and seed a combined two-workspace DB.
    let now = slackless_core::types::time::now_epoch_secs();
    {
        let mut store = Store::open(dir.data().join("T0A.sqlite")).unwrap();
        let ws = TeamId::from("T0A");
        let del_ts = Ts::from("1700000175.000100");
        store
            .upsert_messages(
                &ws,
                &ChannelId::from("C0ENG"),
                &[
                    Message {
                        ts: del_ts.clone(),
                        user: Some(UserId::from("U0ALICE")),
                        text: "Deleted scratch note".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from(format!("{}.000100", now - 60)),
                        user: Some(UserId::from("U0BOB")),
                        text: "Fresh status update for catchup".into(),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        store
            .record_deletion(
                &ws,
                &ChannelId::from("C0ENG"),
                &del_ts,
                Some(&Ts::from("1700000176.000100")),
                None,
            )
            .unwrap();
    }
    // Single-archive directory for `catchup --all-workspaces` with 1 workspace.
    let single_dir = TempArchiveDir::new("catchup-single");
    single_dir.seed_workspace("T0S");
    {
        let mut store = Store::open(single_dir.data().join("T0S.sqlite")).unwrap();
        store
            .upsert_message(
                &TeamId::from("T0S"),
                &ChannelId::from("C0ENG"),
                &Message {
                    ts: Ts::from(format!("{}.000100", now - 60)),
                    user: Some(UserId::from("U0BOB")),
                    text: "Single workspace fresh ping".into(),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    // Single sqlite file holding two workspaces to exercise `briefing.workspaces.len() > 1`
    // without `--all-workspaces`.
    {
        let mut store = Store::open(dir.data().join("T0MULTI.sqlite")).unwrap();
        for (id, name) in [("T0M1", "Multi One"), ("T0M2", "Multi Two")] {
            let ws = TeamId::from(id);
            store
                .upsert_team(
                    &ws,
                    &Team {
                        id: ws.clone(),
                        name: name.into(),
                        domain: id.to_lowercase(),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_conversation(
                    &ws,
                    &Conversation {
                        id: ChannelId::from("C0GEN"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_message(
                    &ws,
                    &ChannelId::from("C0GEN"),
                    &Message {
                        ts: Ts::from(format!("{}.000100", now - 60)),
                        user: Some(UserId::from("U0BOB")),
                        text: format!("Activity in {name}"),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
    }

    // 1. Missing-archive stderr hints: shown in human mode, silent in --json or when archive exists.
    for args in [
        &["--workspace", "T0NONE", "read", "C0X"][..],
        &["--workspace", "T0NONE", "archive", "status"][..],
    ] {
        let out = cli(&dir).args(args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("no local archive for workspace T0NONE"),
            "human missing archive {args:?} stderr={stderr:?}"
        );
    }
    for args in [
        &["--json", "--workspace", "T0NONE", "read", "C0X"][..],
        &["--json", "--workspace", "T0NONE", "archive", "status"][..],
    ] {
        let out = cli(&dir).args(args).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        assert!(
            out.stderr.is_empty(),
            "--json missing archive must not emit hint: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        if args.contains(&"status") {
            assert_eq!(val["archive_exists"], false);
        }
    }
    let out = cli(&dir)
        .args(["--workspace", "T0A", "read", "C0ENG"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "human read with existing archive must not emit hint: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Search routing: --semantic, single-workspace, --all-workspaces, and --format export.
    let (code, sem) = run_json(
        &dir,
        &["--workspace", "T0A", "search", "Deploying", "--semantic"],
    );
    assert_eq!(
        (code, &sem["error"]),
        (Some(1), &json!("semantic_model_missing"))
    );

    let (code, one) = run_json(&dir, &["--workspace", "T0A", "search", "Deploying"]);
    assert_eq!(code, Some(0));
    assert_eq!(one["count"], 1);
    assert!(one.get("all_workspaces").is_none());

    let (code, all) = run_json(&dir, &["search", "Deploying", "--all-workspaces"]);
    assert_eq!(code, Some(0));
    assert_eq!(all["all_workspaces"], true);
    assert_eq!(all["count"], 2);

    // Search stdout export: human `--format md` emits Markdown; `--json --format md` emits JSON
    // terminated with a single trailing newline.
    let md_out = cli(&dir)
        .args([
            "--workspace",
            "T0A",
            "search",
            "Deploying",
            "--format",
            "md",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(md_out.status.success());
    let md_text = String::from_utf8(md_out.stdout).unwrap();
    assert!(md_text.starts_with("# Search: Deploying"), "{md_text:?}");

    let json_export = cli(&dir)
        .args([
            "--json",
            "--workspace",
            "T0A",
            "search",
            "Deploying",
            "--format",
            "md",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(json_export.status.success());
    let json_text = String::from_utf8(json_export.stdout).unwrap();
    assert!(
        json_text.ends_with('\n') && !json_text.ends_with("\n\n"),
        "stdout export must end with one newline: {json_text:?}"
    );
    let parsed_export: Value = serde_json::from_str(json_text.trim()).unwrap();
    assert_eq!(parsed_export["count"], 1);

    // 3. `read --since` and `--include-deleted`, and `export --exclude-deleted`.
    let (code, since_read) = run_json(
        &dir,
        &[
            "--workspace",
            "T0A",
            "read",
            "C0ENG",
            "--since",
            "1700000120",
        ],
    );
    assert_eq!(code, Some(0));
    assert_eq!(since_read["count"], 2);
    assert!(
        !since_read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["ts"] == "1700000100.000100"),
        "--since must exclude older messages: {since_read}"
    );

    let (_, no_del) = run_json(&dir, &["--workspace", "T0A", "read", "C0ENG"]);
    let (_, with_del) = run_json(
        &dir,
        &["--workspace", "T0A", "read", "C0ENG", "--include-deleted"],
    );
    assert_eq!(no_del["count"], 3);
    assert_eq!(with_del["count"], 4);

    let exp_with_del = cli(&dir)
        .args(["--workspace", "T0A", "export", "C0ENG", "--format", "md"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&exp_with_del.stdout).contains("Deleted scratch note"),
        "default export includes deleted messages"
    );
    let exp_no_del = cli(&dir)
        .args([
            "--workspace",
            "T0A",
            "export",
            "C0ENG",
            "--format",
            "md",
            "--exclude-deleted",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&exp_no_del.stdout).contains("Deleted scratch note"),
        "--exclude-deleted must omit deleted messages"
    );

    // 4. `catchup` workspace tags: omitted for single workspace, shown for `--all-workspaces`
    //    even with one archive, and shown when one archive holds multiple workspaces.
    let single_human = cli(&single_dir)
        .args(["--workspace", "T0S", "catchup", "--since", "24h"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let single_txt = String::from_utf8(single_human.stdout).unwrap();
    assert!(
        single_txt.contains("Single workspace fresh ping")
            && !single_txt.contains("[CLI Test Corp]"),
        "single-workspace catchup must omit workspace tag: {single_txt}"
    );

    let all_single_human = cli(&single_dir)
        .args(["catchup", "--since", "24h", "--all-workspaces"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let all_single_txt = String::from_utf8(all_single_human.stdout).unwrap();
    assert!(
        all_single_txt.contains("[CLI Test Corp]"),
        "--all-workspaces catchup must include workspace tag: {all_single_txt}"
    );

    let multi_in_one = cli(&dir)
        .args(["--workspace", "T0MULTI", "catchup", "--since", "24h"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let multi_txt = String::from_utf8(multi_in_one.stdout).unwrap();
    assert!(
        multi_txt.contains("[Multi One]") && multi_txt.contains("[Multi Two]"),
        "multi-workspace briefing without --all-workspaces must tag workspaces: {multi_txt}"
    );

    // 5. Signed-out dispatch for `saved`, `list`, and `status` returns structured `not_signed_in`.
    for args in [
        &["saved", "list"][..],
        &["list", "read", "F1"][..],
        &["status", "show"][..],
    ] {
        let (code, err) = run_json(&dir, args);
        assert_eq!(
            (code, &err["error"]),
            (Some(1), &json!("not_signed_in")),
            "{args:?}: {err}"
        );
    }

    // 6. Offline semantic-model status, index-semantic missing-model error, and isolated prune.
    let (code, model_status) = run_json(&dir, &["archive", "semantic-model", "status"]);
    assert_eq!(code, Some(0), "{model_status}");
    assert_eq!(model_status["model_ready"], false);
    assert!(model_status["model"].is_string());

    let (code, idx_err) = run_json(&dir, &["archive", "index-semantic"]);
    assert_eq!(
        (code, &idx_err["error"]),
        (Some(1), &json!("semantic_model_missing")),
        "{idx_err}"
    );

    let tmp_cache = dir.path.join("tmp");
    std::fs::create_dir_all(&tmp_cache).unwrap();
    let prune_out = cli(&dir)
        .env("TMPDIR", &tmp_cache)
        .args(["--json", "archive", "prune"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(prune_out.status.success());
    let prune_json: Value = serde_json::from_slice(&prune_out.stdout).unwrap();
    assert_eq!(prune_json["ok"], true);
    assert!(prune_json["media"]["removed_files"].is_number());
}

/// Signed-in `auth status` reports the stored workspace + archive count, and `send` mirrors the
/// echoed message into the local SQLite archive so offline `read` sees it immediately.
#[tokio::test]
async fn auth_status_and_send_echo_work_end_to_end() {
    let dir = TempArchiveDir::new("auth-echo");
    dir.seed_workspace("T0ECHO");
    let server = MockServer::start().await;
    Mock::given(path("/api/chat.postMessage"))
        .and(body_string_contains("text=echoed+locally"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "channel": "C0ENG",
            "ts": "1700000300.000100",
            "message": {
                "type": "message",
                "user": "U0E2E",
                "text": "echoed locally",
                "ts": "1700000300.000100"
            }
        })))
        .mount(&server)
        .await;
    sign_in(&dir, "T0ECHO", &server);

    let (code, status) = run_json(&dir, &["auth", "status"]);
    assert_eq!(code, Some(0), "{status}");
    assert_eq!(status["signed_in"], true);
    assert_eq!(status["workspaces"][0]["team_id"], "T0ECHO");
    assert_eq!(status["workspaces"][0]["archive_exists"], true);
    assert_eq!(status["workspaces"][0]["messages"], 3);

    let (code, sent) = run_json(&dir, &["send", "C0ENG", "echoed locally"]);
    assert_eq!(code, Some(0), "{sent}");
    assert_eq!(sent["ts"], "1700000300.000100");

    let (code, read_back) = run_json(&dir, &["--workspace", "T0ECHO", "read", "C0ENG"]);
    assert_eq!(code, Some(0), "{read_back}");
    assert!(
        read_back["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == "echoed locally" && m["ts"] == "1700000300.000100"),
        "record_echo/store_echo must persist sent message locally: {read_back}"
    );
}
