//! Pure websocket-event -> store reducer.

use crate::Event;
use crate::store::{self, Store};
use crate::types::event::{ChannelOrId, MessageEvent, PinEvent, ReactionEvent};
use crate::types::{ChannelId, Message, Reaction, SlackEvent, TeamId, Ts, UserId};

/// Update a stored conversation's `last_read` (and optionally `unread_count_display`) without
/// clobbering other metadata. Used by authoritative RTM read-marker events (which may move
/// `last_read` backward when the user marks a message unread).
pub(crate) fn update_conversation_last_read(
    store: &mut Store,
    ws: &TeamId,
    channel: &ChannelId,
    ts: Ts,
    unread_count: Option<u32>,
) -> store::Result<()> {
    if let Some(mut conv) = store.conversation(ws, channel)? {
        if let Some(unread) = unread_count {
            conv.unread_count_display = Some(unread);
        } else if conv
            .latest
            .as_ref()
            .is_some_and(|latest| &ts >= latest.ts())
        {
            conv.unread_count_display = Some(0);
        } else if conv.latest.is_some()
            && (conv.unread_count_display == Some(0)
                || conv.last_read.as_ref().is_some_and(|cur| ts < *cur))
        {
            conv.unread_count_display = None;
        }
        conv.last_read = Some(ts);
        store.upsert_conversation(ws, &conv)?;
    }
    Ok(())
}

/// Monotonically advance a stored conversation's `last_read` after an outbound `conversations.mark`
/// completes, so an older in-flight response finishing out of order never rewinds a newer marker.
pub(crate) fn update_conversation_last_read_monotonic(
    store: &mut Store,
    ws: &TeamId,
    channel: &ChannelId,
    ts: Ts,
) -> store::Result<()> {
    if let Some(mut conv) = store.conversation(ws, channel)?
        && conv.last_read.as_ref().is_none_or(|cur| ts > *cur)
    {
        if conv
            .latest
            .as_ref()
            .is_some_and(|latest| &ts >= latest.ts())
        {
            conv.unread_count_display = Some(0);
        }
        conv.last_read = Some(ts);
        store.upsert_conversation(ws, &conv)?;
    }
    Ok(())
}

/// Applies one websocket event to the store and says what changed.
///
/// `None` means nothing a front-end renders changed (control frames, events the store does not
/// model, and [`SlackEvent::Unknown`] types Slack added later). A store failure becomes
/// [`Event::Error`]. Ephemeral events (typing, presence, read markers) pass straight through.
pub fn apply_event(store: &mut Store, workspace: &TeamId, event: SlackEvent) -> Option<Event> {
    apply(store, workspace, event).unwrap_or_else(|e| Some(Event::Error(format!("store: {e}"))))
}

fn apply(store: &mut Store, ws: &TeamId, event: SlackEvent) -> store::Result<Option<Event>> {
    Ok(match event {
        SlackEvent::Message(ev) => apply_message(store, ws, ev)?,
        SlackEvent::ReactionAdded(r) => apply_reaction(store, ws, &r, true)?,
        SlackEvent::ReactionRemoved(r) => apply_reaction(store, ws, &r, false)?,
        SlackEvent::PinAdded(p) => apply_pin(store, ws, &p, true)?,
        SlackEvent::PinRemoved(p) => apply_pin(store, ws, &p, false)?,
        SlackEvent::ChannelCreated(e)
        | SlackEvent::ChannelJoined(e)
        | SlackEvent::GroupJoined(e)
        | SlackEvent::ChannelRename(e)
        | SlackEvent::GroupRename(e) => {
            store.merge_conversation(ws, &e.channel)?;
            Some(Event::Conversations(vec![e.channel.id.clone()]))
        }
        SlackEvent::ImCreated(e) | SlackEvent::ImOpen(e) => {
            apply_dm_open(store, ws, e.channel, e.user, false, true)?
        }
        SlackEvent::MpimJoined(e) | SlackEvent::MpimOpen(e) => {
            apply_dm_open(store, ws, e.channel, e.user, true, false)?
        }
        SlackEvent::GroupOpen(e) => apply_dm_open(store, ws, e.channel, e.user, false, false)?,
        SlackEvent::ImClose(e) | SlackEvent::MpimClose(e) | SlackEvent::GroupClose(e) => {
            if let Some(mut conv) = store.conversation(ws, &e.channel)? {
                conv.is_open = false;
                store.upsert_conversation(ws, &conv)?;
                Some(Event::Conversations(vec![e.channel]))
            } else {
                None
            }
        }
        SlackEvent::ChannelArchive(e) | SlackEvent::GroupArchive(e) => {
            if let Some(mut conv) = store.conversation(ws, &e.channel)? {
                conv.is_archived = true;
                store.upsert_conversation(ws, &conv)?;
                Some(Event::Conversations(vec![e.channel]))
            } else {
                None
            }
        }
        SlackEvent::ChannelUnarchive(e) | SlackEvent::GroupUnarchive(e) => {
            if let Some(mut conv) = store.conversation(ws, &e.channel)? {
                conv.is_archived = false;
                store.upsert_conversation(ws, &conv)?;
                Some(Event::Conversations(vec![e.channel]))
            } else {
                None
            }
        }
        SlackEvent::ChannelLeft(e) | SlackEvent::GroupLeft(e) => {
            if let Some(mut conv) = store.conversation(ws, &e.channel)? {
                conv.is_member = false;
                store.upsert_conversation(ws, &conv)?;
                Some(Event::Conversations(vec![e.channel]))
            } else {
                None
            }
        }
        SlackEvent::ChannelDeleted(e) | SlackEvent::GroupDeleted(e) => {
            if let Some(mut conv) = store.conversation(ws, &e.channel)? {
                conv.is_archived = true;
                conv.is_member = false;
                store.upsert_conversation(ws, &conv)?;
                Some(Event::Conversations(vec![e.channel]))
            } else {
                None
            }
        }
        SlackEvent::UserChange(e)
        | SlackEvent::UserProfileChanged(e)
        | SlackEvent::UserHuddleChanged(e) => {
            store.upsert_user(ws, &e.user)?;
            Some(Event::UsersChanged(vec![e.user.id.clone()]))
        }
        SlackEvent::ChannelMarked(m)
        | SlackEvent::ImMarked(m)
        | SlackEvent::GroupMarked(m)
        | SlackEvent::MpimMarked(m) => {
            let unread = m.unread_count_display.or(m.dm_count);
            update_conversation_last_read(store, ws, &m.channel, m.ts.clone(), unread)?;
            Some(Event::ReadMarker {
                channel: m.channel,
                ts: m.ts,
            })
        }
        SlackEvent::ThreadMarked(m) => {
            if let Some(last_read) = m.subscription.last_read.as_ref()
                && let Some(mut root) = store
                    .message(ws, &m.subscription.channel, &m.subscription.thread_ts)?
                    .filter(|stored| !stored.deleted)
            {
                root.message.last_read = Some(last_read.clone());
                store.upsert_message(ws, &m.subscription.channel, &root.message)?;
            }
            Some(Event::ThreadReadMarker {
                channel: m.subscription.channel,
                thread_ts: m.subscription.thread_ts,
                last_read: m.subscription.last_read,
            })
        }
        SlackEvent::UserTyping(t) => Some(Event::Typing {
            channel: t.channel,
            user: t.user,
            thread_ts: t.thread_ts,
        }),
        SlackEvent::PresenceChange(p) => Some(Event::Presence {
            users: p.user_ids().cloned().collect(),
            presence: p.presence,
        }),
        SlackEvent::PrefChange(pc) => {
            if pc.name.is_empty() {
                None
            } else {
                let mut prefs = store.prefs(ws)?.unwrap_or_default();
                if !prefs.is_object() {
                    prefs = serde_json::Value::Object(serde_json::Map::new());
                }
                prefs[pc.name.as_str()] = pc.value;
                store.replace_prefs(ws, &prefs)?;
                Some(Event::SidebarChanged)
            }
        }
        _ => None,
    })
}

fn apply_dm_open(
    store: &mut Store,
    ws: &TeamId,
    channel: ChannelOrId,
    user: Option<UserId>,
    force_mpim: bool,
    force_im: bool,
) -> store::Result<Option<Event>> {
    let (mut conv, is_object) = match channel {
        ChannelOrId::Object(conv) => (*conv, true),
        ChannelOrId::Id(id) => match store.conversation(ws, &id)? {
            Some(conv) => (conv, false),
            None => return Ok(None),
        },
    };
    conv.is_open = true;
    if force_mpim {
        conv.is_mpim = true;
    } else if force_im && !conv.is_mpim {
        conv.is_im = true;
        if conv.user.is_none() {
            conv.user = user;
        }
    }
    let id = conv.id.clone();
    if is_object {
        store.merge_conversation(ws, &conv)?;
    } else {
        store.upsert_conversation(ws, &conv)?;
    }
    Ok(Some(Event::Conversations(vec![id])))
}

fn apply_message(store: &mut Store, ws: &TeamId, ev: MessageEvent) -> store::Result<Option<Event>> {
    let Some(channel) = ev.channel().cloned() else {
        return Ok(None);
    };
    match ev {
        MessageEvent::Message(m) => {
            store.upsert_message(ws, &channel, &m)?;
            let advances_channel_latest = m.thread_ts.as_ref().is_none_or(|t| t == &m.ts)
                || matches!(
                    m.subtype,
                    Some(
                        crate::types::MessageSubtype::ThreadBroadcast
                            | crate::types::MessageSubtype::ReplyBroadcast
                    )
                );
            if advances_channel_latest
                && !m.hidden
                && !m.is_ephemeral
                && let Some(mut conv) = store.conversation(ws, &channel)?
                && conv
                    .latest
                    .as_ref()
                    .is_none_or(|latest| &m.ts > latest.ts())
            {
                conv.latest = Some(crate::types::conversation::Latest::Message(m));
                store.upsert_conversation(ws, &conv)?;
            }
        }
        MessageEvent::Changed(mut c) => {
            if !preserve_stored_message_metadata(
                store,
                ws,
                &channel,
                &mut c.message,
                c.previous_message.as_deref(),
                false,
            )? {
                return Ok(None);
            }
            store.upsert_message(ws, &channel, &c.message)?;
        }
        MessageEvent::Deleted(d) => {
            let existing = store.message(ws, &channel, &d.deleted_ts)?;
            let already_deleted = existing.as_ref().is_some_and(|m| m.deleted);
            let parent_thread_ts = d
                .previous_message
                .as_deref()
                .and_then(|prev| prev.thread_ts.as_ref())
                .or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|stored| stored.message.thread_ts.as_ref())
                })
                .filter(|tts| *tts != &d.deleted_ts)
                .cloned();
            store.record_deletion(
                ws,
                &channel,
                &d.deleted_ts,
                d.event_ts.as_ref().or(d.ts.as_ref()),
                d.previous_message.as_deref(),
            )?;
            if !already_deleted
                && let Some(thread_ts) = parent_thread_ts
                && let Some(mut parent) = store
                    .message(ws, &channel, &thread_ts)?
                    .filter(|m| !m.deleted)
                && let Some(count) = parent.message.reply_count
            {
                let live_replies: Vec<Ts> = store
                    .thread_replies(ws, &channel, &thread_ts)?
                    .into_iter()
                    .filter(|r| {
                        !r.deleted && r.message.ts != thread_ts && r.message.ts != d.deleted_ts
                    })
                    .map(|r| r.message.ts)
                    .collect();
                let new_count = count.saturating_sub(1).max(live_replies.len() as u32);
                if new_count == 0 {
                    parent.message.reply_count = None;
                    parent.message.reply_users_count = None;
                    parent.message.reply_users.clear();
                    parent.message.latest_reply = None;
                } else {
                    parent.message.reply_count = Some(new_count);
                    if parent.message.latest_reply.as_ref() == Some(&d.deleted_ts) {
                        parent.message.latest_reply = live_replies.into_iter().max();
                    }
                }
                store.upsert_message(ws, &channel, &parent.message)?;
            }
        }
        MessageEvent::Replied(r) => match r.message {
            Some(mut root) => {
                if !preserve_stored_message_metadata(store, ws, &channel, &mut root, None, true)? {
                    return Ok(None);
                }
                store.upsert_message(ws, &channel, &root)?;
            }
            None => return Ok(None),
        },
    }
    Ok(Some(Event::StoreChanged { channel }))
}

/// Slack's `message_changed` and `message_replied` RTM envelopes frequently omit `reactions`,
/// `pinned_to`, `bot_profile`, and thread root metadata (`reply_count`, `reply_users_count`,
/// `reply_users`, `latest_reply`, `subscribed`, `last_read`) even when the stored message already
/// carries them. `message_replied` also omits the root's `files`, `attachments`, and `blocks`.
/// Preserve those fields when absent on the incoming partial payload.
///
/// Returns `Ok(false)` when the target message does not exist in `store` and lies below the
/// channel's newest stored channel-level row: updates for older messages outside the stored
/// contiguous span are dropped rather than inserted as disconnected islands (the next history
/// fetch carries them). Updates at or above the newest stored channel-level row (e.g. a bot
/// `chat.update` or unfurl whose initial `message` event was missed in a reconnect gap) are
/// allowed through as tail inserts.
fn preserve_stored_message_metadata(
    store: &Store,
    ws: &TeamId,
    channel: &ChannelId,
    incoming: &mut Message,
    previous: Option<&Message>,
    preserve_content: bool,
) -> store::Result<bool> {
    let Some(existing) = store.message(ws, channel, &incoming.ts)? else {
        return Ok(store
            .newest_channel_message(ws, channel)?
            .is_some_and(|newest| incoming.ts >= newest));
    };
    if existing.deleted {
        return Ok(true);
    }
    if preserve_content {
        if incoming.files.is_empty() && !existing.message.files.is_empty() {
            incoming.files = existing.message.files;
        }
        if incoming.attachments.is_empty() && !existing.message.attachments.is_empty() {
            incoming.attachments = existing.message.attachments;
        }
        if incoming.blocks.is_empty() && !existing.message.blocks.is_empty() {
            incoming.blocks = existing.message.blocks;
        }
    }
    if incoming.reactions.is_empty() && !existing.message.reactions.is_empty() {
        incoming.reactions = existing.message.reactions;
    }
    if incoming.pinned_to.is_empty() && !existing.message.pinned_to.is_empty() {
        incoming.pinned_to = existing.message.pinned_to;
    }
    if incoming.bot_profile.is_none() {
        incoming.bot_profile = existing.message.bot_profile;
    }
    // When Slack clears thread metadata after the last reply is deleted, `previous_message`
    // carried `reply_count: Some(_)` while the new `message` explicitly omits it: do not
    // resurrect stale thread counts from SQLite.
    let cleared_thread_metadata =
        previous.is_some_and(|prev| prev.reply_count.is_some() && incoming.reply_count.is_none());
    if !cleared_thread_metadata {
        if incoming.reply_count.is_none() {
            incoming.reply_count = existing.message.reply_count;
        }
        if incoming.reply_users_count.is_none() {
            incoming.reply_users_count = existing.message.reply_users_count;
        }
        if incoming.reply_users.is_empty() && !existing.message.reply_users.is_empty() {
            incoming.reply_users = existing.message.reply_users;
        }
        if incoming.latest_reply.is_none() {
            incoming.latest_reply = existing.message.latest_reply;
        }
    }
    if incoming.subscribed.is_none() {
        incoming.subscribed = existing.message.subscribed;
    }
    if incoming.last_read.is_none() {
        incoming.last_read = existing.message.last_read;
    }
    if incoming.edited.is_none() {
        incoming.edited = existing.message.edited;
    }
    Ok(true)
}

/// Pins live on the stored message's `pinned_to` list. Pins for files or messages not yet in the
/// store are ignored; the next history fetch carries them.
fn apply_pin(
    store: &mut Store,
    ws: &TeamId,
    ev: &PinEvent,
    added: bool,
) -> store::Result<Option<Event>> {
    let channel = ev.channel_id.clone().or_else(|| {
        ev.item
            .get("channel")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ChannelId::from)
    });
    let ts = ev
        .item
        .get("message")
        .and_then(|m| m.get("ts"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(Ts::from);
    let (Some(channel), Some(ts)) = (channel, ts) else {
        return Ok(None);
    };
    let Some(current) = store.message(ws, &channel, &ts)?.filter(|m| !m.deleted) else {
        return Ok(None);
    };
    let mut message = current.message;
    if added {
        if !message.pinned_to.contains(&channel) {
            message.pinned_to.push(channel.clone());
        }
    } else {
        message.pinned_to.retain(|c| c != &channel);
    }
    store.upsert_message(ws, &channel, &message)?;
    Ok(Some(Event::StoreChanged { channel }))
}

/// Reactions live on the stored message: the current state is re-written with the reaction
/// toggled. Reactions on messages not in the store (or on files) are dropped; the next history
/// fetch carries them.
fn apply_reaction(
    store: &mut Store,
    ws: &TeamId,
    ev: &ReactionEvent,
    added: bool,
) -> store::Result<Option<Event>> {
    let (Some(channel), Some(ts)) = (&ev.item.channel, &ev.item.ts) else {
        return Ok(None);
    };
    let current = store.message(ws, channel, ts)?;
    let Some(current) = current.filter(|m| !m.deleted) else {
        return Ok(None);
    };
    let mut message = current.message;
    toggle_reaction(&mut message.reactions, &ev.reaction, &ev.user, added);
    store.upsert_message(ws, channel, &message)?;
    Ok(Some(Event::StoreChanged {
        channel: ChannelId::clone(channel),
    }))
}

fn toggle_reaction(reactions: &mut Vec<Reaction>, name: &str, user: &UserId, added: bool) {
    let index = reactions.iter().position(|r| r.name == name);
    match (index, added) {
        (Some(i), true) => {
            let r = &mut reactions[i];
            if !r.users.contains(user) {
                r.users.push(user.clone());
                r.count += 1;
            }
        }
        (Some(i), false) => {
            let r = &mut reactions[i];
            r.users.retain(|u| u != user);
            // `users` may be truncated on busy messages, so the count drops regardless.
            r.count = r.count.saturating_sub(1);
            if r.count == 0 {
                reactions.remove(i);
            }
        }
        (None, true) => reactions.push(Reaction {
            name: name.to_owned(),
            count: 1,
            users: vec![user.clone()],
        }),
        (None, false) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Ts;

    fn ws() -> TeamId {
        TeamId::from("T1")
    }

    fn c1() -> ChannelId {
        ChannelId::from("C1")
    }

    fn event(json: &str) -> SlackEvent {
        serde_json::from_str(json).unwrap()
    }

    fn history(store: &Store) -> Vec<store::StoredMessage> {
        store.channel_history(&ws(), &c1(), None, 50).unwrap()
    }

    const HELLO: &str = r#"{"type":"message","channel":"C1","user":"U1","text":"hello",
        "ts":"1700000000.000100"}"#;

    #[test]
    fn inbound_message_lands_in_store_and_emits_store_changed() {
        let mut store = Store::open_in_memory().unwrap();
        let out = apply_event(&mut store, &ws(), event(HELLO));
        assert_eq!(out, Some(Event::StoreChanged { channel: c1() }));
        let stored = history(&store);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].message.text, "hello");
    }

    #[test]
    fn unknown_subtype_is_kept_and_unknown_event_is_ignored() {
        let mut store = Store::open_in_memory().unwrap();
        let out = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"brand_new","channel":"C1","text":"x","ts":"1.1"}"#,
            ),
        );
        assert_eq!(out, Some(Event::StoreChanged { channel: c1() }));
        assert_eq!(history(&store).len(), 1);
        assert_eq!(
            apply_event(&mut store, &ws(), event(r#"{"type":"brand_new_event"}"#)),
            None
        );
    }

    #[test]
    fn edit_and_delete_go_through_the_revision_log() {
        let mut store = Store::open_in_memory().unwrap();
        apply_event(&mut store, &ws(), event(HELLO));
        let changed = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_changed","channel":"C1","ts":"1700000005.0",
                    "message":{"user":"U1","text":"hello there","ts":"1700000000.000100",
                               "edited":{"user":"U1","ts":"1700000005.0"}}}"#,
            ),
        );
        assert_eq!(changed, Some(Event::StoreChanged { channel: c1() }));
        assert_eq!(history(&store)[0].message.text, "hello there");

        let deleted = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_deleted","channel":"C1",
                    "ts":"1700000009.0","deleted_ts":"1700000000.000100"}"#,
            ),
        );
        assert_eq!(deleted, Some(Event::StoreChanged { channel: c1() }));
        let stored = history(&store);
        assert!(stored[0].deleted);
        assert_eq!(
            stored[0].message.text, "hello there",
            "history never disappears"
        );
        let revisions = store
            .revisions(&ws(), &c1(), &Ts::from("1700000000.000100"))
            .unwrap();
        assert_eq!(revisions.len(), 3);
    }

    #[test]
    fn reactions_toggle_on_the_stored_message() {
        let mut store = Store::open_in_memory().unwrap();
        apply_event(&mut store, &ws(), event(HELLO));
        let reaction = |kind: &str, user: &str| {
            event(&format!(
                r#"{{"type":"{kind}","user":"{user}","reaction":"eyes",
                    "item":{{"type":"message","channel":"C1","ts":"1700000000.000100"}}}}"#
            ))
        };
        let out = apply_event(&mut store, &ws(), reaction("reaction_added", "U2"));
        assert_eq!(out, Some(Event::StoreChanged { channel: c1() }));
        apply_event(&mut store, &ws(), reaction("reaction_added", "U3"));
        let r = &history(&store)[0].message.reactions;
        assert_eq!(
            (r[0].name.as_str(), r[0].count, r[0].users.len()),
            ("eyes", 2, 2)
        );

        apply_event(&mut store, &ws(), reaction("reaction_removed", "U2"));
        apply_event(&mut store, &ws(), reaction("reaction_removed", "U3"));
        assert!(history(&store)[0].message.reactions.is_empty());

        // Unknown message: nothing to update.
        let stray = event(
            r#"{"type":"reaction_added","user":"U2","reaction":"eyes",
                "item":{"type":"message","channel":"C1","ts":"9.9"}}"#,
        );
        assert_eq!(apply_event(&mut store, &ws(), stray), None);
    }

    #[test]
    fn conversation_and_ephemeral_events() {
        let mut store = Store::open_in_memory().unwrap();
        let created = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"channel_created","channel":{"id":"C9","name":"new","is_channel":true}}"#,
            ),
        );
        assert_eq!(
            created,
            Some(Event::Conversations(vec![ChannelId::from("C9")]))
        );
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"channel_marked","channel":"C1","ts":"1.5"}"#)
            ),
            Some(Event::ReadMarker {
                channel: c1(),
                ts: Ts::from("1.5")
            })
        );
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"thread_marked","subscription":{"channel":"C1","thread_ts":"1.0","last_read":"1.9","active":true}}"#
                )
            ),
            Some(Event::ThreadReadMarker {
                channel: c1(),
                thread_ts: Ts::from("1.0"),
                last_read: Some(Ts::from("1.9")),
            })
        );
        assert_eq!(
            apply_event(&mut store, &ws(), event(r#"{"type":"hello"}"#)),
            None
        );
    }

    #[test]
    fn im_marked_persists_last_read_and_unread_count() {
        let mut store = Store::open_in_memory().unwrap();
        let dm = crate::types::Conversation {
            id: ChannelId::from("D1"),
            is_im: true,
            last_read: Some(Ts::from("1.0")),
            unread_count_display: Some(3),
            ..Default::default()
        };
        store.upsert_conversation(&ws(), &dm).unwrap();
        let ev = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"im_marked","channel":"D1","ts":"1.5","dm_count":0}"#),
        );
        assert_eq!(
            ev,
            Some(Event::ReadMarker {
                channel: ChannelId::from("D1"),
                ts: Ts::from("1.5"),
            })
        );
        let stored = store
            .conversation(&ws(), &ChannelId::from("D1"))
            .unwrap()
            .unwrap();
        assert_eq!(stored.last_read, Some(Ts::from("1.5")));
        assert_eq!(stored.unread_count_display, Some(0));
    }

    #[test]
    fn replied_and_missing_channel_message_events() {
        let mut store = Store::open_in_memory().unwrap();
        // Missing channel is ignored.
        let orphan = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"message","user":"U1","text":"orphan","ts":"1.0"}"#),
        );
        assert_eq!(orphan, None);

        // `message_replied` and `message_changed` on a message NOT in the store must NOT insert
        // a disconnected far-back island row; they return `None`.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"message","subtype":"message_replied","channel":"C1",
                        "message":{"user":"U1","text":"old root","ts":"10.0","reply_count":2}}"#,
                ),
            ),
            None
        );
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"message","subtype":"message_changed","channel":"C1",
                        "message":{"user":"U1","text":"old edit","ts":"10.0"}}"#,
                ),
            ),
            None
        );
        assert!(
            history(&store).is_empty(),
            "updates for absent messages must never insert disconnected rows"
        );

        // Once the root IS in the store, `message_replied` updates it in place.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","channel":"C1","user":"U1","text":"thread root","ts":"10.0"}"#,
            ),
        );
        let replied = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_replied","channel":"C1",
                    "message":{"user":"U1","text":"thread root","ts":"10.0","reply_count":2}}"#,
            ),
        );
        assert_eq!(replied, Some(Event::StoreChanged { channel: c1() }));
        assert_eq!(history(&store)[0].message.text, "thread root");
        assert_eq!(history(&store)[0].message.reply_count, Some(2));

        // `message_replied` without `message` payload is a no-op.
        let empty_replied = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"message","subtype":"message_replied","channel":"C1"}"#),
        );
        assert_eq!(empty_replied, None);

        // Tail vs below-tail inserts when the target message was missed in a reconnect gap:
        // newest stored channel-level row is `10.0`.
        // - Below `10.0` (`5.0`): dropped for both `message_changed` and `message_replied`.
        // - At or above `10.0` (`15.0`, `16.0`): inserted for both `message_changed` and
        //   `message_replied`.
        let cases = [
            (
                "changed below tail dropped",
                r#"{"type":"message","subtype":"message_changed","channel":"C1",
                    "message":{"user":"U1","text":"old edit","ts":"5.0"}}"#,
                "5.0",
                false,
            ),
            (
                "replied below tail dropped",
                r#"{"type":"message","subtype":"message_replied","channel":"C1",
                    "message":{"user":"U1","text":"old root","ts":"6.0","reply_count":1}}"#,
                "6.0",
                false,
            ),
            (
                "changed at/above tail inserted",
                r#"{"type":"message","subtype":"message_changed","channel":"C1",
                    "message":{"user":"U1","text":"bot update","ts":"15.0"}}"#,
                "15.0",
                true,
            ),
            (
                "replied at/above tail inserted",
                r#"{"type":"message","subtype":"message_replied","channel":"C1",
                    "message":{"user":"U1","text":"fresh root","ts":"16.0","reply_count":1}}"#,
                "16.0",
                true,
            ),
        ];
        for (label, payload, ts, should_insert) in cases {
            let out = apply_event(&mut store, &ws(), event(payload));
            assert_eq!(
                out.is_some(),
                should_insert,
                "{label}: unexpected event emission"
            );
            assert_eq!(
                store
                    .message(&ws(), &c1(), &Ts::from(ts))
                    .unwrap()
                    .is_some(),
                should_insert,
                "{label}: unexpected store presence"
            );
        }
    }

    #[test]
    fn deleted_with_previous_message_on_unseen_row_preserves_text() {
        let mut store = Store::open_in_memory().unwrap();
        let out = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_deleted","channel":"C1",
                    "deleted_ts":"20.0","event_ts":"21.0",
                    "previous_message":{"user":"U1","text":"vanished before sync","ts":"20.0"}}"#,
            ),
        );
        assert_eq!(out, Some(Event::StoreChanged { channel: c1() }));
        let stored = history(&store);
        assert_eq!(stored.len(), 1);
        assert!(stored[0].deleted);
        assert_eq!(stored[0].message.text, "vanished before sync");
    }

    #[test]
    fn reaction_edge_cases_deleted_duplicate_and_truncated_users() {
        let mut store = Store::open_in_memory().unwrap();
        // Seed a message with a reaction whose `users` list is truncated (count 3, only U1 listed).
        store
            .upsert_message(
                &ws(),
                &c1(),
                &crate::types::Message {
                    ts: Ts::from("30.0"),
                    text: "popular".into(),
                    reactions: vec![Reaction {
                        name: "fire".into(),
                        count: 3,
                        users: vec![UserId::from("U1")],
                    }],
                    ..Default::default()
                },
            )
            .unwrap();

        // Duplicate `reaction_added` from U1 does not bump count or duplicate user.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"reaction_added","user":"U1","reaction":"fire",
                    "item":{"type":"message","channel":"C1","ts":"30.0"}}"#,
            ),
        );
        let r = &history(&store)[0].message.reactions[0];
        assert_eq!((r.count, r.users.len()), (3, 1));

        // `reaction_removed` for U99 (absent from truncated `users`) still decrements count.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"reaction_removed","user":"U99","reaction":"fire",
                    "item":{"type":"message","channel":"C1","ts":"30.0"}}"#,
            ),
        );
        let r = &history(&store)[0].message.reactions[0];
        assert_eq!((r.count, r.users.len()), (2, 1));

        // Delete the message; subsequent reactions on a deleted message return None.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_deleted","channel":"C1",
                    "deleted_ts":"30.0","ts":"31.0"}"#,
            ),
        );
        let on_deleted = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"reaction_added","user":"U2","reaction":"eyes",
                    "item":{"type":"message","channel":"C1","ts":"30.0"}}"#,
            ),
        );
        assert_eq!(on_deleted, None);
    }

    #[test]
    fn channel_user_marked_typing_and_presence_events_reduce_cleanly() {
        let mut store = Store::open_in_memory().unwrap();

        for json in [
            r#"{"type":"channel_joined","channel":{"id":"C2","name":"ops","is_channel":true,"is_member":true}}"#,
            r#"{"type":"channel_rename","channel":{"id":"C2","name":"ops-renamed","is_channel":true}}"#,
            r#"{"type":"group_rename","channel":{"id":"G2","name":"secret-renamed","is_group":true}}"#,
        ] {
            let ev = apply_event(&mut store, &ws(), event(json));
            assert!(matches!(ev, Some(Event::Conversations(ref ids)) if ids.len() == 1));
        }
        assert_eq!(
            store
                .conversation(&ws(), &ChannelId::from("C2"))
                .unwrap()
                .unwrap()
                .name
                .as_deref(),
            Some("ops-renamed")
        );

        let user_ev = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"user_change","user":{"id":"U7","name":"alice"}}"#),
        );
        assert_eq!(user_ev, Some(Event::UsersChanged(vec![UserId::from("U7")])));
        assert!(
            store
                .users(&ws())
                .unwrap()
                .iter()
                .any(|u| u.id == UserId::from("U7"))
        );

        // Seed G2 and MPIM G3 so group_marked / mpim_marked update last_read & unread_count_display.
        for id in ["G2", "G3"] {
            store
                .upsert_conversation(
                    &ws(),
                    &crate::types::Conversation {
                        id: ChannelId::from(id),
                        is_group: id == "G2",
                        is_mpim: id == "G3",
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"group_marked","channel":"G2","ts":"5.5","unread_count_display":1}"#
                )
            ),
            Some(Event::ReadMarker {
                channel: ChannelId::from("G2"),
                ts: Ts::from("5.5"),
            })
        );
        assert_eq!(
            store
                .conversation(&ws(), &ChannelId::from("G2"))
                .unwrap()
                .unwrap()
                .unread_count_display,
            Some(1)
        );
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"mpim_marked","channel":"G3","ts":"6.6","dm_count":0}"#)
            ),
            Some(Event::ReadMarker {
                channel: ChannelId::from("G3"),
                ts: Ts::from("6.6"),
            })
        );
        assert_eq!(
            store
                .conversation(&ws(), &ChannelId::from("G3"))
                .unwrap()
                .unwrap()
                .unread_count_display,
            Some(0)
        );

        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"user_typing","channel":"C1","user":"U2","thread_ts":"1.0"}"#)
            ),
            Some(Event::Typing {
                channel: c1(),
                user: UserId::from("U2"),
                thread_ts: Some(Ts::from("1.0")),
            })
        );
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"presence_change","users":["U2","U3"],"presence":"active"}"#)
            ),
            Some(Event::Presence {
                users: vec![UserId::from("U2"), UserId::from("U3")],
                presence: crate::types::Presence::Active,
            })
        );
    }

    #[test]
    fn channel_and_group_rename_preserve_existing_conversation_metadata() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let existing = crate::types::Conversation {
            id: ChannelId::from("C2"),
            name: Some("ops".into()),
            is_channel: true,
            is_member: true,
            topic: Some(crate::types::TopicPurpose {
                value: "On-call rotation".into(),
                ..Default::default()
            }),
            purpose: Some(crate::types::TopicPurpose {
                value: "Incident response".into(),
                ..Default::default()
            }),
            last_read: Some(Ts::from("1700.5")),
            properties: Some(crate::types::ConversationProperties {
                canvas: Some(crate::types::ChannelCanvas {
                    file_id: Some(crate::types::FileId::from("FCANV")),
                    is_empty: false,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        store.upsert_conversation(&ws(), &existing).expect("seed");

        // Partial Slack `channel_rename` payload omits `is_member`, `topic`, `purpose`, `last_read`, `properties`.
        let ev = apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"channel_rename","channel":{"id":"C2","name":"ops-v2","is_channel":true}}"#,
            ),
        );
        assert_eq!(ev, Some(Event::Conversations(vec![ChannelId::from("C2")])));

        let stored = store
            .conversation(&ws(), &ChannelId::from("C2"))
            .expect("query")
            .expect("row");
        assert_eq!(stored.name.as_deref(), Some("ops-v2"));
        assert!(stored.is_member, "rename must preserve is_member");
        assert_eq!(
            stored.topic.as_ref().map(|t| t.value.as_str()),
            Some("On-call rotation")
        );
        assert_eq!(
            stored.purpose.as_ref().map(|p| p.value.as_str()),
            Some("Incident response")
        );
        assert_eq!(stored.last_read, Some(Ts::from("1700.5")));
        assert_eq!(
            stored
                .properties
                .as_ref()
                .and_then(|p| p.canvas.as_ref())
                .and_then(|c| c.file_id.as_ref())
                .map(|id| id.as_str()),
            Some("FCANV")
        );
    }

    #[test]
    fn message_changed_and_replied_preserve_reactions_pins_and_bot_profile() {
        let mut store = Store::open_in_memory().unwrap();
        let initial = event(
            r#"{
                "type": "message",
                "channel": "C1",
                "ts": "1700000000.000100",
                "text": "deploy started",
                "bot_id": "B1",
                "bot_profile": {"id": "B1", "name": "DeployBot"},
                "reactions": [{"name": "rocket", "count": 1, "users": ["U1"]}],
                "pinned_to": ["C1"]
            }"#,
        );
        assert_eq!(
            apply_event(&mut store, &ws(), initial),
            Some(Event::StoreChanged { channel: c1() })
        );

        // Partial `message_changed` omits `reactions`, `pinned_to`, and `bot_profile`.
        let changed = event(
            r#"{
                "type": "message",
                "subtype": "message_changed",
                "channel": "C1",
                "message": {
                    "ts": "1700000000.000100",
                    "text": "deploy succeeded",
                    "bot_id": "B1"
                }
            }"#,
        );
        assert_eq!(
            apply_event(&mut store, &ws(), changed),
            Some(Event::StoreChanged { channel: c1() })
        );
        let after_edit = store
            .message(&ws(), &c1(), &Ts::from("1700000000.000100"))
            .unwrap()
            .unwrap();
        assert_eq!(after_edit.message.text, "deploy succeeded");
        assert_eq!(after_edit.message.reactions.len(), 1);
        assert_eq!(after_edit.message.reactions[0].name, "rocket");
        assert_eq!(after_edit.message.pinned_to, vec![c1()]);
        assert_eq!(
            after_edit
                .message
                .bot_profile
                .as_ref()
                .map(|p| p.name.as_str()),
            Some("DeployBot")
        );

        // Partial `message_replied` also omits `reactions`, `pinned_to`, and `bot_profile`.
        let replied = event(
            r#"{
                "type": "message",
                "subtype": "message_replied",
                "channel": "C1",
                "message": {
                    "ts": "1700000000.000100",
                    "text": "deploy succeeded",
                    "bot_id": "B1",
                    "reply_count": 1
                }
            }"#,
        );
        assert_eq!(
            apply_event(&mut store, &ws(), replied),
            Some(Event::StoreChanged { channel: c1() })
        );
        let after_reply = store
            .message(&ws(), &c1(), &Ts::from("1700000000.000100"))
            .unwrap()
            .unwrap();
        assert_eq!(after_reply.message.reply_count, Some(1));
        assert_eq!(after_reply.message.reactions.len(), 1);
        assert_eq!(after_reply.message.pinned_to, vec![c1()]);
        assert_eq!(
            after_reply
                .message
                .bot_profile
                .as_ref()
                .map(|p| p.name.as_str()),
            Some("DeployBot")
        );
    }

    #[test]
    fn channel_left_channel_deleted_and_pin_events_update_store() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_conversation(
                &ws(),
                &crate::types::Conversation {
                    id: c1(),
                    name: Some("secret-ops".into()),
                    is_private: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        apply_event(&mut store, &ws(), event(HELLO));

        // Pin added then removed updates `pinned_to`.
        let pin_add = event(
            r#"{
                "type": "pin_added",
                "channel_id": "C1",
                "item": {"type": "message", "channel": "C1", "message": {"ts": "1700000000.000100"}}
            }"#,
        );
        assert_eq!(
            apply_event(&mut store, &ws(), pin_add),
            Some(Event::StoreChanged { channel: c1() })
        );
        let pinned = store
            .message(&ws(), &c1(), &Ts::from("1700000000.000100"))
            .unwrap()
            .unwrap();
        assert_eq!(pinned.message.pinned_to, vec![c1()]);

        let pin_rm = event(
            r#"{
                "type": "pin_removed",
                "channel_id": "C1",
                "item": {"type": "message", "channel": "C1", "message": {"ts": "1700000000.000100"}}
            }"#,
        );
        assert_eq!(
            apply_event(&mut store, &ws(), pin_rm),
            Some(Event::StoreChanged { channel: c1() })
        );
        let unpinned = store
            .message(&ws(), &c1(), &Ts::from("1700000000.000100"))
            .unwrap()
            .unwrap();
        assert!(unpinned.message.pinned_to.is_empty());

        // A pin whose channel arrives only inside its item still lands on the message.
        let item_only = event(
            r#"{"type":"pin_added","item":{"type":"message","channel":"C1",
                "message":{"ts":"1700000000.000100"}}}"#,
        );
        assert_eq!(
            apply_event(&mut store, &ws(), item_only),
            Some(Event::StoreChanged { channel: c1() })
        );
        let pinned = store
            .message(&ws(), &c1(), &Ts::from("1700000000.000100"))
            .unwrap()
            .unwrap();
        assert_eq!(pinned.message.pinned_to, [c1()]);

        // `channel_left` clears `is_member` directly without dropping metadata.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"channel_left","channel":"C1"}"#)
            ),
            Some(Event::Conversations(vec![c1()]))
        );
        let after_left = store.conversation(&ws(), &c1()).unwrap().unwrap();
        assert!(!after_left.is_member);
        assert!(!after_left.is_archived);
        assert_eq!(after_left.name.as_deref(), Some("secret-ops"));

        // `channel_deleted` marks archived and non-member.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"channel_deleted","channel":"C1"}"#)
            ),
            Some(Event::Conversations(vec![c1()]))
        );
        let after_del = store.conversation(&ws(), &c1()).unwrap().unwrap();
        assert!(!after_del.is_member);
        assert!(after_del.is_archived);
    }

    #[test]
    fn update_conversation_last_read_monotonic_never_rewinds() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_conversation(
                &ws(),
                &crate::types::Conversation {
                    id: c1(),
                    last_read: Some(Ts::from("1700000010.000000")),
                    ..Default::default()
                },
            )
            .unwrap();

        // Older outbound `conversations.mark` completion must not rewind `last_read`.
        update_conversation_last_read_monotonic(
            &mut store,
            &ws(),
            &c1(),
            Ts::from("1700000005.000000"),
        )
        .unwrap();
        assert_eq!(
            store.conversation(&ws(), &c1()).unwrap().unwrap().last_read,
            Some(Ts::from("1700000010.000000"))
        );

        // Newer `ts` advances normally.
        update_conversation_last_read_monotonic(
            &mut store,
            &ws(),
            &c1(),
            Ts::from("1700000020.000000"),
        )
        .unwrap();
        assert_eq!(
            store.conversation(&ws(), &c1()).unwrap().unwrap().last_read,
            Some(Ts::from("1700000020.000000"))
        );

        // Authoritative RTM `channel_marked` (mark unread) may still move `last_read` backward.
        update_conversation_last_read(
            &mut store,
            &ws(),
            &c1(),
            Ts::from("1700000005.000000"),
            Some(3),
        )
        .unwrap();
        let conv = store.conversation(&ws(), &c1()).unwrap().unwrap();
        assert_eq!(conv.last_read, Some(Ts::from("1700000005.000000")));
        assert_eq!(conv.unread_count_display, Some(3));
    }

    #[test]
    fn dm_and_mpim_lifecycle_events_update_store() {
        let mut store = Store::open_in_memory().unwrap();
        let g = ChannelId::from("G_MPIM");
        let d = ChannelId::from("D_IM");

        // `mpim_open` with a full object merges as open MPIM.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"mpim_open","channel":{"id":"G_MPIM","name":"mpdm-a--b-1","is_mpim":true}}"#
                )
            ),
            Some(Event::Conversations(vec![g.clone()]))
        );
        let stored_g = store.conversation(&ws(), &g).unwrap().unwrap();
        assert!(stored_g.is_mpim);
        assert!(stored_g.is_open);

        // `mpim_close` flips `is_open` off.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"mpim_close","channel":"G_MPIM"}"#)
            ),
            Some(Event::Conversations(vec![g.clone()]))
        );
        assert!(!store.conversation(&ws(), &g).unwrap().unwrap().is_open);

        // `mpim_open` with a bare id reopens the stored row.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"mpim_open","channel":"G_MPIM"}"#)
            ),
            Some(Event::Conversations(vec![g.clone()]))
        );
        assert!(store.conversation(&ws(), &g).unwrap().unwrap().is_open);

        // `im_created` with object stores open IM and carries fallback `user`.
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(r#"{"type":"im_created","user":"U2","channel":{"id":"D_IM","is_im":true}}"#)
            ),
            Some(Event::Conversations(vec![d.clone()]))
        );
        let stored_d = store.conversation(&ws(), &d).unwrap().unwrap();
        assert!(stored_d.is_im);
        assert!(stored_d.is_open);
        assert_eq!(stored_d.user, Some(UserId::from("U2")));

        // `mpim_joined` and `group_joined` merge group DM objects.
        let g2 = ChannelId::from("G_JOINED");
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"group_joined","channel":{"id":"G_JOINED","name":"mpdm-a--c-1","is_mpim":true}}"#
                )
            ),
            Some(Event::Conversations(vec![g2.clone()]))
        );
        assert!(store.conversation(&ws(), &g2).unwrap().unwrap().is_mpim);

        let g3 = ChannelId::from("C_MPIM_JOINED");
        assert_eq!(
            apply_event(
                &mut store,
                &ws(),
                event(
                    r#"{"type":"mpim_joined","channel":{"id":"C_MPIM_JOINED","name":"mpdm-a--d-1"}}"#
                )
            ),
            Some(Event::Conversations(vec![g3.clone()]))
        );
        let stored_g3 = store.conversation(&ws(), &g3).unwrap().unwrap();
        assert!(stored_g3.is_mpim);
        assert!(stored_g3.is_open);

        // Every close and reopen Slack sends by bare id flips `is_open`: the sidebar lists a DM
        // only while it is open.
        for (frame, id, open) in [
            ("group_close", &g2, false),
            ("group_open", &g2, true),
            ("im_close", &d, false),
            ("im_open", &d, true),
        ] {
            let json = format!(r#"{{"type":"{frame}","channel":"{id}"}}"#);
            assert_eq!(
                apply_event(&mut store, &ws(), event(&json)),
                Some(Event::Conversations(vec![id.clone()])),
                "{frame}"
            );
            let stored = store.conversation(&ws(), id).unwrap().unwrap();
            assert_eq!(stored.is_open, open, "{frame}");
        }

        // Opening never turns a private channel or a group DM into a 1:1 DM.
        let private = ChannelId::from("C_PRIV");
        store
            .upsert_conversation(
                &ws(),
                &crate::types::Conversation {
                    id: private.clone(),
                    name: Some("secret".into()),
                    is_channel: true,
                    is_private: true,
                    ..Default::default()
                },
            )
            .unwrap();
        for (frame, id) in [("group_open", &private), ("im_open", &g)] {
            let json = format!(r#"{{"type":"{frame}","channel":"{id}"}}"#);
            apply_event(&mut store, &ws(), event(&json));
            let stored = store.conversation(&ws(), id).unwrap().unwrap();
            assert!(stored.is_open && !stored.is_im, "{frame} on {id}");
        }
    }

    /// A channel's latest message (its sidebar preview and order) moves with top-level messages
    /// and replies also sent to the channel, never with a reply kept in its thread.
    #[test]
    fn only_top_level_messages_and_broadcast_replies_become_the_channels_latest() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_conversation(
                &ws(),
                &crate::types::Conversation {
                    id: c1(),
                    name: Some("general".into()),
                    is_channel: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let latest = |store: &Store| {
            let conv = store.conversation(&ws(), &c1()).unwrap().unwrap();
            conv.latest.map(|latest| latest.ts().as_str().to_owned())
        };
        for (frame, expected) in [
            (
                r#"{"type":"message","channel":"C1","user":"U1","text":"root","ts":"1700000000.000100"}"#,
                "1700000000.000100",
            ),
            (
                r#"{"type":"message","channel":"C1","user":"U2","text":"reply","ts":"1700000001.000100","thread_ts":"1700000000.000100"}"#,
                "1700000000.000100",
            ),
            (
                r#"{"type":"message","subtype":"thread_broadcast","channel":"C1","user":"U2","text":"also","ts":"1700000002.000100","thread_ts":"1700000000.000100"}"#,
                "1700000002.000100",
            ),
        ] {
            apply_event(&mut store, &ws(), event(frame));
            assert_eq!(latest(&store).as_deref(), Some(expected), "{frame}");
        }
    }

    #[test]
    fn message_changed_and_replied_preserve_thread_root_metadata_and_dm_count_updates() {
        let mut store = Store::open_in_memory().expect("store");
        let ch = ChannelId::from("C1");
        let root_ts = Ts::from("1700000001.000100");
        let mut root = Message {
            ts: root_ts.clone(),
            text: "thread root".into(),
            reply_count: Some(3),
            reply_users_count: Some(2),
            reply_users: vec![UserId::from("U1"), UserId::from("U2")],
            latest_reply: Some(Ts::from("1700000005.000100")),
            subscribed: Some(true),
            last_read: Some(Ts::from("1700000005.000100")),
            ..Default::default()
        };
        store.upsert_message(&ws(), &ch, &root).expect("seed root");

        // Partial `message_changed` omitting thread fields must preserve them.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_changed","channel":"C1",
                    "message":{"ts":"1700000001.000100","text":"thread root edited",
                               "edited":{"user":"U1","ts":"1700000006.000100"}}}"#,
            ),
        );
        let after_edit = store
            .message(&ws(), &ch, &root_ts)
            .expect("read")
            .expect("present")
            .message;
        assert_eq!(after_edit.text, "thread root edited");
        assert_eq!(after_edit.reply_count, Some(3));
        assert_eq!(after_edit.reply_users_count, Some(2));
        assert_eq!(after_edit.reply_users.len(), 2);
        assert_eq!(after_edit.latest_reply, Some(Ts::from("1700000005.000100")));
        assert_eq!(after_edit.subscribed, Some(true));
        assert_eq!(after_edit.last_read, Some(Ts::from("1700000005.000100")));

        // Partial `message_replied` updating reply_count but omitting subscribed/last_read must preserve them.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_replied","channel":"C1",
                    "message":{"ts":"1700000001.000100","text":"thread root edited",
                               "reply_count":4,"latest_reply":"1700000009.000100"}}"#,
            ),
        );
        let after_reply = store
            .message(&ws(), &ch, &root_ts)
            .expect("read")
            .expect("present")
            .message;
        assert_eq!(after_reply.reply_count, Some(4));
        assert_eq!(after_reply.subscribed, Some(true));
        assert_eq!(after_reply.last_read, Some(Ts::from("1700000005.000100")));

        // Non-zero `dm_count` on `im_marked` updates `unread_count_display`.
        let dm = ChannelId::from("D1");
        root.ts = Ts::from("1700000010.000100");
        let conv = crate::types::Conversation {
            id: dm.clone(),
            is_im: true,
            unread_count_display: Some(0),
            latest: Some(crate::types::conversation::Latest::Message(Box::new(root))),
            ..Default::default()
        };
        store.upsert_conversation(&ws(), &conv).expect("seed dm");
        apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"im_marked","channel":"D1","ts":"1700000005.000100","dm_count":2}"#),
        );
        let marked = store
            .conversation(&ws(), &dm)
            .expect("read dm")
            .expect("dm");
        assert_eq!(marked.unread_count_display, Some(2));

        // Monotonic mark reaching `latest.ts` clears stale `unread_count_display` to 0.
        update_conversation_last_read_monotonic(
            &mut store,
            &ws(),
            &dm,
            Ts::from("1700000010.000100"),
        )
        .expect("monotonic mark");
        let caught_up = store
            .conversation(&ws(), &dm)
            .expect("read dm")
            .expect("dm");
        assert_eq!(caught_up.unread_count_display, Some(0));
    }

    #[test]
    fn message_replied_preserves_files_attachments_blocks_and_read_markers_stay_consistent() {
        use crate::types::{Attachment, Block, File, FileId};

        let mut store = Store::open_in_memory().expect("store");
        let ch = ChannelId::from("C1");
        let root_ts = Ts::from("1700000100.000100");
        let root = Message {
            ts: root_ts.clone(),
            text: "root with rich content".into(),
            files: vec![File {
                id: FileId::from("F1"),
                name: Some("spec.pdf".into()),
                ..Default::default()
            }],
            attachments: vec![Attachment {
                title: Some("Link preview".into()),
                ..Default::default()
            }],
            blocks: vec![
                serde_json::from_value::<Block>(serde_json::json!({"type": "divider"}))
                    .expect("block"),
            ],
            ..Default::default()
        };
        // Reactions, pins and repliers too, which a newer copy below replaces.
        let stale: Message = serde_json::from_value(serde_json::json!({
            "ts": "1700000100.000100",
            "reactions": [{"name": "eyes", "count": 1, "users": ["U1"]}],
            "pinned_to": ["C1"],
            "reply_users": ["U2"]
        }))
        .expect("stale fields");
        let root = Message {
            reactions: stale.reactions,
            pinned_to: stale.pinned_to,
            reply_users: stale.reply_users,
            ..root
        };
        store.upsert_message(&ws(), &ch, &root).expect("seed root");

        // `message_replied` omitting files/attachments/blocks must preserve them on the stored root.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_replied","channel":"C1",
                    "message":{"ts":"1700000100.000100","text":"root with rich content",
                               "reply_count":1,"latest_reply":"1700000101.000100"}}"#,
            ),
        );
        let after_reply = store
            .message(&ws(), &ch, &root_ts)
            .expect("read")
            .expect("present")
            .message;
        assert_eq!(after_reply.reply_count, Some(1));
        assert_eq!(after_reply.files.len(), 1);
        assert_eq!(after_reply.attachments.len(), 1);
        assert_eq!(after_reply.blocks.len(), 1);

        // A `message_replied` that carries the root's content is the newer copy: everything it
        // carries replaces the stored values.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_replied","channel":"C1",
                    "message":{"ts":"1700000100.000100","text":"root with rich content",
                               "files":[{"id":"F2","name":"spec-v2.pdf"}],
                               "attachments":[{"title":"Fresh preview"}],
                               "blocks":[{"type":"divider"},{"type":"divider"}],
                               "reactions":[{"name":"tada","count":2,"users":["U1","U2"]}],
                               "pinned_to":["C9"],"reply_users":["U3"],
                               "reply_count":1,"latest_reply":"1700000101.000100"}}"#,
            ),
        );
        let replaced = store
            .message(&ws(), &ch, &root_ts)
            .expect("read")
            .expect("present")
            .message;
        let files: Vec<&str> = replaced.files.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(files, ["F2"]);
        assert_eq!(
            replaced.attachments[0].title.as_deref(),
            Some("Fresh preview")
        );
        assert_eq!(replaced.blocks.len(), 2);
        let reactions: Vec<&str> = replaced.reactions.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(reactions, ["tada"]);
        assert_eq!(replaced.pinned_to, [ChannelId::from("C9")]);
        assert_eq!(replaced.reply_users, [UserId::from("U3")]);

        // `thread_marked` persists `last_read` onto the stored thread root.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"thread_marked","subscription":{
                    "channel":"C1","thread_ts":"1700000100.000100","last_read":"1700000101.000100"
                }}"#,
            ),
        );
        let after_thread_mark = store
            .message(&ws(), &ch, &root_ts)
            .expect("read")
            .expect("present")
            .message;
        assert_eq!(
            after_thread_mark.last_read,
            Some(Ts::from("1700000101.000100"))
        );

        // Live RTM top-level message advances `conv.latest`, so a stale mark_read(100) does NOT
        // falsely zero `unread_count_display`, while an authoritative channel_marked(102) without
        // explicit unread_count_display DOES clear it to 0.
        let conv = crate::types::Conversation {
            id: ch.clone(),
            unread_count_display: Some(2),
            latest: Some(crate::types::conversation::Latest::Message(Box::new(root))),
            ..Default::default()
        };
        store.upsert_conversation(&ws(), &conv).expect("seed conv");

        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","channel":"C1","user":"U2","ts":"1700000102.000100","text":"newer"}"#,
            ),
        );
        update_conversation_last_read_monotonic(&mut store, &ws(), &ch, root_ts.clone())
            .expect("stale mark");
        let after_stale = store.conversation(&ws(), &ch).unwrap().unwrap();
        assert_eq!(
            after_stale.unread_count_display,
            Some(2),
            "stale mark must not clear unread count when newer RTM message exists"
        );

        apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"channel_marked","channel":"C1","ts":"1700000102.000100"}"#),
        );
        let after_caught_up = store.conversation(&ws(), &ch).unwrap().unwrap();
        assert_eq!(after_caught_up.unread_count_display, Some(0));
    }

    #[test]
    fn thread_reply_deletion_decrements_reply_count_and_changed_does_not_resurrect() {
        let mut store = Store::open_in_memory().expect("store");
        let ch = c1();
        let root_ts = Ts::from("1700000001.000100");
        let reply2_ts = Ts::from("1700000002.000100");
        let reply3_ts = Ts::from("1700000003.000100");

        let root = Message {
            ts: root_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            text: "root".into(),
            reply_count: Some(2),
            reply_users_count: Some(2),
            reply_users: vec![UserId::from("U1"), UserId::from("U2")],
            latest_reply: Some(reply3_ts.clone()),
            ..Default::default()
        };
        let reply2 = Message {
            ts: reply2_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(UserId::from("U1")),
            text: "first reply".into(),
            ..Default::default()
        };
        let reply3 = Message {
            ts: reply3_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(UserId::from("U2")),
            text: "second reply".into(),
            ..Default::default()
        };
        store.upsert_message(&ws(), &ch, &root).unwrap();
        store.upsert_message(&ws(), &ch, &reply2).unwrap();
        store.upsert_message(&ws(), &ch, &reply3).unwrap();

        // Deleting latest reply T3 decrements reply_count to 1 and recomputes latest_reply to T2.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_deleted","channel":"C1",
                    "deleted_ts":"1700000003.000100",
                    "previous_message":{"ts":"1700000003.000100","thread_ts":"1700000001.000100","text":"second reply"}}"#,
            ),
        );
        let after_first_del = store
            .message(&ws(), &ch, &root_ts)
            .unwrap()
            .unwrap()
            .message;
        assert_eq!(after_first_del.reply_count, Some(1));
        assert_eq!(after_first_del.latest_reply, Some(reply2_ts.clone()));

        // A `message_changed` where `previous_message` had `reply_count` and `message` omits it
        // must NOT resurrect `reply_count` or `latest_reply` from SQLite.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_changed","channel":"C1",
                    "previous_message":{"ts":"1700000001.000100","text":"root","reply_count":1,"latest_reply":"1700000002.000100"},
                    "message":{"ts":"1700000001.000100","text":"root"}}"#,
            ),
        );
        let after_cleared_changed = store
            .message(&ws(), &ch, &root_ts)
            .unwrap()
            .unwrap()
            .message;
        assert_eq!(after_cleared_changed.reply_count, None);
        assert_eq!(after_cleared_changed.latest_reply, None);
        assert!(after_cleared_changed.reply_users.is_empty());

        // Restore reply_count=1 and verify deleting the final remaining reply T2 clears all thread metadata.
        let mut restored = after_cleared_changed;
        restored.reply_count = Some(1);
        restored.reply_users_count = Some(1);
        restored.reply_users = vec![UserId::from("U1")];
        restored.latest_reply = Some(reply2_ts.clone());
        store.upsert_message(&ws(), &ch, &restored).unwrap();

        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_deleted","channel":"C1",
                    "deleted_ts":"1700000002.000100"}"#,
            ),
        );
        let after_second_del = store
            .message(&ws(), &ch, &root_ts)
            .unwrap()
            .unwrap()
            .message;
        assert_eq!(after_second_del.reply_count, None);
        assert_eq!(after_second_del.reply_users_count, None);
        assert!(after_second_del.reply_users.is_empty());
        assert_eq!(after_second_del.latest_reply, None);
    }

    #[test]
    fn update_conversation_last_read_rewinds_and_clears_stale_zero_unread_count() {
        let mut store = Store::open_in_memory().expect("store");
        let ch = c1();
        let conv = crate::types::Conversation {
            id: ch.clone(),
            last_read: Some(Ts::from("1700000100.000100")),
            latest: Some(crate::types::conversation::Latest::Ts(Ts::from(
                "1700000100.000100",
            ))),
            unread_count_display: Some(0),
            ..Default::default()
        };
        store.upsert_conversation(&ws(), &conv).unwrap();

        update_conversation_last_read(&mut store, &ws(), &ch, Ts::from("1700000049.000100"), None)
            .unwrap();
        let rewound = store.conversation(&ws(), &ch).unwrap().unwrap();
        assert_eq!(rewound.last_read, Some(Ts::from("1700000049.000100")));
        assert_eq!(
            rewound.unread_count_display, None,
            "rewinding last_read behind latest must clear stale unread_count_display = Some(0)"
        );
    }

    #[test]
    fn pref_change_patches_store_prefs_and_emits_sidebar_changed() {
        let mut store = Store::open_in_memory().expect("store");
        store
            .replace_prefs(&ws(), &serde_json::json!({ "display_real_names": true }))
            .unwrap();

        let emitted = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"pref_change","name":"muted_channels","value":"C1,C2"}"#),
        );
        assert_eq!(emitted, Some(Event::SidebarChanged));

        let prefs = store.prefs(&ws()).unwrap().expect("prefs persisted");
        assert_eq!(prefs["display_real_names"], serde_json::json!(true));
        assert_eq!(prefs["muted_channels"], serde_json::json!("C1,C2"));
    }

    #[test]
    fn message_deleted_does_not_double_decrement_reply_count_after_parent_changed() {
        let mut store = Store::open_in_memory().expect("store");
        let ch = c1();
        let root_ts = Ts::from("1700000001.000100");
        let reply2_ts = Ts::from("1700000002.000100");
        let reply3_ts = Ts::from("1700000003.000100");

        let root = Message {
            ts: root_ts.clone(),
            text: "root".into(),
            reply_count: Some(2),
            reply_users_count: Some(1),
            reply_users: vec![UserId::from("U1")],
            latest_reply: Some(reply3_ts.clone()),
            ..Default::default()
        };
        let reply2 = Message {
            ts: reply2_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            text: "first reply".into(),
            ..Default::default()
        };
        let reply3 = Message {
            ts: reply3_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            text: "second reply".into(),
            ..Default::default()
        };
        store.upsert_message(&ws(), &ch, &root).unwrap();
        store.upsert_message(&ws(), &ch, &reply2).unwrap();
        store.upsert_message(&ws(), &ch, &reply3).unwrap();

        // Slack delivers parent `message_changed` (already decremented to reply_count = 1)
        // BEFORE `message_deleted(T3)` while T2 is still live.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_changed","channel":"C1",
                    "previous_message":{"ts":"1700000001.000100","text":"root","reply_count":2,"latest_reply":"1700000003.000100"},
                    "message":{"ts":"1700000001.000100","text":"root","reply_count":1,"reply_users_count":1,"reply_users":["U1"],"latest_reply":"1700000002.000100"}}"#,
            ),
        );
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_deleted","channel":"C1",
                    "deleted_ts":"1700000003.000100",
                    "previous_message":{"ts":"1700000003.000100","thread_ts":"1700000001.000100","text":"second reply"}}"#,
            ),
        );

        let after = store
            .message(&ws(), &ch, &root_ts)
            .unwrap()
            .unwrap()
            .message;
        assert_eq!(
            after.reply_count,
            Some(1),
            "deleting T3 after parent message_changed(reply_count=1) must keep live reply count 1"
        );
        assert_eq!(after.latest_reply, Some(reply2_ts));
    }

    #[test]
    fn update_conversation_last_read_preserves_counts_on_forward_or_equal_or_no_latest_and_clears_on_rewind_or_stale_zero()
     {
        let mut store = Store::open_in_memory().expect("store");
        let ws = ws();
        let ch = c1();
        let seed = |store: &mut Store,
                    latest: Option<&str>,
                    last_read: Option<&str>,
                    unread: Option<u32>| {
            let conv = slackless_types::Conversation {
                id: ch.clone(),
                latest: latest.map(|s| slackless_types::Latest::Ts(Ts::from(s))),
                last_read: last_read.map(Ts::from),
                unread_count_display: unread,
                ..Default::default()
            };
            store.upsert_conversation(&ws, &conv).unwrap();
        };

        // Forward advance still below latest preserves non-zero unread_count_display.
        seed(&mut store, Some("100.0"), Some("50.0"), Some(3));
        update_conversation_last_read(&mut store, &ws, &ch, Ts::from("75.0"), None).unwrap();
        assert_eq!(
            store
                .conversation(&ws, &ch)
                .unwrap()
                .unwrap()
                .unread_count_display,
            Some(3)
        );

        // Equal ts == last_read still below latest preserves non-zero unread_count_display.
        seed(&mut store, Some("100.0"), Some("50.0"), Some(3));
        update_conversation_last_read(&mut store, &ws, &ch, Ts::from("50.0"), None).unwrap();
        assert_eq!(
            store
                .conversation(&ws, &ch)
                .unwrap()
                .unwrap()
                .unread_count_display,
            Some(3)
        );

        // Rewind (ts < last_read) below latest clears non-zero unread_count_display to None.
        seed(&mut store, Some("100.0"), Some("80.0"), Some(3));
        update_conversation_last_read(&mut store, &ws, &ch, Ts::from("40.0"), None).unwrap();
        assert_eq!(
            store
                .conversation(&ws, &ch)
                .unwrap()
                .unwrap()
                .unread_count_display,
            None
        );

        // Forward advance below latest with stale Some(0) clears unread_count_display to None.
        seed(&mut store, Some("100.0"), Some("40.0"), Some(0));
        update_conversation_last_read(&mut store, &ws, &ch, Ts::from("60.0"), None).unwrap();
        assert_eq!(
            store
                .conversation(&ws, &ch)
                .unwrap()
                .unwrap()
                .unread_count_display,
            None
        );

        // Without a known latest message, rewind must not clear unread_count_display.
        seed(&mut store, None, Some("80.0"), Some(0));
        update_conversation_last_read(&mut store, &ws, &ch, Ts::from("40.0"), None).unwrap();
        assert_eq!(
            store
                .conversation(&ws, &ch)
                .unwrap()
                .unwrap()
                .unread_count_display,
            Some(0)
        );
    }

    #[test]
    fn message_changed_with_reply_count_present_still_preserves_stored_thread_metadata() {
        let mut store = Store::open_in_memory().expect("store");
        let ch = c1();
        let root_ts = Ts::from("1700000010.000100");
        let latest_ts = Ts::from("1700000020.000100");
        let root = Message {
            ts: root_ts.clone(),
            text: "root".into(),
            reply_count: Some(2),
            reply_users_count: Some(1),
            reply_users: vec![UserId::from("U1")],
            latest_reply: Some(latest_ts.clone()),
            ..Default::default()
        };
        store.upsert_message(&ws(), &ch, &root).unwrap();

        // Incoming edit carries reply_count: Some(2) (not cleared!) while omitting reply_users and
        // latest_reply; stored thread metadata must still be preserved.
        apply_event(
            &mut store,
            &ws(),
            event(
                r#"{"type":"message","subtype":"message_changed","channel":"C1",
                    "previous_message":{"ts":"1700000010.000100","text":"root","reply_count":2},
                    "message":{"ts":"1700000010.000100","text":"root edited","reply_count":2}}"#,
            ),
        );
        let after = store
            .message(&ws(), &ch, &root_ts)
            .unwrap()
            .unwrap()
            .message;
        assert_eq!(after.reply_count, Some(2));
        assert_eq!(after.reply_users, vec![UserId::from("U1")]);
        assert_eq!(after.latest_reply, Some(latest_ts));
    }

    #[test]
    fn group_lifecycle_events_update_membership_and_archive_state() {
        let mut store = Store::open_in_memory().expect("store");
        let ch = ChannelId::from("G1");
        store
            .upsert_conversation(
                &ws(),
                &crate::types::Conversation {
                    id: ch.clone(),
                    name: Some("secret-ops".into()),
                    is_group: true,
                    is_private: true,
                    is_member: true,
                    is_archived: false,
                    ..Default::default()
                },
            )
            .expect("seed private channel");

        let archived = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"group_archive","channel":"G1","user":"U1"}"#),
        );
        assert_eq!(archived, Some(Event::Conversations(vec![ch.clone()])));
        assert!(
            store
                .conversation(&ws(), &ch)
                .expect("query")
                .expect("stored")
                .is_archived
        );

        let unarchived = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"group_unarchive","channel":"G1","user":"U1"}"#),
        );
        assert_eq!(unarchived, Some(Event::Conversations(vec![ch.clone()])));
        assert!(
            !store
                .conversation(&ws(), &ch)
                .expect("query")
                .expect("stored")
                .is_archived
        );

        let left = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"group_left","channel":"G1"}"#),
        );
        assert_eq!(left, Some(Event::Conversations(vec![ch.clone()])));
        let after_left = store
            .conversation(&ws(), &ch)
            .expect("query")
            .expect("stored");
        assert!(!after_left.is_member);
        assert!(!after_left.is_archived);

        // Re-join then delete: sets both is_archived=true and is_member=false.
        let mut rejoined = after_left;
        rejoined.is_member = true;
        store
            .upsert_conversation(&ws(), &rejoined)
            .expect("re-seed member");
        let deleted = apply_event(
            &mut store,
            &ws(),
            event(r#"{"type":"group_deleted","channel":"G1"}"#),
        );
        assert_eq!(deleted, Some(Event::Conversations(vec![ch.clone()])));
        let after_deleted = store
            .conversation(&ws(), &ch)
            .expect("query")
            .expect("stored");
        assert!(after_deleted.is_archived);
        assert!(!after_deleted.is_member);

        // Unknown channel returns None for all 4 variants.
        for ty in [
            "group_archive",
            "group_unarchive",
            "group_left",
            "group_deleted",
        ] {
            assert_eq!(
                apply_event(
                    &mut store,
                    &ws(),
                    event(&format!(r#"{{"type":"{ty}","channel":"G_MISSING"}}"#))
                ),
                None,
                "{ty} on unknown channel must return None"
            );
        }
    }
}
