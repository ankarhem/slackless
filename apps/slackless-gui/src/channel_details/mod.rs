//! Slack's channel details dialog: the About and Members tabs over a channel's record, its
//! member list and the connected organizations of a Slack Connect channel.

mod orgs;
mod render;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::gpui::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    SharedString, Subscription, Task, Window,
};
use slackless_core::NotifyLevel;
use slackless_core::types::{ChannelId, Conversation, TeamId, UserId};

use crate::drafts::now_secs;
use crate::fixtures::Fixtures;

pub use orgs::normalize_channel_slug;
use orgs::{
    FilterChoice, MemberFilter, current_status_emoji, filter_choices, is_listed, non_empty,
    profiles_by_id,
};
pub(crate) use orgs::{OrgLine, external_orgs, host_team, org_chip, orgs, own_team};

/// Members listed at once (the directory caps its lists the same way).
pub(super) const MAX_ROWS: usize = 30;

/// Slack's channel details inset: the content's side padding (its rules run edge to edge).
pub(super) const PAD: f32 = 28.;

/// What the dialog can do, executed by the root (it owns the bridge and the views).
pub enum ChannelDetailsEvent {
    /// "Leave channel": the root reuses its leave path, then closes the dialog.
    Leave(ChannelId),
    /// A channel rename save: the root posts it to the core (`conversations.rename`).
    Rename { channel: ChannelId, name: String },
    /// Archive an active channel (`conversations.archive`).
    Archive(ChannelId),
    /// Unarchive an archived channel (`conversations.unarchive`).
    Unarchive(ChannelId),
    /// Permanently delete a channel (`admin.conversations.delete`, `F-CORE-053`).
    Delete(ChannelId),
    /// Toggle channel-wide thread auto-following (`F-CORE-111`).
    ToggleFollowThreads(ChannelId),
    /// Convert a public channel or group DM into a private channel (`conversations.convertToPrivate`).
    ConvertToPrivate(ChannelId),
    /// Open the "Add people" picker for this channel or DM.
    AddPeople(ChannelId),
    /// A topic save: the root posts it to the core (`conversations.setTopic`).
    SetTopic { channel: ChannelId, topic: String },
    /// A description save: the root posts it to the core (`conversations.setPurpose`).
    SetPurpose { channel: ChannelId, purpose: String },
    /// The button row's huddle button.
    StartHuddle(ChannelId),
    /// The notifications dropdown's choice, the header bell's sibling.
    SetNotifyLevel {
        channel: ChannelId,
        level: NotifyLevel,
    },
    /// A member row: open the person's profile panel (after the dialog closes).
    OpenProfile(UserId),
    /// Export this channel's locally archived messages as Markdown (`markdown = true`) or JSON.
    Export { channel: ChannelId, markdown: bool },
    /// Start background history + thread backfill for this channel.
    Backfill(ChannelId),
    /// Open the "Share channel externally" Slack Connect invitation dialog (`conversations.inviteShared`).
    ShareExternally(ChannelId),
}

/// Which of the dialog's tabs shows: the About cards or the member list.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DetailsTab {
    About,
    Members,
}

/// Where the Members tab's list stands.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MemberList {
    /// Live mode, until the core announces the open-time fetch.
    Loading,
    Ready,
    /// The fetch failed and no earlier list is known: the tab says so instead of loading
    /// forever.
    Failed,
}

/// One row of the Members tab, built when the members or the snapshot change.
pub(super) struct MemberRow {
    id: UserId,
    name: String,
    /// `name` lowercased: what the filter matches.
    key: String,
    /// The member's organization when they are from another one
    /// ([`Fixtures::external_team`]): the row's avatar badge, its square presence glyph and
    /// the organization filter read it.
    team: Option<TeamId>,
    /// The display name shown after the full name, Slack's member list's second text.
    handle: Option<String>,
    /// The person's title, the row's second line.
    job: Option<String>,
    /// A current status emoji, trimmed of its colons; rendered as a glyph.
    emoji: Option<String>,
    /// Holds Slack's channel-manager role here.
    manager: bool,
    /// A guest account (`is_restricted` / `is_ultra_restricted`).
    guest: bool,
}

/// Which About card is being edited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum EditField {
    Name,
    Topic,
    Description,
}

/// Backing text control for an inline About-tab editor: genuine single-line [`InputState`]
/// for channel name, multi-line [`TextareaState`] for topic and description.
#[derive(Clone)]
pub(super) enum EditDraft {
    SingleLine(Entity<InputState>),
    MultiLine(Entity<TextareaState>),
}

impl EditDraft {
    pub(super) fn value(&self, cx: &App) -> String {
        match self {
            Self::SingleLine(state) => state.read(cx).value().to_string(),
            Self::MultiLine(state) => state.read(cx).value().to_string(),
        }
    }

    #[cfg(test)]
    pub(super) fn focus_handle(&self, cx: &App) -> gpui_kit::gpui::FocusHandle {
        match self {
            Self::SingleLine(state) => state.read(cx).focus_handle(cx),
            Self::MultiLine(state) => state.read(cx).focus_handle(cx),
        }
    }

    #[cfg(test)]
    pub(super) fn set_value(
        &self,
        value: impl Into<gpui_kit::gpui::SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let value: gpui_kit::gpui::SharedString = value.into();
        match self {
            Self::SingleLine(state) => state.update(cx, |s, cx| s.set_value(value, window, cx)),
            Self::MultiLine(state) => state.update(cx, |s, cx| s.set_value(value, window, cx)),
        }
    }
}

/// The card being edited: its field, the draft state, and any inline validation error.
pub(super) struct Editing {
    pub(super) field: EditField,
    pub(super) draft: EditDraft,
    pub(super) error: Option<String>,
    /// Last observed text for [`EditField::Name`] so non-text notifications (e.g. cursor blink
    /// or focus changes) do not clear [`Self::error`], while both user typing and programmatic
    /// `InputState::set_value` edits do.
    last_value: SharedString,
    _subs: Vec<Subscription>,
}

pub struct ChannelDetails {
    fixtures: Arc<Fixtures>,
    channel: ChannelId,
    tab: DetailsTab,
    /// The channel's member ids as last announced by the core (live) or the conversation
    /// row (sample); empty while the list loads.
    members: Vec<UserId>,
    member_list: MemberList,
    /// The channel's managers as the core last announced them (empty until then).
    managers: Vec<UserId>,
    /// The Members tab's rows by name and the About tab's Organizations lines, rebuilt when
    /// the members, the managers or the snapshot change - never per frame.
    rows: Vec<MemberRow>,
    orgs: Vec<OrgLine>,
    /// The member filter's choices and counts over [`Self::rows`], rebuilt with the rows.
    filter_choices: Arc<Vec<FilterChoice>>,
    /// The Members tab's filter, Slack's select beside "Find people".
    member_filter: MemberFilter,
    /// The Members tab's filter.
    filter: Entity<InputState>,
    /// Window this dialog belongs to, used to reset the member filter textarea on reopen.
    window_handle: AnyWindowHandle,
    /// Suppresses stale filter text immediately on `open` until the deferred clear runs.
    clear_filter_pending: bool,
    clear_filter_task: Option<Task<()>>,
    /// The About card being edited, with its draft.
    editing: Option<Editing>,
    /// Saves applied here while the core confirms them (a live reload overwrites them).
    local_name: Option<String>,
    local_topic: Option<String>,
    local_purpose: Option<String>,
    /// Whether the user automatically follows all new threads in this channel (`F-CORE-111`).
    follow_all_threads: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChannelDetailsEvent> for ChannelDetails {}

impl ChannelDetails {
    pub fn new(fixtures: Arc<Fixtures>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let window_handle = window.window_handle();
            let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find people"));
            let subscriptions =
                vec![
                    cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            this.clear_filter_pending = false;
                        }
                        cx.notify();
                    }),
                ];
            Self {
                fixtures,
                channel: ChannelId::default(),
                tab: DetailsTab::About,
                members: Vec::new(),
                member_list: MemberList::Ready,
                managers: Vec::new(),
                rows: Vec::new(),
                orgs: Vec::new(),
                filter_choices: Arc::new(Vec::new()),
                member_filter: MemberFilter::All,
                filter,
                window_handle,
                clear_filter_pending: false,
                clear_filter_task: None,
                editing: None,
                local_name: None,
                local_topic: None,
                local_purpose: None,
                follow_all_threads: false,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Point the dialog at `channel`: called every time the dialog opens. `members` is the
    /// freshest list the root holds; `loading_members` keeps the Members tab on its
    /// placeholder until the core announces the open-time fetch; `tab` is the tab the
    /// dialog opens on (the header's members chip opens straight onto Members).
    pub fn open(
        &mut self,
        fixtures: Arc<Fixtures>,
        channel: ChannelId,
        members: Vec<UserId>,
        loading_members: bool,
        tab: DetailsTab,
        cx: &mut Context<Self>,
    ) {
        self.fixtures = fixtures;
        self.channel = channel;
        self.members = members;
        self.member_list = if loading_members {
            MemberList::Loading
        } else {
            MemberList::Ready
        };
        self.managers.clear();
        self.rebuild();
        self.tab = tab;
        self.editing = None;
        self.member_filter = MemberFilter::All;
        if !self.filter.read(cx).value().is_empty() {
            self.clear_filter_pending = true;
            let window_handle = self.window_handle;
            self.clear_filter_task = Some(cx.spawn(async move |this, cx| {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |details, cx| {
                        if details.clear_filter_pending {
                            details.clear_filter_pending = false;
                            details
                                .filter
                                .update(cx, |state, cx| state.set_value("", window, cx));
                            cx.notify();
                        }
                    });
                });
            }));
        } else {
            self.clear_filter_pending = false;
            self.clear_filter_task = None;
        }
        self.local_name = None;
        self.local_topic = None;
        self.local_purpose = None;
        cx.notify();
    }

    /// Update the channel-wide thread following toggle state (`F-CORE-111`).
    pub fn set_follow_all_threads(&mut self, follow: bool, cx: &mut Context<Self>) {
        self.follow_all_threads = follow;
        cx.notify();
    }

    /// Slack's member list puts the caret in "Find people" as the dialog opens; the root's
    /// dialog builder calls this on its first build.
    pub fn find_people_focus(&self, cx: &App) -> gpui_kit::gpui::FocusHandle {
        self.filter.read(cx).focus_handle(cx)
    }

    /// Live refresh: re-read everything from `fixtures`, keeping the open tab, filter and
    /// draft.    /// The core announced `channel`'s managers (`Event::ChannelManagers`); a late answer
    /// for a channel closed since is dropped.
    pub fn set_managers(
        &mut self,
        channel: &ChannelId,
        managers: Vec<UserId>,
        cx: &mut Context<Self>,
    ) {
        if *channel == self.channel {
            self.managers = managers;
            self.rebuild();
            cx.notify();
        }
    }

    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.local_name = None;
        self.local_topic = None;
        self.local_purpose = None;
        self.rebuild();
        cx.notify();
    }

    /// The open-time member fetch for `channel` was announced (`Event::ConversationInfo`):
    /// its list, or none when the fetch failed (an earlier list then stays shown).
    pub fn set_conversation_info(
        &mut self,
        channel: &ChannelId,
        members: Vec<UserId>,
        cx: &mut Context<Self>,
    ) {
        if channel != &self.channel {
            return;
        }
        if !members.is_empty() {
            self.members = members;
            self.rebuild();
        }
        self.member_list = if self.members.is_empty() {
            MemberList::Failed
        } else {
            MemberList::Ready
        };
        cx.notify();
    }

    /// Rebuild the member rows and the organization lines from the members and the snapshot:
    /// one pass over the directory whatever the channel's size, so the filter only matches
    /// strings.
    fn rebuild(&mut self) {
        if self.members.is_empty() {
            self.rows.clear();
            self.orgs.clear();
            self.filter_choices = Arc::new(Vec::new());
            return;
        }
        let fixtures = Arc::clone(&self.fixtures);
        let own = own_team(&fixtures);
        let profiles = profiles_by_id(fixtures.people());
        let now = now_secs();
        let mut rows: Vec<MemberRow> = self
            .members
            .iter()
            .filter(|member| is_listed(member, &profiles))
            .map(|member| {
                let profile = profiles.get(member).copied();
                let name = profile
                    .map_or(member.as_str(), |user| fixtures.name_of(user))
                    .to_owned();
                MemberRow {
                    id: member.clone(),
                    key: name.to_lowercase(),
                    team: fixtures.external_team(member).map(|team| team.id.clone()),
                    handle: profile.and_then(|user| non_empty(&user.profile.display_name)),
                    job: profile.and_then(|user| non_empty(&user.profile.title)),
                    emoji: profile.and_then(|user| current_status_emoji(&user.profile, now)),
                    manager: self.managers.contains(member),
                    guest: profile
                        .is_some_and(|user| user.is_restricted || user.is_ultra_restricted),
                    name,
                }
            })
            .collect();
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        self.rows = rows;
        let shared = fixtures
            .conversation(&self.channel)
            .is_some_and(|c| c.is_external_connect() || c.is_shared || c.is_org_shared);
        self.orgs = if shared {
            orgs(&own, &self.members, fixtures.people(), &fixtures.teams)
        } else {
            Vec::new()
        };
        let choices = filter_choices(&fixtures, &self.rows);
        if !choices.iter().any(|c| c.filter == self.member_filter) {
            self.member_filter = MemberFilter::All;
        }
        self.filter_choices = Arc::new(choices);
    }

    /// What the Members tab says instead of rows: the load in flight, its failure, a channel
    /// without a list, or a filter matching nobody; `None` when there are rows to show.
    fn member_note(&self, nothing_matches: bool, filtering: bool) -> Option<&'static str> {
        match self.member_list {
            MemberList::Loading => Some("Loading members…"),
            MemberList::Failed => Some("Couldn't load this channel's members."),
            MemberList::Ready if self.members.is_empty() => {
                Some("No member list for this channel.")
            }
            MemberList::Ready if !nothing_matches => None,
            MemberList::Ready if filtering => Some("Nothing matches your search."),
            MemberList::Ready => Some("No members to show."),
        }
    }

    fn conversation(&self) -> Option<&Conversation> {
        self.fixtures.conversation(&self.channel)
    }

    fn needle(&self, cx: &Context<Self>) -> String {
        if self.clear_filter_pending {
            return String::new();
        }
        self.filter.read(cx).value().trim().to_lowercase()
    }

    /// The topic card shows the last save made here until the store's copy arrives.
    fn topic(&self, conversation: &Conversation) -> String {
        self.local_topic
            .clone()
            .or_else(|| conversation.topic.as_ref().map(|topic| topic.value.clone()))
            .unwrap_or_default()
    }

    /// The description card, like [`Self::topic`].
    fn purpose(&self, conversation: &Conversation) -> String {
        self.local_purpose
            .clone()
            .or_else(|| {
                conversation
                    .purpose
                    .as_ref()
                    .map(|purpose| purpose.value.clone())
            })
            .unwrap_or_default()
    }

    /// Dynamic dialog header `(icon, title)` reflecting optimistic renames (`local_name`)
    /// immediately while the dialog stays open.
    pub fn dialog_title(
        &self,
    ) -> (
        Option<gpui_kit::assets::IconName>,
        gpui_kit::gpui::SharedString,
    ) {
        use gpui_kit::assets::IconName;
        use slackless_core::types::ConversationKind;
        let Some(conversation) = self.conversation() else {
            return (None, format!("# {}", self.channel).into());
        };
        let is_mpim = conversation.kind() == ConversationKind::Mpim;
        let name = self
            .local_name
            .as_deref()
            .or(conversation.name.as_deref())
            .unwrap_or_else(|| self.channel.as_str());
        if is_mpim {
            (
                Some(IconName::Users),
                self.fixtures.conversation_label(conversation).into(),
            )
        } else if conversation.is_private {
            (Some(IconName::Lock), name.to_owned().into())
        } else {
            (None, format!("# {name}").into())
        }
    }

    /// Reconcile a change in the Name [`InputState`]: strip any embedded line breaks and clear a
    /// stale validation error once the value actually changes (covers both interactive
    /// [`InputEvent::Change`] edits and programmatic `InputState::set_value` updates, which notify
    /// observers without emitting `InputEvent::Change`).
    fn sync_name_draft(
        &mut self,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = input.read(cx).value();
        let Some(editing) = self.editing.as_mut() else {
            return;
        };
        if editing.field != EditField::Name || raw == editing.last_value {
            return;
        }
        if raw.contains(['\n', '\r']) {
            let cleaned: SharedString = raw.replace(['\r', '\n'], " ").into();
            editing.last_value = cleaned.clone();
            let cleared = editing.error.take().is_some();
            input.update(cx, |state, cx| state.set_value(cleaned, window, cx));
            if cleared {
                cx.notify();
            }
            return;
        }
        editing.last_value = raw;
        if editing.error.take().is_some() {
            cx.notify();
        }
    }

    /// Begin editing `field`: the card swaps to a draft box with Save / Cancel.
    fn edit(&mut self, field: EditField, window: &mut Window, cx: &mut Context<Self>) {
        let conversation = self.conversation().cloned().unwrap_or_default();
        let initial = match field {
            EditField::Name => self
                .local_name
                .clone()
                .or_else(|| conversation.name.clone())
                .unwrap_or_default(),
            EditField::Topic => self.topic(&conversation),
            EditField::Description => self.purpose(&conversation),
        };
        let (draft, last_value, subs) = if field == EditField::Name {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("channel-name"));
            if !initial.is_empty() {
                input.update(cx, |state, cx| state.set_value(initial, window, cx));
            }
            let last_value = input.read(cx).value();
            let subs = vec![
                cx.subscribe_in(
                    &input,
                    window,
                    |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                        InputEvent::PressEnter { .. } => this.save_edit(cx),
                        InputEvent::Change => this.sync_name_draft(input, window, cx),
                        _ => {}
                    },
                ),
                cx.observe_in(&input, window, |this: &mut Self, input, window, cx| {
                    this.sync_name_draft(&input, window, cx);
                }),
            ];
            input.read(cx).focus_handle(cx).focus(window, cx);
            (EditDraft::SingleLine(input), last_value, subs)
        } else {
            let textarea = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(match field {
                        EditField::Topic => "Add a topic",
                        EditField::Description => "Add a description",
                        EditField::Name => "channel-name",
                    })
                    .auto_grow(1, 3)
            });
            if !initial.is_empty() {
                textarea.update(cx, |state, cx| state.set_value(initial, window, cx));
            }
            textarea.read(cx).focus_handle(cx).focus(window, cx);
            (
                EditDraft::MultiLine(textarea),
                SharedString::default(),
                Vec::new(),
            )
        };
        self.editing = Some(Editing {
            field,
            draft,
            error: None,
            last_value,
            _subs: subs,
        });
        cx.notify();
    }

    /// Close the open inline editor without saving changes.
    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            cx.notify();
        }
    }

    /// Save the open draft: the root posts it; the card already shows the new value.
    fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(field) = self.editing.as_ref().map(|editing| editing.field) else {
            return;
        };
        let text = self
            .editing
            .as_ref()
            .map(|editing| editing.draft.value(cx).trim().to_owned())
            .unwrap_or_default();
        match field {
            EditField::Name => {
                let slug = normalize_channel_slug(&text);
                if slug.is_empty() {
                    if let Some(editing) = self.editing.as_mut() {
                        editing.error = Some(
                            "Channel names use lowercase letters, numbers, and hyphens.".to_owned(),
                        );
                    }
                    cx.notify();
                    return;
                }
                self.editing = None;
                self.local_name = Some(slug.clone());
                cx.emit(ChannelDetailsEvent::Rename {
                    channel: self.channel.clone(),
                    name: slug,
                });
            }
            EditField::Topic => {
                self.editing = None;
                self.local_topic = Some(text.clone());
                cx.emit(ChannelDetailsEvent::SetTopic {
                    channel: self.channel.clone(),
                    topic: text,
                });
            }
            EditField::Description => {
                self.editing = None;
                self.local_purpose = Some(text.clone());
                cx.emit(ChannelDetailsEvent::SetPurpose {
                    channel: self.channel.clone(),
                    purpose: text,
                });
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod edit_ux_tests {
    use gpui_kit::component::{Root, WindowExt as _};
    use gpui_kit::gpui::{IntoElement, ParentElement, Render, Styled, div, px};

    use super::*;

    struct EmptyHost;
    impl Render for EmptyHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full()
        }
    }

    #[gpui_kit::gpui::test]
    fn edit_focuses_draft_name_submits_on_enter_validates_slug_and_updates_dialog_title(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fixtures = crate::fixtures::load();
        let ch = ChannelId::from("C_EDIT_UX");
        fixtures.channels.push(Conversation {
            id: ch.clone(),
            name: Some("old-name".into()),
            is_channel: true,
            is_member: true,
            ..Default::default()
        });
        let fx = Arc::new(fixtures);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let fx_in = fx.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let entity = ChannelDetails::new(fx_in, window, cx);
            *slot.borrow_mut() = Some(entity);
            let host = cx.new(|_| EmptyHost);
            Root::new(host, window, cx)
        });
        let details = mounted.borrow_mut().take().expect("ChannelDetails");

        let renamed = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let renamed_sub = renamed.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&details, move |_, ev: &ChannelDetailsEvent, _| {
                if let ChannelDetailsEvent::Rename { name, .. } = ev {
                    renamed_sub.borrow_mut().push(name.clone());
                }
            })
            .detach();
            details.update(cx, |d, cx| {
                d.open(
                    fx.clone(),
                    ch.clone(),
                    Vec::new(),
                    false,
                    DetailsTab::About,
                    cx,
                );
                assert_eq!(d.dialog_title().1.as_ref(), "# old-name");
            });
            let d_in = details.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .title("Channel details")
                    .w(px(580.))
                    .child(d_in.clone())
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));

            // Clicking Edit on Topic/Description uses MultiLine TextareaState; Name uses
            // single-line InputState. All three focus their draft immediately.
            details.update(cx, |d, cx| {
                for field in [EditField::Topic, EditField::Description, EditField::Name] {
                    d.edit(field, window, cx);
                    let editing = d.editing.as_ref().expect("editing active");
                    match field {
                        EditField::Name => {
                            assert!(
                                matches!(editing.draft, EditDraft::SingleLine(_)),
                                "EditField::Name must use single-line InputState"
                            );
                        }
                        EditField::Topic | EditField::Description => {
                            assert!(
                                matches!(editing.draft, EditDraft::MultiLine(_)),
                                "EditField::{field:?} must use multi-line TextareaState"
                            );
                        }
                    }
                    assert!(
                        editing.draft.focus_handle(cx).is_focused(window),
                        "Edit({field:?}) must focus its draft input immediately"
                    );
                }
            });
            let _ = window.draw(cx);
        });

        // Empty / invalid slug keeps editor open and renders inline danger error label.
        vcx.update(|window, cx| {
            let draft = details
                .read(cx)
                .editing
                .as_ref()
                .expect("editing name")
                .draft
                .clone();
            draft.set_value("---", window, cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            details.update(cx, |d, cx| {
                d.save_edit(cx);
                let ed = d.editing.as_ref().expect("invalid slug keeps editor open");
                assert!(
                    ed.error.is_some(),
                    "invalid slug must populate inline validation error"
                );
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(
            renamed.borrow().is_empty(),
            "invalid slug must not emit Rename"
        );
        assert!(
            vcx.debug_bounds("details-edit-error-Name").is_some(),
            "invalid slug must render inline error label details-edit-error-Name"
        );

        // Real user typing in the Name input auto-clears the inline error.
        vcx.simulate_input("a");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let ed = details.read(cx).editing.as_ref().expect("editing name");
            assert!(
                ed.error.is_none(),
                "typing in the Name input must auto-clear the validation error"
            );
        });
        assert!(
            vcx.debug_bounds("details-edit-error-Name").is_none(),
            "inline error label must disappear once the user types in the Name input"
        );

        // Trigger validation error again, then verify programmatic `set_value` ALSO auto-clears
        // the inline error and strips embedded newlines.
        vcx.update(|window, cx| {
            let draft = details
                .read(cx)
                .editing
                .as_ref()
                .expect("editing name")
                .draft
                .clone();
            draft.set_value("!!!", window, cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            details.update(cx, |d, cx| {
                d.save_edit(cx);
                assert!(
                    d.editing.as_ref().expect("editing name").error.is_some(),
                    "re-submitting an invalid slug must restore the validation error"
                );
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("details-edit-error-Name").is_some());

        vcx.update(|window, cx| {
            let draft = details
                .read(cx)
                .editing
                .as_ref()
                .expect("editing name")
                .draft
                .clone();
            draft.set_value("New\n Channel", window, cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let ed = details.read(cx).editing.as_ref().expect("editing name");
            assert!(
                ed.error.is_none(),
                "editing the Name input must auto-clear the validation error"
            );
            assert!(
                !ed.draft.value(cx).contains('\n'),
                "Name draft must strip embedded newlines"
            );
        });
        assert!(
            vcx.debug_bounds("details-edit-error-Name").is_none(),
            "inline error label must disappear once the user edits the Name input"
        );

        // Pressing Enter submits the rename, updates dialog_title(), and keeps the dialog open.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(renamed.borrow().as_slice(), ["new-channel"]);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "PressEnter in Name input must NOT close the Channel Details dialog"
            );
            let d = details.read(cx);
            assert!(d.editing.is_none(), "valid PressEnter must close editor");
            assert_eq!(
                d.dialog_title().1.as_ref(),
                "# new-channel",
                "dialog_title must immediately reflect the renamed channel"
            );
        });

        // Pressing Escape cancels Name (and Topic) inline editing without closing the dialog.
        for field in [EditField::Name, EditField::Topic] {
            vcx.update(|window, cx| {
                details.update(cx, |d, cx| d.edit(field, window, cx));
                let _ = window.draw(cx);
            });
            vcx.simulate_keystrokes("escape");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                assert!(
                    details.read(cx).editing.is_none(),
                    "Escape must cancel {field:?} inline editor"
                );
                assert!(
                    window.has_active_dialog(cx),
                    "Escape while editing {field:?} must keep Channel Details dialog open"
                );
            });
        }
        assert_eq!(
            renamed.borrow().as_slice(),
            ["new-channel"],
            "cancelling Name edit with Escape must not emit another Rename"
        );
    }
}
