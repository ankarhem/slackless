//! `watch`: live RTM event stream filtering, formatting, and local store mirroring.

use std::num::NonZeroUsize;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use slackless_core::Event;
use slackless_core::rtm::{ConnectParams, ConnectionState, RtmClient, RtmConfig, RtmEvent};
use slackless_core::types::{ChannelId, MessageEvent, SlackEvent, TeamId};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::archive::Archive;
use crate::output;
use crate::session::resolve_session_from;
use crate::{Ctx, fail};

use super::session::resolve_channel_with;

/// Grace period for the RTM driver to send a WebSocket Close frame before aborting.
const CLOSE_GRACE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) fn watch_reached_limit(count: Option<NonZeroUsize>, emitted: usize) -> bool {
    count.is_some_and(|max| emitted >= max.get())
}

pub(crate) struct WatchStream {
    pub(crate) rtm: RtmClient,
    pub(crate) rx: mpsc::Receiver<RtmEvent>,
    pub(crate) driver_task: JoinHandle<()>,
}

/// `watch [--channel <ch>] [--count N]`: stream live Slack events over the RTM websocket,
/// mirroring incoming events into the local SQLite archive when present and exiting cleanly on Ctrl+C.
pub async fn run_watch(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: Option<&str>,
    count: Option<NonZeroUsize>,
) -> Result<ExitCode> {
    run_watch_on(ctx, flag, channel_arg, count, None).await
}

pub(crate) async fn run_watch_on(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: Option<&str>,
    count: Option<NonZeroUsize>,
    base_url: Option<&str>,
) -> Result<ExitCode> {
    let session = match resolve_session_from(flag, ctx.sessions()) {
        Ok(session) => session,
        Err(not_signed_in) => return Ok(fail(ctx, "not_signed_in", &not_signed_in.to_string())),
    };
    let archive = Archive::open_rw_or_report(&session.team_id);
    let filter_ch =
        channel_arg.map(|ch| resolve_channel_with(archive.as_ref(), &session.team_id, ch).0);
    let mut cfg =
        RtmConfig::new(ConnectParams::new(session.xoxc_token.clone()).with_team(&session.team_id));
    cfg.d_cookie = Some(session.d_cookie.clone());
    if let Some(url) = base_url {
        cfg.base_url = url.to_owned();
    }
    let (rtm, rx, driver) = match RtmClient::new(cfg) {
        Ok(parts) => parts,
        Err(err) => return Ok(fail(ctx, "client_error", &format!("starting RTM: {err}"))),
    };
    let driver_task = tokio::spawn(driver);
    Ok(drive_watch(
        ctx,
        &session.team_id,
        archive,
        filter_ch,
        count,
        WatchStream {
            rtm,
            rx,
            driver_task,
        },
    )
    .await)
}

pub(crate) async fn drive_watch(
    ctx: &Ctx,
    team_id: &TeamId,
    mut archive: Option<Archive>,
    filter_ch: Option<ChannelId>,
    count: Option<NonZeroUsize>,
    mut stream: WatchStream,
) -> ExitCode {
    let mut emitted = 0usize;
    let mut clean_exit = false;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                clean_exit = true;
                break;
            }
            ev = stream.rx.recv() => {
                match ev {
                    Some(RtmEvent::State(ConnectionState::Disconnected { reason })) => {
                        stream.driver_task.abort();
                        return fail(ctx, "disconnected", &reason);
                    }
                    Some(RtmEvent::Event(slack_ev)) => {
                        let maybe_out = format_watch_event(&slack_ev, filter_ch.as_ref());
                        if let Some(archive) = archive.as_mut()
                            && let Some(err) = mirror_event(archive, team_id, slack_ev)
                        {
                            // stderr: `--json` consumers read only events on stdout.
                            eprintln!(
                                "slackless: could not mirror the event into the local archive ({err})"
                            );
                        }
                        if let Some((json_val, human_line)) = maybe_out {
                            output::emit(ctx.json, &json_val, &human_line);
                            emitted += 1;
                            if watch_reached_limit(count, emitted) {
                                clean_exit = true;
                                break;
                            }
                        }
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }

    if clean_exit {
        stream.rtm.close();
        if tokio::time::timeout(CLOSE_GRACE_TIMEOUT, &mut stream.driver_task)
            .await
            .is_err()
        {
            stream.driver_task.abort();
        }
        ExitCode::SUCCESS
    } else {
        stream.driver_task.abort();
        fail(ctx, "disconnected", "realtime stream ended unexpectedly")
    }
}

/// Mirrors one websocket event into the local archive and returns the store failure to report:
/// the reducer folds a failed write into [`Event::Error`] rather than failing, so ignoring its
/// answer loses the error silently.
pub(crate) fn mirror_event(
    archive: &mut Archive,
    workspace: &TeamId,
    ev: SlackEvent,
) -> Option<String> {
    match slackless_core::apply_event(archive.store_mut(), workspace, ev) {
        Some(Event::Error(err)) => Some(err),
        _ => None,
    }
}

pub(crate) fn format_watch_event(
    ev: &SlackEvent,
    filter_ch: Option<&ChannelId>,
) -> Option<(serde_json::Value, String)> {
    match ev {
        SlackEvent::Message(MessageEvent::Message(msg)) => {
            if let Some(target) = filter_ch
                && msg.channel.as_ref() != Some(target)
            {
                return None;
            }
            let ch = msg.channel.as_ref().map(|c| c.as_str()).unwrap_or("");
            let who = msg
                .user
                .as_ref()
                .map(|u| u.as_str())
                .or(msg.bot_id.as_ref().map(|b| b.as_str()))
                .unwrap_or("unknown");
            let json = serde_json::json!({
                "type": "message",
                "channel": ch,
                "ts": msg.ts.as_str(),
                "thread_ts": msg.thread_ts.as_ref().map(|t| t.as_str()),
                "user": msg.user.as_ref().map(|u| u.as_str()),
                "text": msg.text,
            });
            let human = format!("message\t{ch}\t{}\t{who}: {}\n", msg.ts, msg.text);
            Some((json, human))
        }
        SlackEvent::ReactionAdded(rx) => {
            if let Some(target) = filter_ch
                && rx.item.channel.as_ref() != Some(target)
            {
                return None;
            }
            let ch = rx.item.channel.as_ref().map(|c| c.as_str()).unwrap_or("");
            let ts = rx.item.ts.as_ref().map(|t| t.as_str()).unwrap_or("");
            let json = serde_json::json!({
                "type": "reaction_added",
                "channel": ch,
                "ts": ts,
                "user": rx.user.as_str(),
                "reaction": rx.reaction,
            });
            let human = format!(
                "reaction_added\t{ch}\t{ts}\t{} :{}:\n",
                rx.user, rx.reaction
            );
            Some((json, human))
        }
        SlackEvent::ThreadMarked(tm) => {
            let sub = &tm.subscription;
            if let Some(target) = filter_ch
                && &sub.channel != target
            {
                return None;
            }
            let last_read = sub.last_read.as_ref().map(|t| t.as_str());
            let json = serde_json::json!({
                "type": "thread_marked",
                "channel": sub.channel.as_str(),
                "thread_ts": sub.thread_ts.as_str(),
                "last_read": last_read,
                "active": sub.active,
            });
            let human = format!(
                "thread_marked\t{}\t{}\tlast_read={}\n",
                sub.channel,
                sub.thread_ts,
                last_read.unwrap_or("-")
            );
            Some((json, human))
        }
        _ => None,
    }
}
