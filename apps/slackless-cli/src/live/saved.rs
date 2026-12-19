//! `mark-thread` and `saved` (Later) live commands.

use std::process::ExitCode;

use anyhow::Result;
use slackless_core::api::{SavedItem, SavedMark};
use slackless_core::types::{ChannelId, TeamId, Ts};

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

pub(crate) fn format_saved_list(filter: &str, items: &[SavedItem]) -> (serde_json::Value, String) {
    let json_items: Vec<serde_json::Value> = items
        .iter()
        .map(|it| {
            serde_json::json!({
                "channel": it.channel.as_str(),
                "ts": it.ts.as_str(),
                "state": it.state,
                "date_due": it.date_due,
                "text": it.message.as_ref().map(|m| m.text.as_str()),
            })
        })
        .collect();
    let mut human = String::new();
    for it in items {
        let preview = it
            .message
            .as_ref()
            .map(|m| m.text.as_str())
            .unwrap_or("(no preview)");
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
    let items = match session.api.saved_list(filter, limit).await {
        Ok(items) => items,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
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
    use slackless_core::types::Message;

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
}
