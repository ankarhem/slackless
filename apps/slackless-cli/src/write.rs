//! Live write & message commands (`send`, `reply`, `edit`, `delete`, `react`, `upload`,
//! `thread --live`, `mark-read`, `pins`, `pin`, `schedule`, `scheduled`, `unschedule`).
//!
//! They go through `slackless-core`'s REST client with a stored session — one deterministic
//! request per invocation, no websocket session to keep alive. Without a stored session they
//! print a clear "not signed in" message instead of failing hard.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use slackless_core::api::{MessageContent, UploadFile};
use slackless_core::domain::mrkdwn::{
    PlainDirectory, message_content_from_mrkdwn, mrkdwn_from_blocks,
};
use slackless_core::types::time::now_epoch_secs;
use slackless_core::types::{ChannelId, Message, TeamId, Ts};

use crate::archive::Archive;
use crate::commands::messages::{live_thread_read, thread_payload};
use crate::live::session::{
    api_fail, api_for, display_channel, resolve_channel, resolve_channel_with,
};
use crate::output::{self, emit_payload};
use crate::{Ctx, fail};

/// Build a [`MessageContent`] from Slack `mrkdwn` so CLI/MCP sends carry styled `rich_text`
/// blocks instead of a literal unstyled text run.
pub(crate) fn mrkdwn_content(text: &str) -> MessageContent {
    message_content_from_mrkdwn(text, &PlainDirectory)
}

/// Resolve a message text argument: when `text == "-"`, read the body from stdin.
pub fn resolve_text_arg(text: String) -> Result<String> {
    if text != "-" {
        return Ok(text);
    }
    resolve_text_from(&text, std::io::stdin())
}

/// Pure helper backing [`resolve_text_arg`]: returns `text` verbatim unless `text == "-"`,
/// in which case it reads all of `reader` and strips trailing `\r`/`\n`.
pub(crate) fn resolve_text_from(text: &str, mut reader: impl std::io::Read) -> Result<String> {
    if text != "-" {
        return Ok(text.to_owned());
    }
    let mut buf = String::new();
    reader
        .read_to_string(&mut buf)
        .context("reading message text from stdin")?;
    Ok(buf.trim_end_matches(&['\r', '\n'][..]).to_owned())
}

/// Normalize an emoji shortcode for `reactions.add`/`reactions.remove` by stripping surrounding
/// whitespace and `:`.
pub(crate) fn normalize_emoji_shortcode(emoji: &str) -> String {
    emoji
        .trim_matches(|c: char| c.is_whitespace() || c == ':')
        .to_owned()
}

/// The secrets `text` appears to hold, as `kind (preview)` entries, when the pre-send
/// detector finds any.
pub(crate) fn detect_secret_hits(text: &str) -> Option<String> {
    let hits = slackless_core::detect_secrets(text);
    (!hits.is_empty()).then(|| {
        hits.iter()
            .map(|h| format!("{} ({})", h.kind, h.preview))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// Pre-send guard shared across `send`, `reply`, `edit`, `schedule`, `upload`, and
/// `canvas comment`: refuses a blank body locally (Slack answers `no_text` only after a round
/// trip), then possible secrets unless `allow_secrets`.
pub(crate) fn check_outgoing_text(ctx: &Ctx, text: &str, allow_secrets: bool) -> Option<ExitCode> {
    if text.trim().is_empty() {
        return Some(fail(ctx, "invalid_args", "the message text is empty"));
    }
    let summary = if allow_secrets {
        None
    } else {
        detect_secret_hits(text)
    };
    summary.map(|summary| {
        fail(
            ctx,
            "secret_detected",
            &format!(
                "refused to send possible secret(s): {summary}; pass --allow-secrets to override"
            ),
        )
    })
}

/// `send <channel> <text>`: posts and mirrors the echo into the local archive.
pub async fn run_send(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    text: String,
    allow_secrets: bool,
) -> Result<ExitCode> {
    let text = resolve_text_arg(text)?;
    if let Some(exit) = check_outgoing_text(ctx, &text, allow_secrets) {
        return Ok(exit);
    }
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let posted = match session
        .api
        .chat_post_message(&channel, &mrkdwn_content(&text), None, false)
        .await
    {
        Ok(posted) => posted,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let canonical = canonical_posted_channel(&channel, &posted.channel);
    let echo = normalized_echo_message(posted.message, &posted.ts);
    record_echo(&session.workspace, canonical, echo.as_ref());
    output::emit(
        ctx.json,
        &serde_json::json!({"ok": true, "channel": canonical.as_str(), "ts": posted.ts.as_str()}),
        &format!(
            "posted to {} as {}\n",
            display_channel(canonical, label.as_deref()),
            posted.ts
        ),
    );
    Ok(ExitCode::SUCCESS)
}

/// `reply <channel> <thread_ts> <text>`: posts into a thread.
pub async fn run_reply(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    thread_ts: &str,
    text: String,
    allow_secrets: bool,
) -> Result<ExitCode> {
    let text = resolve_text_arg(text)?;
    if let Some(exit) = check_outgoing_text(ctx, &text, allow_secrets) {
        return Ok(exit);
    }
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let thread_ts = Ts::from(thread_ts.to_owned());
    let posted = match session
        .api
        .chat_post_message(&channel, &mrkdwn_content(&text), Some(&thread_ts), false)
        .await
    {
        Ok(posted) => posted,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let canonical = canonical_posted_channel(&channel, &posted.channel);
    let echo = normalized_echo_message(posted.message, &posted.ts);
    record_echo(&session.workspace, canonical, echo.as_ref());
    output::emit(
        ctx.json,
        &serde_json::json!({
            "ok": true,
            "channel": canonical.as_str(),
            "thread_ts": thread_ts.as_str(),
            "ts": posted.ts.as_str(),
        }),
        &format!(
            "replied to {} in {} as {}\n",
            thread_ts,
            display_channel(canonical, label.as_deref()),
            posted.ts
        ),
    );
    Ok(ExitCode::SUCCESS)
}

/// `react <channel> <ts> <emoji>`: adds a reaction.
pub async fn run_react(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
    emoji: &str,
) -> Result<ExitCode> {
    let name = normalize_emoji_shortcode(emoji);
    if name.is_empty() {
        return Ok(fail(ctx, "invalid_args", "emoji shortcode cannot be empty"));
    }
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    match session.api.reactions_add(&channel, &ts, &name).await {
        Ok(()) => {
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "channel": channel.as_str(),
                    "ts": ts.as_str(),
                    "name": name,
                }),
                &format!(
                    "reacted :{name}: to {} at {}\n",
                    display_channel(&channel, label.as_deref()),
                    ts
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `unreact <channel> <ts> <emoji>`: removes an emoji reaction from a message.
pub async fn run_unreact(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
    emoji: &str,
) -> Result<ExitCode> {
    let name = normalize_emoji_shortcode(emoji);
    if name.is_empty() {
        return Ok(fail(ctx, "invalid_args", "emoji shortcode cannot be empty"));
    }
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    match session.api.reactions_remove(&channel, &ts, &name).await {
        Ok(()) => {
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "channel": channel.as_str(),
                    "ts": ts.as_str(),
                    "name": name,
                    "removed": true,
                }),
                &format!(
                    "removed :{name}: from {} at {}\n",
                    display_channel(&channel, label.as_deref()),
                    ts
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `edit <channel> <ts> <text>`: updates an existing message (`chat.update`).
pub async fn run_edit(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
    text: String,
    allow_secrets: bool,
) -> Result<ExitCode> {
    let text = resolve_text_arg(text)?;
    if let Some(exit) = check_outgoing_text(ctx, &text, allow_secrets) {
        return Ok(exit);
    }
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    let outcome = match perform_edit(&session.api, &channel, label.as_deref(), &ts, &text).await {
        Ok(outcome) => outcome,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    record_echo(&session.workspace, &outcome.channel, outcome.echo.as_ref());
    output::emit(ctx.json, &outcome.json, &outcome.human);
    Ok(ExitCode::SUCCESS)
}

struct EditOutcome {
    channel: ChannelId,
    echo: Option<Message>,
    json: serde_json::Value,
    human: String,
}

async fn perform_edit(
    api: &slackless_core::api::SlackApi,
    channel: &ChannelId,
    label: Option<&str>,
    ts: &Ts,
    text: &str,
) -> std::result::Result<EditOutcome, slackless_core::api::ApiError> {
    let updated = api.chat_update(channel, ts, &mrkdwn_content(text)).await?;
    let canonical = canonical_posted_channel(channel, &updated.channel).clone();
    let fallback_ts = if updated.ts.as_str().is_empty() {
        ts
    } else {
        &updated.ts
    };
    let echo = normalized_echo_message(updated.message, fallback_ts);
    let json = serde_json::json!({
        "ok": true,
        "channel": canonical.as_str(),
        "ts": fallback_ts.as_str(),
    });
    let human = format!(
        "updated {} in {}\n",
        fallback_ts,
        display_channel(&canonical, label),
    );
    Ok(EditOutcome {
        channel: canonical,
        echo,
        json,
        human,
    })
}

/// `delete <channel> <ts>`: deletes a message (`chat.delete`) and mirrors the tombstone locally.
pub async fn run_delete(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts: &str,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let mut archive = Archive::open_rw_or_report(&session.workspace);
    let (channel, label) = resolve_channel_with(archive.as_ref(), &session.workspace, channel_arg);
    let ts = Ts::from(ts.to_owned());
    match session.api.chat_delete(&channel, &ts).await {
        Ok(()) => {
            if let Some(archive) = archive.as_mut()
                && let Err(err) = archive.store_mut().record_deletion(
                    &session.workspace,
                    &channel,
                    &ts,
                    None,
                    None,
                )
            {
                eprintln!(
                    "slackless: deleted, but could not record deletion in local archive ({err})"
                );
            }
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "channel": channel.as_str(),
                    "ts": ts.as_str(),
                    "deleted": true,
                }),
                &format!(
                    "deleted {} in {}\n",
                    ts,
                    display_channel(&channel, label.as_deref()),
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `upload <channel> <files...> [--comment TEXT] [--thread-ts TS] [--allow-secrets]`: uploads local files via v2.
pub async fn run_upload(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    paths: &[PathBuf],
    comment: Option<String>,
    thread_ts: Option<&str>,
    allow_secrets: bool,
) -> Result<ExitCode> {
    if paths.is_empty() {
        return Ok(fail(ctx, "invalid_args", "provide at least one file path"));
    }
    let comment = comment.map(resolve_text_arg).transpose()?;
    if let Some(ref text) = comment
        && let Some(exit) = check_outgoing_text(ctx, text, allow_secrets)
    {
        return Ok(exit);
    }
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let mut uploads = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading file {}", path.display()))?;
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid file name: {}", path.display()))?
            .to_owned();
        uploads.push(UploadFile {
            filename,
            bytes: bytes.into(),
        });
    }
    let thread_ts = thread_ts.map(|t| Ts::from(t.to_owned()));
    let content = comment.as_deref().map(mrkdwn_content);
    let files = match session
        .api
        .upload_files(&channel, thread_ts.as_ref(), content.as_ref(), &uploads)
        .await
    {
        Ok(files) => files,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let file_views: Vec<serde_json::Value> = files
        .iter()
        .map(|f| {
            serde_json::json!({
                "id": f.id.as_str(),
                "name": f.name,
                "title": f.title,
                "mimetype": f.mimetype,
                "size": f.size,
                "permalink": f.permalink,
            })
        })
        .collect();
    let names = files
        .iter()
        .map(|f| {
            f.name
                .as_deref()
                .or(f.title.as_deref())
                .unwrap_or(f.id.as_str())
        })
        .collect::<Vec<_>>()
        .join(", ");
    output::emit(
        ctx.json,
        &serde_json::json!({
            "ok": true,
            "channel": channel.as_str(),
            "thread_ts": thread_ts.as_ref().map(Ts::as_str),
            "count": files.len(),
            "files": file_views,
        }),
        &format!(
            "uploaded {} file(s) to {}: {}\n",
            files.len(),
            display_channel(&channel, label.as_deref()),
            names
        ),
    );
    Ok(ExitCode::SUCCESS)
}

/// `thread <channel> <thread_ts> --live`: fetches live thread replies via `conversations.replies`,
/// mirrors them into the local SQLite archive, and prints them oldest first.
pub async fn run_thread_live(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    thread_ts_arg: &str,
    limit: u32,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let mut archive =
        Archive::open_or_create_rw(&session.workspace).map_err(|err| format!("{err:#}"));
    let thread_ts = Ts::from(thread_ts_arg.to_owned());
    let read = live_thread_read(
        &session.api,
        &session.workspace,
        &mut archive,
        channel_arg,
        &thread_ts,
        limit,
    )
    .await;
    Ok(match read {
        Ok(read) => emit_payload(ctx, Ok(thread_payload(&read, &thread_ts, true))),
        Err(err) => api_fail(ctx, &err),
    })
}

/// `mark-read <channel> [ts]`: marks `channel` read up to `ts` (or newest locally archived message)
/// and updates `conv.last_read` in the local archive when present.
pub async fn run_mark_read(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts_arg: Option<&str>,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let mut archive = Archive::open_rw_or_report(&session.workspace);
    let (channel, label) = resolve_channel_with(archive.as_ref(), &session.workspace, channel_arg);
    let ts_str = match ts_arg {
        Some(ts) => ts.to_owned(),
        None => match archive
            .as_ref()
            .and_then(|a| a.latest_ts(&session.workspace, &channel).ok().flatten())
        {
            Some(ts) => ts,
            None => {
                return Ok(fail(
                    ctx,
                    "missing_ts",
                    "no archived messages for this channel; pass an explicit <TS> to mark read",
                ));
            }
        },
    };
    let ts = Ts::from(ts_str);
    match session.api.conversations_mark(&channel, &ts).await {
        Ok(()) => {
            if let Some(archive) = archive.as_mut()
                && let Err(err) = archive.store_mut().set_conversation_last_read(
                    &session.workspace,
                    &channel,
                    &ts,
                )
            {
                eprintln!("slackless: marked read, but could not update local archive ({err})");
            }
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "channel": channel.as_str(),
                    "ts": ts.as_str(),
                }),
                &format!(
                    "marked {} read at {}\n",
                    display_channel(&channel, label.as_deref()),
                    ts
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `pins <channel>`: lists pinned messages and files in a conversation (`pins.list`).
pub async fn run_pins(ctx: &Ctx, flag: Option<&str>, channel_arg: &str) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let archive = Archive::open(&session.workspace).ok().flatten();
    let (channel, label) = resolve_channel_with(archive.as_ref(), &session.workspace, channel_arg);
    let pins = match session.api.pins_list(&channel).await {
        Ok(pins) => pins,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let user_names = archive
        .as_ref()
        .and_then(|a| a.user_display_map(&session.workspace).ok())
        .unwrap_or_default();
    let mut human = String::new();
    let json_items: Vec<serde_json::Value> = pins
        .items
        .iter()
        .map(|item| {
            let kind = item.kind.as_deref().unwrap_or("message");
            let created_by_name = item
                .created_by
                .as_ref()
                .and_then(|u| user_names.get(u).cloned());
            if let Some(msg) = &item.message {
                let who = msg
                    .user
                    .as_ref()
                    .and_then(|u| user_names.get(u).cloned())
                    .or_else(|| msg.user.as_ref().map(|u| u.as_str().to_owned()))
                    .unwrap_or_else(|| "unknown".to_owned());
                human.push_str(&format!(
                    "{}\t{}\t{who}: {}\n",
                    label.as_deref().unwrap_or(channel.as_str()),
                    msg.ts,
                    msg.text.replace('\n', " ")
                ));
                serde_json::json!({
                    "type": kind,
                    "created": item.created,
                    "created_by": item.created_by.as_ref().map(|u| u.as_str()),
                    "created_by_name": created_by_name,
                    "ts": msg.ts.as_str(),
                    "user": msg.user.as_ref().map(|u| u.as_str()),
                    "text": msg.text,
                    "permalink": msg.permalink,
                })
            } else {
                let file_name = item
                    .file
                    .as_ref()
                    .and_then(|f| f.name.as_deref().or(f.title.as_deref()))
                    .unwrap_or("(file)");
                human.push_str(&format!(
                    "{}\t{kind}\t{file_name}\n",
                    label.as_deref().unwrap_or(channel.as_str()),
                ));
                serde_json::json!({
                    "type": kind,
                    "created": item.created,
                    "created_by": item.created_by.as_ref().map(|u| u.as_str()),
                    "created_by_name": created_by_name,
                    "file": item.file.as_ref().map(|f| serde_json::json!({
                        "id": f.id.as_str(),
                        "name": f.name,
                        "title": f.title,
                    })),
                })
            }
        })
        .collect();
    output::emit(
        ctx.json,
        &serde_json::json!({
            "channel": channel.as_str(),
            "count": json_items.len(),
            "pins": json_items,
        }),
        &human,
    );
    Ok(ExitCode::SUCCESS)
}

/// `pin <channel> <ts>` / `unpin <channel> <ts>`: pins or unpins one message.
pub async fn run_pin(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    ts_arg: &str,
    remove: bool,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let ts = Ts::from(ts_arg.to_owned());
    let res = if remove {
        session.api.pins_remove(&channel, &ts).await
    } else {
        session.api.pins_add(&channel, &ts).await
    };
    match res {
        Ok(()) => {
            let verb = if remove { "unpinned" } else { "pinned" };
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "channel": channel.as_str(),
                    "ts": ts.as_str(),
                    "pinned": !remove,
                }),
                &format!(
                    "{verb} {} in {}\n",
                    ts,
                    display_channel(&channel, label.as_deref()),
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// Parse a schedule `--at` specification into unix epoch seconds:
/// supports relative durations (`+15m`, `+2h`, `+1d`, `+90s`) or an absolute unix epoch timestamp.
pub fn parse_schedule_at(spec: &str, now_secs: u64) -> Result<u64, String> {
    let trimmed = spec.trim();
    if let Some(rel) = trimmed.strip_prefix('+') {
        let delta = parse_duration_secs(rel)?;
        if delta == 0 {
            return Err("schedule offset must be > 0".to_owned());
        }
        return Ok(now_secs.saturating_add(delta));
    }
    let epoch = trimmed.parse::<u64>().map_err(|_| {
        format!("invalid --at value '{trimmed}'; use +15m, +2h, +1d, or a unix timestamp")
    })?;
    if epoch <= now_secs {
        return Err("scheduled time must be in the future".to_owned());
    }
    Ok(epoch)
}

/// Parse a compact duration string like `30s`, `15m`, `24h`, `7d`, `2w` into seconds.
pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    let mut chars = s.chars();
    let Some(unit) = chars.next_back() else {
        return Err(format!(
            "invalid duration '{raw}'; expected e.g. 30m, 24h, 7d"
        ));
    };
    let num_part = chars.as_str();
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid duration '{raw}'; expected e.g. 30m, 24h, 7d"
        ));
    }
    let value: u64 = num_part
        .parse()
        .map_err(|_| format!("invalid duration '{raw}'; expected e.g. 30m, 24h, 7d"))?;
    let mult: u64 = match unit {
        's' | 'S' => 1,
        'm' | 'M' => 60,
        'h' | 'H' => 3600,
        'd' | 'D' => 86_400,
        'w' | 'W' => 604_800,
        _ => {
            return Err(format!(
                "unknown duration unit '{unit}' in '{raw}'; use s, m, h, d, or w"
            ));
        }
    };
    Ok(value.saturating_mul(mult))
}

/// `schedule <channel> <text> --at <WHEN> [--thread-ts TS]`: schedules a message via `chat.scheduleMessage`.
pub async fn run_schedule(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    text: String,
    at: &str,
    thread_ts: Option<&str>,
    allow_secrets: bool,
) -> Result<ExitCode> {
    let text = resolve_text_arg(text)?;
    if let Some(exit) = check_outgoing_text(ctx, &text, allow_secrets) {
        return Ok(exit);
    }
    let now = u64::try_from(now_epoch_secs()).unwrap_or(0);
    let post_at = match parse_schedule_at(at, now) {
        Ok(ts) => ts,
        Err(msg) => return Ok(fail(ctx, "invalid_args", &msg)),
    };
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    let thread_ts = thread_ts.map(|t| Ts::from(t.to_owned()));
    match session
        .api
        .chat_schedule_message(
            &channel,
            post_at,
            &mrkdwn_content(&text),
            thread_ts.as_ref(),
        )
        .await
    {
        Ok(created) => {
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "scheduled_message_id": created.scheduled_message_id,
                    "channel": created.channel.as_str(),
                    "post_at": created.post_at,
                }),
                &format!(
                    "scheduled {} in {} for {}\n",
                    created.scheduled_message_id,
                    display_channel(&created.channel, label.as_deref()),
                    created.post_at
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// `scheduled [--channel CHANNEL]`: lists pending scheduled messages (`chat.scheduledMessages.list`).
pub async fn run_scheduled(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: Option<&str>,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let archive = Archive::open(&session.workspace).ok().flatten();
    let channel =
        channel_arg.map(|arg| resolve_channel_with(archive.as_ref(), &session.workspace, arg).0);
    let items = match session
        .api
        .chat_scheduled_messages_list(channel.as_ref())
        .await
    {
        Ok(items) => items,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let names: HashMap<String, String> = archive
        .as_ref()
        .and_then(|a| a.channel_names(&session.workspace).ok())
        .unwrap_or_default();
    let mut human = String::new();
    let json_items: Vec<serde_json::Value> = items
        .iter()
        .map(|m| {
            let ch_label = names
                .get(m.channel_id.as_str())
                .cloned()
                .unwrap_or_else(|| m.channel_id.to_string());
            let text =
                mrkdwn_from_blocks(&m.blocks).map_or(Cow::Borrowed(m.text.as_str()), Cow::Owned);
            human.push_str(&format!(
                "{}\t{ch_label}\t{}\t{}\n",
                m.id,
                m.post_at,
                text.replace('\n', " ")
            ));
            serde_json::json!({
                "id": m.id,
                "channel": m.channel_id.as_str(),
                "thread_ts": m.thread_ts.as_ref().map(Ts::as_str),
                "post_at": m.post_at,
                "date_created": m.date_created,
                "text": text,
            })
        })
        .collect();
    output::emit(
        ctx.json,
        &serde_json::json!({
            "count": json_items.len(),
            "scheduled_messages": json_items,
        }),
        &human,
    );
    Ok(ExitCode::SUCCESS)
}

/// `unschedule <channel> <id>`: cancels a pending scheduled message (`chat.deleteScheduledMessage`
/// or `drafts.delete`).
pub async fn run_unschedule(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: &str,
    id: &str,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let (channel, label) = resolve_channel(&session.workspace, channel_arg);
    match session
        .api
        .chat_delete_scheduled_message(&channel, id)
        .await
    {
        Ok(()) => {
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "channel": channel.as_str(),
                    "scheduled_message_id": id,
                }),
                &format!(
                    "cancelled scheduled message {} in {}\n",
                    id,
                    display_channel(&channel, label.as_deref()),
                ),
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(api_fail(ctx, &err)),
    }
}

/// Canonical Slack channel ID for echoing and reporting a posted message: prefers the ID
/// returned by Slack (`posted_channel`) over the caller-supplied fallback (which may be an
/// unresolved channel name like `general` when not yet cached in SQLite).
pub(crate) fn canonical_posted_channel<'a>(
    fallback: &'a ChannelId,
    posted_channel: &'a ChannelId,
) -> &'a ChannelId {
    if posted_channel.as_str().is_empty() {
        fallback
    } else {
        posted_channel
    }
}

/// Backfills `message.ts` from `fallback_ts` when a Slack write response (such as `chat.update`)
/// carries `ts` at the top level and omits it inside the nested `message` object.
fn normalized_echo_message(message: Option<Message>, fallback_ts: &Ts) -> Option<Message> {
    let mut message = message?;
    if message.ts.as_str().is_empty() && !fallback_ts.as_str().is_empty() {
        message.ts = fallback_ts.clone();
    }
    Some(message)
}

/// Local-first: record the just-sent message so `read` shows it offline too.
fn record_echo(workspace: &TeamId, channel: &ChannelId, message: Option<&Message>) {
    let Some(message) = message else {
        return;
    };
    if message.ts.as_str().is_empty() {
        return;
    }
    if let Err(err) = store_echo(workspace, channel, message) {
        eprintln!("slackless: sent, but could not record the echo locally ({err:#})");
    }
}

fn store_echo(workspace: &TeamId, channel: &ChannelId, message: &Message) -> Result<()> {
    if message.ts.as_str().is_empty() {
        return Ok(());
    }
    let mut archive = Archive::open_or_create_rw(workspace)?;
    store_echo_in(&mut archive, workspace, channel, message)
}

fn store_echo_in(
    archive: &mut Archive,
    workspace: &TeamId,
    channel: &ChannelId,
    message: &Message,
) -> Result<()> {
    if message.ts.as_str().is_empty() {
        return Ok(());
    }
    archive
        .store_mut()
        .upsert_message(workspace, channel, message)
        .context("recording the sent message")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_secs_handles_units_bounds_and_multibyte_utf8() {
        assert_eq!(parse_duration_secs("30s"), Ok(30));
        assert_eq!(parse_duration_secs("30S"), Ok(30));
        assert_eq!(parse_duration_secs("15m"), Ok(900));
        assert_eq!(parse_duration_secs("15M"), Ok(900));
        assert_eq!(parse_duration_secs("2h"), Ok(7_200));
        assert_eq!(parse_duration_secs("2H"), Ok(7_200));
        assert_eq!(parse_duration_secs("3d"), Ok(259_200));
        assert_eq!(parse_duration_secs("3D"), Ok(259_200));
        assert_eq!(parse_duration_secs("2w"), Ok(1_209_600));
        assert_eq!(parse_duration_secs("2W"), Ok(1_209_600));
        assert_eq!(parse_duration_secs("  10m  "), Ok(600));
        assert_eq!(parse_duration_secs("0s"), Ok(0));

        // Saturating multiplication prevents overflow panic.
        assert_eq!(parse_duration_secs(&format!("{}w", u64::MAX)), Ok(u64::MAX));

        // Short / malformed inputs.
        assert!(parse_duration_secs("").is_err());
        assert!(parse_duration_secs("   ").is_err());
        assert!(parse_duration_secs("5").is_err());
        assert!(parse_duration_secs("m").is_err());
        assert!(parse_duration_secs("abcm").is_err());
        assert!(parse_duration_secs("-5m").is_err());
        assert!(parse_duration_secs("+5m").is_err());
        assert!(parse_duration_secs("1.5h").is_err());
        assert!(parse_duration_secs("10 m").is_err());

        // Unknown ASCII units.
        let err = parse_duration_secs("10x").unwrap_err();
        assert!(err.contains("unknown duration unit 'x'"));

        // Multi-byte UTF-8 trailing characters must return Err cleanly, never panic.
        for bad in ["10µ", "5€", "µ", "€", "10🎉"] {
            assert!(
                parse_duration_secs(bad).is_err(),
                "expected Err for multi-byte input {bad:?}"
            );
        }
    }

    #[test]
    fn parse_schedule_at_edge_cases() {
        let now = 1_700_000_000u64;
        assert_eq!(parse_schedule_at("+90s", now), Ok(now + 90));
        assert_eq!(parse_schedule_at("  +15m  ", now), Ok(now + 900));
        assert_eq!(parse_schedule_at("+1d", now), Ok(now + 86_400));
        assert_eq!(parse_schedule_at("  1700000001  ", now), Ok(now + 1));

        // Relative zero offset and double signs are rejected.
        assert!(parse_schedule_at("+0s", now).is_err());
        assert!(parse_schedule_at("+0m", now).is_err());
        assert!(parse_schedule_at("+0w", now).is_err());
        assert!(parse_schedule_at("++15m", now).is_err());
        assert!(parse_schedule_at("+-15m", now).is_err());
        assert!(parse_schedule_at("+", now).is_err());
        assert_eq!(parse_schedule_at("+2w", now), Ok(now + 1_209_600));
        assert_eq!(parse_schedule_at("+1s", 0), Ok(1));
        assert_eq!(parse_schedule_at("1", 0), Ok(1));
        assert!(parse_schedule_at("0", 0).is_err());

        // Epoch equal to or before `now` is rejected.
        assert!(parse_schedule_at("1700000000", now).is_err());
        assert!(parse_schedule_at("1699999999", now).is_err());
        assert!(parse_schedule_at("-1700005000", now).is_err());
        assert!(parse_schedule_at("2026-01-01", now).is_err());

        // Non-numeric / malformed inputs.
        assert!(parse_schedule_at("tomorrow", now).is_err());
        assert!(parse_schedule_at("", now).is_err());
        assert!(parse_schedule_at("+10€", now).is_err());

        // Relative addition saturates at u64::MAX.
        assert_eq!(parse_schedule_at("+10s", u64::MAX - 5), Ok(u64::MAX));
    }

    #[test]
    fn resolve_text_from_passthrough_and_stdin_trimming() {
        // Literal argument passes through without reading.
        let mut failing_reader = std::io::empty();
        assert_eq!(
            resolve_text_from("hello world\n", &mut failing_reader).unwrap(),
            "hello world\n"
        );

        // "-" reads from reader and trims trailing CR/LF only.
        assert_eq!(
            resolve_text_from("-", "line 1\nline 2\r\n".as_bytes()).unwrap(),
            "line 1\nline 2"
        );
        assert_eq!(
            resolve_text_from("-", "hello\n\r\n".as_bytes()).unwrap(),
            "hello"
        );
        assert_eq!(resolve_text_from("-", "".as_bytes()).unwrap(), "");

        // I/O errors propagate cleanly.
        struct BrokenReader;
        impl std::io::Read for BrokenReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdin closed",
                ))
            }
        }
        assert!(resolve_text_from("-", BrokenReader).is_err());
    }

    #[test]
    fn normalize_emoji_shortcode_strips_colons() {
        assert_eq!(normalize_emoji_shortcode(":tada:"), "tada");
        assert_eq!(normalize_emoji_shortcode("tada"), "tada");
        assert_eq!(normalize_emoji_shortcode("::fire::"), "fire");
        assert_eq!(normalize_emoji_shortcode(":+1:"), "+1");
        assert_eq!(normalize_emoji_shortcode(" :tada: "), "tada");
        assert_eq!(normalize_emoji_shortcode("::"), "");
        assert_eq!(normalize_emoji_shortcode("   "), "");
        assert_eq!(normalize_emoji_shortcode(" : : "), "");
        assert_eq!(normalize_emoji_shortcode(": : :"), "");
        assert_eq!(normalize_emoji_shortcode(": :tada: :"), "tada");
        assert_eq!(
            normalize_emoji_shortcode(" :thumbsup::skin-tone-3: "),
            "thumbsup::skin-tone-3"
        );
    }

    #[test]
    fn check_outgoing_text_blocks_empty_and_secrets_unless_overridden() {
        let ctx = Ctx::new(true, None);
        assert!(check_outgoing_text(&ctx, "   \n\t ", false).is_some());
        assert!(check_outgoing_text(&ctx, "normal update", false).is_none());

        let secret = format!(
            "token: {}{}",
            "ghp_", "abcdefghijklmnopqrstuvwxyz1234567890"
        );
        assert!(detect_secret_hits(&secret).is_some());
        assert!(check_outgoing_text(&ctx, &secret, false).is_some());
        assert!(check_outgoing_text(&ctx, &secret, true).is_none());
    }

    #[test]
    fn mrkdwn_content_builds_styled_rich_text_blocks() {
        let content = mrkdwn_content(
            "Klart! *order* satt till `completed`.\n\n_Skrivet av Jakobs AI-assistent 🤖_",
        );
        let json = serde_json::to_string(&content.blocks).expect("serialize blocks");
        assert!(
            json.contains(r#""text":"Skrivet av Jakobs AI-assistent 🤖""#),
            "italic markers must be parsed rather than kept literal: {json}"
        );
        assert!(
            json.contains(r#""italic":true"#),
            "expected italic style run in rich_text block: {json}"
        );
        assert!(
            json.contains(r#""bold":true"#),
            "expected bold style run in rich_text block: {json}"
        );
        assert!(
            json.contains(r#""code":true"#),
            "expected code style run in rich_text block: {json}"
        );
        assert_eq!(
            content.text,
            "Klart! *order* satt till `completed`.\n\n_Skrivet av Jakobs AI-assistent 🤖_"
        );
    }

    #[tokio::test]
    async fn react_and_unreact_reject_empty_normalized_emoji_before_http() {
        let server = wiremock::MockServer::start().await;
        let session = slackless_core::auth::Session::new(
            server.uri(),
            "T0REACTEMPTY",
            "xoxc-test",
            "xoxd-test",
            "U0TEST",
        );
        let ctx = Ctx::with_sessions(true, None, vec![session]);

        for bad in ["", "::", "  ", " : : ", ":::"] {
            assert_eq!(
                run_react(&ctx, None, "C1", "1700000001.000100", bad)
                    .await
                    .expect("run_react"),
                ExitCode::FAILURE,
                "run_react must reject empty normalized emoji {bad:?}"
            );
            assert_eq!(
                run_unreact(&ctx, None, "C1", "1700000001.000100", bad)
                    .await
                    .expect("run_unreact"),
                ExitCode::FAILURE,
                "run_unreact must reject empty normalized emoji {bad:?}"
            );
        }

        assert!(
            server
                .received_requests()
                .await
                .expect("requests")
                .is_empty(),
            "empty emoji shortcodes must fail locally without making HTTP calls"
        );
    }

    #[tokio::test]
    async fn run_edit_with_missing_inner_message_ts_updates_existing_row_and_record_echo_ignores_empty_ts()
     {
        use wiremock::matchers::{body_string_contains, method as http_method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let ws = TeamId::from("T0EDITECHOTEST");
        let ch = ChannelId::from("C1");
        let orig_ts = Ts::from("1700000001.000100");

        // Use an isolated in-memory archive so parallel tests never see a stray sqlite file in
        // the shared process test data directory.
        let mut archive = Archive::from_store(
            slackless_core::store::Store::open_in_memory().expect("in-memory store"),
        );
        archive
            .store_mut()
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: orig_ts.clone(),
                    text: "original text".to_owned(),
                    ..Message::default()
                },
            )
            .expect("seed original message");

        // Direct defense-in-depth check: empty message.ts is ignored without touching disk or store.
        let empty_ts_msg = Message {
            ts: Ts::from(""),
            text: "should never be stored".to_owned(),
            ..Message::default()
        };
        record_echo(&ws, &ch, Some(&empty_ts_msg));
        assert!(
            !crate::archive::store_path(&ws)
                .expect("archive path")
                .exists(),
            "record_echo with empty ts must return before creating an archive on disk"
        );
        store_echo_in(&mut archive, &ws, &ch, &empty_ts_msg).expect("empty ts no-op");
        assert!(
            archive
                .store()
                .message(&ws, &ch, &Ts::from(""))
                .expect("lookup empty ts")
                .is_none(),
            "store_echo_in must never insert a ts == \"\" row"
        );
        assert_eq!(archive.message_count(&ws).expect("count"), 1);

        // Mock `chat.update` omitting inner `message.ts` (top-level `ts` present).
        let server = MockServer::start().await;
        Mock::given(http_method("POST"))
            .and(path("/api/chat.update"))
            .and(body_string_contains("channel=C1"))
            .and(body_string_contains("ts=1700000001.000100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channel": "C1",
                "ts": "1700000001.000100",
                "text": "edited body",
                "message": {
                    "text": "edited body",
                    "user": "U1",
                    "edited": { "user": "U1", "ts": "1700000005.000100" }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = slackless_core::api::SlackApi::new(
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let updated = api
            .chat_update(&ch, &orig_ts, &mrkdwn_content("edited body"))
            .await
            .expect("chat_update");
        let fallback_ts = if updated.ts.as_str().is_empty() {
            &orig_ts
        } else {
            &updated.ts
        };
        let echo = normalized_echo_message(updated.message, fallback_ts).expect("echo message");
        store_echo_in(&mut archive, &ws, &ch, &echo).expect("store edited echo");

        assert_eq!(
            archive.message_count(&ws).expect("count after edit"),
            1,
            "edit must update the existing row without creating a second ts == \"\" row"
        );
        assert!(
            archive
                .store()
                .message(&ws, &ch, &Ts::from(""))
                .expect("lookup empty ts after edit")
                .is_none()
        );
        let updated_row = archive
            .store()
            .message(&ws, &ch, &orig_ts)
            .expect("lookup edited row")
            .expect("edited row exists");
        assert_eq!(updated_row.message.text, "edited body");
    }

    #[tokio::test]
    async fn canonical_posted_channel_prefers_slack_id_for_unresolved_channel_echo() {
        use wiremock::matchers::{body_string_contains, method as http_method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let fallback = ChannelId::from("general");
        let slack_id = ChannelId::from("C0123ABC");
        assert_eq!(canonical_posted_channel(&fallback, &slack_id), &slack_id);
        assert_eq!(
            canonical_posted_channel(&fallback, &ChannelId::from("")),
            &fallback
        );

        let ws = TeamId::from("T0CANONICAL");
        let mut archive = Archive::from_store(
            slackless_core::store::Store::open_in_memory().expect("in-memory store"),
        );

        // `#general` is not cached in SQLite, so resolution falls back to the raw name `general`.
        let (channel, label) = resolve_channel_with(Some(&archive), &ws, "#general");
        assert_eq!(channel, ChannelId::from("general"));
        assert!(label.is_none());

        let server = MockServer::start().await;
        Mock::given(http_method("POST"))
            .and(path("/api/chat.postMessage"))
            .and(body_string_contains("channel=general"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channel": "C0123ABC",
                "ts": "1700000300.000100",
                "message": {
                    "ts": "1700000300.000100",
                    "user": "U1",
                    "text": "hello general"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = slackless_core::api::SlackApi::new(
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let posted = api
            .chat_post_message(&channel, &mrkdwn_content("hello general"), None, false)
            .await
            .expect("chat_post_message");
        let canonical = canonical_posted_channel(&channel, &posted.channel);
        assert_eq!(canonical, &ChannelId::from("C0123ABC"));

        let echo = normalized_echo_message(posted.message, &posted.ts).expect("echo");
        store_echo_in(&mut archive, &ws, canonical, &echo).expect("store echo");

        let stored = archive
            .store()
            .message(&ws, &ChannelId::from("C0123ABC"), &posted.ts)
            .expect("lookup canonical row")
            .expect("canonical row exists");
        assert_eq!(stored.message.text, "hello general");
        assert!(
            archive
                .store()
                .message(&ws, &ChannelId::from("general"), &posted.ts)
                .expect("lookup orphan row")
                .is_none(),
            "unresolved channel name must never create an orphaned SQLite row"
        );
    }

    #[tokio::test]
    async fn run_edit_uses_canonical_channel_and_fallback_ts_for_output_and_echo() {
        use wiremock::matchers::{body_string_contains, method as http_method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let ws = TeamId::from("T0EDITCANONICAL");
        let orig_ts = Ts::from("1700000001.000100");
        let mut archive = Archive::from_store(
            slackless_core::store::Store::open_in_memory().expect("in-memory store"),
        );

        // `#general` is absent from the empty archive, so resolution falls back to raw `general`.
        let (channel, label) = resolve_channel_with(Some(&archive), &ws, "#general");
        assert_eq!(channel, ChannelId::from("general"));
        assert!(label.is_none());

        let server = MockServer::start().await;
        // Case 1: outer `ts` is empty, inner `message.ts` is present — exercises `fallback_ts`
        // for output while preserving the canonical-channel echo.
        Mock::given(http_method("POST"))
            .and(path("/api/chat.update"))
            .and(body_string_contains("channel=general"))
            .and(body_string_contains("ts=1700000001.000100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channel": "C_REAL",
                "ts": "",
                "message": {
                    "ts": "1700000001.000100",
                    "text": "edited"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Case 2: outer `ts` is empty AND inner `message` lacks `ts` — `PostedMessageWire` drops
        // the ts-less inner message so `echo` is `None`, while JSON/human still report `fallback_ts`.
        let orig_ts_no_inner = Ts::from("1700000002.000100");
        Mock::given(http_method("POST"))
            .and(path("/api/chat.update"))
            .and(body_string_contains("channel=general"))
            .and(body_string_contains("ts=1700000002.000100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channel": "C_REAL",
                "ts": "",
                "message": {
                    "text": "edited without inner ts"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = slackless_core::api::SlackApi::new(
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let outcome = perform_edit(&api, &channel, label.as_deref(), &orig_ts, "edited")
            .await
            .expect("perform_edit");

        assert_eq!(outcome.channel, ChannelId::from("C_REAL"));
        assert_eq!(outcome.json["ok"], true);
        assert_eq!(outcome.json["channel"], "C_REAL");
        assert_eq!(outcome.json["ts"], "1700000001.000100");
        assert_eq!(outcome.human, "updated 1700000001.000100 in C_REAL\n");

        let echo = outcome.echo.as_ref().expect("echo message");
        store_echo_in(&mut archive, &ws, &outcome.channel, echo).expect("store canonical echo");

        let stored = archive
            .store()
            .message(&ws, &ChannelId::from("C_REAL"), &orig_ts)
            .expect("lookup C_REAL row")
            .expect("canonical row exists");
        assert_eq!(stored.message.text, "edited");
        assert!(
            archive
                .store()
                .message(&ws, &ChannelId::from("general"), &orig_ts)
                .expect("lookup orphan general row")
                .is_none(),
            "edit echo must not be stored under unresolved channel name"
        );

        let outcome_no_echo = perform_edit(
            &api,
            &channel,
            label.as_deref(),
            &orig_ts_no_inner,
            "edited without inner ts",
        )
        .await
        .expect("perform_edit without inner ts");
        assert_eq!(outcome_no_echo.channel, ChannelId::from("C_REAL"));
        assert_eq!(outcome_no_echo.json["ok"], true);
        assert_eq!(outcome_no_echo.json["channel"], "C_REAL");
        assert_eq!(outcome_no_echo.json["ts"], "1700000002.000100");
        assert_eq!(
            outcome_no_echo.human,
            "updated 1700000002.000100 in C_REAL\n"
        );
        assert!(
            outcome_no_echo.echo.is_none(),
            "ts-less inner message must be dropped rather than stored with an empty ts"
        );
    }
}
