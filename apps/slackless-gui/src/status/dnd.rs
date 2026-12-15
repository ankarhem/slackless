//! Notification pauses and Slack's do-not-disturb snooze in one workspace. Notifications pause
//! for the user's own pause, for focus mode, and for a status that pauses them; Slack holds one
//! snooze for all of them, ending with the longest. What Slack holds is learned from its answers
//! to this app's writes and from the reads this app asks for, which Slack answers in order after
//! the writes before them; a push (an echo, or a change on another device) only prompts a read.
//! Every change returns what the workspace's Slack still has to be told.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::{ScheduledStatus, SelfState, StatusSource, UserStatus};

const DAY_SECS: i64 = 24 * 60 * 60;
/// The longest snooze asked for at once (a longer pause renews it near its end); after Slack
/// refuses one longer than a day (`too_long`), a day. An indefinite pause holds a day.
const WEEK_SECS: i64 = 7 * DAY_SECS;
/// Slack keeps a snooze to the minute: ends this close are the same snooze.
const ROUNDING_SECS: i64 = 120;
/// How long before a held snooze runs out a pause that outlasts it renews it.
const RENEW_SECS: i64 = 10 * 60;
/// How long Slack's pushes about a write may trail it.
const ECHO_SECS: i64 = 60;
/// A write or read unanswered this long was lost (well past a request's timeout and its
/// rate-limit retries).
const LOST_SECS: i64 = 15 * 60;
/// How long a refused snooze waits before it is asked for again on the app's own.
const REFUSED_RETRY_SECS: i64 = 5 * 60;
/// How long a failed read waits before it is asked again.
const READ_RETRY_SECS: i64 = 30;
/// A gap this long between polls (every 10 s) means the Mac slept.
const SLEEP_SECS: i64 = 2 * 60;

/// What a workspace's Slack still has to be told.
#[derive(Clone, Debug, PartialEq)]
pub enum Outgoing {
    /// `users.profile.set` with this status (`None` clears it).
    Status(Option<UserStatus>),
    /// `dnd.setSnooze` for this many minutes; it replaces a running snooze.
    Snooze(u32),
    /// `dnd.endSnooze`.
    EndSnooze,
    /// `dnd.info`, read after the writes sent before it.
    ReadDnd,
}

/// What Slack reports about the signed-in user's snooze: when it ends, on this Mac's clock
/// (`None`: notifications are on).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DndReport {
    /// Slack's answer to this app's write.
    Answered(Option<i64>),
    /// This app's write failed (it may still have landed); `too_long`: Slack refused the
    /// snooze as too long.
    Failed { too_long: bool },
    /// Slack's answer to a read this app asked for.
    Read(Option<i64>),
    /// A read this app asked for failed.
    ReadFailed,
    /// A push: an echo of a write, or a change on another device.
    Pushed(Option<i64>),
}

/// When the snooze `status` reports ends, on this Mac's clock at `now` (`None`: notifications
/// are on). Slack's seconds remaining are used over its end time, which is on Slack's clock.
pub fn snooze_end(status: &slackless_core::types::DndStatus, now: i64) -> Option<i64> {
    if !status.snooze_enabled {
        return None;
    }
    status
        .snooze_remaining
        .map(|remaining| now.saturating_add(remaining))
        .or(status.snooze_endtime)
}

/// What a report shows the user did on another device.
enum Elsewhere {
    Nothing,
    /// Unknown yet: read what Slack holds.
    Read,
    /// They paused notifications until then.
    Snoozed(i64),
    /// They turned notifications back on.
    Resumed,
}

/// Whose change [`DndState::sync`] brings Slack in line with.
#[derive(Clone, Copy, PartialEq)]
enum Change {
    /// The app's own: a poll, a report, calendar sync.
    Auto,
    /// The user's, here, pausing nothing new: focus mode off, a status that does not pause.
    Own,
    /// The user paused notifications here: their own pause, focus mode, a pausing status.
    Pause,
    /// The user turned notifications back on here.
    Resume,
}

/// Whether two snooze ends are the same snooze.
fn same(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.abs_diff(b) <= ROUNDING_SECS.unsigned_abs(),
        _ => false,
    }
}

/// A write sent to Slack: when, the snooze end it asks for, the pause end it serves, and
/// `pushes` and `long_refused` then.
#[derive(Clone, Copy, Debug)]
struct Write {
    at: i64,
    target: Option<i64>,
    wanted: Option<i64>,
    pushes: u32,
    long_refused: bool,
}

/// The snooze Slack holds for a workspace, and the user's own pause.
#[derive(Clone, Debug, Default)]
pub struct DndState {
    /// The user's own pause ends here: `/dnd`, Pause in the user menu or the menu bar, or one
    /// set on another device.
    pub user_until: Option<i64>,
    /// The snooze end Slack last confirmed, by an answer or a read.
    held: Option<i64>,
    /// The snooze end Slack holds once the writes in flight land.
    asked: Option<i64>,
    /// When the pauses last brought in line end; a change held back is not recorded.
    wanted: Option<i64>,
    /// Writes in flight, answered in order.
    in_flight: VecDeque<Write>,
    /// The latest write, until a read: Slack pushes an echo of it.
    last_write: Option<Write>,
    /// A write that failed or got lost may still have landed: a read showing it is this
    /// app's snooze.
    doubt: Option<Option<i64>>,
    /// The last refused write: the pause end it served, `long_refused` then, and when.
    refused: Option<(Option<i64>, bool, i64)>,
    /// Slack refused a snooze as too long: ask for a day at a time.
    long_refused: bool,
    /// What Slack holds is unknown until a read tells (just launched, reconnected or woken, a
    /// push, a write failed or got lost): nothing is sent on the app's own meanwhile, nor an
    /// end the user did not ask for.
    unsure: bool,
    /// Reads in flight, answered in order: when asked, and `pushes` then.
    reads: VecDeque<(i64, u32)>,
    /// When a read last failed.
    read_failed_at: Option<i64>,
    /// Pushes (and reconnections) that may have changed the snooze behind this app's back.
    pushes: u32,
    /// When the poll last ran.
    last_poll: Option<i64>,
}

impl DndState {
    /// Forget writes and reads Slack never answered; what it holds is then unknown, and a
    /// write it never answered may still have landed.
    fn forget_lost(&mut self, now: i64) {
        self.reads.retain(|&(at, _)| now - at < LOST_SECS);
        let sent = self.in_flight.len();
        self.in_flight.retain(|write| now - write.at < LOST_SECS);
        if self.in_flight.len() < sent && self.in_flight.is_empty() {
            self.doubt = Some(self.asked);
            self.asked = self.held;
            // The change may not have landed: it is still to be made.
            self.wanted = None;
            self.unsure = true;
        }
    }

    /// The Mac slept for `gap` seconds after the poll at `last`: requests sent by then were not
    /// answered meanwhile.
    fn woke(&mut self, last: i64, gap: i64) {
        for write in self.in_flight.iter_mut().filter(|write| write.at <= last) {
            write.at += gap;
        }
        for (at, _) in self.reads.iter_mut().filter(|(at, _)| *at <= last) {
            *at += gap;
        }
    }

    /// Read what Slack holds, now or once the writes in flight land.
    fn read(&mut self, now: i64) -> Option<Outgoing> {
        self.unsure = true;
        self.ask_read(now)
    }

    /// Ask Slack what it holds while that is unknown, unless a read asked after the latest push
    /// is on its way, writes are in flight (it is asked once they land), or a read just failed.
    fn ask_read(&mut self, now: i64) -> Option<Outgoing> {
        let on_its_way = self
            .reads
            .back()
            .is_some_and(|&(_, pushes)| pushes == self.pushes);
        let failed_lately = self
            .read_failed_at
            .is_some_and(|at| now - at < READ_RETRY_SECS);
        if !self.unsure || on_its_way || failed_lately || !self.in_flight.is_empty() {
            return None;
        }
        self.reads.push_back((now, self.pushes));
        Some(Outgoing::ReadDnd)
    }

    /// Whether what Slack holds once the writes in flight land is known: read since anything
    /// could have changed it behind this app's back, or set by a write sent since (a snooze or
    /// its end replaces whatever Slack held).
    fn knows(&self) -> bool {
        !self.unsure
            || self
                .in_flight
                .back()
                .is_some_and(|write| write.pushes == self.pushes)
    }

    /// Bring Slack's snooze in line with notifications paused until `wanted`: one
    /// `dnd.setSnooze` for the pause, at most a week at a time (an indefinite pause a day at a
    /// time) and renewed near its end, or a `dnd.endSnooze` once nothing pauses. The user's own
    /// pause or resume goes out even while what Slack holds is unknown, and any change of theirs
    /// even after a snooze was refused.
    fn sync(&mut self, wanted: Option<i64>, change: Change, now: i64) -> Option<Outgoing> {
        let knows = self.knows();
        if !knows && change == Change::Auto {
            return None;
        }
        let became = self.wanted != wanted;
        let cap = if self.long_refused {
            DAY_SECS
        } else {
            WEEK_SECS
        };
        let target = wanted.map(|end| {
            if end == i64::MAX {
                now.saturating_add(DAY_SECS)
            } else {
                end.min(now.saturating_add(cap))
            }
        });
        let send = if !knows {
            // What Slack holds is unknown: only the user's own pause or resume goes out; anything
            // else waits for the read.
            (change == Change::Pause && target.is_some()) || change == Change::Resume
        } else {
            match (target, self.asked) {
                (None, asked) => asked.is_some_and(|asked| asked > now),
                (Some(_), None) => true,
                (Some(_), Some(asked)) if asked <= now => true,
                // The snooze covers the whole pause: it ends with it.
                (Some(target), Some(asked)) if target == wanted.unwrap_or(target) => {
                    asked.abs_diff(target) > ROUNDING_SECS.unsigned_abs()
                }
                // It holds part of a longer pause: renewed near its end, and lengthened at
                // once when the pause just grew.
                (Some(target), Some(asked)) => {
                    asked.saturating_sub(now) < RENEW_SECS
                        || (became && asked < target.saturating_sub(ROUNDING_SECS))
                }
            }
        };
        if !send {
            if knows {
                self.wanted = wanted;
            }
            return None;
        }
        let refused_lately = self.refused.is_some_and(|(refused, long_refused, at)| {
            refused == wanted && long_refused == self.long_refused && now - at < REFUSED_RETRY_SECS
        });
        if refused_lately && change == Change::Auto {
            return None;
        }
        self.wanted = wanted;
        let command = match target {
            None => Outgoing::EndSnooze,
            Some(target) => {
                let secs = target.saturating_sub(now).max(1);
                let minutes = u32::try_from(secs.saturating_add(59) / 60).unwrap_or(u32::MAX);
                Outgoing::Snooze(minutes)
            }
        };
        self.asked = match command {
            Outgoing::Snooze(minutes) => Some(now.saturating_add(i64::from(minutes) * 60)),
            _ => None,
        };
        let write = Write {
            at: now,
            target: self.asked,
            wanted,
            pushes: self.pushes,
            long_refused: self.long_refused,
        };
        self.in_flight.push_back(write);
        self.last_write = Some(write);
        Some(command)
    }

    /// Take a report of the snooze; returns what it shows the user did elsewhere.
    fn report(&mut self, report: DndReport, now: i64) -> Elsewhere {
        // Until the poll after a sleep has moved the times on, nothing in flight is lost.
        if self.last_poll.is_none_or(|last| now - last <= SLEEP_SECS) {
            self.forget_lost(now);
        }
        match report {
            DndReport::Answered(until) => {
                let write = self.in_flight.pop_front();
                self.held = until;
                // The answer tells what Slack holds, unless the snooze may have changed behind
                // this app's back since the write was sent.
                if self.in_flight.is_empty()
                    && write.is_some_and(|write| write.pushes == self.pushes)
                {
                    self.unsure = false;
                }
                self.refused = None;
                self.doubt = None;
                self.settle()
            }
            DndReport::Failed { too_long } => {
                let Some(write) = self.in_flight.pop_front() else {
                    return Elsewhere::Nothing;
                };
                self.doubt = Some(write.target);
                self.refused = Some((write.wanted, write.long_refused, now));
                self.long_refused |= too_long;
                // The change did not land: it is still to be made.
                self.wanted = None;
                self.unsure = true;
                self.settle()
            }
            DndReport::Pushed(until) => {
                let echo = self.last_write.is_some_and(|write| {
                    now - write.at < ECHO_SECS
                        && match (write.target, until) {
                            (None, None) => true,
                            // Slack counts a snooze from when it got the write.
                            (Some(ours), Some(until)) => (-ROUNDING_SECS
                                ..=ROUNDING_SECS + ECHO_SECS)
                                .contains(&until.saturating_sub(ours)),
                            _ => false,
                        }
                });
                // What Slack holds once the writes in flight land (what it held before them is
                // out of date).
                let known = same(until, self.asked);
                // While a read is on its way even an echo counts: the snooze may have changed
                // and changed back since that read was asked.
                if self.reads.is_empty() && (echo || known) {
                    return Elsewhere::Nothing;
                }
                self.pushes += 1;
                Elsewhere::Read
            }
            DndReport::ReadFailed => {
                self.reads.pop_front();
                self.read_failed_at = Some(now);
                Elsewhere::Nothing
            }
            DndReport::Read(until) => {
                let asked_for = self.reads.pop_front();
                // One answered before the writes in flight landed is old.
                if !self.in_flight.is_empty() {
                    self.unsure = true;
                    return Elsewhere::Nothing;
                }
                // A push after this read was asked (a newer read is then on its way) may be
                // newer than it.
                if asked_for.is_some_and(|(_, pushes)| pushes < self.pushes) {
                    return Elsewhere::Read;
                }
                self.unsure = false;
                self.read_failed_at = None;
                self.last_write = None;
                let doubt = self.doubt.take();
                let (held, asked) = (self.held, self.asked);
                self.held = until;
                self.asked = until;
                match until {
                    _ if same(until, held)
                        || same(until, asked)
                        || doubt.is_some_and(|doubt| same(until, doubt)) =>
                    {
                        Elsewhere::Nothing
                    }
                    Some(end) => Elsewhere::Snoozed(end),
                    // A snooze of this app's simply ran out.
                    None if [held, asked, doubt.flatten()]
                        .into_iter()
                        .flatten()
                        .any(|end| end <= now.saturating_add(ROUNDING_SECS)) =>
                    {
                        Elsewhere::Nothing
                    }
                    None => Elsewhere::Resumed,
                }
            }
        }
    }

    /// Once no write is in flight, Slack holds what it last answered; read when that is
    /// unknown or a report came in meanwhile.
    fn settle(&mut self) -> Elsewhere {
        if !self.in_flight.is_empty() {
            return Elsewhere::Nothing;
        }
        self.asked = self.held;
        if self.unsure {
            Elsewhere::Read
        } else {
            Elsewhere::Nothing
        }
    }
}

/// What of Slack's snooze outlives the app.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct SavedDnd {
    user_until: Option<i64>,
    held: Option<i64>,
    asked: Option<i64>,
}

/// What of a workspace's [`SelfState`] outlives the app: restored on the next launch, so a
/// status keeps its pause and Slack's snooze stays this app's.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSelf {
    status: Option<UserStatus>,
    status_here: bool,
    paused_until: Option<i64>,
    focus_until: Option<i64>,
    focus_preset: usize,
    scheduled_statuses: Vec<ScheduledStatus>,
    calendar_status: bool,
    dnd: SavedDnd,
}

impl SelfState {
    /// What to remember for the next launch.
    pub fn saved(&self) -> SavedSelf {
        SavedSelf {
            status: self.status.clone(),
            status_here: self.status_here,
            paused_until: self.paused_until,
            focus_until: self.focus_until,
            focus_preset: self.focus_preset,
            scheduled_statuses: self.scheduled_statuses.clone(),
            calendar_status: self.calendar_status,
            dnd: SavedDnd {
                user_until: self.dnd.user_until,
                held: self.dnd.held,
                asked: self.dnd.asked,
            },
        }
    }

    /// Take back what the last launch remembered. What Slack holds is unknown until it is
    /// read again.
    pub fn restore(&mut self, saved: SavedSelf) {
        self.status = saved.status;
        self.status_here = saved.status_here;
        self.paused_until = saved.paused_until;
        self.focus_until = saved.focus_until;
        self.focus_preset = saved.focus_preset;
        self.scheduled_statuses = saved.scheduled_statuses;
        self.calendar_status = saved.calendar_status;
        self.dnd = DndState {
            user_until: saved.dnd.user_until,
            held: saved.dnd.held,
            asked: saved.dnd.asked,
            wanted: saved.paused_until,
            unsure: true,
            ..DndState::default()
        };
    }

    /// The status, when it pauses notifications: its own "Pause notifications", or one set here
    /// while Preferences pauses notifications on a status.
    fn pausing_status(&self, pause_on_status: bool) -> Option<&UserStatus> {
        self.status
            .as_ref()
            .filter(|status| status.pause || (pause_on_status && self.status_here))
    }

    /// When the pauses in effect end, `None` when nothing pauses: the user's own, focus mode,
    /// and a status that pauses notifications.
    fn pause_wanted(&self, pause_on_status: bool, now: i64) -> Option<i64> {
        let status = self
            .pausing_status(pause_on_status)
            .map(|status| status.expiration.unwrap_or(i64::MAX));
        [self.dnd.user_until, self.focus_until, status]
            .into_iter()
            .flatten()
            .filter(|&end| end > now)
            .max()
    }

    /// Bring the pause, and Slack's snooze, in line with what pauses notifications now, after
    /// `change`.
    fn sync_pause(
        &mut self,
        change: Change,
        pause_on_status: bool,
        now: i64,
        out: &mut Vec<Outgoing>,
    ) {
        let wanted = self.pause_wanted(pause_on_status, now);
        self.paused_until = wanted;
        out.extend(self.dnd.sync(wanted, change, now));
    }

    /// Tell Slack the status, and wait for its copy before trusting a snapshot again.
    fn status_update(&mut self, now: i64) -> Outgoing {
        self.echo.sent(self.status.clone(), now);
        Outgoing::Status(self.status.clone())
    }

    /// Notifications back on: the user's own pause ends, focus mode turns off, and the status
    /// stops pausing them.
    fn lift_pauses(&mut self, now: i64, out: &mut Vec<Outgoing>) {
        self.dnd.user_until = None;
        if self.focus_until.is_some() && self.end_focus() {
            out.push(self.status_update(now));
        }
        if let Some(status) = &mut self.status {
            status.pause = false;
        }
        self.status_here = false;
    }

    /// Set (or with `None` clear) the status from here: by the user, or by calendar sync.
    fn set_status_here(
        &mut self,
        status: Option<UserStatus>,
        own: bool,
        pause_on_status: bool,
        now: i64,
    ) -> Vec<Outgoing> {
        self.set_status(status);
        self.status_here = self.status.is_some();
        let mut out = vec![self.status_update(now)];
        let change = match (own, self.pausing_status(pause_on_status)) {
            (false, _) => Change::Auto,
            (true, Some(_)) => Change::Pause,
            (true, None) => Change::Own,
        };
        self.sync_pause(change, pause_on_status, now, &mut out);
        out
    }

    /// The user sets (or with `None` clears) their status here.
    pub fn set_own_status(
        &mut self,
        status: Option<UserStatus>,
        pause_on_status: bool,
        now: i64,
    ) -> Vec<Outgoing> {
        self.set_status_here(status, true, pause_on_status, now)
    }

    /// The user pauses notifications until `until`, or resumes them with `None` (`/dnd`, Pause
    /// in the user menu, the menu bar): resuming also turns focus mode off and stops the
    /// status pausing them.
    pub fn pause(&mut self, until: Option<i64>, pause_on_status: bool, now: i64) -> Vec<Outgoing> {
        let mut out = Vec::new();
        let change = match until {
            Some(_) => {
                self.dnd.user_until = until;
                Change::Pause
            }
            None => {
                self.lift_pauses(now, &mut out);
                Change::Resume
            }
        };
        self.sync_pause(change, pause_on_status, now, &mut out);
        out
    }

    /// Focus mode turns on with `preset`, setting the automatic "In focus mode" status when
    /// `auto_status` and no other status is set.
    pub fn start_focus(
        &mut self,
        preset: usize,
        auto_status: bool,
        pause_on_status: bool,
        now: i64,
    ) -> Vec<Outgoing> {
        let mut out = Vec::new();
        if self.start_focus_with_status(preset, auto_status, now) {
            self.status_here = false;
            out.push(self.status_update(now));
        }
        self.sync_pause(Change::Pause, pause_on_status, now, &mut out);
        out
    }

    /// Focus mode turns off, taking its automatic status with it.
    pub fn stop_focus(&mut self, pause_on_status: bool, now: i64) -> Vec<Outgoing> {
        let mut out = Vec::new();
        if self.end_focus() {
            out.push(self.status_update(now));
        }
        self.sync_pause(Change::Own, pause_on_status, now, &mut out);
        out
    }

    /// The poll: focus mode or the status ran out, a scheduled status is due (returned, to
    /// announce), what Slack holds is read when that is wanted, and Slack's snooze is renewed
    /// while a pause outlasts it.
    pub fn tick(
        &mut self,
        pause_on_status: bool,
        now: i64,
        offset: i64,
    ) -> (Vec<Outgoing>, Option<UserStatus>) {
        let mut out = Vec::new();
        // After the Mac slept, the websocket may not have noticed it dropped yet, and requests
        // sent before it slept are still on their way.
        let last = self.dnd.last_poll.replace(now);
        if let Some(last) = last.filter(|&last| now - last > SLEEP_SECS) {
            self.dnd.woke(last, now - last);
            out.extend(self.connected(now));
        }
        if self.focus_until.is_some_and(|until| until <= now) && self.end_focus() {
            out.push(self.status_update(now));
        }
        // Slack clears an expired status itself.
        if self.expire_status_at(now) {
            self.status_here = false;
        }
        let activated = self.activate_due_scheduled_at(now, offset);
        if activated.is_some() {
            self.status_here = true;
            out.push(self.status_update(now));
        }
        self.dnd.forget_lost(now);
        out.extend(self.dnd.ask_read(now));
        self.sync_pause(Change::Auto, pause_on_status, now, &mut out);
        (out, activated)
    }

    /// The workspace's websocket connected (at launch, or again): what Slack holds may have
    /// changed meanwhile, and a read asked before is out of date.
    pub fn connected(&mut self, now: i64) -> Vec<Outgoing> {
        self.dnd.read_failed_at = None;
        self.dnd.pushes += 1;
        self.dnd.read(now).into_iter().collect()
    }

    /// The app starts: take back what the last launch remembered, and read what Slack holds.
    pub fn launch(&mut self, saved: Option<SavedSelf>) {
        if let Some(saved) = saved {
            self.restore(saved);
        }
        self.dnd.unsure = true;
    }

    /// Calendar sync: a meeting is on (`busy`) or not. A meeting sets "In a meeting" once,
    /// when no other status is set; its end clears that status unless the user changed it.
    pub fn calendar(&mut self, busy: bool, pause_on_status: bool, now: i64) -> Vec<Outgoing> {
        if self.focused_at(now) {
            return Vec::new();
        }
        if busy {
            if !self.calendar_status && self.status.is_none() {
                self.calendar_status = true;
                return self.set_status_here(Some(calendar_status()), false, pause_on_status, now);
            }
        } else if self.calendar_status {
            return self.calendar_off(pause_on_status, now);
        }
        Vec::new()
    }

    /// Calendar sync is over (turned off, or the meeting ended): its status goes.
    pub fn calendar_off(&mut self, pause_on_status: bool, now: i64) -> Vec<Outgoing> {
        let showing = std::mem::take(&mut self.calendar_status)
            && self
                .status
                .as_ref()
                .is_some_and(|status| status.source == StatusSource::Calendar);
        if showing {
            return self.set_status_here(None, false, pause_on_status, now);
        }
        Vec::new()
    }

    /// Preferences changed whether a status pauses notifications.
    pub fn resync(&mut self, pause_on_status: bool, now: i64) -> Vec<Outgoing> {
        let mut out = Vec::new();
        let change = match self.pausing_status(pause_on_status) {
            // The preference turned on made the status pause.
            Some(status) if pause_on_status && !status.pause => Change::Pause,
            _ => Change::Own,
        };
        self.sync_pause(change, pause_on_status, now, &mut out);
        out
    }

    /// Slack's copy of the status, from a snapshot; one older than what this app last sent is
    /// ignored. Returns whether the status changed, and what that changes for the pause.
    pub fn remote_status(
        &mut self,
        remote: Option<UserStatus>,
        pause_on_status: bool,
        now: i64,
    ) -> (bool, Vec<Outgoing>) {
        let mut out = Vec::new();
        if !self.echo.accepts(remote.as_ref(), now) || !self.sync_remote_status(remote) {
            return (false, out);
        }
        self.status_here = false;
        self.sync_pause(Change::Auto, pause_on_status, now, &mut out);
        (true, out)
    }

    /// Slack reports the snooze. A snooze set on another device is the user's own pause; one
    /// ended there turned notifications back on, unless it simply ran out.
    pub fn dnd_report(
        &mut self,
        report: DndReport,
        pause_on_status: bool,
        now: i64,
    ) -> Vec<Outgoing> {
        let mut out = Vec::new();
        match self.dnd.report(report, now) {
            Elsewhere::Nothing => {}
            Elsewhere::Read => out.extend(self.dnd.read(now)),
            Elsewhere::Snoozed(end) => self.dnd.user_until = Some(end),
            Elsewhere::Resumed => self.lift_pauses(now, &mut out),
        }
        self.sync_pause(Change::Auto, pause_on_status, now, &mut out);
        out
    }
}

/// The status Calendar sync sets during a meeting.
fn calendar_status() -> UserStatus {
    UserStatus {
        emoji: "spiral_calendar_pad".to_owned(),
        text: "In a meeting".to_owned(),
        clear_after: 0,
        pause: false,
        expiration: None,
        source: StatusSource::Calendar,
    }
}
