//! The "New message" view's recipient model and To-field dropdown: what a composed message
//! can target ([`Recipient`]), the suggestion list over conversations and people, and the
//! dropdown's rows. The view entity lives in [`crate::new_message`].
//!
//! Conversations come first, ordered by latest activity (Slack's "recent"), people without a
//! DM after them; prefix matches rank before substring matches.

use std::collections::HashSet;

use gpui_kit::component::input::TextareaState;
use gpui_kit::component::{ActiveTheme as _, h_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div,
};
use slackless_core::api::MessageContent;
use slackless_core::types::{ChannelId, Conversation, ConversationKind, Ts, UserId};

use crate::avatars::{conversation_avatar, user_chip};
use crate::fixtures::Fixtures;
use crate::new_message::{NewMessageEvent, NewMessageView};

/// Suggestions listed at once.
const MAX_ROWS: usize = 8;

/// Slack's group DM limit: up to 8 other people (9 total including yourself).
pub(crate) const MAX_GROUP_USERS: usize = 8;

/// Where a composed message goes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Recipient {
    /// An existing conversation, ready to receive the message.
    Conversation(ChannelId),
    /// A person; one or more people open a DM / group DM (`conversations.open`).
    User(UserId),
}

/// One row of the To field's dropdown.
pub(crate) struct Suggestion {
    pub label: String,
    pub kind: &'static str,
    pub recipient: Recipient,
}

/// A picked recipient chip in the To field.
#[derive(Clone)]
pub(crate) struct Picked {
    pub recipient: Recipient,
    pub label: String,
}

/// Whether `picked` already forms a terminal recipient (a conversation, a self-DM, or a full
/// group DM at [`MAX_GROUP_USERS`]) so no further recipients can be added in the To: field.
pub(crate) fn recipient_is_terminal(fixtures: &Fixtures, picked: &[Picked]) -> bool {
    if picked.is_empty() {
        return false;
    }
    let has_conversation = picked
        .iter()
        .any(|p| matches!(p.recipient, Recipient::Conversation(_)));
    let has_self = picked
        .iter()
        .any(|p| matches!(&p.recipient, Recipient::User(u) if u == &fixtures.self_user));
    has_conversation || has_self || picked.len() >= MAX_GROUP_USERS
}

/// Every pickable recipient matching `query` (lowercased, trimmed), best first.
/// When one or more people are already picked, only additional people are offered (up to
/// [`MAX_GROUP_USERS`]) so the user can compose a group DM.
pub(crate) fn suggestions(fixtures: &Fixtures, picked: &[Picked], query: &str) -> Vec<Suggestion> {
    let people_only = !picked.is_empty()
        && picked
            .iter()
            .all(|p| matches!(p.recipient, Recipient::User(_)));
    if !picked.is_empty() && !people_only {
        return Vec::new();
    }
    // A self-DM cannot be combined with other users into a group DM.
    if picked
        .iter()
        .any(|p| matches!(&p.recipient, Recipient::User(u) if u == &fixtures.self_user))
    {
        return Vec::new();
    }
    if people_only && picked.len() >= MAX_GROUP_USERS {
        return Vec::new();
    }
    let chosen_users: HashSet<&UserId> = picked
        .iter()
        .filter_map(|p| match &p.recipient {
            Recipient::User(u) => Some(u),
            Recipient::Conversation(_) => None,
        })
        .collect();

    let all: Vec<Suggestion> = if people_only {
        fixtures
            .people()
            .filter(|u| !u.deleted && !chosen_users.contains(&u.id) && u.id != fixtures.self_user)
            .map(|user| Suggestion {
                label: fixtures.user_name(&user.id).to_owned(),
                kind: "Person",
                recipient: Recipient::User(user.id.clone()),
            })
            .collect()
    } else {
        let mut conversations: Vec<Conversation> = fixtures
            .channels
            .iter()
            .chain(&fixtures.dms)
            .filter(|c| !c.is_archived)
            .filter(|c| {
                !(c.kind() == ConversationKind::Im
                    && c.user
                        .as_ref()
                        .is_some_and(|u| fixtures.user(u).is_some_and(|user| user.deleted)))
            })
            .cloned()
            .collect();
        conversations
            .sort_by_key(|conversation| std::cmp::Reverse(latest_activity(fixtures, conversation)));
        let with_dm: HashSet<UserId> = fixtures
            .dms
            .iter()
            .filter(|dm| !dm.is_archived)
            .filter_map(|dm| dm.user.clone())
            .collect();
        conversations
            .into_iter()
            .map(|conversation| {
                // Picking a 1:1 IM's peer as `User` lets the user add more people to form a
                // group DM; if sent alone, the root still routes to the existing IM.
                let (recipient, label, kind) = match conversation.kind() {
                    ConversationKind::Im => match conversation.user.clone() {
                        Some(peer) => {
                            let is_self = peer == fixtures.self_user;
                            let name = if is_self {
                                format!("{} (you)", fixtures.user_name(&peer))
                            } else {
                                fixtures.user_name(&peer).to_owned()
                            };
                            (Recipient::User(peer), name, "Direct message")
                        }
                        None => (
                            Recipient::Conversation(conversation.id.clone()),
                            fixtures.conversation_label(&conversation),
                            "Direct message",
                        ),
                    },
                    ConversationKind::Mpim => (
                        Recipient::Conversation(conversation.id.clone()),
                        fixtures.conversation_label(&conversation),
                        "Group DM",
                    ),
                    _ => (
                        Recipient::Conversation(conversation.id.clone()),
                        fixtures.conversation_label(&conversation),
                        "Channel",
                    ),
                };
                Suggestion {
                    recipient,
                    label,
                    kind,
                }
            })
            .chain(
                fixtures
                    .people()
                    .filter(|user| !user.deleted && !with_dm.contains(&user.id))
                    .map(|user| {
                        let is_self = user.id == fixtures.self_user;
                        Suggestion {
                            label: if is_self {
                                format!("{} (you)", fixtures.user_name(&user.id))
                            } else {
                                fixtures.user_name(&user.id).to_owned()
                            },
                            kind: if is_self { "Direct message" } else { "Person" },
                            recipient: Recipient::User(user.id.clone()),
                        }
                    }),
            )
            .collect()
    };
    let needle = query.trim().trim_start_matches(['#', '@']).to_lowercase();
    let key = |label: &str| label.trim_start_matches("# ").to_lowercase();
    let matches_query = |s: &Suggestion| -> bool {
        if needle.is_empty() {
            return true;
        }
        if key(&s.label).contains(&needle) {
            return true;
        }
        if let Recipient::User(uid) = &s.recipient
            && let Some(user) = fixtures.user(uid)
        {
            return user.name.to_lowercase().contains(&needle)
                || user
                    .profile
                    .email
                    .as_deref()
                    .is_some_and(|e| e.to_lowercase().contains(&needle));
        }
        false
    };
    let (mut prefix, mut rest): (Vec<_>, Vec<_>) = all
        .into_iter()
        .filter(matches_query)
        .partition(|suggestion| key(&suggestion.label).starts_with(&needle));
    prefix.append(&mut rest);
    prefix.truncate(MAX_ROWS);
    prefix
}

/// A conversation's latest known activity: Slack's `counts` value, else its stored history.
fn latest_activity(fixtures: &Fixtures, conversation: &Conversation) -> Ts {
    fixtures
        .counts
        .get(&conversation.id)
        .and_then(|counts| counts.latest.clone())
        .or_else(|| {
            fixtures
                .messages
                .get(&conversation.id)
                .and_then(|history| history.last())
                .map(|message| message.ts.clone())
        })
        .unwrap_or_default()
}

/// The dropdown's rows; row `selected` is highlighted while `picking`.
pub(super) fn suggestion_rows(
    fixtures: &Fixtures,
    suggestions: &[Suggestion],
    selected: usize,
    picking: bool,
    cx: &mut Context<NewMessageView>,
) -> Vec<AnyElement> {
    let theme = cx.theme();
    let (hover, active, active_fg, popover, muted) = (
        theme.accent,
        theme.sidebar_accent,
        theme.sidebar_accent_foreground,
        theme.popover,
        theme.muted_foreground,
    );
    suggestions
        .iter()
        .enumerate()
        .map(|(ix, suggestion)| {
            let on = ix == selected && picking;
            let label = suggestion.label.trim_start_matches("# ").to_owned();
            let leading = match &suggestion.recipient {
                Recipient::Conversation(channel) => fixtures
                    .conversation(channel)
                    .map(|conversation| {
                        conversation_avatar(fixtures, conversation, 20., popover, cx)
                    })
                    .unwrap_or_else(div)
                    .into_any_element(),
                Recipient::User(user) => user_chip(fixtures, user, 20.).into_any_element(),
            };
            h_flex()
                .id(("compose-to-row", ix))
                .items_center()
                .gap_2()
                .px_3()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .when(on, |row| row.bg(active).text_color(active_fg))
                .when(!on, |row| row.hover(|el| el.bg(hover)))
                .child(leading)
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if on { active_fg } else { muted })
                        .child(suggestion.kind),
                )
                .on_click(cx.listener(move |this, _, window: &mut Window, cx| {
                    this.selected = ix;
                    this.confirm(window, cx);
                }))
                .into_any_element()
        })
        .collect()
}

/// The recipient pick and send routing of [`NewMessageView`]: the To field's query state, the
/// confirm that picks a suggestion, the send that routes by recipient, and the dropdown's
/// Up/Down keys.
impl NewMessageView {
    pub(super) fn on_query_change(&mut self, to: &Entity<TextareaState>, cx: &mut Context<Self>) {
        let value = to.read(cx).value().to_string();
        self.query = value.trim().to_lowercase();
        self.selected = 0;
        cx.notify();
    }

    pub(super) fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query.clone();
        let fixtures = self.fixtures.clone();
        let list = suggestions(&fixtures, &self.picked, &query);
        let idx = self.selected.min(list.len().saturating_sub(1));
        let Some(suggestion) = list.into_iter().nth(idx) else {
            return;
        };
        let label = suggestion.label.trim_start_matches("# ").to_owned();
        match &suggestion.recipient {
            Recipient::Conversation(_) => {
                self.picked = vec![Picked {
                    recipient: suggestion.recipient,
                    label,
                }];
            }
            Recipient::User(user) => {
                if !self
                    .picked
                    .iter()
                    .any(|p| matches!(&p.recipient, Recipient::User(u) if u == user))
                    && self.picked.len() < MAX_GROUP_USERS
                {
                    self.picked.push(Picked {
                        recipient: suggestion.recipient,
                        label,
                    });
                }
            }
        }
        self.query.clear();
        self.selected = 0;
        self.to
            .update(cx, |state, cx| state.set_value("", window, cx));
        if recipient_is_terminal(&self.fixtures, &self.picked) {
            self.composer
                .update(cx, |composer, cx| composer.focus_input(window, cx));
        }
        cx.notify();
    }

    pub(super) fn remove_picked(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.picked.len() {
            self.picked.remove(index);
            self.selected = 0;
            cx.notify();
        }
    }

    pub(super) fn send(
        &mut self,
        content: MessageContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.picked.is_empty() {
            // Keep the draft (its mrkdwn reads back with formatting): nothing is picked yet.
            self.composer
                .update(cx, |composer, cx| composer.load_draft(&content.text, cx));
            self.to.read(cx).focus_handle(cx).focus(window, cx);
            cx.notify();
            return;
        }
        if let [
            Picked {
                recipient: Recipient::Conversation(channel),
                ..
            },
        ] = self.picked.as_slice()
        {
            cx.emit(NewMessageEvent::Send {
                channel: channel.clone(),
                content,
            });
            return;
        }
        let users: Vec<UserId> = self
            .picked
            .iter()
            .filter_map(|p| match &p.recipient {
                Recipient::User(u) => Some(u.clone()),
                Recipient::Conversation(_) => None,
            })
            .collect();
        if !users.is_empty() {
            cx.emit(NewMessageEvent::OpenDm {
                users,
                content: Some(content),
                files: Vec::new(),
            });
        }
    }

    pub(super) fn on_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only intercept Backspace / Up / Down while the To: field itself is focused, so the
        // message composer's own Backspace and cursor/menu navigation are never hijacked.
        if !self.to.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        if event.keystroke.key.as_str() == "backspace"
            && self.to.read(cx).value().is_empty()
            && !self.picked.is_empty()
        {
            self.picked.pop();
            self.selected = 0;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let (fixtures, query) = (self.fixtures.clone(), self.query.clone());
        let count = suggestions(&fixtures, &self.picked, &query).len();
        match event.keystroke.key.as_str() {
            "down" if count > 0 => self.selected = (self.selected + 1) % count,
            "up" if count > 0 => self.selected = (self.selected + count - 1) % count,
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slackless_core::types::{Profile, User};

    #[test]
    fn suggestions_filter_archived_deleted_self_dm_and_match_prefix_handle_and_email() {
        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.dms.clear();
        let me = UserId::from("U_ME");
        let alice = UserId::from("U_ALICE");
        let bob = UserId::from("U_BOB");
        let gone = UserId::from("U_GONE");
        fx.self_user = me.clone();
        fx.users_mut().clear();
        fx.users_mut().extend([
            User {
                id: me.clone(),
                name: "me".into(),
                real_name: Some("Me Self".into()),
                ..Default::default()
            },
            User {
                id: alice.clone(),
                name: "alice_handle".into(),
                profile: Profile {
                    display_name: Some("Alice Ada".into()),
                    email: Some("alice@acme.test".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: bob.clone(),
                name: "bob".into(),
                profile: Profile {
                    display_name: Some("Bob Builder".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            User {
                id: gone.clone(),
                name: "gone".into(),
                deleted: true,
                ..Default::default()
            },
        ]);
        fx.channels.extend([
            Conversation {
                id: ChannelId::from("C_ENG"),
                name: Some("engineering".into()),
                is_channel: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C_ARCH"),
                name: Some("archived-eng".into()),
                is_channel: true,
                is_archived: true,
                ..Default::default()
            },
        ]);
        fx.dms.extend([
            Conversation {
                id: ChannelId::from("D_GONE"),
                is_im: true,
                user: Some(gone.clone()),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D_SELF"),
                is_im: true,
                user: Some(me.clone()),
                ..Default::default()
            },
        ]);

        // Archived channels and deleted DM peers are excluded.
        let all = suggestions(&fx, &[], "");
        assert!(
            all.iter()
                .all(|s| !s.label.contains("archived-eng") && !s.label.contains("gone")),
            "archived channel and deleted DM peer must be excluded"
        );

        // `#`, `@`, handle, and email queries all match.
        let hash = suggestions(&fx, &[], "#eng");
        assert_eq!(hash.len(), 1);
        assert!(
            matches!(hash[0].recipient, Recipient::Conversation(ref c) if c.as_str() == "C_ENG")
        );

        let at = suggestions(&fx, &[], "@alice_handle");
        assert_eq!(at.len(), 1);
        assert!(matches!(at[0].recipient, Recipient::User(ref u) if u == &alice));

        let by_email = suggestions(&fx, &[], "alice@acme.test");
        assert_eq!(by_email.len(), 1);
        assert!(matches!(by_email[0].recipient, Recipient::User(ref u) if u == &alice));

        // Picking self-DM yields no further suggestions (cannot mix self into a group DM).
        let self_picked = vec![Picked {
            recipient: Recipient::User(me.clone()),
            label: "Me Self (you)".into(),
        }];
        assert!(suggestions(&fx, &self_picked, "").is_empty());

        // Picking a normal user enters people_only mode, excluding self and already-picked users.
        let alice_picked = vec![Picked {
            recipient: Recipient::User(alice.clone()),
            label: "Alice Ada".into(),
        }];
        let more = suggestions(&fx, &alice_picked, "");
        assert_eq!(more.len(), 1);
        assert!(matches!(more[0].recipient, Recipient::User(ref u) if u == &bob));

        let ch_picked = vec![Picked {
            recipient: Recipient::Conversation(ChannelId::from("C_ENG")),
            label: "engineering".into(),
        }];
        assert!(suggestions(&fx, &ch_picked, "").is_empty());
    }

    #[gpui_kit::gpui::test]
    fn new_message_targets_arrow_keys_user_confirm_remove_and_empty_send_preserve_draft(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Keystroke;
        use gpui_kit::base::Root;
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.dms.clear();
        let alice = UserId::from("U_CT_ALICE");
        let bob = UserId::from("U_CT_BOB");
        fx.users_mut().extend([
            User {
                id: alice.clone(),
                name: "alice.ct".into(),
                real_name: Some("Alice CT".into()),
                ..Default::default()
            },
            User {
                id: bob.clone(),
                name: "bob.ct".into(),
                real_name: Some("Bob CT".into()),
                ..Default::default()
            },
        ]);
        let fx = Arc::new(fx);

        let slot: Rc<RefCell<Option<Entity<NewMessageView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = NewMessageView::new(fx, window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("NewMessageView");

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.send(MessageContent::plain("keep my draft"), window, cx);
                assert_eq!(v.composer.read(cx).text(), "keep my draft");

                let to = v.to.clone();
                to.update(cx, |st, cx| st.set_value("ct", window, cx));
                v.on_query_change(&to, cx);
                assert_eq!(v.query, "ct");
                assert_eq!(v.selected, 0);

                v.to.read(cx).focus_handle(cx).focus(window, cx);
                let down = KeyDownEvent {
                    keystroke: Keystroke::parse("down").unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                };
                let up = KeyDownEvent {
                    keystroke: Keystroke::parse("up").unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                };
                v.on_key(&down, window, cx);
                assert_eq!(v.selected, 1);
                v.on_key(&up, window, cx);
                assert_eq!(v.selected, 0);

                v.confirm(window, cx);
                assert_eq!(v.picked.len(), 1);
                assert!(matches!(v.picked[0].recipient, Recipient::User(_)));
                assert!(v.query.is_empty());

                v.remove_picked(0, cx);
                assert!(v.picked.is_empty());
            });
        });
    }
}
