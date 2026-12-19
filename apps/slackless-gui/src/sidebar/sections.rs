//! Custom channel sections, starring, notification levels, section filters/sorts, and dialogs.

use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _};
use gpui_kit::gpui::{
    Context, DismissEvent, Div, Focusable as _, ParentElement as _, SharedString, Window, px,
};
use slackless_core::NotifyLevel;
use slackless_core::types::{
    ChannelId, ChannelSection, Conversation, ConversationKind, SectionKind, Ts,
};

use super::helpers::{SectionFormMode, SectionSearch};
use super::{Sidebar, SidebarEvent, Unread};
use crate::avatars::conversation_avatar;
use crate::sidebar_menu::{
    Hidden, HiddenConversations, MenuRow, SectionFilter, SectionMenuInput, SectionSort,
    more_conversations_menu,
};

pub(super) fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

impl Sidebar {
    /// The sidebar's sections: the fixture-mode overlay once anything changed locally,
    /// else the snapshot's.
    pub(super) fn section_set(&self) -> &[ChannelSection] {
        self.local_sections
            .as_deref()
            .unwrap_or(&self.fixtures.sections)
    }

    /// Allocate a fresh monotonic ID for a locally created fixture section (`LLOCAL1`, `LLOCAL2`, …)
    /// so create -> create -> delete -> create never collides with an existing section ID.
    fn alloc_local_section_id(&mut self) -> String {
        loop {
            let id = format!("LLOCAL{}", self.next_local_section_id);
            self.next_local_section_id += 1;
            if !self.section_set().iter().any(|s| s.id == id) {
                return id;
            }
        }
    }

    /// List a section created locally (fixture mode) after the stored ones.
    pub fn add_section(&mut self, name: String, cx: &mut Context<Self>) {
        let id = self.alloc_local_section_id();
        let mut sections = self.section_set().to_vec();
        sections.push(ChannelSection {
            id,
            name,
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: Vec::new(),
        });
        self.local_sections = Some(sections);
        cx.notify();
    }

    /// Fixture mode's row-menu "+ Create new section": create the section and move the
    /// channel into it in one step, as Slack does.
    pub fn add_section_with_channel(
        &mut self,
        name: String,
        channel: ChannelId,
        cx: &mut Context<Self>,
    ) {
        let id = self.alloc_local_section_id();
        let mut sections = self.section_set().to_vec();
        sections.push(ChannelSection {
            id: id.clone(),
            name,
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![channel.clone()],
        });
        for section in sections.iter_mut() {
            if section.kind == SectionKind::Standard && section.id != id {
                section.channel_ids.retain(|other| *other != channel);
            }
        }
        self.local_sections = Some(sections);
        cx.notify();
    }

    /// Fixture mode's rename of a section (live mode's goes through
    /// [`SidebarEvent::RenameSection`]).
    pub fn rename_section_local(&mut self, section: &str, name: &str, cx: &mut Context<Self>) {
        let mut sections = self.section_set().to_vec();
        if let Some(target) = sections.iter_mut().find(|known| known.id == section) {
            target.name = name.to_owned();
            self.local_sections = Some(sections);
            cx.notify();
        }
    }

    /// Fixture mode's section delete; its conversations fall back to their default buckets.
    pub fn delete_section_local(&mut self, section: &str, cx: &mut Context<Self>) {
        let mut sections = self.section_set().to_vec();
        let before = sections.len();
        sections.retain(|known| known.id != section);
        if sections.len() != before {
            self.local_sections = Some(sections);
            cx.notify();
        }
    }

    /// A conversation moved between sections: fixture mode edits the overlay; live mode
    /// asks the root for the `users.channelSections.channels.bulkUpdate` round.
    pub(crate) fn move_channel(
        &mut self,
        channel: ChannelId,
        from: Option<String>,
        to: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if from == to {
            return;
        }
        // Dragging into or out of the local fallback Starred section routes through `toggle_star`,
        // then completes any move into a custom target section.
        let from_local_star = from.as_deref() == Some("local-starred");
        let to_local_star = to.as_deref() == Some("local-starred");
        if from_local_star || to_local_star {
            if to_local_star {
                if !self.is_starred(&channel) {
                    self.toggle_star(channel, cx);
                }
            } else {
                if self.is_starred(&channel) {
                    self.toggle_star(channel.clone(), cx);
                }
                if to.is_some() {
                    self.move_channel(channel, None, to, cx);
                }
            }
            return;
        }
        // Slack refuses section moves into or out of its Starred section: star through
        // `stars.add` / `stars.remove` instead, then move into any other target.
        let stars = (self.section_set().iter())
            .find(|section| section.kind == SectionKind::Stars)
            .map(|section| section.id.clone());
        if !self.fixtures.sample && stars.is_some() && (from == stars || to == stars) {
            let starred = to == stars;
            self.ask_star(&channel, starred);
            cx.emit(SidebarEvent::SetStarred {
                channel: channel.clone(),
                starred,
            });
            if !starred && to.is_some() {
                cx.emit(SidebarEvent::MoveChannel {
                    channel,
                    from: None,
                    to,
                });
            }
            cx.notify();
            return;
        }
        if self.fixtures.sample {
            let mut sections = self.section_set().to_vec();
            for section in sections.iter_mut() {
                if matches!(section.kind, SectionKind::Standard | SectionKind::Stars) {
                    section.channel_ids.retain(|id| *id != channel);
                }
            }
            if let Some(target) = to.as_ref().and_then(|to| {
                sections.iter_mut().find(|section| {
                    section.id == *to
                        && matches!(section.kind, SectionKind::Standard | SectionKind::Stars)
                })
            }) {
                target.channel_ids.push(channel);
            }
            self.local_sections = Some(sections);
            cx.notify();
            return;
        }
        cx.emit(SidebarEvent::MoveChannel { channel, from, to });
    }

    /// Whether `channel` is currently starred (either in the server `Stars` section or in
    /// the local starred set, `F-CORE-019`).
    pub(crate) fn is_starred(&self, channel: &ChannelId) -> bool {
        if let Some(&(starred, _)) = self.pending_star.get(channel) {
            return starred;
        }
        if self.local_starred.contains(channel) {
            return true;
        }
        self.section_set().iter().any(|section| {
            section.kind == SectionKind::Stars && section.channel_ids.contains(channel)
        })
    }

    /// Show `starred` for `channel` until Slack has answered every star asked of it.
    fn ask_star(&mut self, channel: &ChannelId, starred: bool) {
        let in_flight = self.pending_star.get(channel).map_or(0, |&(_, n)| n);
        self.pending_star
            .insert(channel.clone(), (starred, in_flight + 1));
    }

    /// Slack answered one star asked for `channel`; once none is left in flight, the next
    /// snapshot of its sections decides. Returns whether none is left.
    pub(crate) fn star_settled(&mut self, channel: &ChannelId) -> bool {
        let Some((_, in_flight)) = self.pending_star.get_mut(channel) else {
            return false;
        };
        *in_flight = in_flight.saturating_sub(1);
        *in_flight == 0
    }

    /// Star or unstar `channel` (`F-CORE-019`). Uses Slack's `Stars` channel section when
    /// present on the workspace, otherwise toggles the local Starred section at the top of Home.
    pub(crate) fn toggle_star(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        let stars_id = self
            .section_set()
            .iter()
            .find(|section| section.kind == SectionKind::Stars)
            .map(|section| section.id.clone());
        if !self.fixtures.sample {
            // Like Slack's client, star through `stars.add` / `stars.remove` (Slack refuses
            // section moves into Starred); the choice shows until Slack's sections reload.
            // When the workspace has no server `Stars` section yet, mirror into `local_starred`
            // so the channel still renders under Starred until Slack returns one.
            let starred = !self.is_starred(&channel);
            self.ask_star(&channel, starred);
            if stars_id.is_none() {
                if starred {
                    self.local_starred.insert(channel.clone());
                } else {
                    self.local_starred.remove(&channel);
                }
            } else {
                self.local_starred.remove(&channel);
            }
            cx.emit(SidebarEvent::SetStarred { channel, starred });
            cx.notify();
            return;
        }
        if let Some(stars_id) = stars_id {
            let mut updated = self.section_set().to_vec();
            if let Some(target) = updated.iter_mut().find(|s| s.id == stars_id) {
                if target.channel_ids.contains(&channel) {
                    target.channel_ids.retain(|id| *id != channel);
                } else {
                    target.channel_ids.push(channel.clone());
                }
            }
            self.local_sections = Some(updated);
            cx.notify();
            return;
        }
        if !self.local_starred.remove(&channel) {
            self.local_starred.insert(channel);
        }
        cx.notify();
    }

    /// One notification-level choice: fixture mode keeps it locally (the snapshot carries
    /// live ones); live mode asks the root for the `Command::SetNotifyLevel` path.
    pub(crate) fn set_notify(
        &mut self,
        channel: ChannelId,
        level: NotifyLevel,
        cx: &mut Context<Self>,
    ) {
        if self.fixtures.sample {
            self.notify_override.insert(channel, level);
            self.bump_unread_rev();
            cx.notify();
            return;
        }
        cx.emit(SidebarEvent::SetNotifyLevel { channel, level });
    }

    /// A conversation's effective notification level: this session's fixture override, or
    /// the snapshot's.
    pub(super) fn notify_level(&self, channel: &ChannelId) -> Option<NotifyLevel> {
        self.notify_override
            .get(channel)
            .or_else(|| self.fixtures.notify_levels.get(channel))
            .copied()
    }

    /// "Mute all conversations": one choice per unmuted conversation of the section.
    pub(crate) fn mute_section(&mut self, channels: &[ChannelId], cx: &mut Context<Self>) {
        for channel in channels {
            if self.notify_level(channel) != Some(NotifyLevel::Muted) {
                self.set_notify(channel.clone(), NotifyLevel::Muted, cx);
            }
        }
    }

    /// "Mark all as read": every conversation with unread messages in the section, through
    /// the root's existing read path (and, in fixture mode, the local read marks the
    /// snapshot cannot carry).
    pub(crate) fn mark_section_read(&mut self, channels: &[ChannelId], cx: &mut Context<Self>) {
        let watermark = self.read_watermark();
        for channel in channels {
            let Some(conversation) = self
                .fixtures
                .channels
                .iter()
                .chain(&self.fixtures.dms)
                .find(|conversation| conversation.id == *channel)
            else {
                continue;
            };
            if self.unread_in(conversation, watermark.as_ref()).count == 0 {
                continue;
            }
            let latest =
                self.fixtures
                    .counts
                    .get(channel)
                    .and_then(|counts| counts.latest.clone())
                    .or_else(|| {
                        self.fixtures.messages.get(channel).and_then(|history| {
                            history.iter().map(|message| message.ts.clone()).max()
                        })
                    })
                    .or_else(|| {
                        self.fixtures
                            .latest
                            .get(channel)
                            .map(|message| message.ts.clone())
                    });
            if let Some(latest) = latest {
                let cleared_explicit = self.explicit_unread.remove(channel);
                if self.read.insert(channel.clone()) || cleared_explicit {
                    self.bump_unread_rev();
                }
                cx.emit(SidebarEvent::MarkRead {
                    channel: channel.clone(),
                    ts: latest,
                });
            }
        }
        cx.notify();
    }

    /// The section's effective filter: its own choice, or the workspace's "Active only"
    /// default (`All` while the gear menu's toggle is off).
    pub(super) fn section_filter(&self, key: &SharedString) -> SectionFilter {
        self.section_filters.get(key).copied().unwrap_or({
            if self.active_only {
                SectionFilter::ActiveOnly
            } else {
                SectionFilter::All
            }
        })
    }

    pub(crate) fn set_section_filter(
        &mut self,
        key: SharedString,
        filter: SectionFilter,
        cx: &mut Context<Self>,
    ) {
        self.section_filters.insert(key, filter);
        cx.emit(SidebarEvent::SectionPrefsChanged);
        cx.notify();
    }

    /// The section's effective sort: its own choice, or the global Home sort preference
    /// (`0 = Alpha`, `1 = Recency`, `2 = Priority`), with the Direct messages bucket defaulting
    /// to `Recency` under the default preference.
    pub(super) fn section_sort(&self, key: &SharedString, dm: bool) -> SectionSort {
        if let Some(&sort) = self.section_sorts.get(key) {
            return sort;
        }
        if self.home_prefs.sort == 2 {
            SectionSort::Priority
        } else if dm || self.home_prefs.sort == 1 {
            SectionSort::Recency
        } else {
            SectionSort::Alpha
        }
    }

    pub(crate) fn set_section_sort(
        &mut self,
        key: SharedString,
        sort: SectionSort,
        cx: &mut Context<Self>,
    ) {
        self.section_sorts.insert(key, sort);
        cx.emit(SidebarEvent::SectionPrefsChanged);
        cx.notify();
    }

    /// Toggle a sidebar section's collapsed state and persist via [`SidebarEvent::SectionPrefsChanged`].
    pub(super) fn toggle_section_collapsed(&mut self, key: SharedString, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&key) {
            self.collapsed.insert(key);
        }
        cx.emit(SidebarEvent::SectionPrefsChanged);
        cx.notify();
    }

    /// Snapshot per-section filter, sort, and collapse choices for SQLite `local_state` persistence.
    pub(crate) fn export_section_prefs(&self) -> crate::bridge::SectionPrefs {
        crate::bridge::SectionPrefs {
            filters: self
                .section_filters
                .iter()
                .map(|(k, &v)| (k.to_string(), v))
                .collect(),
            sorts: self
                .section_sorts
                .iter()
                .map(|(k, &v)| (k.to_string(), v))
                .collect(),
            collapsed: Some(self.collapsed.iter().map(|k| k.to_string()).collect()),
        }
    }

    /// Restore per-section filter, sort, and collapse choices loaded from SQLite `local_state`.
    pub(crate) fn restore_section_prefs(
        &mut self,
        prefs: crate::bridge::SectionPrefs,
        cx: &mut Context<Self>,
    ) {
        self.section_filters = prefs
            .filters
            .into_iter()
            .map(|(k, v)| (SharedString::from(k), v))
            .collect();
        self.section_sorts = prefs
            .sorts
            .into_iter()
            .map(|(k, v)| (SharedString::from(k), v))
            .collect();
        if let Some(collapsed) = prefs.collapsed {
            self.collapsed = collapsed.into_iter().map(SharedString::from).collect();
        }
        cx.notify();
    }

    /// "Search in this section": the find field filters the list, so it takes the focus.
    pub(crate) fn focus_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find
            .update(cx, |state, cx| state.focus_handle(cx).focus(window, cx));
    }

    /// The row menu's "Channel details": the root owns the dialog.
    pub(crate) fn open_details(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        cx.emit(SidebarEvent::OpenChannelDetails(channel));
    }

    /// The row menu's "Leave channel": the root's existing leave path.
    pub(crate) fn leave(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        cx.emit(SidebarEvent::LeaveChannel(channel));
    }

    pub(crate) fn open_in_new_window(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        cx.emit(SidebarEvent::OpenInNewWindow(channel));
    }

    /// The rows a section's menus and popover list: this menu's labels and glyphs.
    pub(crate) fn menu_rows(&self, ids: &[ChannelId]) -> Vec<MenuRow> {
        let watermark = self.read_watermark();
        ids.iter()
            .filter_map(|id| {
                let conversation = self.fixtures.conversation(id)?;
                let label = self.fixtures.conversation_label(conversation).to_owned();
                Some(MenuRow {
                    id: id.clone(),
                    label,
                    private: matches!(conversation.kind(), ConversationKind::PrivateChannel),
                    is_dm: matches!(
                        conversation.kind(),
                        ConversationKind::Im | ConversationKind::Mpim
                    ),
                    unread: self.unread_in(conversation, watermark.as_ref()).count > 0,
                })
            })
            .collect()
    }

    /// A DM menu row's avatar, cut out of the menu's surface.
    pub(crate) fn menu_avatar(&self, id: &ChannelId, cx: &gpui_kit::gpui::App) -> Option<Div> {
        let conversation = self.fixtures.conversation(id)?;
        Some(conversation_avatar(
            &self.fixtures,
            conversation,
            20.,
            cx.theme().popover,
            cx,
        ))
    }

    /// One section menu's whole input, gathered as the menu opens (never per frame): the
    /// section's channels, the ones its rows leave out, and the mark-read / mute targets.
    pub(super) fn section_menu_input(
        &self,
        key: SharedString,
        section: Option<&str>,
        title: String,
        ids: &[ChannelId],
    ) -> SectionMenuInput {
        let section = section
            .and_then(|id| self.section_set().iter().find(|known| known.id == id))
            .cloned();
        let watermark = self.read_watermark();
        let (mut unread, mut unmuted) = (Vec::new(), Vec::new());
        for id in ids {
            let Some(conversation) = self.fixtures.conversation(id) else {
                continue;
            };
            if self.unread_in(conversation, watermark.as_ref()).count > 0 {
                unread.push(id.clone());
            }
            if self.notify_level(id) != Some(NotifyLevel::Muted) {
                unmuted.push(id.clone());
            }
        }
        let is_dm = key.as_ref() == "dms"
            || section
                .as_ref()
                .is_some_and(|s| s.kind == SectionKind::DirectMessages);
        let recent = is_dm || self.home_prefs.sort == 1;
        let sort = if self.home_prefs.sort == 2 && !self.section_sorts.contains_key(&key) {
            SectionSort::Priority
        } else {
            self.section_sort(&key, recent)
        };
        let filter = self.section_filter(&key);
        let hidden = self.hidden_conversations(&key, ids);
        SectionMenuInput {
            key,
            title,
            section,
            hidden,
            unread,
            unmuted,
            filter,
            sort,
        }
    }

    /// The conversations of `ids` (the section keyed `key`) its rows leave out, grouped by
    /// why ([`Self::hidden_reason`]).
    pub(super) fn hidden_conversations(
        &self,
        key: &SharedString,
        ids: &[ChannelId],
    ) -> HiddenConversations {
        let (open, filter) = (!self.collapsed.contains(key), self.section_filter(key));
        let watermark = self.read_watermark();
        let now_secs = now_epoch_secs();
        let mut hidden = HiddenConversations::default();
        for conversation in ids.iter().filter_map(|id| self.fixtures.conversation(id)) {
            let unread = self.unread_in(conversation, watermark.as_ref());
            if let Some(why) = self.hidden_reason_at(conversation, unread, filter, open, now_secs) {
                hidden.push(why, conversation.id.clone());
            }
        }
        hidden
    }

    /// Open `key`'s "More conversations" popover over the section as it is now: "Mark all
    /// as read" while anything in it is unread, then what its rows leave out.
    pub(super) fn open_more_conversations(
        &mut self,
        key: &SharedString,
        ids: &[ChannelId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hidden = self.hidden_conversations(key, ids);
        let watermark = self.read_watermark();
        let mark: Vec<ChannelId> = ids
            .iter()
            .filter(|id| {
                self.fixtures
                    .conversation(id)
                    .is_some_and(|c| self.unread_in(c, watermark.as_ref()).count > 0)
            })
            .cloned()
            .collect();
        let this = cx.entity().downgrade();
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            more_conversations_menu(
                menu.min_w(px(300.)).max_w(px(300.)),
                &hidden,
                mark,
                |ids| self.menu_rows(ids),
                &this,
            )
        });
        let dismiss = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.section_search = None;
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.section_search = Some(SectionSearch {
            key: key.clone(),
            menu,
            _dismiss: dismiss,
        });
        cx.notify();
    }

    /// Why the section leaves `conversation` out of its rows, by Slack's rules in Slack's
    /// order; `None` keeps it. The open conversation always stays. A muted one leaves unless
    /// something mentions you there (Slack's "Mute and hide"); a collapsed section keeps
    /// only the conversations that mention you; an expanded one applies its filter. What
    /// leaves is grouped as the "More conversations" popover lists it: dormant (under
    /// "Active only"), then muted, then unread, then read.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn hidden_reason(
        &self,
        conversation: &Conversation,
        unread: Unread,
        filter: SectionFilter,
        open: bool,
    ) -> Option<Hidden> {
        self.hidden_reason_at(conversation, unread, filter, open, now_epoch_secs())
    }

    pub(super) fn hidden_reason_at(
        &self,
        conversation: &Conversation,
        unread: Unread,
        filter: SectionFilter,
        open: bool,
        now_secs: i64,
    ) -> Option<Hidden> {
        if conversation.id == self.selected {
            return None;
        }
        let muted = !self.home_prefs.show_muted
            && self.notify_level(&conversation.id) == Some(NotifyLevel::Muted);
        let dormant =
            filter == SectionFilter::ActiveOnly && self.is_dormant_at(conversation, now_secs);
        let listed = if muted || !open {
            unread.mentions > 0
        } else {
            match filter {
                SectionFilter::ActiveOnly => unread.count > 0 || !dormant,
                SectionFilter::All => true,
                SectionFilter::Unreads => unread.count > 0,
                SectionFilter::Mentions => unread.mentions > 0,
            }
        };
        if listed {
            return None;
        }
        Some(if dormant {
            Hidden::Dormant
        } else if muted {
            Hidden::Muted
        } else if unread.count > 0 {
            Hidden::Unread
        } else {
            Hidden::Read
        })
    }

    /// Whether Slack marks the conversation dormant ("No messages in at least 30 days"),
    /// #general included. The archive keeps the flag Slack last reported until it refreshes the
    /// conversation, so one with a message inside those 30 days since is active again, as
    /// Slack's next report has it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn is_dormant(&self, conversation: &Conversation) -> bool {
        self.is_dormant_at(conversation, now_epoch_secs())
    }

    /// Effective latest message timestamp for `channel`: fresher store read (`fresh_latest`),
    /// else live `counts.latest`, else snapshot `fixtures.latest`, else the last message in
    /// `fixtures.messages`.
    pub(super) fn effective_latest_ts(&self, channel: &ChannelId) -> Option<&Ts> {
        if let Some(fresh) = self.fresh_latest.get(channel) {
            return fresh.as_ref().map(|m| &m.ts);
        }
        self.fixtures
            .counts
            .get(channel)
            .and_then(|counts| counts.latest.as_ref())
            .or_else(|| self.fixtures.latest.get(channel).map(|m| &m.ts))
            .or_else(|| {
                self.fixtures
                    .messages
                    .get(channel)
                    .and_then(|history| history.last().map(|m| &m.ts))
            })
    }

    /// Whether `conversation` matches a lowercased sidebar filter `query` (its display label, or
    /// for 1:1 and group DMs any participant's handle / `@handle` / display name / real name).
    pub(super) fn matches_filter_query(&self, conversation: &Conversation, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let is_dm = matches!(
            conversation.kind(),
            ConversationKind::Im | ConversationKind::Mpim
        );
        let (at_only, needle) = match query.strip_prefix('@') {
            Some(rest) => (true, rest),
            None => (false, query),
        };
        if at_only && !is_dm {
            return false;
        }
        if needle.is_empty() {
            return is_dm;
        }
        if self
            .fixtures
            .conversation_label(conversation)
            .to_lowercase()
            .contains(needle)
        {
            return true;
        }
        if !is_dm {
            return false;
        }
        let user_matches = |uid: &slackless_core::types::UserId| {
            let Some(user) = self.fixtures.user(uid) else {
                return false;
            };
            user.name.to_lowercase().contains(needle)
                || user
                    .profile
                    .display_name
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(needle))
                || user
                    .profile
                    .real_name
                    .as_deref()
                    .or(user.real_name.as_deref())
                    .is_some_and(|s| s.to_lowercase().contains(needle))
        };
        match conversation.kind() {
            ConversationKind::Im => conversation.user.as_ref().is_some_and(user_matches),
            ConversationKind::Mpim => conversation
                .members
                .iter()
                .filter(|uid| **uid != self.fixtures.self_user)
                .any(user_matches),
            _ => false,
        }
    }

    /// Top matching conversation for pressing Enter in the Home (`is_dm == false`) or DM
    /// (`is_dm == true`) sidebar filter box.
    pub(super) fn top_find_match(&self, is_dm: bool) -> Option<ChannelId> {
        if is_dm {
            let query = self.dm_find_query.as_str();
            if query.is_empty() {
                return None;
            }
            let watermark = self.read_watermark();
            let mut dms: Vec<(&Conversation, Option<&slackless_core::types::Message>)> = self
                .fixtures
                .dms
                .iter()
                .filter(|dm| {
                    !dm.user.as_ref().is_some_and(|user| {
                        matches!(user.as_str(), "USLACKBOT" | "USLACK")
                            || self.fixtures.user(user).is_some_and(|u| u.is_bot)
                    })
                })
                .filter(|dm| self.matches_filter_query(dm, query))
                .filter(|dm| {
                    !self.dm_unreads_only || self.unread_in(dm, watermark.as_ref()).count > 0
                })
                .map(|dm| (dm, self.dm_latest(dm)))
                .collect();
            dms.sort_by(|a, b| b.1.map(|m| &m.ts).cmp(&a.1.map(|m| &m.ts)));
            return dms.first().map(|(dm, _)| dm.id.clone());
        }
        let query = self.find_query.as_str();
        if query.is_empty() {
            return None;
        }
        if let Some((id, _)) = self.rows.borrow().iter().find(|(id, _)| {
            self.listed_conversation(id)
                .is_some_and(|c| self.matches_filter_query(c, query))
        }) {
            return Some(id.clone());
        }
        self.home_channels()
            .chain(&self.fixtures.dms)
            .find(|c| self.matches_filter_query(c, query))
            .map(|c| c.id.clone())
    }

    pub(super) fn is_dormant_at(&self, conversation: &Conversation, now_secs: i64) -> bool {
        const DORMANT_AFTER_SECS: i64 = 30 * 86_400;
        let flagged = (conversation.properties.as_ref())
            .and_then(|properties| properties.extra.get("is_dormant"))
            .and_then(|dormant| dormant.as_bool())
            .unwrap_or(false);
        if !flagged {
            return false;
        }
        let latest = self
            .effective_latest_ts(&conversation.id)
            .and_then(Ts::secs);
        latest.is_none_or(|secs| now_secs - secs >= DORMANT_AFTER_SECS)
    }

    /// Whether a DM belongs in the sidebar: Slack lists it while it is open (`client.counts`
    /// lists exactly those, and `im_open` / `mpim_open` since mark it); a closed one stays in
    /// the DMs tab only. Until counts arrive (startup, offline) every DM is listed, as
    /// channels are.
    pub(super) fn dm_open(&self, dm: &Conversation) -> bool {
        let counts = &self.fixtures.counts;
        dm.is_open || counts.is_empty() || counts.contains_key(&dm.id)
    }

    /// The gear menu's "Create a channel section": the dialog over a fresh name field.
    pub(crate) fn open_section_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.section_form_mode = SectionFormMode::Create;
        self.section_form
            .update(cx, |form, cx| form.open(window, cx));
        let form = self.section_form.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Create a channel section")
                .w(px(440.))
                .child(form.clone())
        });
    }

    /// A section's "Rename": the same dialog seeded with the current name.
    pub(crate) fn open_rename_section(
        &mut self,
        section: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.section_form_mode = SectionFormMode::Rename(section);
        self.section_form
            .update(cx, |form, cx| form.open_editing(&name, window, cx));
        let form = self.section_form.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Rename section")
                .w(px(440.))
                .child(form.clone())
        });
    }

    /// The row menu's "+ Create new section": the dialog, and the channel moves into the
    /// fresh section once it confirms.
    pub(crate) fn open_create_with_channel(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.section_form_mode = SectionFormMode::CreateWithChannel(channel);
        self.section_form
            .update(cx, |form, cx| form.open(window, cx));
        let form = self.section_form.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Create a channel section")
                .w(px(440.))
                .child(form.clone())
        });
    }

    /// "Delete section", behind Slack's confirmation: the section's channels fall back to
    /// their default buckets.
    pub(crate) fn ask_delete_section(
        &mut self,
        section: &ChannelSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        let id = section.id.clone();
        let name = section.name.clone();
        crate::ui::ConfirmDialog::new(
            format!("Delete {name}?"),
            format!("Any channels in {name} will move back to their default sections."),
            "Delete section",
        )
        .danger()
        .width(px(440.))
        .open(window, cx, move |_, cx| {
            let _ = this.update(cx, |_, cx| {
                cx.emit(SidebarEvent::DeleteSection {
                    section: id.clone(),
                })
            });
        });
    }
}
