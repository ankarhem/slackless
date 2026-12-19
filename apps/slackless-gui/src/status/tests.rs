use super::pause::parse_until_time;
use super::{ScheduledStatus, SelfState, StatusEcho, StatusSource, UserStatus};

#[test]
fn activates_due_scheduled_statuses_in_earliest_timestamp_order() {
    let mut state = SelfState::default();
    // Push out of chronological order; earliest due timestamp must activate first.
    state.scheduled_statuses.push(ScheduledStatus {
        emoji: "palm_tree".to_owned(),
        text: "Future PTO".to_owned(),
        starts_at: i64::MAX - 10,
        clear_after: 0,
        pause: true,
    });
    state.scheduled_statuses.push(ScheduledStatus {
        emoji: "coffee".to_owned(),
        text: "Lunch".to_owned(),
        starts_at: 2_000,
        clear_after: 1,
        pause: false,
    });
    state.scheduled_statuses.push(ScheduledStatus {
        emoji: "spiral_calendar_pad".to_owned(),
        text: "Standup".to_owned(),
        starts_at: 1_000,
        clear_after: 1,
        pause: true,
    });

    let first = state
        .activate_due_scheduled_at(5_000, 0)
        .expect("earliest due status activates");
    assert_eq!(first.text, "Standup");
    assert_eq!(first.expiration, Some(6_800));
    // The status carries its pause; the app pauses notifications until its expiration.
    assert!(state.status.as_ref() == Some(&first));
    assert!(first.pause);

    let second = state
        .activate_due_scheduled_at(5_000, 0)
        .expect("second due status activates");
    assert_eq!(second.text, "Lunch");
    assert_eq!(state.scheduled_statuses.len(), 1);
    assert!(state.activate_due_scheduled_at(5_000, 0).is_none());
}

#[test]
fn scheduled_status_clears_at_respects_timezone_boundaries() {
    // 2024-03-07 23:00:00 UTC (Thursday):
    // - In UTC (offset 0): Today ends at 2024-03-08 00:00:00 UTC (+3600s).
    // - In UTC+02:00 (+7200): local time is already 2024-03-08 01:00 (Friday),
    //   so Today ends at 2024-03-09 00:00 local = 2024-03-08 22:00 UTC (+82800s).
    let now_utc = 1_709_852_400; // 2024-03-07 23:00:00 UTC
    let status_today = UserStatus {
        emoji: "bus".into(),
        text: "Commuting".into(),
        clear_after: 4, // Today
        pause: false,
        expiration: None,
        source: StatusSource::Manual,
    };
    assert_eq!(
        status_today.clears_at_from(now_utc, 0),
        Some(now_utc + 3_600)
    );
    assert_eq!(
        status_today.clears_at_from(now_utc, 7_200),
        Some(now_utc + 23 * 3_600)
    );
    // "This week" on Thursday (day 3 since Monday) -> +4 days from local midnight
    let status_week = UserStatus {
        clear_after: 5,
        ..status_today.clone()
    };
    assert_eq!(
        status_week.clears_at_from(now_utc, 0),
        Some(now_utc + 3_600 + 3 * 86_400)
    );
    // In UTC+02:00 it is already Friday (day 4 since Monday) -> +3 days from Friday local midnight
    assert_eq!(
        status_week.clears_at_from(now_utc, 7_200),
        Some(now_utc + 23 * 3_600 + 2 * 86_400)
    );
}

#[test]
fn user_status_expiry_countdown_and_self_state_expiration() {
    let mut s = UserStatus {
        emoji: "coffee".into(),
        text: "Break".into(),
        clear_after: 0,
        pause: true,
        expiration: None,
        source: StatusSource::Manual,
    };
    assert!(!s.is_expired_at(1_000));
    assert!(!s.is_expired());
    assert_eq!(s.format_remaining(1_000), None);

    s.expiration = Some(1_045);
    assert!(!s.is_expired_at(1_000));
    assert_eq!(s.format_remaining(1_000).as_deref(), Some("45s"));
    assert!(s.is_expired_at(1_045));
    assert!(s.is_expired_at(1_046));
    assert_eq!(s.format_remaining(1_045), None);

    s.expiration = Some(1_000 + 12 * 60 + 30);
    assert_eq!(s.format_remaining(1_000).as_deref(), Some("12m"));
    s.expiration = Some(1_000 + 2 * 3_600);
    assert_eq!(s.format_remaining(1_000).as_deref(), Some("2h"));
    s.expiration = Some(1_000 + 2 * 3_600 + 15 * 60);
    assert_eq!(s.format_remaining(1_000).as_deref(), Some("2h 15m"));
    s.expiration = Some(1_000 + 3 * 86_400);
    assert_eq!(s.format_remaining(1_000).as_deref(), Some("3d"));
    s.expiration = Some(1_000 + 3 * 86_400 + 4 * 3_600);
    assert_eq!(s.format_remaining(1_000).as_deref(), Some("3d 4h"));

    // A status expires at its expiration. Its pause is the app's to end, which knows who holds
    // do-not-disturb (`App::sync_status_snooze`).
    let mut state = SelfState::default();
    s.expiration = Some(2_000);
    state.set_status(Some(s));
    assert!(!state.expire_status_at(1_999));
    assert!(state.status.is_some());
    assert!(state.expire_status_at(2_000));
    assert!(state.status.is_none());
}

#[test]
fn pause_label_formats_today_tomorrow_multi_day_indefinite_and_expired() {
    // 2024-03-07 10:00:00 UTC
    let mut state = SelfState {
        paused_until: Some(NOW - 1),
        ..SelfState::default()
    };
    assert_eq!(state.pause_label_at(NOW, 0), None);

    state.paused_until = Some(i64::MAX);
    assert_eq!(
        state.pause_label_at(NOW, 0).as_deref(),
        Some("Notifications paused")
    );

    state.paused_until = Some(NOW + 23_400); // 4:30 PM today
    assert_eq!(
        state.pause_label_at(NOW, 0).as_deref(),
        Some("Notifications paused until 4:30 PM")
    );

    state.paused_until = Some(NOW + 86_400); // 10:00 AM tomorrow
    assert_eq!(
        state.pause_label_at(NOW, 0).as_deref(),
        Some("Notifications paused until tomorrow, 10:00 AM")
    );

    state.paused_until = Some(NOW + 3 * 86_400);
    assert_eq!(
        state.pause_label_at(NOW, 0).as_deref(),
        Some("Notifications paused until 10:00 AM, in 3 days")
    );
}

/// 2024-03-07 10:00:00 UTC (`offset` 0 in the calls below).
const NOW: i64 = 1_709_805_600;

fn until(text: &str) -> Option<i64> {
    parse_until_time(text, NOW, 0)
}

#[test]
fn parses_clock_times_to_the_next_occurrence() {
    // 4:30 PM today is ahead of 10:00 AM: today at 16:30.
    assert_eq!(until("4:30 pm"), Some(NOW + 23_400));
    assert_eq!(until("4:30pm"), Some(NOW + 23_400));
    assert_eq!(until("4:30 PM"), Some(NOW + 23_400));
    assert_eq!(until("  16:30 "), Some(NOW + 23_400));
    // Noon: 12 PM and 24-hour 12:00 are both noon today; 12 AM and 0:00 are midnight tomorrow.
    assert_eq!(until("12 pm"), Some(NOW + 7_200));
    assert_eq!(until("12:00 PM"), Some(NOW + 7_200));
    assert_eq!(until("12:00"), Some(NOW + 7_200));
    assert_eq!(until("12 am"), Some(NOW + 86_400 - 36_000));
    assert_eq!(until("12:00 am"), Some(NOW + 86_400 - 36_000));
    assert_eq!(until("0:00"), Some(NOW + 86_400 - 36_000));
    assert_eq!(until("00:00"), Some(NOW + 86_400 - 36_000));
    // Single-digit hours and exact current time (rolls to tomorrow).
    assert_eq!(until("9:05 am"), Some(NOW + 83_100));
    assert_eq!(until("9:05 AM"), Some(NOW + 83_100));
    assert_eq!(until("10:00"), Some(NOW + 86_400));
    assert_eq!(until("11"), Some(NOW + 3_600));
    // Bare hours count as 24-hour clock times.
    assert_eq!(until("23"), Some(NOW + 46_800));
    // Timezone offset boundary: at 10:00 UTC in UTC-08:00 it is 02:00 local, so 09:00 local is +7h.
    assert_eq!(
        parse_until_time("9:00 am", NOW, -8 * 3_600),
        Some(NOW + 7 * 3_600)
    );
}

#[test]
fn rejects_non_times() {
    assert_eq!(until(""), None);
    assert_eq!(until("soon"), None);
    assert_eq!(until("13 pm"), None);
    assert_eq!(until("13:00 pm"), None);
    assert_eq!(until("13:00 am"), None);
    assert_eq!(until("0 pm"), None);
    assert_eq!(until("0:00 am"), None);
    assert_eq!(until("4:65 pm"), None);
    assert_eq!(until("12:60"), None);
    assert_eq!(until("24:00"), None);
    assert_eq!(until("25:00"), None);
    assert_eq!(until("4:3:00 pm"), None);
    assert_eq!(until("-4 pm"), None);
    assert_eq!(until("4:"), None);
}

/// Slack keeps only a status's text, emoji and expiration. Its echo of the status that is set
/// keeps the pause only this app knows about; any other remote status replaces it.
#[test]
fn a_remote_echo_of_the_status_keeps_its_pause() {
    let local = UserStatus {
        emoji: ":palm_tree:".to_owned(),
        text: "R&D offsite ".to_owned(),
        clear_after: 0,
        pause: true,
        expiration: Some(i64::MAX - 1),
        source: StatusSource::Manual,
    };
    let echo = UserStatus {
        emoji: "palm_tree".to_owned(),
        text: "R&amp;D offsite".to_owned(),
        pause: false,
        source: StatusSource::Calendar,
        ..local.clone()
    };
    let cases = [
        (
            "Slack's trimmed, escaped echo",
            Some(echo.clone()),
            false,
            true,
        ),
        (
            "another text",
            Some(UserStatus {
                text: "Lunch".to_owned(),
                ..echo.clone()
            }),
            true,
            false,
        ),
        (
            "another expiration",
            Some(UserStatus {
                expiration: Some(i64::MAX - 2),
                ..echo.clone()
            }),
            true,
            false,
        ),
        ("cleared elsewhere", None, true, false),
    ];
    for (case, remote, changed, pauses) in cases {
        let mut state = SelfState::default();
        state.set_status(Some(local.clone()));
        assert_eq!(state.sync_remote_status(remote), changed, "{case}: changed");
        let still_pauses = state.status.as_ref().is_some_and(|status| status.pause);
        assert_eq!(still_pauses, pauses, "{case}: still pauses");
    }
}

/// A snapshot read before Slack stored a status change still holds the previous status: it is
/// ignored until Slack's copy matches what was sent, or for half a minute at most.
#[test]
fn a_stale_remote_status_waits_for_the_echo() {
    let status = |text: &str| UserStatus {
        emoji: "coffee".to_owned(),
        text: text.to_owned(),
        clear_after: 0,
        pause: false,
        expiration: None,
        source: StatusSource::Manual,
    };
    // (case, what was sent at 0, remote copy, when, taken)
    let cases = [
        ("nothing sent", None, Some(status("old")), 5, true),
        (
            "the stale copy",
            Some(Some(status("new"))),
            Some(status("old")),
            5,
            false,
        ),
        ("a stale clear", Some(Some(status("new"))), None, 5, false),
        (
            "the echo",
            Some(Some(status("new"))),
            Some(status("new")),
            5,
            true,
        ),
        ("a clear's echo", Some(None), None, 5, true),
        (
            "a change after the wait",
            Some(Some(status("new"))),
            Some(status("other")),
            30,
            true,
        ),
    ];
    for (case, sent, remote, at, taken) in cases {
        let mut echo = StatusEcho::default();
        if let Some(sent) = sent {
            echo.sent(sent, 0);
        }
        assert_eq!(echo.accepts(remote.as_ref(), at), taken, "{case}");
        // Once taken, the wait is over.
        if taken {
            assert!(
                echo.accepts(Some(&status("anything")), at),
                "{case}: wait over"
            );
        }
    }
}

/// Notifications pause for the longest of the user's own pause, focus mode and a status that
/// pauses them, and Slack holds one snooze for all of them: one command per change, a finite
/// pause for its whole length, an indefinite one a day at a time renewed near its end. Slack's
/// answers and reads are what it holds; a push only prompts a read, and a read overtaken by a
/// push or a write is read again. A resume, here or on another device, turns notifications back
/// on until something pauses them again; a snooze that just ran out is renewed, not taken as a
/// resume; a restart keeps the snooze this app's and sends nothing on its own until Slack is read.
#[test]
fn notifications_pause_for_the_longest_reason_and_slack_holds_one_snooze() {
    use super::DndReport;
    use super::Outgoing::{EndSnooze as End, ReadDnd as Ask, Snooze};
    use std::collections::VecDeque;

    #[derive(Clone, Copy)]
    enum Step {
        /// Set a status here: whether it pauses notifications, and minutes until it clears.
        Status(bool, Option<i64>),
        Clear,
        /// The user's own pause, for these minutes, or resuming notifications.
        Pause(i64),
        Resume,
        /// Focus mode on with a `FOCUS_DURATIONS` preset, or off.
        Focus(usize),
        FocusOff,
        /// Preferences: pause notifications on a status.
        Preference(bool),
        /// This many seconds pass, the app polling every 10 seconds.
        Wait(i64),
        /// This many seconds pass with the Mac asleep: no poll runs.
        Asleep(i64),
        /// Slack's copy of the status set here arrives in a snapshot.
        Copy,
        /// A status is set on another device.
        SetElsewhere,
        /// A read: Slack holds a snooze for these minutes from now, or none.
        SlackHolds(Option<i64>),
        /// A push: Slack reports a snooze for these minutes from now, or none.
        SlackPushes(Option<i64>),
        /// A read fails.
        ReadFails,
        /// Calendar sync: a meeting is on or not.
        Calendar(bool),
        /// Slack pushes an echo of every write so far, newest first.
        Echoes,
        /// Slack stops answering writes; `AnswerAll` answers them and goes on answering.
        Hang,
        AnswerAll,
        /// The next unanswered write fails (each step queues one more); Slack refuses it as too
        /// long.
        FailNext,
        TooLongNext,
        /// The websocket connects again.
        Connected,
        /// The app quits and starts again.
        Restart,
    }
    use Step::*;

    const START: i64 = 1_800_000_000;
    // (case, steps, what Slack is sent, notifications paused at the end)
    let cases: &[(&str, &[Step], &[super::Outgoing], bool)] = &[
        (
            "a pausing status, cleared",
            &[Status(true, Some(30)), Clear],
            &[Snooze(30), End],
            false,
        ),
        (
            "any status set here with the preference, cleared",
            &[Preference(true), Status(false, Some(30)), Clear],
            &[Snooze(30), End],
            false,
        ),
        (
            "a pausing status that never clears holds a day, renewed once near its end",
            &[
                Status(true, None),
                Wait(3_600),
                Wait(86_400 - 3_600 - 300),
                Wait(10),
            ],
            &[Snooze(1440), Snooze(1440)],
            true,
        ),
        (
            "a week-long pause holds its whole length",
            &[Pause(7 * 24 * 60), Wait(86_400)],
            &[Snooze(7 * 24 * 60)],
            true,
        ),
        (
            "an expiring pausing status is neither renewed nor ended",
            &[
                Status(true, Some(30)),
                Wait(25 * 60),
                Wait(10),
                Wait(10 * 60),
            ],
            &[Snooze(30)],
            false,
        ),
        (
            "the user's own longer pause outlasts the status",
            &[Status(true, Some(30)), Pause(240), Clear],
            &[Snooze(30), Snooze(240)],
            true,
        ),
        (
            "a pausing status leaves a longer own pause alone",
            &[Pause(240), Status(true, Some(30))],
            &[Snooze(240)],
            true,
        ),
        (
            "focus mode ending hands back to the status with one command",
            &[Status(true, Some(30)), Focus(2), FocusOff],
            &[Snooze(30), Snooze(120), Snooze(30)],
            true,
        ),
        (
            "focus mode that never ends holds a day at once",
            &[Status(true, Some(30)), Focus(3), Clear],
            &[Snooze(30), Snooze(1440)],
            true,
        ),
        (
            "focus mode leaves the user's own longer pause alone",
            &[Pause(240), Focus(0), FocusOff],
            &[Snooze(240)],
            true,
        ),
        (
            "an own pause that ran out lets a status pause again",
            &[Pause(10), Wait(11 * 60), Status(true, Some(30))],
            &[Snooze(10), Snooze(30)],
            true,
        ),
        (
            "the preference turned on and off under a status",
            &[Status(false, None), Preference(true), Preference(false)],
            &[Snooze(1440), End],
            false,
        ),
        (
            "resuming lifts every pause; a short one after it is its own",
            &[Status(true, None), Focus(2), Resume, Pause(60)],
            &[Snooze(1440), End, Snooze(60)],
            true,
        ),
        (
            "resuming during focus mode turns it off",
            &[Focus(0), Resume, Wait(10)],
            &[Snooze(30), End],
            false,
        ),
        (
            "a status set elsewhere does not pause, and ends this status's pause",
            &[
                Preference(true),
                Status(false, Some(30)),
                Wait(30),
                SetElsewhere,
            ],
            &[Snooze(30), End],
            false,
        ),
        (
            "resumed on another device stays resumed until something pauses again",
            &[
                Status(true, None),
                SlackPushes(None),
                SlackHolds(None),
                Wait(10),
                Status(true, Some(60)),
            ],
            &[Snooze(1440), Ask, Snooze(60)],
            true,
        ),
        (
            "a snooze set on another device is the user's own",
            &[
                SlackPushes(Some(60)),
                SlackHolds(Some(60)),
                Status(true, Some(30)),
                Clear,
            ],
            &[Ask],
            true,
        ),
        (
            "a snooze running out while the Mac slept is renewed, not taken as resumed",
            &[Status(true, None), Asleep(86_400), SlackHolds(None)],
            &[Snooze(1440), Snooze(1440)],
            true,
        ),
        (
            "Slack's echoes, newest first, change nothing but a read or two",
            &[
                Status(true, Some(30)),
                Focus(2),
                FocusOff,
                Echoes,
                SlackHolds(Some(30)),
                SlackHolds(Some(30)),
                Clear,
            ],
            &[Snooze(30), Snooze(120), Snooze(30), Ask, Ask, End],
            false,
        ),
        (
            "a push while a write is in flight is read after the answer",
            &[
                Hang,
                Status(true, Some(30)),
                SlackPushes(Some(240)),
                AnswerAll,
            ],
            &[Snooze(30), Ask],
            true,
        ),
        (
            "a failed write is read back, then tried again after a while",
            &[
                FailNext,
                Status(true, None),
                Wait(30),
                SlackHolds(None),
                Wait(10),
                Wait(100),
                Wait(200),
            ],
            &[Snooze(1440), Ask, Snooze(1440)],
            true,
        ),
        (
            "a write Slack never answers is read back",
            &[Hang, Status(true, None), Wait(910)],
            &[Snooze(1440), Ask],
            true,
        ),
        (
            "a read overtaken by a push is read again",
            &[
                SlackPushes(Some(60)),
                SlackPushes(Some(90)),
                SlackHolds(Some(60)),
            ],
            &[Ask, Ask],
            false,
        ),
        (
            "a pause longer than a week holds a week at a time",
            &[Pause(14 * 24 * 60), Wait(7 * 86_400 - 300)],
            &[Snooze(7 * 24 * 60), Snooze(7 * 24 * 60)],
            true,
        ),
        (
            "a refused long snooze falls back to a day at a time",
            &[TooLongNext, Pause(7 * 24 * 60), SlackHolds(None)],
            &[Snooze(7 * 24 * 60), Ask, Snooze(1440)],
            true,
        ),
        (
            "a write that landed though its answer failed is this app's",
            &[
                FailNext,
                Status(true, Some(60)),
                SlackHolds(Some(60)),
                Clear,
            ],
            &[Snooze(60), Ask, End],
            false,
        ),
        (
            "an unanswered read is asked again",
            &[SlackPushes(Some(60)), Wait(910)],
            &[Ask, Ask],
            false,
        ),
        (
            "a failed read is asked again after a while",
            &[SlackPushes(Some(60)), ReadFails, Wait(10), Wait(30)],
            &[Ask, Ask],
            false,
        ),
        (
            "a push back to what Slack held while a read is on its way is read again",
            &[
                SlackPushes(Some(60)),
                SlackPushes(None),
                SlackHolds(Some(60)),
            ],
            &[Ask, Ask],
            false,
        ),
        (
            "a failed lengthening is tried again",
            &[
                Status(true, Some(30)),
                FailNext,
                Focus(3),
                SlackHolds(Some(30)),
                Wait(300),
            ],
            &[Snooze(30), Snooze(1440), Ask, Snooze(1440)],
            true,
        ),
        (
            "a pause that became indefinite while unsure is lengthened once Slack is read",
            &[
                Preference(true),
                Pause(60),
                Restart,
                Calendar(true),
                SlackHolds(Some(60)),
            ],
            &[Snooze(60), Snooze(1440)],
            true,
        ),
        (
            "a long snooze failing for another reason keeps its length",
            &[FailNext, Pause(7 * 24 * 60), SlackHolds(None), Wait(310)],
            &[Snooze(7 * 24 * 60), Ask, Snooze(10075)],
            true,
        ),
        (
            "a resume elsewhere right after this app's own end is read",
            &[
                Status(true, Some(30)),
                Clear,
                SlackPushes(Some(60)),
                SlackHolds(Some(60)),
                SlackPushes(None),
                SlackHolds(None),
            ],
            &[Snooze(30), End, Ask, Ask],
            false,
        ),
        (
            "a reconnect reads before renewing anything",
            &[
                Status(true, None),
                Asleep(86_400 - 300),
                Connected,
                Wait(10),
                SlackHolds(None),
            ],
            &[Snooze(1440), Ask],
            false,
        ),
        (
            "a lost write that landed is this app's",
            &[
                Hang,
                Status(true, Some(75)),
                Wait(900),
                SlackHolds(Some(60)),
                Clear,
            ],
            &[Snooze(75), Ask, End],
            false,
        ),
        (
            "a reconnect makes a read on its way out of date",
            &[SlackPushes(Some(60)), Connected, SlackHolds(Some(60))],
            &[Ask, Ask],
            false,
        ),
        (
            "a reconnect reads at once even after a failed read",
            &[SlackPushes(Some(60)), ReadFails, Connected],
            &[Ask, Ask],
            false,
        ),
        (
            "resuming while what Slack holds is unknown ends its snooze",
            &[Restart, Resume],
            &[End],
            false,
        ),
        (
            "focus mode started while what Slack holds is unknown is sent",
            &[Status(true, None), Restart, Focus(3)],
            &[Snooze(1440), Snooze(1440)],
            true,
        ),
        (
            "a poll after the Mac slept reads before renewing anything",
            &[
                Status(true, None),
                Wait(3_600),
                Asleep(86_400 - 3_600 - 300),
                Wait(10),
                SlackHolds(None),
            ],
            &[Snooze(1440), Ask],
            false,
        ),
        (
            "a resume elsewhere while this app's write is in flight is read",
            &[Hang, Status(true, Some(120)), SlackPushes(None), AnswerAll],
            &[Snooze(120), Ask],
            true,
        ),
        (
            "clearing a pausing status while a push is being read waits for the read",
            &[
                Status(true, Some(30)),
                SlackPushes(Some(60)),
                Clear,
                SlackHolds(Some(60)),
            ],
            &[Snooze(30), Ask],
            true,
        ),
        (
            "a lost lengthening is made once Slack is read",
            &[
                Status(true, Some(30)),
                Hang,
                Focus(3),
                Wait(900),
                SlackHolds(Some(15)),
            ],
            &[Snooze(30), Snooze(1440), Ask, Snooze(1440)],
            true,
        ),
        (
            "a failed shorter snooze that landed and ran out is not a resume",
            &[
                Preference(true),
                Status(true, Some(60)),
                Focus(2),
                FailNext,
                FocusOff,
                Asleep(3_660),
                Wait(10),
                Calendar(true),
                SlackHolds(None),
            ],
            &[Snooze(60), Snooze(120), Snooze(60), Ask, Ask, Snooze(1440)],
            true,
        ),
        (
            "a pausing status set and cleared before Slack is read is ended",
            &[Restart, Hang, Status(true, Some(30)), Clear],
            &[Snooze(30), End],
            false,
        ),
        (
            "a late answer after a long sleep belongs to its own write",
            &[
                Status(true, Some(30)),
                Wait(10),
                Hang,
                Clear,
                Asleep(3_600),
                Wait(10),
                Focus(0),
                FailNext,
                AnswerAll,
            ],
            &[Snooze(30), End, Snooze(30)],
            true,
        ),
        (
            "an answer before the poll after a long sleep belongs to its own write",
            &[
                Status(true, Some(30)),
                Wait(10),
                Hang,
                Clear,
                Asleep(3_600),
                FailNext,
                AnswerAll,
            ],
            &[Snooze(30), End, Ask],
            false,
        ),
        (
            "two long snoozes refused at once still fall back to a day at once",
            &[
                Hang,
                Pause(2 * 24 * 60),
                Pause(3 * 24 * 60),
                TooLongNext,
                TooLongNext,
                AnswerAll,
                SlackHolds(None),
            ],
            &[Snooze(2880), Snooze(4320), Ask, Snooze(1440)],
            true,
        ),
        (
            "turning focus mode off while Slack is unknown waits for the read",
            &[Pause(240), Focus(2), Restart, FocusOff, SlackHolds(None)],
            &[Snooze(240)],
            false,
        ),
        (
            "a status that does not pause, set while Slack is unknown, waits for the read",
            &[
                Pause(240),
                Restart,
                Status(false, None),
                SlackHolds(Some(240)),
            ],
            &[Snooze(240)],
            true,
        ),
        (
            "the user's own pause while Slack is unknown goes out at once",
            &[Restart, Pause(60)],
            &[Snooze(60)],
            true,
        ),
        (
            "the preference turned on under a status while Slack is unknown pauses at once",
            &[Status(false, None), Restart, Preference(true)],
            &[Snooze(1440)],
            true,
        ),
        (
            "a request sent after waking but before the next poll is not moved on",
            &[
                Status(true, Some(30)),
                Wait(10),
                Asleep(3_600),
                Hang,
                Pause(60),
                Wait(910),
            ],
            &[Snooze(30), Snooze(60), Ask],
            true,
        ),
        (
            "toggling the preference under a status that pauses on its own waits for the read",
            &[Status(true, None), Restart, Preference(false)],
            &[Snooze(1440)],
            true,
        ),
        (
            "a restart keeps the status's pause and Slack's snooze as this app's",
            &[
                Status(true, None),
                Restart,
                SlackHolds(Some(1440)),
                Copy,
                Clear,
            ],
            &[Snooze(1440), End],
            false,
        ),
        (
            "a snooze sent just before quitting is this app's after the restart",
            &[
                Hang,
                Status(true, Some(60)),
                Restart,
                SlackHolds(Some(60)),
                Clear,
            ],
            &[Snooze(60), End],
            false,
        ),
        (
            "after a restart nothing is renewed until Slack is read; a resume meanwhile is taken",
            &[
                Status(true, None),
                Restart,
                Asleep(86_400 - 300),
                Wait(10),
                SlackHolds(None),
            ],
            &[Snooze(1440), Ask],
            false,
        ),
    ];
    for (case, steps, expected, paused) in cases {
        let mut state = SelfState::default();
        let (mut now, mut preference) = (START, false);
        let mut sent = Vec::new();
        // When each write sent ends Slack's snooze (`None`: ends it); those not yet answered.
        let mut writes: Vec<Option<i64>> = Vec::new();
        let mut unanswered: VecDeque<Option<i64>> = VecDeque::new();
        let (mut answering, mut fail_next) = (true, VecDeque::new());
        let minutes_from = |now: i64, minutes: Option<i64>| minutes.map(|m| now + m * 60);
        for step in *steps {
            let mut out = match *step {
                Status(pause, minutes) => {
                    let status = UserStatus {
                        emoji: "palm_tree".into(),
                        text: "OOO".into(),
                        clear_after: 0,
                        pause,
                        expiration: minutes_from(now, minutes),
                        source: StatusSource::Manual,
                    };
                    state.set_own_status(Some(status), preference, now)
                }
                Clear => state.set_own_status(None, preference, now),
                Pause(minutes) => state.pause(Some(now + minutes * 60), preference, now),
                Resume => state.pause(None, preference, now),
                Focus(preset) => state.start_focus(preset, false, preference, now),
                FocusOff => state.stop_focus(preference, now),
                Preference(on) => {
                    preference = on;
                    state.resync(preference, now)
                }
                Wait(secs) => {
                    let end = now + secs;
                    let mut out = Vec::new();
                    while now < end {
                        now = (now + 10).min(end);
                        out.extend(state.tick(preference, now, 0).0);
                    }
                    out
                }
                Asleep(secs) => {
                    now += secs;
                    Vec::new()
                }
                Copy => {
                    let copy = state.status.clone().map(|status| UserStatus {
                        pause: false,
                        ..status
                    });
                    let (changed, out) = state.remote_status(copy, preference, now);
                    assert!(!changed, "{case}: Slack's copy changes nothing");
                    out
                }
                SetElsewhere => {
                    let lunch = UserStatus {
                        emoji: "sandwich".into(),
                        text: "Lunch".into(),
                        clear_after: 0,
                        pause: false,
                        expiration: None,
                        source: StatusSource::Manual,
                    };
                    state.remote_status(Some(lunch), preference, now).1
                }
                SlackHolds(minutes) => {
                    let report = DndReport::Read(minutes_from(now, minutes));
                    state.dnd_report(report, preference, now)
                }
                SlackPushes(minutes) => {
                    let report = DndReport::Pushed(minutes_from(now, minutes));
                    state.dnd_report(report, preference, now)
                }
                ReadFails => state.dnd_report(DndReport::ReadFailed, preference, now),
                Calendar(busy) => state.calendar(busy, preference, now),
                Echoes => writes
                    .iter()
                    .rev()
                    .flat_map(|&end| state.dnd_report(DndReport::Pushed(end), preference, now))
                    .collect(),
                Hang => {
                    answering = false;
                    Vec::new()
                }
                AnswerAll => {
                    answering = true;
                    Vec::new()
                }
                FailNext => {
                    fail_next.push_back(false);
                    Vec::new()
                }
                TooLongNext => {
                    fail_next.push_back(true);
                    Vec::new()
                }
                Connected => state.connected(now),
                Restart => {
                    let saved = state.saved();
                    state = SelfState::default();
                    state.restore(saved);
                    unanswered.clear();
                    Vec::new()
                }
            };
            // What the app sends; Slack answers its writes in order while it answers.
            loop {
                for outgoing in out.drain(..) {
                    match &outgoing {
                        Snooze(minutes) => {
                            let end = Some(now + i64::from(*minutes) * 60);
                            writes.push(end);
                            unanswered.push_back(end);
                        }
                        End => {
                            writes.push(None);
                            unanswered.push_back(None);
                        }
                        Ask => {}
                        super::Outgoing::Status(_) => continue,
                    }
                    sent.push(outgoing);
                }
                while answering && let Some(end) = unanswered.pop_front() {
                    let report = match fail_next.pop_front() {
                        Some(too_long) => DndReport::Failed { too_long },
                        None => DndReport::Answered(end),
                    };
                    out.extend(state.dnd_report(report, preference, now));
                }
                if out.is_empty() {
                    break;
                }
            }
        }
        assert_eq!(&sent, expected, "{case}: sent to Slack");
        let is_paused = state.paused_until.is_some_and(|until| until > now);
        assert_eq!(is_paused, *paused, "{case}: paused");
    }
}

#[test]
fn focus_preset_out_of_bounds_falls_back_safely() {
    let mut state = SelfState::default();
    state.start_focus_with_status(999, true, NOW);
    assert_eq!(state.focus_preset, super::FOCUS_UNTIL_OFF);
    assert_eq!(state.focus_until, Some(i64::MAX));
    assert!(state.focused());
}

#[test]
fn status_source_inference_and_automatic_huddle_hydration() {
    let profile = slackless_core::types::Profile {
        huddle_state: Some("in_a_huddle".to_owned()),
        ..Default::default()
    };
    let huddle = UserStatus::from_profile(&profile).expect("huddle synthesizes automatic status");
    assert_eq!(huddle.text, "In a huddle");
    assert_eq!(huddle.source, StatusSource::Huddle);
    assert!(huddle.source.is_automatic());
    assert_eq!(huddle.source.badge_label(), Some("Automatic · In a huddle"));

    let cal = slackless_core::types::Profile {
        status_emoji: Some(":calendar:".to_owned()),
        status_text: Some("In a meeting".to_owned()),
        ..Default::default()
    };
    let cal_status = UserStatus::from_profile(&cal).expect("calendar status");
    assert_eq!(cal_status.source, StatusSource::Calendar);
    assert!(cal_status.source.is_automatic());
    assert_eq!(
        cal_status.source.badge_label(),
        Some("Automatic · Calendar")
    );

    let custom = slackless_core::types::Profile {
        status_emoji: Some(":coffee:".to_owned()),
        status_text: Some("Grabbing coffee".to_owned()),
        ..Default::default()
    };
    let manual = UserStatus::from_profile(&custom).expect("manual status");
    assert_eq!(manual.source, StatusSource::Manual);
    assert!(!manual.source.is_automatic());
    assert_eq!(manual.source.badge_label(), None);

    let zoom = slackless_core::types::Profile {
        status_emoji: Some(":video_camera:".to_owned()),
        status_text: Some("In a Zoom meeting".to_owned()),
        ..Default::default()
    };
    let app_status = UserStatus::from_profile(&zoom).expect("app status");
    assert_eq!(app_status.source, StatusSource::App);
    assert_eq!(app_status.source.badge_label(), Some("Automatic · App"));

    let mut state = SelfState::default();
    state.scheduled_statuses.push(ScheduledStatus {
        emoji: "spiral_calendar_pad".to_owned(),
        text: "Standup".to_owned(),
        starts_at: 1_000,
        clear_after: 1,
        pause: false,
    });
    let activated = state
        .activate_due_scheduled_at(2_000, 0)
        .expect("scheduled status activates");
    assert_eq!(activated.source, StatusSource::Scheduled);
    assert!(activated.source.is_automatic());
}

#[test]
fn idle_presence_tracker_throttles_pauses_when_idle_and_respects_manual_away() {
    use std::time::{Duration, Instant};

    use slackless_core::rtm::TickleReason;

    let mut tracker = super::IdlePresenceTracker::default();
    let t0 = Instant::now();

    // First focus activity emits immediately; repeat within 19s is throttled.
    assert_eq!(
        tracker.on_activity(t0, false, TickleReason::Focus),
        Some(TickleReason::Focus)
    );
    assert_eq!(
        tracker.on_activity(t0 + Duration::from_secs(10), false, TickleReason::Keydown),
        None
    );
    assert_eq!(
        tracker.on_activity(t0 + Duration::from_secs(19), false, TickleReason::Keydown),
        Some(TickleReason::Keydown)
    );

    // Periodic poll waits for 4-minute keep-alive interval while active.
    let t1 = t0 + Duration::from_secs(19);
    assert_eq!(
        tracker.on_poll(t1 + Duration::from_secs(60), false, Some(5.0)),
        None
    );
    assert_eq!(
        tracker.on_poll(t1 + Duration::from_secs(240), false, Some(15.0)),
        Some(TickleReason::Polling)
    );

    // OS idle >= 10 minutes pauses keep-alive so Slack transitions to auto-away.
    let t2 = t1 + Duration::from_secs(240);
    assert_eq!(
        tracker.on_poll(t2 + Duration::from_secs(600), false, Some(600.0)),
        None
    );
    // Returning from idle resumes immediately on activity.
    assert_eq!(
        tracker.on_activity(t2 + Duration::from_secs(605), false, TickleReason::Focus),
        Some(TickleReason::Focus)
    );

    // Manual away suppresses both activity and polling tickles.
    let t3 = t2 + Duration::from_secs(605);
    assert_eq!(
        tracker.on_activity(t3 + Duration::from_secs(300), true, TickleReason::Focus),
        None
    );
    assert_eq!(
        tracker.on_poll(t3 + Duration::from_secs(300), true, Some(0.0)),
        None
    );

    // Unknown OS idle (`None`) keeps polling silent so presence follows explicit activity only.
    assert_eq!(
        tracker.on_poll(t3 + Duration::from_secs(600), false, None),
        None
    );
}

#[gpui::test]
fn status_picker_and_user_menu_drive_status_presence_and_pause_flows(
    cx: &mut gpui::TestAppContext,
) {
    use super::{StatusEvent, StatusPicker, UserMenu, UserMenuEvent};
    use gpui_kit::gpui;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let no_mod = gpui::Modifiers::default();

    // 1. StatusPicker: load existing status + scheduled items, toggle dropdowns, schedule, save, clear.
    let status_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let se_sub = status_events.clone();
    let mut picker_slot = None;
    let picker_fixtures = Arc::new(crate::fixtures::load());
    let win = cx.add_window(|window, cx| {
        let picker = StatusPicker::new(picker_fixtures, window, cx);
        cx.subscribe(&picker, move |_, _, ev: &StatusEvent, _| {
            let tag = match ev {
                StatusEvent::Save(Some(_)) => "save_some",
                StatusEvent::Save(None) => "save_clear",
                StatusEvent::Schedule(_) => "schedule",
                StatusEvent::RemoveScheduled(_) => "remove_sched",
                StatusEvent::Cancel => "cancel",
            };
            se_sub.borrow_mut().push(tag);
        })
        .detach();
        picker_slot = Some(picker.clone());
        gpui_kit::base::Root::new(picker, window, cx)
    });
    let picker = picker_slot.expect("mounted StatusPicker");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let initial_status = UserStatus {
        emoji: "coffee".into(),
        text: "Coffee break".into(),
        clear_after: 1,
        pause: false,
        expiration: None,
        source: StatusSource::Manual,
    };
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.set_presets(vec![("coffee".into(), "Coffee break".into(), 1)], cx);
            p.set_scheduled(
                vec![ScheduledStatus {
                    emoji: "palm_tree".into(),
                    text: "PTO".into(),
                    starts_at: 2_000_000_000,
                    clear_after: 0,
                    pause: true,
                }],
                cx,
            );
            // Render suggestions step first (empty draft), then edit step with loaded status.
            p.edit(None, "Acme".into(), window, cx);
        });
        let _ = window.draw(cx);
        picker.update(cx, |p, cx| {
            p.edit(Some(&initial_status), "Acme".into(), window, cx);
        });
        let _ = window.draw(cx);
    });

    // Open emoji dropdown & clear-after dropdown, schedule +1h, save, then clear.
    for id in [
        "status-emoji",
        "status-clear-after",
        "status-sched-1h",
        "status-save",
    ] {
        let pt = vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("StatusPicker control {id:?} must render"))
            .center();
        vcx.simulate_click(pt, no_mod);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }
    assert!(status_events.borrow().contains(&"schedule"));
    assert!(status_events.borrow().contains(&"save_some"));

    let cancel_pt = vcx
        .debug_bounds("status-cancel")
        .expect("Cancel button rendered")
        .center();
    vcx.simulate_click(cancel_pt, no_mod);
    vcx.run_until_parked();
    assert!(status_events.borrow().contains(&"cancel"));

    // 2. UserMenu: render with active status + pause state, click key rows and assert emitted events.
    let menu_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let me_sub = menu_events.clone();
    let mut menu_slot = None;
    let fixtures = Arc::new(crate::fixtures::load());
    let win2 = cx.add_window(|window, cx| {
        let menu = UserMenu::new(fixtures, cx);
        cx.subscribe(&menu, move |_, _, ev: &UserMenuEvent, _| {
            let tag = match ev {
                UserMenuEvent::EditStatus => "edit_status",
                UserMenuEvent::ClearStatus => "clear_status",
                UserMenuEvent::SetAway(true) => "set_away",
                UserMenuEvent::SetAway(false) => "set_active",
                UserMenuEvent::Pause(_) => "pause",
                UserMenuEvent::OpenProfile => "profile",
                UserMenuEvent::OpenPreferences => "prefs",
                UserMenuEvent::OpenSchedule => "schedule",
                UserMenuEvent::OpenPauseCustom => "pause_custom",
                UserMenuEvent::OpenAccount => "account",
                UserMenuEvent::OpenDownloads => "downloads",
                UserMenuEvent::SignOut => "sign_out",
            };
            me_sub.borrow_mut().push(tag);
        })
        .detach();
        menu_slot = Some(menu.clone());
        gpui_kit::base::Root::new(menu, window, cx)
    });
    let menu = menu_slot.expect("mounted UserMenu");
    let mut vcx2 = gpui_kit::VisualTestContext::from_window(win2.into(), cx);
    vcx2.update(|window, cx| {
        let mut st = SelfState::default();
        st.set_status(Some(UserStatus {
            emoji: "coffee".into(),
            text: "Lunch".into(),
            clear_after: 1,
            pause: false,
            expiration: Some(2_000_000_000),
            source: StatusSource::Manual,
        }));
        menu.update(cx, |m, cx| {
            m.set_state(st, "9:00 AM - 6:00 PM".into(), cx);
        });
        let _ = window.draw(cx);
    });

    for (id, expected) in [
        ("menu-status", "edit_status"),
        ("menu-status-clear", "clear_status"),
        ("menu-prefs", "prefs"),
        ("menu-account", "account"),
    ] {
        let pt = vcx2
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("menu row {id:?} must render"))
            .center();
        vcx2.simulate_click(pt, no_mod);
        vcx2.run_until_parked();
        assert!(
            menu_events.borrow().contains(&expected),
            "clicking {id:?} must emit {expected:?}, got {:?}",
            menu_events.borrow()
        );
    }

    // Clicking Notifications pins the pause submenu open.
    let notif_pt = vcx2
        .debug_bounds("menu-notifications")
        .expect("Notifications row")
        .center();
    vcx2.simulate_click(notif_pt, no_mod);
    vcx2.run_until_parked();
    vcx2.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx2.debug_bounds("menu-submenu").is_some(),
        "clicking Notifications must render pause submenu"
    );
    vcx2.update(|_, cx| {
        menu.update(cx, |m, cx| m.closed(cx));
    });
}

/// Slack's snooze end is on Slack's clock; the seconds remaining put it on this Mac's.
#[test]
fn a_snooze_end_counts_from_this_macs_clock() {
    use slackless_core::types::DndStatus;
    let status = |remaining: Option<i64>| DndStatus {
        snooze_enabled: true,
        snooze_endtime: Some(1_000),
        snooze_remaining: remaining,
        ..Default::default()
    };
    assert_eq!(super::snooze_end(&status(Some(600)), 5_000), Some(5_600));
    assert_eq!(super::snooze_end(&status(None), 5_000), Some(1_000));
    let off = DndStatus {
        snooze_remaining: Some(600),
        ..Default::default()
    };
    assert_eq!(super::snooze_end(&off, 5_000), None);
}

#[test]
fn resolve_status_emoji_handles_standard_custom_aliases_tones_and_fallback() {
    use super::{STATUS_EMOJI_FALLBACK, StatusEmoji, resolve_status_emoji};
    use crate::fixtures::EmojiImage;

    let mut fixtures = crate::fixtures::load();
    fixtures.custom_emoji.insert(
        "pushed".into(),
        EmojiImage::Url("https://cdn.example/pushed.png".into()),
    );
    fixtures
        .custom_emoji_aliases
        .insert("vacation".into(), "palm_tree".into());
    fixtures
        .custom_emoji_aliases
        .insert("salute_wave".into(), "wave".into());

    #[derive(Debug, PartialEq, Eq)]
    enum Expected {
        Glyph(&'static str),
        Image,
    }

    let cases = [
        (":palm_tree:", Expected::Glyph("🌴")),
        ("palm_tree", Expected::Glyph("🌴")),
        (":pushed:", Expected::Image),
        ("pushed", Expected::Image),
        (":vacation:", Expected::Glyph("🌴")),
        (":salute_wave::skin-tone-3:", Expected::Glyph("👋🏼")),
        (
            ":definitely_unknown_status:",
            Expected::Glyph(STATUS_EMOJI_FALLBACK),
        ),
        ("", Expected::Glyph(STATUS_EMOJI_FALLBACK)),
    ];

    for (shortcode, expected) in cases {
        let actual = match resolve_status_emoji(shortcode, &fixtures) {
            StatusEmoji::Glyph(glyph) => Expected::Glyph(glyph),
            StatusEmoji::Image(_) => Expected::Image,
        };
        assert_eq!(actual, expected, "resolve_status_emoji({shortcode:?})");

        let status = UserStatus {
            emoji: shortcode.to_owned(),
            text: "Status".into(),
            clear_after: 0,
            pause: false,
            expiration: None,
            source: StatusSource::Manual,
        };
        let via_status = match status.resolve_emoji(&fixtures) {
            StatusEmoji::Glyph(glyph) => Expected::Glyph(glyph),
            StatusEmoji::Image(_) => Expected::Image,
        };
        assert_eq!(
            via_status, expected,
            "UserStatus::resolve_emoji({shortcode:?})"
        );
    }
}

#[gpui::test]
fn status_picker_renders_custom_emoji_image_instead_of_fallback_glyph(
    cx: &mut gpui::TestAppContext,
) {
    use super::StatusPicker;
    use crate::fixtures::EmojiImage;
    use std::sync::Arc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let base_fixtures = Arc::new(crate::fixtures::load());
    let mut with_custom = crate::fixtures::load();
    with_custom.custom_emoji.insert(
        "pushed".into(),
        EmojiImage::Url("https://cdn.example/pushed.png".into()),
    );
    let custom_fixtures = Arc::new(with_custom);

    let mut picker_slot = None;
    let init_fx = base_fixtures.clone();
    let win = cx.add_window(|window, cx| {
        let picker = StatusPicker::new(init_fx, window, cx);
        picker_slot = Some(picker.clone());
        gpui_kit::base::Root::new(picker, window, cx)
    });
    let picker = picker_slot.expect("mounted StatusPicker");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

    let pushed_status = UserStatus {
        emoji: "pushed".into(),
        text: "Shipped".into(),
        clear_after: 0,
        pause: false,
        expiration: None,
        source: StatusSource::Manual,
    };

    // Without `:pushed:` in Fixtures, the unknown shortcode keeps the 💬 glyph fallback.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.edit(Some(&pushed_status), "Acme".into(), window, cx);
        });
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("status-emoji").is_some());
    assert!(
        vcx.debug_bounds("status-emoji-glyph").is_some(),
        "unknown status emoji must keep the glyph fallback"
    );
    assert!(vcx.debug_bounds("status-emoji-image").is_none());

    // Once workspace fixtures include `:pushed:`, the picker draws the custom emoji image.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| p.set_fixtures(custom_fixtures.clone(), cx));
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("status-emoji-image").is_some(),
        "custom status emoji must draw its image rather than the 💬 fallback"
    );
    assert!(vcx.debug_bounds("status-emoji-glyph").is_none());

    // Switching back to a standard emoji renders a glyph again.
    let standard_status = UserStatus {
        emoji: "palm_tree".into(),
        text: "Vacationing".into(),
        clear_after: 0,
        pause: false,
        expiration: None,
        source: StatusSource::Manual,
    };
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.edit(Some(&standard_status), "Acme".into(), window, cx);
        });
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("status-emoji-glyph").is_some());
    assert!(vcx.debug_bounds("status-emoji-image").is_none());
}

#[gpui::test]
fn status_picker_supports_clearing_initial_status_emoji_only_save_and_workspace_reset(
    cx: &mut gpui::TestAppContext,
) {
    use super::{StatusEvent, StatusPicker};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    cx.update(|cx| {
        cx.set_global(crate::zoom::Zoom::default());
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });

    let fx_a = Arc::new(crate::fixtures::load());
    let fx_b = Arc::new(crate::fixtures::workspace(1));
    let saved: Rc<RefCell<Vec<Option<UserStatus>>>> = Rc::new(RefCell::new(Vec::new()));
    let saved_sub = saved.clone();
    let mut picker_slot = None;
    let init_fx = fx_a.clone();
    let win = cx.add_window(|window, cx| {
        let picker = StatusPicker::new(init_fx, window, cx);
        cx.subscribe(&picker, move |_, _, ev: &StatusEvent, _| {
            if let StatusEvent::Save(status) = ev {
                saved_sub.borrow_mut().push(status.clone());
            }
        })
        .detach();
        picker_slot = Some(picker.clone());
        gpui_kit::base::Root::new(picker, window, cx)
    });
    let picker = picker_slot.expect("mounted StatusPicker");
    let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    let no_mod = gpui::Modifiers::default();

    // 1. Blank picker: Save is disabled and clicking Save emits nothing.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| p.edit(None, "Acme".into(), window, cx));
        let _ = window.draw(cx);
    });
    assert!(vcx.debug_bounds("status-clear").is_none());
    assert!(vcx.debug_bounds("status-clear-after").is_none());
    let save_pt = vcx
        .debug_bounds("status-save")
        .expect("status-save")
        .center();
    vcx.simulate_click(save_pt, no_mod);
    vcx.run_until_parked();
    assert!(
        saved.borrow().is_empty(),
        "blank status with no initial status must keep Save disabled"
    );

    // 2. Picking an emoji alone (no text) enables clear, details, and Save, emitting Some(UserStatus)
    //    with empty text.
    let em_pt = vcx
        .debug_bounds("status-emoji")
        .expect("status-emoji")
        .center();
    vcx.simulate_click(em_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let choice_pt = vcx
        .debug_bounds("status-emoji-choice-0")
        .expect("status-emoji-choice-0")
        .center();
    vcx.simulate_click(choice_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        vcx.debug_bounds("status-clear").is_some(),
        "emoji-only status must show clear button"
    );
    assert!(
        vcx.debug_bounds("status-clear-after").is_some(),
        "emoji-only status must show details section"
    );
    let save_pt = vcx
        .debug_bounds("status-save")
        .expect("status-save")
        .center();
    vcx.simulate_click(save_pt, no_mod);
    vcx.run_until_parked();
    {
        let log = saved.borrow();
        assert_eq!(log.len(), 1);
        let status = log[0]
            .as_ref()
            .expect("emoji-only status must save as Some");
        assert!(!status.emoji.is_empty());
        assert!(status.text.is_empty());
    }
    assert_eq!(picker.read_with(&vcx, |p, _| p.recent_count()), 1);

    // 3. Opening with an existing status, clicking Clear, then clicking Save must emit Save(None).
    let existing = UserStatus {
        emoji: "coffee".into(),
        text: "Lunch".into(),
        clear_after: 1,
        pause: false,
        expiration: None,
        source: StatusSource::Manual,
    };
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.edit(Some(&existing), "Acme".into(), window, cx)
        });
        let _ = window.draw(cx);
    });
    let clear_pt = vcx
        .debug_bounds("status-clear")
        .expect("status-clear")
        .center();
    vcx.simulate_click(clear_pt, no_mod);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let save_pt = vcx
        .debug_bounds("status-save")
        .expect("status-save")
        .center();
    vcx.simulate_click(save_pt, no_mod);
    vcx.run_until_parked();
    assert_eq!(
        saved.borrow().last(),
        Some(&None),
        "clearing an existing status and clicking Save must emit StatusEvent::Save(None)"
    );

    // 4. Switching workspaces clears `recent` so outgoing workspace statuses do not leak.
    vcx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.clear_for_workspace(fx_b.clone(), cx);
            p.edit(None, "Beta".into(), window, cx);
        });
        let _ = window.draw(cx);
    });
    assert_eq!(
        picker.read_with(&vcx, |p, _| p.recent_count()),
        0,
        "clear_for_workspace must drop outgoing workspace recent statuses"
    );
    assert!(
        vcx.debug_bounds("status-recent-0").is_none(),
        "recent section must not render outgoing workspace statuses"
    );
}

#[test]
fn expired_custom_status_falls_through_to_active_huddle_status() {
    let profile = slackless_core::types::Profile {
        status_text: Some("Lunch".to_owned()),
        status_emoji: Some(":sandwich:".to_owned()),
        status_expiration: Some(1),
        huddle_state: Some("in_a_huddle".to_owned()),
        huddle_state_expiration_ts: None,
        ..Default::default()
    };
    let status = UserStatus::from_profile(&profile)
        .expect("active huddle status must surface when custom status is expired");
    assert_eq!(status.source, StatusSource::Huddle);
    assert_eq!(status.emoji, "headphones");
    assert_eq!(status.text, "In a huddle");

    // If the huddle status itself is also expired, return None.
    let expired_huddle = slackless_core::types::Profile {
        huddle_state_expiration_ts: Some(1),
        ..profile
    };
    assert!(UserStatus::from_profile(&expired_huddle).is_none());
}
