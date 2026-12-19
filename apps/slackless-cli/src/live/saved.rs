//! `mark-thread` and `saved` (Later) live commands.

use std::collections::HashMap;
use std::process::ExitCode;

use anyhow::Result;
use slackless_core::api::{SavedItem, SavedItemState, SavedMark, SlackApi};
use slackless_core::types::{ChannelId, Message, TeamId, Ts};

use crate::Ctx;
use crate::archive::Archive;
use crate::output;

use super::session::{api_fail, api_for, display_channel, resolve_channel, resolve_channel_with};

/// Legacy pure helper retained for `live/tests.rs` compatibility; `run_mark_thread` uses
/// [`resolve_mark_thread_cursor`].
#[cfg(test)]
pub(crate) fn mark_thread_cursor(thread_ts: &str, ts: Option<&str>, unread: bool) -> Ts {
    if unread && ts.is_none() {
        Ts::from("0".to_owned())
    } else {
        Ts::from(ts.unwrap_or(thread_ts).to_owned())
    }
}

/// Steps a Slack timestamp (`"<secs>[.<frac>]"`) back by 1 microsecond, clamping to `"0"`.
///
/// `subscriptions.thread.mark` records the *last read* timestamp, so `--unread <ts>` must send a
/// cursor strictly before `<ts>` to leave `<ts>` unread.
pub(crate) fn ts_just_before(raw: &str) -> Ts {
    let trimmed = raw.trim();
    let (secs_str, frac) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    if secs_str.is_empty()
        || !secs_str.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Ts::from("0".to_owned());
    }
    let Ok(secs) = secs_str.parse::<u64>() else {
        return Ts::from("0".to_owned());
    };
    let mut micros: u64 = 0;
    let mut digits = 0u32;
    for ch in frac.chars().take(6) {
        if let Some(d) = ch.to_digit(10) {
            micros = micros * 10 + u64::from(d);
            digits += 1;
        }
    }
    while digits < 6 {
        micros *= 10;
        digits += 1;
    }
    if micros > 0 {
        let prev = micros - 1;
        if secs == 0 && prev == 0 {
            Ts::from("0".to_owned())
        } else {
            Ts::from(format!("{secs}.{prev:06}"))
        }
    } else if secs > 0 {
        Ts::from(format!("{}.999999", secs - 1))
    } else {
        Ts::from("0".to_owned())
    }
}

/// Resolves the newest known reply timestamp for `root` from the local archive (`thread_replies`
/// last message or `root.latest_reply`), falling back to `root` when no replies exist locally.
fn latest_thread_ts(
    archive: Option<&Archive>,
    workspace: &TeamId,
    channel: &ChannelId,
    root: &Ts,
) -> Ts {
    let mut newest = root.clone();
    let Some(archive) = archive else {
        return newest;
    };
    let Ok(messages) = archive.store().thread_replies(workspace, channel, root) else {
        return newest;
    };
    for stored in &messages {
        if !stored.message.ts.as_str().is_empty() && stored.message.ts > newest {
            newest = stored.message.ts.clone();
        }
        if let Some(latest) = stored.message.latest_reply.as_ref()
            && !latest.as_str().is_empty()
            && *latest > newest
        {
            newest = latest.clone();
        }
    }
    newest
}

/// Selects the read cursor timestamp for `mark-thread`:
/// - `--unread` without `ts`: `"0"` (marks all replies unread).
/// - `--unread <ts>`: 1 microsecond before `<ts>` (clamped to `"0"`), so `<ts>` stays unread.
/// - mark-read with explicit `ts`: `<ts>`.
/// - mark-read without `ts`: newest reply in the thread from `archive` (`thread_replies` or
///   `root.latest_reply`), falling back to `thread_ts` only if no replies exist locally.
pub(crate) fn resolve_mark_thread_cursor(
    archive: Option<&Archive>,
    workspace: &TeamId,
    channel: &ChannelId,
    thread_ts: &str,
    ts: Option<&str>,
    unread: bool,
) -> Ts {
    if unread {
        match ts {
            Some(t) => ts_just_before(t),
            None => Ts::from("0".to_owned()),
        }
    } else if let Some(t) = ts {
        Ts::from(t.to_owned())
    } else {
        let root = Ts::from(thread_ts.to_owned());
        latest_thread_ts(archive, workspace, channel, &root)
    }
}

pub(crate) fn format_mark_thread_output(
    channel: &ChannelId,
    label: Option<&str>,
    root: &Ts,
    cursor: &Ts,
    read: bool,
) -> (serde_json::Value, String) {
    let state = if read { "read" } else { "unread" };
    let json = serde_json::json!({
        "ok": true,
        "channel": channel.as_str(),
        "thread_ts": root.as_str(),
        "ts": cursor.as_str(),
        "read": read,
    });
    let human = format!(
        "marked thread {} in {} as {state}\n",
        root,
        display_channel(channel, label)
    );
    (json, human)
}

/// `mark-thread <channel> <thread_ts> [ts] [--unread]`
pub async fn run_mark_thread(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    thread_ts: &str,
    ts: Option<&str>,
    unread: bool,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let archive = Archive::open(&session.workspace).ok().flatten();
    let (channel, label) = resolve_channel_with(archive.as_ref(), &session.workspace, channel_arg);
    let root = Ts::from(thread_ts.to_owned());
    let cursor = resolve_mark_thread_cursor(
        archive.as_ref(),
        &session.workspace,
        &channel,
        thread_ts,
        ts,
        unread,
    );
    let read = !unread;
    match session
        .api
        .subscriptions_thread_mark(&channel, &root, &cursor)
        .await
    {
        Ok(()) => {
            let (json, human) =
                format_mark_thread_output(&channel, label.as_deref(), &root, &cursor, read);
            output::emit(ctx.json, &json, &human);
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// Cap on per-invocation `files.info` lookups when hydrating saved file items (`F...` with empty `ts`).
const MAX_SAVED_FILE_HYDRATIONS: usize = 24;

fn saved_item_preview(it: &SavedItem) -> Option<&str> {
    if let Some(msg) = it.message.as_ref() {
        if !msg.text.is_empty() {
            return Some(msg.text.as_str());
        }
        if let Some(file) = msg.files.first()
            && let Some(label) = file
                .title
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| file.name.as_deref().filter(|s| !s.is_empty()))
        {
            return Some(label);
        }
        return Some(msg.text.as_str());
    }
    it.file.as_ref().and_then(|f| {
        f.title
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| f.name.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| (!f.id.as_str().is_empty()).then_some(f.id.as_str()))
    })
}

/// Best-effort hydration for `saved.list` rows:
/// - Saved messages (non-empty `ts`) are fetched in batch via `messages.list`, falling back to
///   the local SQLite archive if a message is absent or `messages.list` fails.
/// - Saved files (empty `ts`, `F...` file ID) are hydrated via `files.info` (capped at
///   [`MAX_SAVED_FILE_HYDRATIONS`], prioritizing active `InProgress` entries), falling back
///   gracefully on per-item failures.
pub(crate) async fn hydrate_saved_items(
    api: &SlackApi,
    archive: Option<&Archive>,
    workspace: &TeamId,
    items: &mut [SavedItem],
) {
    let mut grouped: HashMap<ChannelId, Vec<Ts>> = HashMap::new();
    for item in items.iter() {
        if item.message.is_none()
            && !item.ts.as_str().is_empty()
            && !item.channel.as_str().is_empty()
        {
            let stamps = grouped.entry(item.channel.clone()).or_default();
            if !stamps.contains(&item.ts) {
                stamps.push(item.ts.clone());
            }
        }
    }
    if !grouped.is_empty() {
        let by_channel: Vec<(ChannelId, Vec<Ts>)> = grouped.into_iter().collect();
        if let Ok(bodies) = api.messages_list(&by_channel).await {
            let mut lookup: HashMap<(ChannelId, Ts), Message> = HashMap::new();
            for (channel, messages) in bodies {
                for msg in messages {
                    lookup.insert((channel.clone(), msg.ts.clone()), msg);
                }
            }
            for item in items.iter_mut() {
                if item.message.is_none()
                    && !item.ts.as_str().is_empty()
                    && let Some(msg) = lookup.get(&(item.channel.clone(), item.ts.clone()))
                {
                    item.message = Some(msg.clone());
                }
            }
        }
    }

    if let Some(archive) = archive {
        for item in items.iter_mut() {
            if item.message.is_none()
                && !item.ts.as_str().is_empty()
                && !item.channel.as_str().is_empty()
                && let Ok(Some(stored)) =
                    archive.store().message(workspace, &item.channel, &item.ts)
            {
                item.message = Some(stored.message);
            }
        }
    }

    let mut file_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            (item.file.is_none()
                && item.ts.as_str().is_empty()
                && item.channel.as_str().starts_with('F'))
            .then_some(idx)
        })
        .collect();
    file_indices.sort_by_key(|&idx| u8::from(items[idx].state != SavedItemState::InProgress));
    file_indices.truncate(MAX_SAVED_FILE_HYDRATIONS);
    for idx in file_indices {
        let file_id = items[idx].channel.as_str().to_owned();
        match api.files_info(&file_id).await {
            Ok(file) => items[idx].file = Some(file),
            Err(err)
                if err.is_auth_expired()
                    || matches!(err, slackless_core::api::ApiError::RateLimited { .. }) =>
            {
                break;
            }
            Err(_) => {}
        }
    }
}

pub(crate) fn format_saved_list(filter: &str, items: &[SavedItem]) -> (serde_json::Value, String) {
    let json_items: Vec<serde_json::Value> = items
        .iter()
        .map(|it| {
            let preview = saved_item_preview(it);
            serde_json::json!({
                "channel": it.channel.as_str(),
                "ts": it.ts.as_str(),
                "state": it.state,
                "date_due": it.date_due,
                "text": preview,
            })
        })
        .collect();
    let mut human = String::new();
    for it in items {
        let preview = saved_item_preview(it)
            .map(|s| s.replace('\n', " "))
            .unwrap_or_else(|| "(no preview)".to_owned());
        human.push_str(&format!(
            "{}\t{}\t{:?}\t{}\n",
            it.channel, it.ts, it.state, preview
        ));
    }
    let json = serde_json::json!({ "filter": filter, "count": items.len(), "items": json_items });
    (json, human)
}

/// `saved list [--filter saved|completed|archived] [--limit N]`
pub async fn run_saved_list(
    ctx: &Ctx,
    flag: Option<&str>,
    filter: &str,
    limit: u32,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let mut items = match session.api.saved_list(filter, limit).await {
        Ok(items) => items,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let archive = Archive::open(&session.workspace).ok().flatten();
    hydrate_saved_items(
        &session.api,
        archive.as_ref(),
        &session.workspace,
        &mut items,
    )
    .await;
    let (json, human) = format_saved_list(filter, &items);
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

/// `saved add <channel> <ts> [--due <unix_ts>]`
pub async fn run_saved_add(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
    due: Option<u64>,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    match session.api.saved_add(&channel, &ts, due).await {
        Ok(()) => {
            output::emit(
                ctx.json,
                &serde_json::json!({ "ok": true, "channel": channel.as_str(), "ts": ts.as_str(), "date_due": due }),
                &format!(
                    "saved {} in {}\n",
                    ts,
                    display_channel(&channel, label.as_deref())
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `saved done <channel> <ts>`
pub async fn run_saved_done(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, _) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    match session
        .api
        .saved_update(&channel, &ts, Some(SavedMark::Completed), None)
        .await
    {
        Ok(()) => {
            output::emit(
                ctx.json,
                &serde_json::json!({ "ok": true, "channel": channel.as_str(), "ts": ts.as_str(), "state": "completed" }),
                &format!("marked saved item {} in {} completed\n", ts, channel),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `saved delete <channel> <ts>`
pub async fn run_saved_delete(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, _) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    match session.api.saved_delete(&channel, &ts).await {
        Ok(()) => {
            output::emit(
                ctx.json,
                &serde_json::json!({ "ok": true, "channel": channel.as_str(), "ts": ts.as_str() }),
                &format!("removed saved item {} in {}\n", ts, channel),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

#[cfg(test)]
mod tests {
    use slackless_core::store::Store;

    use super::*;

    #[test]
    fn resolve_mark_thread_cursor_handles_default_read_and_unread_cursors() {
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C1");
        let root_ts = "1700000100.000100";

        // 1. --unread without ts -> "0".
        assert_eq!(
            resolve_mark_thread_cursor(None, &ws, &ch, root_ts, None, true),
            Ts::from("0")
        );

        // 2. --unread <reply_ts> -> 1 microsecond before <reply_ts> (with borrow and clamp to "0").
        assert_eq!(
            resolve_mark_thread_cursor(None, &ws, &ch, root_ts, Some("1700000200.000100"), true),
            Ts::from("1700000200.000099")
        );
        assert_eq!(
            resolve_mark_thread_cursor(None, &ws, &ch, root_ts, Some("1700000200.000000"), true),
            Ts::from("1700000199.999999")
        );
        assert_eq!(
            resolve_mark_thread_cursor(None, &ws, &ch, root_ts, Some("0.000001"), true),
            Ts::from("0")
        );
        assert_eq!(
            resolve_mark_thread_cursor(None, &ws, &ch, root_ts, Some("0"), true),
            Ts::from("0")
        );

        // 3. Default mark-read without archive falls back to thread_ts.
        assert_eq!(
            resolve_mark_thread_cursor(None, &ws, &ch, root_ts, None, false),
            Ts::from(root_ts)
        );

        // 4. Default mark-read with root.latest_reply in archive uses root.latest_reply.
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: Ts::from(root_ts),
                    latest_reply: Some(Ts::from("1700000300.000500")),
                    text: "root".to_owned(),
                    ..Message::default()
                },
            )
            .expect("upsert root");
        let archive_root_only = Archive::from_store(store);
        assert_eq!(
            resolve_mark_thread_cursor(Some(&archive_root_only), &ws, &ch, root_ts, None, false),
            Ts::from("1700000300.000500")
        );

        // 5. Default mark-read with stored thread_replies newer than root.latest_reply picks newest reply.
        let mut store_with_replies = Store::open_in_memory().expect("in-memory store");
        store_with_replies
            .upsert_messages(
                &ws,
                &ch,
                &[
                    Message {
                        ts: Ts::from(root_ts),
                        latest_reply: Some(Ts::from("1700000250.000100")),
                        text: "root".to_owned(),
                        ..Message::default()
                    },
                    Message {
                        ts: Ts::from("1700000250.000100"),
                        thread_ts: Some(Ts::from(root_ts)),
                        text: "reply 1".to_owned(),
                        ..Message::default()
                    },
                    Message {
                        ts: Ts::from("1700000400.000200"),
                        thread_ts: Some(Ts::from(root_ts)),
                        text: "reply 2".to_owned(),
                        ..Message::default()
                    },
                ],
            )
            .expect("upsert thread");
        let archive_replies = Archive::from_store(store_with_replies);
        assert_eq!(
            resolve_mark_thread_cursor(Some(&archive_replies), &ws, &ch, root_ts, None, false),
            Ts::from("1700000400.000200")
        );

        // 6. Explicit ts on mark-read is sent verbatim.
        assert_eq!(
            resolve_mark_thread_cursor(
                Some(&archive_replies),
                &ws,
                &ch,
                root_ts,
                Some("1700000250.000100"),
                false,
            ),
            Ts::from("1700000250.000100")
        );
    }

    #[tokio::test]
    async fn hydrate_saved_items_short_circuits_files_info_on_auth_expired_and_rate_limit() {
        use wiremock::matchers::{body_string_contains, method as http_method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let ws = TeamId::from("T1");
        let make_file_items = || {
            vec![
                SavedItem {
                    channel: ChannelId::from("F_ONE"),
                    ts: Ts::from(""),
                    state: SavedItemState::InProgress,
                    date_due: None,
                    date_created: None,
                    message: None,
                    file: None,
                },
                SavedItem {
                    channel: ChannelId::from("F_TWO"),
                    ts: Ts::from(""),
                    state: SavedItemState::InProgress,
                    date_due: None,
                    date_created: None,
                    message: None,
                    file: None,
                },
            ]
        };

        // 1. AuthExpired on first file stops immediately without requesting F_TWO.
        let auth_server = MockServer::start().await;
        Mock::given(http_method("POST"))
            .and(path("/api/files.info"))
            .and(body_string_contains("file=F_ONE"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": false, "error": "invalid_auth" })),
            )
            .expect(1)
            .mount(&auth_server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/files.info"))
            .and(body_string_contains("file=F_TWO"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "file": { "id": "F_TWO" } })),
            )
            .expect(0)
            .mount(&auth_server)
            .await;
        let auth_api = SlackApi::new(
            &format!("{}/api/", auth_server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let mut items = make_file_items();
        hydrate_saved_items(&auth_api, None, &ws, &mut items).await;
        assert!(items.iter().all(|it| it.file.is_none()));

        // 2. RateLimited on first file stops immediately without requesting F_TWO.
        let rl_server = MockServer::start().await;
        Mock::given(http_method("POST"))
            .and(path("/api/files.info"))
            .and(body_string_contains("file=F_ONE"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .expect(4)
            .mount(&rl_server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/files.info"))
            .and(body_string_contains("file=F_TWO"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "file": { "id": "F_TWO" } })),
            )
            .expect(0)
            .mount(&rl_server)
            .await;
        let rl_api = SlackApi::new(
            &format!("{}/api/", rl_server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let mut rl_items = make_file_items();
        hydrate_saved_items(&rl_api, None, &ws, &mut rl_items).await;
        assert!(rl_items.iter().all(|it| it.file.is_none()));
    }
}
