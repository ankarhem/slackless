//! Drafts & sent (docs/research/api-messaging.md, drafts + `chat.scheduleMessage`): an
//! in-memory store of per-conversation composer drafts, scheduled messages and messages sent
//! this session, and the view that replaces the message column while it is open (tabs
//! Drafts / Scheduled / Sent, like Slack's "Drafts & sent").
//!
//! The root saves the composer's text here whenever the open conversation (or workspace)
//! changes and loads it back on return. Scheduled messages are not delivered by a timer in
//! fixture mode; "Send now" delivers one immediately and "Cancel" drops it.
//!
//! `DraftsView::new(&mut App) -> Entity<DraftsView>`
//! emits `DraftsEvent::Open { workspace, channel, thread_ts }` / `DraftsEvent::SendNow(Entry)` /
//! `DraftsEvent::Close`

use std::ops::Range;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use slackless_core::types::{ChannelId, time};

const DAY: u64 = 86_400;
const HOUR: u64 = 3_600;
/// Uniform height of one row in the virtualized Drafts / Scheduled / Sent list.
const ROW_HEIGHT: f32 = 60.;

/// Unix seconds now.
pub fn now_secs() -> u64 {
    time::now_epoch_secs().max(0) as u64
}

/// The composer's "Schedule for later" presets (times are UTC in fixture mode).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SendLater {
    InThirtyMinutes,
    InOneHour,
    TomorrowMorning,
    NextMonday,
}

impl SendLater {
    pub const ALL: [SendLater; 4] = [
        SendLater::InThirtyMinutes,
        SendLater::InOneHour,
        SendLater::TomorrowMorning,
        SendLater::NextMonday,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SendLater::InThirtyMinutes => "In 30 minutes",
            SendLater::InOneHour => "In 1 hour",
            SendLater::TomorrowMorning => "Tomorrow at 9:00",
            SendLater::NextMonday => "Monday at 9:00",
        }
    }

    /// Delivery time in unix seconds, counted from `now` using the user's local timezone.
    pub fn at(self, now: u64) -> u64 {
        self.at_with_offset(now, crate::messages::local_offset_now())
    }

    /// Pure local-timezone schedule calculation with an explicit UTC offset in seconds.
    pub fn at_with_offset(self, now: u64, offset_secs: i64) -> u64 {
        match self {
            SendLater::InThirtyMinutes => return now.saturating_add(HOUR / 2),
            SendLater::InOneHour => return now.saturating_add(HOUR),
            _ => {}
        }
        let local_now = i64::try_from(now)
            .unwrap_or(i64::MAX)
            .saturating_add(offset_secs);
        let today = local_now.div_euclid(DAY as i64);
        let local_target = match self {
            SendLater::TomorrowMorning => today
                .saturating_add(1)
                .saturating_mul(DAY as i64)
                .saturating_add(9 * HOUR as i64),
            SendLater::NextMonday => {
                // Day 0 (1970-01-01) was a Thursday; Monday = 0.
                let weekday = (today.rem_euclid(7) + 3) % 7;
                today
                    .saturating_add(7 - weekday)
                    .saturating_mul(DAY as i64)
                    .saturating_add(9 * HOUR as i64)
            }
            SendLater::InThirtyMinutes | SendLater::InOneHour => unreachable!(),
        };
        local_target.saturating_sub(offset_secs).max(0) as u64
    }
}

/// "Today 14:05" / "Tomorrow 09:00" / "Mon 09:00" / "Yesterday 08:12" in the user's local timezone.
pub fn when_label(at: u64, now: u64) -> String {
    when_label_with_offset(at, now, crate::messages::local_offset_now())
}

/// Pure local-timezone label formatter with an explicit UTC offset in seconds.
pub fn when_label_with_offset(at: u64, now: u64, offset_secs: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local_at = i64::try_from(at)
        .unwrap_or(i64::MAX)
        .saturating_add(offset_secs);
    let local_now = i64::try_from(now)
        .unwrap_or(i64::MAX)
        .saturating_add(offset_secs);
    let day = local_at.div_euclid(DAY as i64);
    let today = local_now.div_euclid(DAY as i64);
    let secs_in_day = local_at.rem_euclid(DAY as i64) as u64;
    let clock = format!("{:02}:{:02}", secs_in_day / HOUR, (secs_in_day % HOUR) / 60);
    let delta = day.saturating_sub(today);
    let date = match delta {
        0 => "Today".to_owned(),
        1 => "Tomorrow".to_owned(),
        -1 => "Yesterday".to_owned(),
        d if d.unsigned_abs() <= 6 => {
            let (year, month, dom) = time::civil_from_days(day);
            WEEKDAYS[time::weekday_sunday0(year, month, dom) as usize].to_owned()
        }
        _ => {
            let (year, month, dom) = time::civil_from_days(day);
            let mon = MONTHS[(month.saturating_sub(1) as usize).min(11)];
            let (now_year, _, _) = time::civil_from_days(today);
            if year != now_year {
                format!("{mon} {dom}, {year}")
            } else {
                format!("{mon} {dom}")
            }
        }
    };
    format!("{date} {clock}")
}

/// One draft, scheduled or sent message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Slack's `scheduled_message_id` for a live scheduled message (`None` for local entries).
    pub id: Option<String>,
    /// Index into the workspace list the conversation belongs to.
    pub workspace: usize,
    pub channel: ChannelId,
    /// Optional parent thread timestamp when scheduling a thread reply.
    pub thread_ts: Option<slackless_core::types::Ts>,
    /// Conversation label at the time of writing (`# name` / peer names).
    pub label: String,
    pub text: String,
    /// Unix seconds: last edit, delivery time or send time.
    pub at: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DraftsTab {
    Drafts,
    Scheduled,
    Sent,
}

pub enum DraftsEvent {
    Open {
        workspace: usize,
        channel: ChannelId,
        thread_ts: Option<slackless_core::types::Ts>,
    },
    /// Deliver a scheduled message now (already removed from the schedule).
    SendNow(Entry),
    /// Edit a pending scheduled message (kept in the schedule until saved).
    EditScheduled(Entry),
    /// Reschedule a pending scheduled message (kept in the schedule until confirmed).
    RescheduleScheduled(Entry),
    /// Cancel a pending scheduled message (already removed from the schedule).
    CancelScheduled(Entry),
    /// A saved draft was deleted from the Drafts tab.
    Deleted {
        workspace: usize,
        channel: ChannelId,
    },
    Close,
}

pub struct DraftsView {
    focus: FocusHandle,
    workspace: usize,
    tab: DraftsTab,
    /// Keyboard-selected row index within the active tab's entries (`Up` / `Down` / `Enter`).
    selected: Option<usize>,
    /// Tracks virtualized `drafts-list` so keyboard stepping scrolls the selected row into view.
    scroll_handle: UniformListScrollHandle,
    drafts: Vec<Entry>,
    scheduled: Vec<Entry>,
    sent: Vec<Entry>,
    /// Optimistic scheduled entries (`id: None`) canceled or sent-now before Slack's
    /// `Event::MessageScheduled` returned their `scheduled_message_id`. When confirmation arrives,
    /// we immediately emit `DraftsEvent::CancelScheduled` with the confirmed id so Slack deletes it.
    canceled_optimistic: Vec<(usize, ChannelId, u64)>,
}

impl EventEmitter<DraftsEvent> for DraftsView {}

impl Focusable for DraftsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DraftsView {
    pub fn new(cx: &mut App) -> Entity<DraftsView> {
        cx.new(|cx| DraftsView {
            focus: cx.focus_handle(),
            workspace: 0,
            tab: DraftsTab::Drafts,
            selected: None,
            scroll_handle: UniformListScrollHandle::new(),
            drafts: Vec::new(),
            scheduled: Vec::new(),
            sent: Vec::new(),
            canceled_optimistic: Vec::new(),
        })
    }

    /// Scope rendered tabs, entries, and `draft_count()` to the active `workspace`.
    pub fn set_workspace(&mut self, workspace: usize, cx: &mut Context<Self>) {
        if self.workspace != workspace {
            self.workspace = workspace;
            self.selected = None;
            self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
            cx.notify();
        }
    }

    /// Save the draft of one conversation; blank text removes it.
    pub fn set_draft(&mut self, entry: Entry, cx: &mut Context<Self>) {
        self.drafts
            .retain(|d| !(d.workspace == entry.workspace && d.channel == entry.channel));
        if !entry.text.trim().is_empty() {
            self.drafts.insert(0, entry);
        }
        cx.notify();
    }

    /// The saved draft of one conversation.
    pub fn draft(&self, workspace: usize, channel: &ChannelId) -> Option<String> {
        self.drafts
            .iter()
            .find(|d| d.workspace == workspace && d.channel == *channel)
            .map(|d| d.text.clone())
    }

    /// Count of saved drafts in the currently active workspace.
    #[cfg(test)]
    pub fn draft_count(&self) -> usize {
        self.draft_count_for(self.workspace)
    }

    /// Count of saved drafts in `workspace`.
    pub fn draft_count_for(&self, workspace: usize) -> usize {
        self.drafts
            .iter()
            .filter(|d| d.workspace == workspace)
            .count()
    }

    /// All saved drafts for `workspace`, newest first.
    pub fn drafts_for(&self, workspace: usize) -> Vec<Entry> {
        self.drafts
            .iter()
            .filter(|d| d.workspace == workspace)
            .cloned()
            .collect()
    }

    /// Restore persisted drafts at launch (replacing any existing entries for their workspaces).
    pub fn load_drafts(&mut self, entries: Vec<Entry>, cx: &mut Context<Self>) {
        for entry in entries {
            if !entry.text.trim().is_empty() {
                self.drafts
                    .retain(|d| !(d.workspace == entry.workspace && d.channel == entry.channel));
                self.drafts.push(entry);
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn scheduled_count(&self) -> usize {
        self.scheduled.len()
    }

    pub fn schedule(&mut self, entry: Entry, cx: &mut Context<Self>) {
        let at = entry.at;
        let index = self.scheduled.partition_point(|s| s.at <= at);
        self.scheduled.insert(index, entry);
        cx.notify();
    }

    /// Put a scheduled entry back after a canceled send guard, clearing one matching pending
    /// optimistic-cancel marker recorded when "Send now" removed it.
    pub fn restore_scheduled(&mut self, entry: Entry, cx: &mut Context<Self>) {
        if entry.id.is_none()
            && let Some(pos) = self.canceled_optimistic.iter().position(|(ws, ch, at)| {
                *ws == entry.workspace && *ch == entry.channel && *at == entry.at
            })
        {
            self.canceled_optimistic.remove(pos);
        }
        self.schedule(entry, cx);
    }

    /// Pending scheduled top-level messages for one conversation, paired with their index in
    /// `scheduled` (earliest first), excluding scheduled thread replies so they never appear in
    /// the main channel banner above the composer.
    pub fn scheduled_for_channel(
        &self,
        workspace: usize,
        channel: &ChannelId,
    ) -> Vec<(usize, Entry)> {
        self.scheduled
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.workspace == workspace && e.channel == *channel && e.thread_ts.is_none()
            })
            .map(|(ix, e)| (ix, e.clone()))
            .collect()
    }

    /// If an earlier optimistic scheduled entry at `(workspace, channel, post_at)` was already
    /// canceled or sent-now before Slack confirmed it, consume that FIFO marker and immediately
    /// emit `DraftsEvent::CancelScheduled` carrying `id` so Slack deletes it. Returns `true` when
    /// `id` belonged to a canceled optimistic request.
    pub fn consume_canceled_optimistic(
        &mut self,
        workspace: usize,
        channel: &ChannelId,
        post_at: u64,
        id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(pos) = self
            .canceled_optimistic
            .iter()
            .position(|(ws, ch, at)| *ws == workspace && ch == channel && *at == post_at)
        {
            self.canceled_optimistic.remove(pos);
            cx.emit(DraftsEvent::CancelScheduled(Entry {
                id: Some(id.to_owned()),
                workspace,
                channel: channel.clone(),
                thread_ts: None,
                label: String::new(),
                text: String::new(),
                at: post_at,
            }));
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Discard one matching FIFO `canceled_optimistic` marker without emitting
    /// `DraftsEvent::CancelScheduled` (used when `App::in_flight_schedules` has already handled
    /// deleting or dropping the canceled optimistic request).
    pub fn discard_canceled_optimistic(
        &mut self,
        workspace: usize,
        channel: &ChannelId,
        post_at: u64,
    ) -> bool {
        if let Some(pos) = self
            .canceled_optimistic
            .iter()
            .position(|(ws, ch, at)| *ws == workspace && ch == channel && *at == post_at)
        {
            self.canceled_optimistic.remove(pos);
            true
        } else {
            false
        }
    }

    /// Stamp `id` onto an optimistic (`id: None`) scheduled entry without checking
    /// `canceled_optimistic` (used when `App::in_flight_schedules` has already resolved FIFO
    /// ordering across regular schedules, cancellations, and replacements).
    pub fn confirm_optimistic_entry(
        &mut self,
        target: &Entry,
        id: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let pos = self
            .scheduled
            .iter()
            .position(|e| {
                e.workspace == target.workspace
                    && e.channel == target.channel
                    && e.id.is_none()
                    && e.at == target.at
                    && e.thread_ts == target.thread_ts
                    && e.text == target.text
            })
            .or_else(|| {
                self.scheduled.iter().position(|e| {
                    e.workspace == target.workspace
                        && e.channel == target.channel
                        && e.id.is_none()
                        && e.at == target.at
                })
            });
        if let Some(pos) = pos {
            self.scheduled[pos].id = Some(id);
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Remove ONLY the single unconfirmed local optimistic scheduled entry (`id.is_none()`)
    /// matching `target`, leaving any other concurrently in-flight scheduled entries untouched.
    pub fn drop_one_pending_scheduled(&mut self, target: &Entry, cx: &mut Context<Self>) -> bool {
        let pos = self
            .scheduled
            .iter()
            .position(|e| {
                e.workspace == target.workspace
                    && e.channel == target.channel
                    && e.id.is_none()
                    && e.at == target.at
                    && e.thread_ts == target.thread_ts
                    && e.text == target.text
            })
            .or_else(|| {
                self.scheduled.iter().position(|e| {
                    e.workspace == target.workspace
                        && e.channel == target.channel
                        && e.id.is_none()
                        && e.at == target.at
                })
            });
        if let Some(pos) = pos {
            self.scheduled.remove(pos);
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Attach Slack's authoritative `scheduled_message_id` to an optimistic local scheduled entry
    /// once `Event::MessageScheduled` confirms it, so immediate Cancel / Send now reaches Slack.
    /// Checks `canceled_optimistic` first (FIFO order) so a canceled earlier request at the same
    /// `(workspace, channel, post_at)` is deleted rather than inverting IDs with a newer entry.
    pub fn confirm_scheduled(
        &mut self,
        workspace: usize,
        channel: &ChannelId,
        post_at: u64,
        id: String,
        cx: &mut Context<Self>,
    ) {
        if self.consume_canceled_optimistic(workspace, channel, post_at, &id, cx) {
            return;
        }
        if let Some(entry) = self.scheduled.iter_mut().find(|e| {
            e.workspace == workspace && e.channel == *channel && e.id.is_none() && e.at == post_at
        }) {
            entry.id = Some(id);
            cx.notify();
        }
    }

    /// Remove and return the scheduled entry at `index`.
    #[cfg(test)]
    pub fn take_scheduled(&mut self, index: usize, cx: &mut Context<Self>) -> Option<Entry> {
        if index < self.scheduled.len() {
            let entry = self.scheduled.remove(index);
            cx.notify();
            Some(entry)
        } else {
            None
        }
    }

    /// Remove unconfirmed local optimistic scheduled entries (`id.is_none()`) for `workspace`
    /// when Slack rejects `chat.scheduleMessage` / `drafts.create`.
    pub fn drop_pending_scheduled(&mut self, workspace: usize, cx: &mut Context<Self>) {
        let before = self.scheduled.len();
        self.scheduled
            .retain(|e| !(e.workspace == workspace && e.id.is_none()));
        self.canceled_optimistic
            .retain(|(ws, _, _)| *ws != workspace);
        if self.scheduled.len() != before {
            cx.notify();
        }
    }

    /// Replace `workspace`'s confirmed scheduled list with Slack's authoritative
    /// `chat.scheduledMessages.list` entries, sorted earliest first, while preserving any
    /// in-flight optimistic (`id.is_none()`) entries not yet echoed by the server.
    pub fn set_remote_scheduled(
        &mut self,
        workspace: usize,
        entries: Vec<Entry>,
        cx: &mut Context<Self>,
    ) {
        self.scheduled.retain(|e| {
            if e.workspace != workspace {
                return true;
            }
            if e.id.is_some() {
                return false;
            }
            // Keep optimistic entries unless the server already returned a matching scheduled item.
            !entries.iter().any(|remote| {
                remote.channel == e.channel
                    && remote.at == e.at
                    && remote.thread_ts == e.thread_ts
                    && remote.text == e.text
            })
        });
        self.scheduled.extend(entries);
        self.scheduled.sort_by_key(|e| e.at);
        cx.notify();
    }

    pub fn record_sent(&mut self, entry: Entry, cx: &mut Context<Self>) {
        self.sent.insert(0, entry);
        cap_sent_per_workspace(&mut self.sent, 100);
        cx.notify();
    }

    /// Merge persisted recent sent messages from the local SQLite store for `workspace`,
    /// deduplicating against in-session entries and sorting newest first (capped per workspace).
    pub fn set_stored_sent(
        &mut self,
        _workspace: usize,
        stored: Vec<Entry>,
        cx: &mut Context<Self>,
    ) {
        for entry in stored {
            let duplicate = self.sent.iter().any(|existing| {
                existing.workspace == entry.workspace
                    && existing.channel == entry.channel
                    && existing.at.abs_diff(entry.at) <= 5
                    && (existing.text == entry.text
                        || (existing.thread_ts == entry.thread_ts
                            && slackless_core::domain::mrkdwn::mrkdwn_to_plain(&existing.text)
                                == slackless_core::domain::mrkdwn::mrkdwn_to_plain(&entry.text)))
            });
            if !duplicate {
                self.sent.push(entry);
            }
        }
        self.sent.sort_by_key(|a| std::cmp::Reverse(a.at));
        cap_sent_per_workspace(&mut self.sent, 100);
        cx.notify();
    }

    fn delete_draft(
        &mut self,
        workspace: usize,
        channel: &ChannelId,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(pos) = self
            .drafts
            .iter()
            .position(|e| e.workspace == workspace && e.channel == *channel)
        {
            self.drafts.remove(pos);
            cx.emit(DraftsEvent::Deleted {
                workspace,
                channel: channel.clone(),
            });
            cx.notify();
            true
        } else {
            false
        }
    }

    fn find_matching_scheduled_pos(
        &self,
        workspace: usize,
        channel: &ChannelId,
        at: u64,
        id: Option<&str>,
        thread_ts: Option<&slackless_core::types::Ts>,
        text: &str,
    ) -> Option<usize> {
        self.scheduled
            .iter()
            .position(|e| {
                e.workspace == workspace
                    && e.channel == *channel
                    && e.at == at
                    && e.id.as_deref() == id
                    && e.thread_ts.as_ref() == thread_ts
                    && e.text == text
            })
            .or_else(|| {
                if let Some(target_id) = id {
                    // Slack's `scheduled_message_id` uniquely identifies a confirmed entry in its
                    // workspace/channel even if a remote refresh normalized its text.
                    self.scheduled.iter().position(|e| {
                        e.workspace == workspace
                            && e.channel == *channel
                            && e.id.as_deref() == Some(target_id)
                    })
                } else {
                    // If an optimistic entry (`id: None`) was confirmed by Slack before the click
                    // arrived, locate it by its remaining identity fields.
                    self.scheduled.iter().position(|e| {
                        e.workspace == workspace
                            && e.channel == *channel
                            && e.at == at
                            && e.thread_ts.as_ref() == thread_ts
                            && e.text == text
                    })
                }
            })
    }

    /// Whether a scheduled entry matching `target` is still pending in `DraftsView`.
    pub fn has_matching_scheduled(&self, target: &Entry) -> bool {
        self.find_matching_scheduled_pos(
            target.workspace,
            &target.channel,
            target.at,
            target.id.as_deref(),
            target.thread_ts.as_ref(),
            &target.text,
        )
        .is_some()
    }

    /// Remove and return the scheduled entry matching its identity so stale `Vec` indices from an
    /// earlier frame can never send or cancel the wrong message after list mutations.
    #[allow(clippy::too_many_arguments)]
    pub fn take_matching_scheduled(
        &mut self,
        workspace: usize,
        channel: &ChannelId,
        at: u64,
        id: Option<&str>,
        thread_ts: Option<&slackless_core::types::Ts>,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entry> {
        let pos = self.find_matching_scheduled_pos(workspace, channel, at, id, thread_ts, text)?;
        let entry = self.scheduled.remove(pos);
        if entry.id.is_none() {
            if self.canceled_optimistic.len() >= 64 {
                self.canceled_optimistic.remove(0);
            }
            self.canceled_optimistic
                .push((entry.workspace, entry.channel.clone(), entry.at));
        }
        cx.notify();
        Some(entry)
    }

    /// Replace a matching scheduled entry with `replacement` (re-sorted earliest-first) ONLY when
    /// `target` is still present, returning the removed original entry if found (carrying any
    /// confirmed `scheduled_message_id` even if `target` was captured before confirmation arrived).
    pub fn replace_scheduled_entry(
        &mut self,
        target: &Entry,
        replacement: Entry,
        cx: &mut Context<Self>,
    ) -> Option<Entry> {
        let removed = self.take_matching_scheduled(
            target.workspace,
            &target.channel,
            target.at,
            target.id.as_deref(),
            target.thread_ts.as_ref(),
            &target.text,
            cx,
        )?;
        self.schedule(replacement, cx);
        Some(removed)
    }

    fn send_scheduled_now(&mut self, target: &Entry, cx: &mut Context<Self>) -> bool {
        if let Some(entry) = self.take_matching_scheduled(
            target.workspace,
            &target.channel,
            target.at,
            target.id.as_deref(),
            target.thread_ts.as_ref(),
            &target.text,
            cx,
        ) {
            cx.emit(DraftsEvent::SendNow(entry));
            true
        } else {
            false
        }
    }

    fn cancel_scheduled_entry(&mut self, target: &Entry, cx: &mut Context<Self>) -> bool {
        if let Some(entry) = self.take_matching_scheduled(
            target.workspace,
            &target.channel,
            target.at,
            target.id.as_deref(),
            target.thread_ts.as_ref(),
            &target.text,
            cx,
        ) {
            cx.emit(DraftsEvent::CancelScheduled(entry));
            true
        } else {
            false
        }
    }

    pub fn show(&mut self, tab: DraftsTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.selected = None;
            self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let len = self.entries().len();
        if len == 0 {
            if self.selected.take().is_some() {
                cx.notify();
            }
            return;
        }
        let last = len - 1;
        let next = match self.selected.map(|pos| pos.min(last)) {
            Some(pos) if forward => (pos + 1).min(last),
            Some(pos) => pos.saturating_sub(1),
            None => 0,
        };
        self.selected = Some(next);
        self.scroll_handle
            .scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    pub fn open_selected(&mut self, cx: &mut Context<Self>) {
        let target = {
            let entries = self.entries();
            if entries.is_empty() {
                None
            } else {
                self.selected
                    .map(|pos| pos.min(entries.len() - 1))
                    .map(|pos| {
                        let entry = entries[pos];
                        (
                            entry.workspace,
                            entry.channel.clone(),
                            entry.thread_ts.clone(),
                        )
                    })
            }
        };
        if let Some((workspace, channel, thread_ts)) = target {
            cx.emit(DraftsEvent::Open {
                workspace,
                channel,
                thread_ts,
            });
        } else if self.entries().is_empty() {
            self.selected = None;
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => self.step(true, cx),
            "up" => self.step(false, cx),
            "enter" => self.open_selected(cx),
            "escape" => cx.emit(DraftsEvent::Close),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn entries(&self) -> Vec<&Entry> {
        let slice = match self.tab {
            DraftsTab::Drafts => &self.drafts,
            DraftsTab::Scheduled => &self.scheduled,
            DraftsTab::Sent => &self.sent,
        };
        slice
            .iter()
            .filter(|e| e.workspace == self.workspace)
            .collect()
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        selected: Option<usize>,
        now: u64,
        offset_secs: i64,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (border, muted, hover, secondary) = (
            theme.border,
            theme.muted_foreground,
            theme.accent,
            theme.secondary.opacity(0.65),
        );
        let tab = self.tab;
        let entries = self.entries();
        let end = range.end.min(entries.len());
        let start = range.start.min(end);
        (start..end)
            .map(|ix| {
                let entry = entries[ix];
                let stamp = match tab {
                    DraftsTab::Scheduled => {
                        format!(
                            "Sends {}",
                            when_label_with_offset(entry.at, now, offset_secs)
                        )
                    }
                    _ => when_label_with_offset(entry.at, now, offset_secs),
                };
                let (workspace, channel, thread_ts) = (
                    entry.workspace,
                    entry.channel.clone(),
                    entry.thread_ts.clone(),
                );
                let is_thread = thread_ts.as_ref().is_some_and(|t| !t.as_str().is_empty());
                let actions = match tab {
                    DraftsTab::Drafts => {
                        let del_ch = channel.clone();
                        h_flex().flex_none().child(
                            Button::new(("draft-delete", ix))
                                .debug_selector(move || format!("draft-delete-{ix}"))
                                .ghost()
                                .with_size(Size::Small)
                                .icon(IconName::Trash)
                                .tooltip("Delete draft")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.delete_draft(workspace, &del_ch, cx);
                                })),
                        )
                    }
                    DraftsTab::Scheduled => {
                        let entry_for_edit = entry.clone();
                        let entry_for_reschedule = entry.clone();
                        let entry_for_send = entry.clone();
                        let entry_for_cancel = entry.clone();
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                Button::new(("drafts-sched-edit", ix))
                                    .debug_selector(move || format!("drafts-sched-edit-{ix}"))
                                    .ghost()
                                    .with_size(Size::Small)
                                    .label("Edit")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(DraftsEvent::EditScheduled(entry_for_edit.clone()));
                                    })),
                            )
                            .child(
                                Button::new(("drafts-sched-reschedule", ix))
                                    .debug_selector(move || format!("drafts-sched-reschedule-{ix}"))
                                    .ghost()
                                    .with_size(Size::Small)
                                    .label("Reschedule")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(DraftsEvent::RescheduleScheduled(
                                            entry_for_reschedule.clone(),
                                        ));
                                    })),
                            )
                            .child(
                                Button::new(("scheduled-send", ix))
                                    .debug_selector(move || format!("scheduled-send-{ix}"))
                                    .ghost()
                                    .with_size(Size::Small)
                                    .label("Send now")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.send_scheduled_now(&entry_for_send, cx);
                                    })),
                            )
                            .child(
                                Button::new(("scheduled-cancel", ix))
                                    .debug_selector(move || format!("scheduled-cancel-{ix}"))
                                    .ghost()
                                    .with_size(Size::Small)
                                    .label("Cancel")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_scheduled_entry(&entry_for_cancel, cx);
                                    })),
                            )
                    }
                    DraftsTab::Sent => h_flex(),
                };
                h_flex()
                    .id(("drafts-row", ix))
                    .debug_selector(move || format!("drafts-row-{ix}"))
                    .w_full()
                    .h(px(ROW_HEIGHT))
                    .items_start()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(border)
                    .cursor_pointer()
                    .when(selected == Some(ix), |el| el.bg(hover))
                    .hover(|el| el.bg(hover))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(entry.label.clone()),
                                    )
                                    .when(is_thread, |row| {
                                        row.child(
                                            div()
                                                .flex_none()
                                                .debug_selector(move || {
                                                    format!("drafts-thread-badge-{ix}")
                                                })
                                                .px_1p5()
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(secondary)
                                                .text_xs()
                                                .text_color(muted)
                                                .child("Thread"),
                                        )
                                    })
                                    .child(
                                        div().flex_none().text_xs().text_color(muted).child(stamp),
                                    ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .truncate()
                                    .child(entry.text.replace('\n', " ")),
                            ),
                    )
                    .child(actions)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(DraftsEvent::Open {
                            workspace,
                            channel: channel.clone(),
                            thread_ts: thread_ts.clone(),
                        });
                    }))
                    .into_any_element()
            })
            .collect()
    }
}

impl Render for DraftsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, foreground, link) = (
            theme.border,
            theme.muted_foreground,
            theme.foreground,
            theme.link,
        );
        let now = now_secs();
        let offset_secs = crate::messages::local_offset_now();

        let ws = self.workspace;
        let tabs = [
            (
                DraftsTab::Drafts,
                "Drafts",
                self.drafts.iter().filter(|e| e.workspace == ws).count(),
            ),
            (
                DraftsTab::Scheduled,
                "Scheduled",
                self.scheduled.iter().filter(|e| e.workspace == ws).count(),
            ),
            (
                DraftsTab::Sent,
                "Sent",
                self.sent.iter().filter(|e| e.workspace == ws).count(),
            ),
        ];
        let tab_row = h_flex()
            .flex_none()
            .px_4()
            .gap_5()
            .h(px(38.))
            .border_b_1()
            .border_color(border)
            .children(tabs.map(|(tab, label, count)| {
                let active = tab == self.tab;
                let color = if active { foreground } else { muted };
                div()
                    .id(SharedString::from(format!("drafts-tab-{label}")))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(color)
                    .when(active, |tab| {
                        tab.font_weight(FontWeight::SEMIBOLD)
                            .border_b_2()
                            .border_color(link)
                    })
                    .hover(|el| el.text_color(foreground))
                    .child(label)
                    .when(count > 0, |tab| {
                        tab.child(div().text_xs().text_color(muted).child(count.to_string()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.show(tab, cx)))
            }));

        let tab = self.tab;
        let entry_count = self.entries().len();
        let selected = self
            .selected
            .and_then(|pos| (entry_count > 0).then(|| pos.min(entry_count - 1)));
        let list_body = if entry_count == 0 {
            let (icon, text) = match tab {
                DraftsTab::Drafts => (
                    IconName::Pencil,
                    "No drafts. Unsent text in a conversation shows up here.",
                ),
                DraftsTab::Scheduled => (
                    IconName::Clock,
                    "Nothing scheduled. Use the arrow beside Send to schedule a message.",
                ),
                DraftsTab::Sent => (
                    IconName::Send,
                    "Messages you send this session show up here.",
                ),
            };
            v_flex()
                .id("drafts-list")
                .flex_1()
                .min_h_0()
                .child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .py_10()
                        .text_sm()
                        .text_color(muted)
                        .child(Icon::new(icon).text_color(muted).size(px(28.)))
                        .child(text),
                )
                .into_any_element()
        } else {
            uniform_list(
                "drafts-list",
                entry_count,
                cx.processor(move |this, range: Range<usize>, _, cx| {
                    this.render_rows(range, selected, now, offset_secs, cx)
                }),
            )
            .flex_1()
            .min_h_0()
            .w_full()
            .track_scroll(&self.scroll_handle)
            .into_any_element()
        };

        v_flex()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .h(px(46.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .font_weight(FontWeight::BOLD)
                            .child(
                                Icon::new(IconName::Send)
                                    .text_color(foreground)
                                    .size(px(16.)),
                            )
                            .child("Drafts & sent"),
                    )
                    .child(
                        Button::new("drafts-close")
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::X)
                            .tooltip("Close")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DraftsEvent::Close))),
                    ),
            )
            .child(tab_row)
            .child(list_body)
    }
}

/// Keep at most `limit` newest entries per workspace (assuming `entries` is sorted newest-first)
/// so one active workspace never evicts another workspace's sent history.
fn cap_sent_per_workspace(entries: &mut Vec<Entry>, limit: usize) {
    let mut counts: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    entries.retain(|entry| {
        let count = counts.entry(entry.workspace).or_insert(0);
        if *count < limit {
            *count += 1;
            true
        } else {
            false
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;

    #[test]
    fn send_later_and_when_label_compute_schedule_times() {
        // Day 0 = Thursday 1970-01-01; day 4 = Monday 1970-01-05.
        let thursday = 10 * HOUR + 15 * 60;
        assert_eq!(
            SendLater::InThirtyMinutes.at_with_offset(thursday, 0),
            thursday + 1_800
        );
        assert_eq!(
            SendLater::InOneHour.at_with_offset(thursday, 0),
            thursday + 3_600
        );
        assert_eq!(
            SendLater::TomorrowMorning.at_with_offset(thursday, 0),
            DAY + 9 * HOUR
        );
        assert_eq!(
            SendLater::NextMonday.at_with_offset(thursday, 0),
            4 * DAY + 9 * HOUR
        );

        // CET (+01:00): Tomorrow at 09:00 local = 08:00 UTC.
        assert_eq!(
            SendLater::TomorrowMorning.at_with_offset(thursday, 3_600),
            DAY + 8 * HOUR
        );
        assert_eq!(
            when_label_with_offset(DAY + 8 * HOUR, thursday, 3_600),
            "Tomorrow 09:00"
        );
        // 10:00 UTC is 11:00 CET local.
        assert_eq!(
            when_label_with_offset(10 * HOUR, thursday, 3_600),
            "Today 11:00"
        );
        // EST (-05:00): 02:00 UTC on day 1 is still day 0 at 21:00 local.
        assert_eq!(
            when_label_with_offset(DAY + 2 * HOUR, thursday, -5 * 3_600),
            "Today 21:00"
        );

        // On Monday itself, NextMonday schedules for the following Monday (+7 days).
        let monday = 4 * DAY + 8 * HOUR;
        assert_eq!(
            SendLater::NextMonday.at_with_offset(monday, 0),
            11 * DAY + 9 * HOUR
        );

        assert_eq!(when_label_with_offset(thursday, thursday, 0), "Today 10:15");
        assert_eq!(
            when_label_with_offset(DAY + 9 * HOUR, thursday, 0),
            "Tomorrow 09:00"
        );
        assert_eq!(
            when_label_with_offset(3 * DAY + 8 * HOUR + 5 * 60, 4 * DAY + 12 * HOUR, 0),
            "Yesterday 08:05"
        );
        assert_eq!(
            when_label_with_offset(4 * DAY + 9 * HOUR, thursday, 0),
            "Mon 09:00"
        );
    }

    #[gpui::test]
    fn drafts_view_upserts_dedups_and_sorts_scheduled_and_sent(cx: &mut gpui::TestAppContext) {
        let view = cx.update(DraftsView::new);
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let entry = |ws, ch: &ChannelId, text: &str, at| Entry {
            id: None,
            workspace: ws,
            channel: ch.clone(),
            thread_ts: None,
            label: format!("# {}", ch.as_str()),
            text: text.into(),
            at,
        };

        // Upsert draft, replace existing draft for same (ws, channel), and delete on blank text.
        view.update(cx, |v, cx| {
            v.set_draft(entry(0, &c1, "first", 10), cx);
            v.set_draft(entry(0, &c1, "updated", 20), cx);
            v.set_draft(entry(1, &c1, "other ws", 30), cx);
            v.set_draft(entry(0, &c2, "   ", 40), cx);
        });
        view.read_with(cx, |v, _| {
            assert_eq!(v.draft_count(), 1);
            assert_eq!(v.draft_count_for(0), 1);
            assert_eq!(v.draft_count_for(1), 1);
            assert_eq!(v.draft(0, &c1).as_deref(), Some("updated"));
            assert_eq!(v.draft(0, &c2), None);
            assert_eq!(v.drafts_for(0).len(), 1);
            assert_eq!(v.drafts_for(1).len(), 1);
        });
        view.update(cx, |v, cx| v.set_draft(entry(0, &c1, "", 50), cx));
        view.read_with(cx, |v, _| {
            assert_eq!(v.draft(0, &c1), None);
            assert_eq!(v.draft_count(), 0);
            assert_eq!(v.draft_count_for(1), 1);
        });

        // Scheduled entries stay ordered earliest-first across `schedule` and `set_remote_scheduled`.
        view.update(cx, |v, cx| {
            v.schedule(entry(0, &c1, "later", 500), cx);
            v.schedule(entry(0, &c2, "sooner", 200), cx);
            v.schedule(entry(1, &c1, "ws1", 300), cx);
        });
        view.read_with(cx, |v, _| {
            let ats: Vec<u64> = v.scheduled.iter().map(|e| e.at).collect();
            assert_eq!(ats, vec![200, 300, 500]);
        });
        view.update(cx, |v, cx| {
            let mut confirmed = entry(0, &c1, "remote", 100);
            confirmed.id = Some("Dr1".to_owned());
            v.set_remote_scheduled(0, vec![confirmed], cx);
            v.schedule(entry(0, &c2, "optimistic", 150), cx);
        });
        view.update(cx, |v, cx| {
            v.drop_pending_scheduled(0, cx);
        });
        view.read_with(cx, |v, _| {
            // Only the unconfirmed workspace-0 entry was dropped; confirmed remote + ws-1 stay.
            let ats: Vec<u64> = v.scheduled.iter().map(|e| e.at).collect();
            assert_eq!(ats, vec![100, 300]);
            assert!(v.scheduled.iter().all(|e| e.text != "optimistic"));
        });

        // `scheduled_for_channel`, `confirm_scheduled`, and `take_scheduled` back the inline chat strip.
        view.update(cx, |v, cx| {
            v.schedule(entry(0, &c1, "confirm-me", 250), cx);
            v.confirm_scheduled(0, &c1, 250, "Q_CONFIRMED".to_owned(), cx);
        });
        let taken_ix = view.read_with(cx, |v, _| {
            let for_c1 = v.scheduled_for_channel(0, &c1);
            assert_eq!(for_c1.len(), 2);
            assert_eq!(for_c1[1].1.id.as_deref(), Some("Q_CONFIRMED"));
            for_c1[1].0
        });
        let taken = view.update(cx, |v, cx| v.take_scheduled(taken_ix, cx));
        assert_eq!(
            taken.as_ref().and_then(|e| e.id.as_deref()),
            Some("Q_CONFIRMED")
        );
        view.read_with(cx, |v, _| {
            assert_eq!(v.scheduled_for_channel(0, &c1).len(), 1);
        });

        // `set_stored_sent` deduplicates within 5 seconds and sorts newest-first.
        view.update(cx, |v, cx| {
            v.record_sent(entry(0, &c1, "hello", 1000), cx);
            v.set_stored_sent(
                0,
                vec![
                    entry(0, &c1, "hello", 1003),
                    entry(0, &c1, "older", 900),
                    entry(0, &c2, "newer", 1200),
                ],
                cx,
            );
        });
        view.read_with(cx, |v, _| {
            let texts: Vec<&str> = v.sent.iter().map(|e| e.text.as_str()).collect();
            assert_eq!(texts, vec!["newer", "hello", "older"]);
        });
    }

    #[gpui::test]
    fn drafts_view_preserves_optimistic_scheduled_disambiguates_same_at_and_caps_sent_per_workspace(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(DraftsView::new);
        let c1 = ChannelId::from("C1");
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let events_sub = events.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |_, event, _| match event {
                DraftsEvent::SendNow(e) => events_sub.borrow_mut().push(format!("send:{}", e.text)),
                DraftsEvent::EditScheduled(e) => {
                    events_sub.borrow_mut().push(format!("edit:{}", e.text))
                }
                DraftsEvent::RescheduleScheduled(e) => events_sub
                    .borrow_mut()
                    .push(format!("reschedule:{}", e.text)),
                DraftsEvent::CancelScheduled(e) => {
                    events_sub.borrow_mut().push(format!("cancel:{}", e.text))
                }
                DraftsEvent::Deleted { channel, .. } => {
                    events_sub.borrow_mut().push(format!("del:{}", channel))
                }
                DraftsEvent::Open { channel, .. } => {
                    events_sub.borrow_mut().push(format!("open:{}", channel))
                }
                DraftsEvent::Close => {}
            })
            .detach();
        });

        let mk = |ws, text: &str, at, id: Option<&str>| Entry {
            id: id.map(str::to_owned),
            workspace: ws,
            channel: c1.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: text.into(),
            at,
        };

        // 1. Two scheduled messages sharing the exact same (workspace, channel, at, id: None)
        //    must target the exact chosen entry on Cancel / Send now.
        let first = mk(0, "morning standup", 5_000, None);
        let second = mk(0, "afternoon demo", 5_000, None);
        view.update(cx, |v, cx| {
            v.schedule(first.clone(), cx);
            v.schedule(second.clone(), cx);
            assert!(v.cancel_scheduled_entry(&second, cx));
        });
        view.read_with(cx, |v, _| {
            assert_eq!(v.scheduled.len(), 1);
            assert_eq!(v.scheduled[0].text, "morning standup");
        });

        // 2. `set_remote_scheduled` must preserve in-flight optimistic (`id: None`) entries
        //    not yet returned by Slack while replacing stale confirmed ones.
        view.update(cx, |v, cx| {
            v.set_remote_scheduled(0, vec![mk(0, "from slack", 4_000, Some("Q1"))], cx);
        });
        view.read_with(cx, |v, _| {
            let texts: Vec<&str> = v.scheduled.iter().map(|e| e.text.as_str()).collect();
            assert_eq!(texts, vec!["from slack", "morning standup"]);
        });
        view.update(cx, |v, cx| {
            assert!(v.send_scheduled_now(&first, cx));
        });
        assert_eq!(
            *events.borrow(),
            vec![
                "cancel:afternoon demo".to_owned(),
                "send:morning standup".to_owned()
            ]
        );

        // 3. Sent dedup handles formatted mrkdwn vs plain text and caps per workspace (never
        //    evicting workspace 1 when workspace 0 has 100+ sent rows).
        view.update(cx, |v, cx| {
            v.record_sent(mk(0, "Hey *team*", 2_000, None), cx);
            v.set_stored_sent(0, vec![mk(0, "Hey team", 2_002, None)], cx);
            assert_eq!(v.sent.len(), 1, "formatted vs plain text must dedup");
            v.record_sent(mk(1, "ws1 oldest", 10, None), cx);
            for i in 0..110u64 {
                v.record_sent(mk(0, &format!("ws0 msg {i}"), 3_000 + i, None), cx);
            }
        });
        view.read_with(cx, |v, _| {
            let ws0 = v.sent.iter().filter(|e| e.workspace == 0).count();
            let ws1 = v.sent.iter().filter(|e| e.workspace == 1).count();
            assert_eq!(ws0, 100);
            assert_eq!(
                ws1, 1,
                "workspace 0 cap must not evict workspace 1 sent rows"
            );
        });
    }

    #[test]
    fn send_later_and_when_label_never_overflow_on_extreme_timestamps() {
        let _ = SendLater::InThirtyMinutes.at_with_offset(u64::MAX, 3_600);
        let _ = SendLater::InOneHour.at_with_offset(u64::MAX, -18_000);
        let _ = SendLater::TomorrowMorning.at_with_offset(u64::MAX, 3_600);
        let _ = SendLater::NextMonday.at_with_offset(u64::MAX, -18_000);
        let label = when_label_with_offset(u64::MAX, 0, 3_600);
        assert!(!label.is_empty());
    }

    #[gpui::test]
    fn drafts_view_scopes_entries_and_counts_by_workspace_and_filters_thread_scheduled(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(DraftsView::new);
        let c1 = ChannelId::from("C1");
        let ts = slackless_core::types::Ts::from("1760000001.000100");
        let mk = |ws, text: &str, at, thread_ts: Option<slackless_core::types::Ts>| Entry {
            id: None,
            workspace: ws,
            channel: c1.clone(),
            thread_ts,
            label: "# general".into(),
            text: text.into(),
            at,
        };

        view.update(cx, |v, cx| {
            v.set_draft(mk(0, "ws0 draft", 10, None), cx);
            v.set_draft(mk(1, "ws1 draft", 20, None), cx);
            v.schedule(mk(0, "ws0 channel sched", 100, None), cx);
            v.schedule(mk(0, "ws0 thread sched", 110, Some(ts.clone())), cx);
            v.schedule(mk(1, "ws1 channel sched", 120, None), cx);
            v.record_sent(mk(0, "ws0 sent", 200, None), cx);
            v.record_sent(mk(1, "ws1 sent", 210, None), cx);
        });

        // Workspace 0 sees only workspace 0 across Drafts, Scheduled, and Sent.
        view.read_with(cx, |v, _| {
            assert_eq!(v.draft_count(), 1);
            assert_eq!(
                v.entries()
                    .iter()
                    .map(|e| e.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["ws0 draft"]
            );
            // Main channel banner excludes scheduled thread replies.
            let banner = v.scheduled_for_channel(0, &c1);
            assert_eq!(banner.len(), 1);
            assert_eq!(banner[0].1.text, "ws0 channel sched");
        });

        view.update(cx, |v, cx| v.show(DraftsTab::Scheduled, cx));
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.entries()
                    .iter()
                    .map(|e| e.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["ws0 channel sched", "ws0 thread sched"]
            );
        });

        view.update(cx, |v, cx| v.show(DraftsTab::Sent, cx));
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.entries()
                    .iter()
                    .map(|e| e.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["ws0 sent"]
            );
        });

        // Switching to Workspace 1 isolates all three tabs and `draft_count()` to workspace 1.
        view.update(cx, |v, cx| {
            v.set_workspace(1, cx);
            v.show(DraftsTab::Drafts, cx);
        });
        view.read_with(cx, |v, _| {
            assert_eq!(v.draft_count(), 1);
            assert_eq!(
                v.entries()
                    .iter()
                    .map(|e| e.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["ws1 draft"]
            );
        });
        view.update(cx, |v, cx| v.show(DraftsTab::Scheduled, cx));
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.entries()
                    .iter()
                    .map(|e| e.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["ws1 channel sched"]
            );
        });

        // `take_matching_scheduled` removes the exact entry even after earlier items shift indices.
        view.update(cx, |v, cx| {
            v.schedule(mk(0, "earlier ws0", 50, None), cx);
            let taken = v.take_matching_scheduled(0, &c1, 100, None, None, "ws0 channel sched", cx);
            assert_eq!(taken.map(|e| e.text), Some("ws0 channel sched".to_owned()));
            assert!(
                v.scheduled
                    .iter()
                    .any(|e| e.workspace == 0 && e.text == "earlier ws0")
            );
            assert!(
                v.scheduled
                    .iter()
                    .any(|e| e.workspace == 1 && e.text == "ws1 channel sched")
            );
        });
    }

    #[test]
    fn when_label_includes_month_and_day_for_dates_at_least_seven_days_away() {
        // Day 20 = 1970-01-21 10:00 UTC.
        let base = 20 * DAY + 10 * HOUR;
        // Within 6 days: still weekday only.
        assert_eq!(
            when_label_with_offset(26 * DAY + 9 * HOUR, base, 0),
            "Tue 09:00"
        );
        assert_eq!(
            when_label_with_offset(14 * DAY + 9 * HOUR, base, 0),
            "Thu 09:00"
        );
        // 14 days in the future (1970-02-04 09:00) -> includes month + day.
        assert_eq!(
            when_label_with_offset(34 * DAY + 9 * HOUR, base, 0),
            "Feb 4 09:00"
        );
        // 14 days in the past (1970-01-07 09:00) -> includes month + day.
        assert_eq!(
            when_label_with_offset(6 * DAY + 9 * HOUR, base, 0),
            "Jan 7 09:00"
        );
        // Cross-year date (1969-12-18 09:00 from 1970-01-01) -> includes month, day, and year.
        let jan1_1970 = 10 * HOUR;
        assert_eq!(
            when_label_with_offset(365 * DAY + 9 * HOUR, jan1_1970, 0),
            "Jan 1, 1971 09:00"
        );
    }

    #[gpui::test]
    fn canceling_or_sending_optimistic_scheduled_emits_cancel_on_late_confirmation(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(DraftsView::new);
        let c1 = ChannelId::from("C1");
        let canceled_ids = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Option<String>>::new()));
        let canceled_sub = canceled_ids.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let DraftsEvent::CancelScheduled(entry) = event {
                    canceled_sub.borrow_mut().push(entry.id.clone());
                }
            })
            .detach();
        });

        let entry = Entry {
            id: None,
            workspace: 0,
            channel: c1.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "ship it".into(),
            at: 9_000,
        };
        view.update(cx, |v, cx| {
            v.schedule(entry.clone(), cx);
            assert!(v.cancel_scheduled_entry(&entry, cx));
            // Late Slack confirmation arrives after the local cancel: must emit CancelScheduled
            // carrying the authoritative `Q_LATE` id so Slack deletes the server-side schedule.
            v.confirm_scheduled(0, &c1, 9_000, "Q_LATE".to_owned(), cx);
        });
        assert_eq!(
            *canceled_ids.borrow(),
            vec![None, Some("Q_LATE".to_owned())]
        );

        // Restoring after a canceled send guard clears the optimistic-cancel marker so the
        // confirmation attaches to the restored entry instead of deleting it.
        let entry2 = Entry {
            id: None,
            workspace: 0,
            channel: c1.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "guarded".into(),
            at: 10_000,
        };
        view.update(cx, |v, cx| {
            v.schedule(entry2.clone(), cx);
            assert!(v.send_scheduled_now(&entry2, cx));
            v.restore_scheduled(entry2.clone(), cx);
            v.confirm_scheduled(0, &c1, 10_000, "Q_RESTORED".to_owned(), cx);
            assert_eq!(v.scheduled.len(), 1);
            assert_eq!(v.scheduled[0].id.as_deref(), Some("Q_RESTORED"));
        });
        assert_eq!(
            *canceled_ids.borrow(),
            vec![None, Some("Q_LATE".to_owned())],
            "restored entry must not emit a late CancelScheduled"
        );
    }

    #[gpui::test]
    fn drafts_open_event_carries_thread_ts_and_renders_thread_badge(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(
            usize,
            ChannelId,
            Option<slackless_core::types::Ts>,
        )>::new()));
        let opened_sub = opened.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = DraftsView::new(cx);
            cx.subscribe(&view, move |_, _, event, _| {
                if let DraftsEvent::Open {
                    workspace,
                    channel,
                    thread_ts,
                } = event
                {
                    opened_sub
                        .borrow_mut()
                        .push((*workspace, channel.clone(), thread_ts.clone()));
                }
            })
            .detach();
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DraftsView mounted");
        let ch = ChannelId::from("C0ENG");
        let root_ts = slackless_core::types::Ts::from("1760000100.000100");
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.record_sent(
                    Entry {
                        id: None,
                        workspace: 0,
                        channel: ch.clone(),
                        thread_ts: Some(root_ts.clone()),
                        label: "# engineering".into(),
                        text: "replied in thread".into(),
                        at: now_secs(),
                    },
                    cx,
                );
                v.show(DraftsTab::Sent, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(
            cx.debug_bounds("drafts-thread-badge-0").is_some(),
            "thread entry in DraftsView must render the Thread badge"
        );
        let row_pt = cx
            .debug_bounds("drafts-row-0")
            .expect("sent thread row")
            .center();
        cx.simulate_click(row_pt, gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(*opened.borrow(), vec![(0, ch, Some(root_ts))]);
    }

    #[gpui::test]
    fn drafts_view_keyboard_navigation_selects_opens_and_closes(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let events_sub = events.clone();
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = DraftsView::new(cx);
            cx.subscribe(&view, move |_, _, event, _| match event {
                DraftsEvent::Open {
                    workspace,
                    channel,
                    thread_ts,
                } => {
                    events_sub.borrow_mut().push(format!(
                        "open:{workspace}:{}:{}",
                        channel.as_str(),
                        thread_ts.as_ref().map_or("", |t| t.as_str())
                    ));
                }
                DraftsEvent::Close => {
                    events_sub.borrow_mut().push("close".to_owned());
                }
                _ => {}
            })
            .detach();
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DraftsView mounted");
        let c1 = ChannelId::from("C0FIRST");
        let c2 = ChannelId::from("C0SECOND");
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                // `set_draft` inserts at index 0, so c2 becomes row 0 and c1 becomes row 1.
                v.set_draft(
                    Entry {
                        id: None,
                        workspace: 0,
                        channel: c1.clone(),
                        thread_ts: None,
                        label: "# first".into(),
                        text: "draft one".into(),
                        at: 100,
                    },
                    cx,
                );
                v.set_draft(
                    Entry {
                        id: None,
                        workspace: 0,
                        channel: c2.clone(),
                        thread_ts: None,
                        label: "# second".into(),
                        text: "draft two".into(),
                        at: 200,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
            let focus = view.read(cx).focus_handle(cx);
            focus.focus(window, cx);
            let _ = window.draw(cx);
        });

        // Arrow Down moves None -> 0 -> 1 (clamped at 1); Arrow Up moves back 1 -> 0.
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(view.read(cx).selected, Some(0)));

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(view.read(cx).selected, Some(1)));

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(view.read(cx).selected, Some(1)));

        // Enter emits DraftsEvent::Open for row 1 (C0FIRST).
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(*events.borrow(), vec!["open:0:C0FIRST:".to_owned()]);

        // Up returns to row 0 (C0SECOND); Enter opens it; Escape emits Close.
        vcx.simulate_keystrokes("up");
        vcx.run_until_parked();
        vcx.read(|cx| assert_eq!(view.read(cx).selected, Some(0)));

        vcx.simulate_keystrokes("enter");
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(
            *events.borrow(),
            vec![
                "open:0:C0FIRST:".to_owned(),
                "open:0:C0SECOND:".to_owned(),
                "close".to_owned(),
            ]
        );
    }

    #[gpui::test]
    fn drafts_view_scheduled_edit_and_reschedule_buttons_emit_events_and_replace_entry(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, Entry)>::new()));
        let events_sub = events.clone();
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = DraftsView::new(cx);
            cx.subscribe(&view, move |_, _, event, _| match event {
                DraftsEvent::EditScheduled(entry) => {
                    events_sub
                        .borrow_mut()
                        .push(("edit".to_owned(), entry.clone()));
                }
                DraftsEvent::RescheduleScheduled(entry) => {
                    events_sub
                        .borrow_mut()
                        .push(("reschedule".to_owned(), entry.clone()));
                }
                _ => {}
            })
            .detach();
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DraftsView mounted");
        let ch = ChannelId::from("C0SCHED");
        let root_ts = slackless_core::types::Ts::from("1760000100.000100");
        let initial = Entry {
            id: Some("Q_BTN_1".to_owned()),
            workspace: 0,
            channel: ch.clone(),
            thread_ts: Some(root_ts.clone()),
            label: "# general".into(),
            text: "scheduled hello".into(),
            at: now_secs() + 3_600,
        };
        let later_entry = Entry {
            id: Some("Q_BTN_2".to_owned()),
            workspace: 0,
            channel: ch.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "scheduled later".into(),
            at: now_secs() + 7_200,
        };
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.schedule(initial.clone(), cx);
                v.schedule(later_entry.clone(), cx);
                v.show(DraftsTab::Scheduled, cx);
            });
            let _ = window.draw(cx);
        });

        let edit_pt = vcx
            .debug_bounds("drafts-sched-edit-0")
            .expect("Edit button on scheduled row 0")
            .center();
        vcx.simulate_click(edit_pt, gpui::Modifiers::default());
        vcx.run_until_parked();

        let resched_pt = vcx
            .debug_bounds("drafts-sched-reschedule-0")
            .expect("Reschedule button on scheduled row 0")
            .center();
        vcx.simulate_click(resched_pt, gpui::Modifiers::default());
        vcx.run_until_parked();

        assert_eq!(
            *events.borrow(),
            vec![
                ("edit".to_owned(), initial.clone()),
                ("reschedule".to_owned(), initial.clone()),
            ],
            "clicking Edit and Reschedule must emit EditScheduled and RescheduleScheduled"
        );
        // Clicking Edit / Reschedule keeps the entry intact until confirmed.
        vcx.read(|cx| {
            assert_eq!(view.read(cx).scheduled_count(), 2);
        });

        // `replace_scheduled_entry` replaces the matching entry and keeps scheduled order sorted.
        let replacement = Entry {
            id: None,
            workspace: 0,
            channel: ch,
            thread_ts: Some(root_ts),
            label: "# general".into(),
            text: "scheduled updated".into(),
            at: now_secs() + 10_800,
        };
        let removed = vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.replace_scheduled_entry(&initial, replacement.clone(), cx)
            })
        });
        assert_eq!(removed, Some(initial.clone()));
        vcx.read(|cx| {
            let texts: Vec<&str> = view
                .read(cx)
                .scheduled
                .iter()
                .map(|e| e.text.as_str())
                .collect();
            assert_eq!(texts, vec!["scheduled later", "scheduled updated"]);
        });

        // `replace_scheduled_entry` must NOT insert a phantom replacement when `target` is absent.
        let phantom = vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                assert!(!v.has_matching_scheduled(&initial));
                v.replace_scheduled_entry(
                    &initial,
                    Entry {
                        text: "phantom entry".into(),
                        ..replacement.clone()
                    },
                    cx,
                )
            })
        });
        assert_eq!(phantom, None);
        vcx.read(|cx| {
            let texts: Vec<&str> = view
                .read(cx)
                .scheduled
                .iter()
                .map(|e| e.text.as_str())
                .collect();
            assert_eq!(texts, vec!["scheduled later", "scheduled updated"]);
        });
    }

    #[gpui::test]
    fn confirm_scheduled_honors_fifo_order_when_canceled_optimistic_shares_slot(
        cx: &mut gpui::TestAppContext,
    ) {
        let view = cx.update(DraftsView::new);
        let c1 = ChannelId::from("C0FIFO");
        let canceled_ids = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Option<String>>::new()));
        let canceled_sub = canceled_ids.clone();
        cx.update(|cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let DraftsEvent::CancelScheduled(entry) = event {
                    canceled_sub.borrow_mut().push(entry.id.clone());
                }
            })
            .detach();
        });

        let first = Entry {
            id: None,
            workspace: 0,
            channel: c1.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "first (canceled)".into(),
            at: 20_000,
        };
        let second = Entry {
            id: None,
            workspace: 0,
            channel: c1.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "second (live)".into(),
            at: 20_000,
        };

        // Schedule first, cancel it before confirmation, then schedule second at the same slot.
        view.update(cx, |v, cx| {
            v.schedule(first.clone(), cx);
            assert!(v.cancel_scheduled_entry(&first, cx));
            v.schedule(second.clone(), cx);
            // First confirmation belongs to the earlier canceled request (FIFO) -> must emit
            // CancelScheduled("Q_FIRST") and leave `second` unconfirmed (`id: None`).
            v.confirm_scheduled(0, &c1, 20_000, "Q_FIRST".to_owned(), cx);
            assert_eq!(v.scheduled.len(), 1);
            assert_eq!(v.scheduled[0].text, "second (live)");
            assert_eq!(v.scheduled[0].id, None);
            // Second confirmation attaches to `second` without emitting another cancel.
            v.confirm_scheduled(0, &c1, 20_000, "Q_SECOND".to_owned(), cx);
            assert_eq!(v.scheduled.len(), 1);
            assert_eq!(v.scheduled[0].id.as_deref(), Some("Q_SECOND"));
        });
        assert_eq!(
            *canceled_ids.borrow(),
            vec![None, Some("Q_FIRST".to_owned())],
            "FIFO cancel must delete Q_FIRST and keep Q_SECOND attached to the newer entry"
        );
    }

    #[gpui::test]
    fn drafts_view_virtualizes_long_list_scrolls_on_step_and_resets_on_tab_or_workspace_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(gpui::size(px(720.), px(400.)), move |window, cx| {
            let view = DraftsView::new(cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DraftsView mounted");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                for i in 0..50usize {
                    v.set_draft(
                        Entry {
                            id: None,
                            workspace: 0,
                            channel: ChannelId::from(format!("C_WS0_{i:02}")),
                            thread_ts: None,
                            label: format!("# channel-{i:02}"),
                            text: format!("draft body {i:02}"),
                            at: 1000 + i as u64,
                        },
                        cx,
                    );
                }
                for i in 0..20usize {
                    v.schedule(
                        Entry {
                            id: Some(format!("Q_{i:02}")),
                            workspace: 0,
                            channel: ChannelId::from(format!("C_SCHED_{i:02}")),
                            thread_ts: None,
                            label: format!("# sched-{i:02}"),
                            text: format!("scheduled body {i:02}"),
                            at: 5000 + i as u64,
                        },
                        cx,
                    );
                    v.set_draft(
                        Entry {
                            id: None,
                            workspace: 1,
                            channel: ChannelId::from(format!("C_WS1_{i:02}")),
                            thread_ts: None,
                            label: format!("# ws1-{i:02}"),
                            text: format!("ws1 draft body {i:02}"),
                            at: 2000 + i as u64,
                        },
                        cx,
                    );
                }
            });
            let _ = window.draw(cx);
        });

        // Initial render shows top rows and virtualizes far off-screen rows.
        assert!(
            vcx.debug_bounds("drafts-row-0").is_some(),
            "first draft row must render initially"
        );
        assert!(
            vcx.debug_bounds("drafts-row-30").is_none(),
            "off-screen row 30 must be virtualized out of the initial render"
        );

        // Stepping down 31 times selects row 30 and scrolls it into view.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                for _ in 0..31 {
                    v.step(true, cx);
                }
                assert_eq!(v.selected_index(), Some(30));
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("drafts-row-30").is_some(),
            "DraftsView::step() must scroll selected row 30 into view"
        );
        assert!(
            vcx.debug_bounds("drafts-row-0").is_none(),
            "scrolling down to row 30 must move row 0 out of the viewport"
        );

        // Switching tabs clears selection and resets scroll back to top.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.show(DraftsTab::Scheduled, cx));
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).selected_index(), None);
        });
        assert!(
            vcx.debug_bounds("drafts-row-0").is_some(),
            "switching tabs must reset scroll to the top of the new tab"
        );

        // Stepping down in Drafts then switching workspace resets selection and scroll back to top.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show(DraftsTab::Drafts, cx);
                for _ in 0..31 {
                    v.step(true, cx);
                }
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            view.update(cx, |v, cx| v.set_workspace(1, cx));
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).selected_index(), None);
        });
        assert!(
            vcx.debug_bounds("drafts-row-0").is_some(),
            "switching workspaces must reset scroll to the top"
        );
    }
}
