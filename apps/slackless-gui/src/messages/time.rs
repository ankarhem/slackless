//! Local-time & civil-calendar formatting (jiff time zones; no chrono/time dependency).

#[cfg(not(test))]
use std::sync::{
    PoisonError, RwLock,
    atomic::{AtomicU64, Ordering},
};

use jiff::{Timestamp, tz::TimeZone};
use slackless_core::types::Ts;
use slackless_core::types::time as core_time;

use super::MONTHS;

// ---------------------------------------------------------------------------
// Local-time formatting: no chrono/time dependency, so the display zone (jiff) provides
// the UTC offset and the civil conversion is done by hand.
// ---------------------------------------------------------------------------

/// Local wall-clock fields of a Unix timestamp, used for clock and date-divider labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CivilTime {
    pub(super) year: i32,
    pub(super) month: u32,
    pub(super) day: u32,
    /// Local days since the Unix epoch; date breaks compare this.
    pub(super) day_index: i64,
    pub(super) hour: u32,
    pub(super) minute: u32,
}

impl CivilTime {
    pub(super) fn from_unix_with_offset(secs: i64, offset_secs: i64) -> Self {
        let shifted = secs + offset_secs;
        let day_index = shifted.div_euclid(86_400);
        let second_of_day = shifted.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(day_index);
        CivilTime {
            year,
            month,
            day,
            day_index,
            hour: u32::try_from(second_of_day / 3_600).unwrap_or(0),
            minute: u32::try_from((second_of_day % 3_600) / 60).unwrap_or(0),
        }
    }

    pub(super) fn from_unix(secs: i64) -> Self {
        Self::from_unix_with_offset(secs, local_utc_offset(secs))
    }

    pub(super) fn now() -> Self {
        Self::from_unix(now_secs())
    }
}

pub(super) fn day_index(ts: &Ts) -> Option<i64> {
    ts.secs()
        .map(|secs| (secs + local_utc_offset(secs)).div_euclid(86_400))
}

pub(super) fn format_clock_civil(time: &CivilTime, clock_24h: bool) -> String {
    if clock_24h {
        format!("{:02}:{:02}", time.hour, time.minute)
    } else {
        let hour12 = match time.hour % 12 {
            0 => 12,
            hour => hour,
        };
        let meridiem = if time.hour < 12 { "AM" } else { "PM" };
        format!("{}:{:02} {}", hour12, time.minute, meridiem)
    }
}

#[cfg(test)]
pub(super) fn format_clock(ts: &Ts) -> String {
    format_clock_with(ts, false)
}

pub(crate) fn format_clock_with(ts: &Ts, clock_24h: bool) -> String {
    match ts.secs() {
        Some(secs) => format_clock_civil(&CivilTime::from_unix(secs), clock_24h),
        None => ts.as_str().to_owned(),
    }
}

/// Current Unix seconds.
pub(crate) fn now_secs() -> i64 {
    core_time::now_epoch_secs()
}

/// Default `(YYYY-MM-DD, HH:MM)` local strings ~1 hour from now for custom schedule/reminder dialogs.
pub(crate) fn default_custom_datetime() -> (String, String) {
    let local = now_secs() + local_offset_now() + 3_600;
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (
        format!("{y:04}-{m:02}-{d:02}"),
        format!("{:02}:{:02}", secs / 3_600, (secs % 3_600) / 60),
    )
}

/// Parse a local `YYYY-MM-DD` date and `HH:MM` (24-hour) time into a future unix timestamp.
pub(crate) fn parse_local_schedule(date_str: &str, time_str: &str) -> Option<u64> {
    let date = slackless_core::store::Date::parse(date_str)?;
    let (h_str, m_str) = time_str.split_once(':')?;
    let hour: i64 = h_str.trim().parse().ok()?;
    let min: i64 = m_str.trim().parse().ok()?;
    if !(0..24).contains(&hour) || !(0..60).contains(&min) {
        return None;
    }
    let naive_utc = date.unix_start() + hour * 3_600 + min * 60;
    let approx_utc = naive_utc - local_offset_now();
    let offset = local_utc_offset(approx_utc);
    let utc = naive_utc - offset;
    let now = now_secs();
    (utc > now + 30).then_some(utc as u64)
}

/// `3:42 PM` for `secs` on this machine's clock, or in the zone `utc_offset` seconds from UTC.
pub(crate) fn clock(secs: i64, utc_offset: Option<i64>) -> String {
    let shifted = secs + utc_offset.unwrap_or_else(|| local_utc_offset(secs));
    let second_of_day = shifted.rem_euclid(86_400);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let hour12 = match hour % 12 {
        0 => 12,
        hour => hour,
    };
    let meridiem = if hour < 12 { "AM" } else { "PM" };
    format!("{hour12}:{minute:02} {meridiem}")
}

/// This machine's offset from UTC right now, in seconds.
pub(crate) fn local_offset_now() -> i64 {
    local_utc_offset(now_secs())
}

/// Pure relative compact stamp for list rows against an explicit `now`.
pub(super) fn list_stamp_at(time: &CivilTime, now: &CivilTime) -> String {
    if time.day_index == now.day_index {
        format_clock_civil(time, false)
    } else if (1..=7).contains(&(now.day_index - time.day_index)) {
        // A week back still reads as the weekday ("Friday" on a Friday), as Slack shows it.
        let label = date_label(time, now);
        match label.split_once(',') {
            Some((weekday, _)) => weekday.to_owned(),
            None => label,
        }
    } else {
        date_label(time, now)
    }
}

/// Compact stamp for list rows (DM list, activity, search): the clock time for today's
/// messages, just the weekday within the past week ("Monday"), the divider's day label
/// otherwise.
pub(crate) fn list_stamp(ts: &Ts) -> String {
    let now = CivilTime::now();
    match ts.secs().map(CivilTime::from_unix) {
        Some(time) => list_stamp_at(&time, &now),
        None => ts.as_str().to_owned(),
    }
}

/// Pure Activity-page stamp, by Slack's own rule from the time elapsed: "Just now", "1 min" /
/// "N mins" within the hour, the clock time within 8 hours, "Yesterday" for the day before,
/// the clock time within a day, the weekday within a week (and a week back to the day), else
/// "Dec 9th", with the year once it is a year old.
pub(super) fn activity_stamp_at(
    elapsed_secs: i64,
    time: &CivilTime,
    now: &CivilTime,
    clock_24h: bool,
) -> String {
    const HOUR: i64 = 3_600;
    const DAY: i64 = 24 * HOUR;
    let days_back = now.day_index - time.day_index;
    match elapsed_secs {
        ..60 => "Just now".to_owned(),
        60..HOUR => match (elapsed_secs + 30) / 60 {
            1 => "1 min".to_owned(),
            mins => format!("{mins} mins"),
        },
        _ if elapsed_secs < 8 * HOUR => format_clock_civil(time, clock_24h),
        _ if days_back == 1 => "Yesterday".to_owned(),
        HOUR..DAY => format_clock_civil(time, clock_24h),
        _ if elapsed_secs < 7 * DAY || (elapsed_secs < 8 * DAY && days_back % 7 == 0) => {
            weekday_name(time.day_index).to_owned()
        }
        _ => {
            let day = format!(
                "{} {}{}",
                MONTHS[(time.month - 1) as usize],
                time.day,
                ordinal_suffix(time.day)
            );
            if elapsed_secs < 365 * DAY {
                day
            } else {
                format!("{day}, {}", time.year)
            }
        }
    }
}

/// The Activity page's stamp for `ts` (see [`activity_stamp_at`]).
pub(crate) fn activity_stamp(ts: &Ts, clock_24h: bool) -> String {
    let Some(secs) = ts.secs() else {
        return ts.as_str().to_owned();
    };
    let (time, now) = (CivilTime::from_unix(secs), CivilTime::now());
    activity_stamp_at(now_secs() - secs, &time, &now, clock_24h)
}

/// Pure file creation day string against an explicit `now`.
pub(super) fn file_day_at(time: &CivilTime, now: &CivilTime) -> String {
    let label = date_label(time, now);
    if time.day_index == now.day_index || time.day_index + 1 == now.day_index {
        return label.to_lowercase();
    }
    // Within the current year the label leads with the weekday: "Monday, October 1st".
    match label.split_once(", ") {
        Some((_, day)) if time.year == now.year => format!("on {day}"),
        _ => format!("on {label}"),
    }
}

/// When a file was created, as the Files view words it after "Created": "today",
/// "yesterday", "on October 1st", or "on January 19th, 2025" outside the current year.
pub(crate) fn file_day(secs: i64) -> String {
    let now = CivilTime::now();
    let time = CivilTime::from_unix(secs);
    file_day_at(&time, &now)
}

/// Pure message-card stamp against an explicit `now` honoring `clock_24h`.
pub(super) fn card_stamp_at(time: &CivilTime, now: &CivilTime, clock_24h: bool) -> String {
    let day = match now.day_index - time.day_index {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        _ => short_date_at(time, now),
    };
    format!("{day} at {}", format_clock_civil(time, clock_24h))
}

/// The stamp on a message card outside the day-divided transcript (threads, search, pins),
/// as Slack's: "Today at 2:56 PM", "Yesterday at …", "Dec 14th at …", and "Dec 8th, 2025 at
/// …" outside the current year.
pub(super) fn card_stamp(ts: &Ts, clock_24h: bool) -> String {
    let Some(secs) = ts.secs() else {
        return ts.as_str().to_owned();
    };
    let time = CivilTime::from_unix(secs);
    let now = CivilTime::now();
    card_stamp_at(&time, &now, clock_24h)
}

/// Relative past-time wording (`< 1 minute ago`, `1 minute ago`, `N minutes ago`, `1 hour ago`,
/// `N hours ago`, `1 day ago`, `N days ago`, `1 month ago`, `N months ago`, `1 year ago`,
/// `N years ago`) using half-up rounding at bucket boundaries.
pub(super) fn slack_time_ago(elapsed_secs: i64) -> String {
    fn js_round(v: f64) -> i64 {
        (v + 0.5).floor() as i64
    }
    let secs = elapsed_secs.max(0) as f64;
    let mins = secs / 60.0;
    let hours = mins / 60.0;
    let days = hours / 24.0;
    let months = days / (365.0 / 12.0);
    let years = days / 365.0;
    if secs < 45.0 {
        "< 1 minute ago".to_owned()
    } else if secs < 90.0 {
        "1 minute ago".to_owned()
    } else if mins < 45.0 {
        format!("{} minutes ago", js_round(mins))
    } else if mins < 90.0 {
        "1 hour ago".to_owned()
    } else if hours < 24.0 {
        format!("{} hours ago", js_round(hours))
    } else if days < 2.0 {
        "1 day ago".to_owned()
    } else if days < 30.0 {
        format!("{} days ago", js_round(days))
    } else if days < 365.0 {
        if months < 1.5 {
            "1 month ago".to_owned()
        } else {
            format!("{} months ago", js_round(months))
        }
    } else if years < 1.5 {
        "1 year ago".to_owned()
    } else {
        format!("{} years ago", js_round(years))
    }
}

/// Pure "Last reply …" time phrase against an explicit `now`: same-day replies read
/// `"today at 7:21 PM"`, every earlier day (including yesterday) reads via [`slack_time_ago`]
/// (`"10 hours ago"`, `"1 day ago"`, `"5 days ago"`, `"2 months ago"`, `"1 year ago"`).
pub(super) fn last_reply_at(
    elapsed_secs: i64,
    time: &CivilTime,
    now: &CivilTime,
    clock_24h: bool,
) -> String {
    if time.day_index == now.day_index {
        format!("today at {}", format_clock_civil(time, clock_24h))
    } else {
        slack_time_ago(elapsed_secs)
    }
}

/// Reply-bar metadata text:
/// - `reply_count == 1`: `"Today at {time}"` or `"{time_ago}"` (omits `"Last reply "`),
/// - `reply_count > 1`: `"Last reply today at {time}"` or `"Last reply {time_ago}"`,
/// - `latest_reply == None`: `"View thread"`.
pub(super) fn reply_bar_meta_text(reply_count: u32, latest_reply: Option<&str>) -> String {
    let Some(when) = latest_reply else {
        return "View thread".to_owned();
    };
    if reply_count == 1 {
        if let Some(rest) = when.strip_prefix("today at ") {
            format!("Today at {rest}")
        } else {
            when.to_owned()
        }
    } else {
        format!("Last reply {when}")
    }
}

/// When a thread's last reply landed, as Slack's reply bar says it: `"today at 7:21 PM"` for
/// same-day replies, else relative (`"10 hours ago"`, `"3 days ago"`, etc.).
pub(super) fn last_reply_stamp(ts: &Ts, clock_24h: bool) -> Option<String> {
    let secs = ts.secs()?;
    let time = CivilTime::from_unix(secs);
    let now_unix = now_secs();
    let now = CivilTime::from_unix(now_unix);
    Some(last_reply_at(now_unix - secs, &time, &now, clock_24h))
}

/// The weekday of a day counted from the Unix epoch, which began on a Thursday.
pub(super) fn weekday_name(day_index: i64) -> &'static str {
    const WEEKDAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    WEEKDAYS[(day_index + 4).rem_euclid(7) as usize]
}

/// The day header of a day-grouped list (the Activity page): the divider's day label
/// (`Today`, `Yesterday`, `Tuesday, November 10th`), or the raw ts when it does not parse.
pub(crate) fn day_label(ts: &Ts) -> String {
    ts.secs()
        .map(|secs| date_label(&CivilTime::from_unix(secs), &CivilTime::now()))
        .unwrap_or_else(|| ts.as_str().to_owned())
}

/// Pure long stamp against an explicit `now` honoring `clock_24h`.
pub(super) fn day_and_time_at(time: &CivilTime, now: &CivilTime, clock_24h: bool) -> String {
    format!(
        "{} at {}",
        date_label(time, now),
        format_clock_civil(time, clock_24h)
    )
}

/// Slack's long stamp honoring `clock_24h` (`Yesterday at 09:25`, `Yesterday at 9:25 AM`).
pub(crate) fn day_and_time_with(ts: &Ts, clock_24h: bool) -> String {
    match ts.secs() {
        Some(secs) => day_and_time_at(&CivilTime::from_unix(secs), &CivilTime::now(), clock_24h),
        None => ts.as_str().to_owned(),
    }
}

/// Slack's long stamp (attachment footers, thread replies from other days):
/// `Yesterday at 9:25 AM`, `Today at 3:01 PM`, `Tuesday, November 10th at 8:00 AM`.
#[cfg(test)]
pub(crate) fn day_and_time(ts: &Ts) -> String {
    day_and_time_with(ts, false)
}

/// `2026-11-19` (local date) for Unix `secs`; Block Kit date pickers use this format.
pub(crate) fn iso_date(secs: i64) -> String {
    let time = CivilTime::from_unix(secs);
    format!("{:04}-{:02}-{:02}", time.year, time.month, time.day)
}

/// Slack's divider label: `Today` / `Yesterday` / `Tuesday, November 10th`, plus `, 2025`
/// outside the current year.
pub(super) fn date_label(time: &CivilTime, now: &CivilTime) -> String {
    const MONTH_NAMES: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    if time.day_index == now.day_index {
        return "Today".to_owned();
    }
    if time.day_index + 1 == now.day_index {
        return "Yesterday".to_owned();
    }
    let weekday = weekday_name(time.day_index);
    let month = MONTH_NAMES[(time.month - 1) as usize];
    let day = time.day;
    let suffix = ordinal_suffix(day);
    // Slack names the weekday only within the current year: "October 25th, 2022".
    if time.year == now.year {
        format!("{weekday}, {month} {day}{suffix}")
    } else {
        format!("{month} {day}{suffix}, {}", time.year)
    }
}

/// `st`, `nd`, `rd` or `th` after `day`.
pub(super) fn ordinal_suffix(day: u32) -> &'static str {
    match (day % 10, day % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    }
}

/// Pure shared-message short date against an explicit `now`.
pub(super) fn short_date_at(time: &CivilTime, now: &CivilTime) -> String {
    let day = format!(
        "{} {}{}",
        MONTHS[(time.month - 1) as usize],
        time.day,
        ordinal_suffix(time.day)
    );
    if time.year == now.year {
        day
    } else {
        format!("{day}, {}", time.year)
    }
}

/// A shared message's day as Slack's card for it shows it: `Nov 18th`, plus `, 2025` outside
/// the current year.
pub(crate) fn short_date(secs: i64) -> String {
    let time = CivilTime::from_unix(secs);
    short_date_at(&time, &CivilTime::now())
}

pub(super) fn date_label_absolute(time: &CivilTime) -> String {
    format!("{} {}", MONTHS[(time.month - 1) as usize], time.day)
}

/// The zone timestamps render in (`F-SHELL-100`): the manual override, else the system zone,
/// resolved once per settings change by [`set_timezone_override`]. A zone's offset at a timestamp
/// is an in-memory lookup, so unlike `localtime_r` it needs no per-hour cache. Tests keep it
/// thread-local so they do not override each other.
#[cfg(not(test))]
static DISPLAY_ZONE: RwLock<Option<TimeZone>> = RwLock::new(None);

#[cfg(not(test))]
static TIMEZONE_GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static DISPLAY_ZONE: std::cell::RefCell<Option<TimeZone>> =
        const { std::cell::RefCell::new(None) };
    static TIMEZONE_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Monotonic counter incremented whenever [`set_timezone_override`] updates the display zone,
/// allowing memoized message and Block Kit date caches to invalidate immediately.
#[cfg(not(test))]
pub(crate) fn timezone_generation() -> u64 {
    TIMEZONE_GENERATION.load(Ordering::Acquire)
}

#[cfg(test)]
pub(crate) fn timezone_generation() -> u64 {
    TIMEZONE_GENERATION.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn bump_timezone_generation() {
    TIMEZONE_GENERATION.fetch_add(1, Ordering::Release);
}

#[cfg(test)]
fn bump_timezone_generation() {
    TIMEZONE_GENERATION.with(|slot| slot.set(slot.get().wrapping_add(1)));
}

/// The stored override, if any.
#[cfg(not(test))]
fn load_zone() -> Option<TimeZone> {
    DISPLAY_ZONE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[cfg(test)]
fn load_zone() -> Option<TimeZone> {
    DISPLAY_ZONE.with(|slot| slot.borrow().clone())
}

#[cfg(not(test))]
fn store_zone(zone: TimeZone) {
    *DISPLAY_ZONE.write().unwrap_or_else(PoisonError::into_inner) = Some(zone);
}

#[cfg(test)]
fn store_zone(zone: TimeZone) {
    DISPLAY_ZONE.with(|slot| *slot.borrow_mut() = Some(zone));
}

/// The display zone, resolving the system zone on first use.
fn display_zone() -> TimeZone {
    load_zone().unwrap_or_else(|| {
        let zone = TimeZone::system();
        store_zone(zone.clone());
        zone
    })
}

/// Override the display clock's time zone with the IANA zone `name` (`None` restores the
/// automatic system zone; an unknown name shows UTC, as an out-of-range index used to).
pub fn set_timezone_override(name: Option<&str>) {
    store_zone(match name {
        Some(name) => TimeZone::get(name).unwrap_or(TimeZone::UTC),
        None => TimeZone::system(),
    });
    bump_timezone_generation();
}

/// Offset from UTC in seconds at `unix_secs` in the display zone.
pub(crate) fn local_utc_offset(unix_secs: i64) -> i64 {
    i64::from(
        Timestamp::from_second(unix_secs).map_or(0, |ts| display_zone().to_offset(ts).seconds()),
    )
}

/// (year, month, day) from days since the Unix epoch (proleptic Gregorian).
pub(super) fn civil_from_days(days: i64) -> (i32, u32, u32) {
    core_time::civil_from_days(days)
}

#[cfg(test)]
mod huddle_card_tests {
    use super::super::render::format_huddle_duration;

    #[test]
    fn formats_huddle_durations_cleanly() {
        assert_eq!(format_huddle_duration(16), "16s");
        assert_eq!(format_huddle_duration(120), "2m");
        assert_eq!(format_huddle_duration(724), "12m 4s");
        assert_eq!(format_huddle_duration(3600), "1h");
        assert_eq!(format_huddle_duration(3900), "1h 5m");
    }
}

#[cfg(test)]
mod time_tests {
    use super::*;

    fn civil(day_index: i64, hour: u32, minute: u32) -> CivilTime {
        let (year, month, day) = civil_from_days(day_index);
        CivilTime {
            year,
            month,
            day,
            day_index,
            hour,
            minute,
        }
    }

    #[test]
    fn civil_from_days_covers_epoch_pre_1970_leap_and_year_boundaries() {
        // Unix epoch & pre-1970 negative days
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(-365), (1969, 1, 1));
        // 1900 is NOT a leap year (divisible by 100, not 400)
        assert_eq!(civil_from_days(-25_567), (1900, 1, 1));
        assert_eq!(civil_from_days(-25_509), (1900, 2, 28));
        assert_eq!(civil_from_days(-25_508), (1900, 3, 1));
        // 2000 IS a leap year (divisible by 400)
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(11_017), (2000, 3, 1));
        // 2024 IS a leap year
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(19_783), (2024, 3, 1));
        // 2025 is NOT a leap year
        assert_eq!(civil_from_days(20_147), (2025, 2, 28));
        assert_eq!(civil_from_days(20_148), (2025, 3, 1));
        // 2100 is NOT a leap year
        assert_eq!(civil_from_days(47_540), (2100, 2, 28));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
        // Year boundary Dec 31 -> Jan 1
        assert_eq!(civil_from_days(20_453), (2025, 12, 31));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
    }

    #[test]
    fn format_clock_civil_and_malformed_ts_passthrough() {
        let cases = [
            (0, 0, "12:00 AM", "00:00"),
            (0, 30, "12:30 AM", "00:30"),
            (1, 5, "1:05 AM", "01:05"),
            (11, 59, "11:59 AM", "11:59"),
            (12, 0, "12:00 PM", "12:00"),
            (12, 45, "12:45 PM", "12:45"),
            (13, 5, "1:05 PM", "13:05"),
            (23, 59, "11:59 PM", "23:59"),
        ];
        for (h, m, expected_12h, expected_24h) in cases {
            let ct = civil(20_454, h, m);
            assert_eq!(format_clock_civil(&ct, false), expected_12h);
            assert_eq!(format_clock_civil(&ct, true), expected_24h);
        }

        // Malformed Ts passes through verbatim across clock/list/card/day helpers
        let bad = Ts::from("not-a-timestamp");
        assert_eq!(format_clock(&bad), "not-a-timestamp");
        assert_eq!(format_clock_with(&bad, true), "not-a-timestamp");
        assert_eq!(list_stamp(&bad), "not-a-timestamp");
        assert_eq!(card_stamp(&bad, false), "not-a-timestamp");
        assert_eq!(card_stamp(&bad, true), "not-a-timestamp");
        assert_eq!(day_and_time(&bad), "not-a-timestamp");
        assert_eq!(day_and_time_with(&bad, true), "not-a-timestamp");
        assert_eq!(day_label(&bad), "not-a-timestamp");
    }

    #[test]
    fn clock_handles_positive_negative_fractional_offsets_and_pre_epoch_timestamps() {
        // 1970-01-01 00:00:00 UTC
        assert_eq!(clock(0, Some(0)), "12:00 AM");
        // +01:00 (CET)
        assert_eq!(clock(0, Some(3_600)), "1:00 AM");
        // -08:00 (PST) wraps to prior day 4:00 PM
        assert_eq!(clock(0, Some(-28_800)), "4:00 PM");
        // +05:30 (IST)
        assert_eq!(clock(0, Some(19_800)), "5:30 AM");
        // -03:30 (NST)
        assert_eq!(clock(0, Some(-12_600)), "8:30 PM");
        // +05:45 (NPT)
        assert_eq!(clock(0, Some(20_700)), "5:45 AM");
        // Noon UTC + 05:45 = 5:45 PM
        assert_eq!(clock(12 * 3_600, Some(20_700)), "5:45 PM");
        // Negative Unix timestamps (1969-12-31 23:30:00 UTC = -1800)
        assert_eq!(clock(-1_800, Some(0)), "11:30 PM");
        assert_eq!(clock(-1_800, Some(3_600)), "12:30 AM");
        assert_eq!(clock(-86_400, Some(0)), "12:00 AM");
        assert_eq!(clock(-3_660, Some(-12_600)), "7:29 PM");
    }

    #[test]
    fn ordinal_suffix_covers_all_days_1_through_31() {
        let expected = [
            (1, "st"),
            (2, "nd"),
            (3, "rd"),
            (4, "th"),
            (5, "th"),
            (6, "th"),
            (7, "th"),
            (8, "th"),
            (9, "th"),
            (10, "th"),
            (11, "th"),
            (12, "th"),
            (13, "th"),
            (14, "th"),
            (15, "th"),
            (16, "th"),
            (17, "th"),
            (18, "th"),
            (19, "th"),
            (20, "th"),
            (21, "st"),
            (22, "nd"),
            (23, "rd"),
            (24, "th"),
            (25, "th"),
            (26, "th"),
            (27, "th"),
            (28, "th"),
            (29, "th"),
            (30, "th"),
            (31, "st"),
        ];
        for (day, suffix) in expected {
            assert_eq!(ordinal_suffix(day), suffix, "day {day}");
        }
    }

    #[test]
    fn weekday_name_handles_epoch_negative_indices_and_known_dates() {
        // Epoch 1970-01-01 was Thursday
        assert_eq!(weekday_name(0), "Thursday");
        // Negative indices wrapping backwards from Thursday
        assert_eq!(weekday_name(-1), "Wednesday");
        assert_eq!(weekday_name(-2), "Tuesday");
        assert_eq!(weekday_name(-3), "Monday");
        assert_eq!(weekday_name(-4), "Sunday");
        assert_eq!(weekday_name(-5), "Saturday");
        assert_eq!(weekday_name(-6), "Friday");
        assert_eq!(weekday_name(-7), "Thursday");
        // Known calendar dates
        assert_eq!(weekday_name(10_957), "Saturday"); // 2000-01-01
        assert_eq!(weekday_name(11_016), "Tuesday"); // 2000-02-29
        assert_eq!(weekday_name(19_782), "Thursday"); // 2024-02-29
        assert_eq!(weekday_name(20_454), "Thursday"); // 2026-01-01
    }

    /// Slack's Activity stamps, at each boundary of its rule.
    #[test]
    fn activity_stamps_read_like_slacks_activity_page() {
        // Wednesday, November 25th, 2026, 15:30 (as in the test below).
        let now = civil(20_782, 15, 30);
        let minutes = |t: &CivilTime| {
            (now.day_index - t.day_index) * 1_440 + i64::from(now.hour * 60 + now.minute)
                - i64::from(t.hour * 60 + t.minute)
        };
        for (time, extra_secs, expected) in [
            (civil(20_782, 15, 30), 59, "Just now"),
            (civil(20_782, 15, 29), 29, "1 min"),
            (civil(20_782, 15, 29), 30, "2 mins"),
            (civil(20_782, 15, 11), 0, "19 mins"),
            (civil(20_782, 14, 31), 59, "60 mins"),
            (civil(20_782, 14, 30), 0, "2:30 PM"),
            (civil(20_782, 7, 31), 0, "7:31 AM"),
            (civil(20_781, 21, 15), 0, "Yesterday"),
            (civil(20_782, 0, 30), 0, "12:30 AM"),
            (civil(20_780, 14, 0), 0, "Monday"),
            (civil(20_775, 18, 45), 0, "Wednesday"),
            (civil(20_775, 8, 0), 0, "Wednesday"),
            (civil(20_774, 20, 0), 0, "Nov 17th"),
            (civil(20_430, 9, 0), 0, "Dec 8th"),
            (civil(20_400, 13, 20), 0, "Nov 8th, 2025"),
        ] {
            let elapsed = minutes(&time) * 60 + extra_secs;
            assert_eq!(
                activity_stamp_at(elapsed, &time, &now, false),
                expected,
                "{elapsed}s ago"
            );
        }
        // A minute in the future (clock skew) is still "Just now".
        assert_eq!(activity_stamp_at(-60, &now, &now, false), "Just now");
        // Across midnight within 8 hours stays a clock time, in the reader's clock.
        let after_midnight = civil(20_783, 1, 0);
        let late = civil(20_782, 23, 0);
        assert_eq!(
            activity_stamp_at(7_200, &late, &after_midnight, true),
            "23:00"
        );
    }

    #[test]
    fn relative_formatters_cover_today_yesterday_past_week_older_prior_year_and_future() {
        // Anchor: Wednesday, November 25th, 2026 (2026-01-01 is 20454; Nov 25 is +328 = 20782).
        let now = civil(20_782, 15, 30);
        assert_eq!((now.year, now.month, now.day), (2026, 11, 25));
        assert_eq!(weekday_name(now.day_index), "Wednesday");

        let today = civil(20_782, 9, 5);
        let yesterday = civil(20_781, 21, 15);
        let two_days_ago = civil(20_780, 14, 0); // Monday, Nov 23
        let six_days_ago = civil(20_776, 8, 30); // Thursday, Nov 19
        let seven_days_ago = civil(20_775, 18, 45); // Wednesday, Nov 18
        let older_same_year = civil(20_740, 10, 0); // Wednesday, Oct 14, 2026
        let prior_year = civil(20_400, 13, 20); // Saturday, Nov 8, 2025
        let future_same_year = civil(20_784, 16, 0); // Friday, Nov 27, 2026
        let future_next_year = civil(20_820, 7, 10); // Saturday, Jan 2, 2027

        // date_label
        assert_eq!(date_label(&today, &now), "Today");
        assert_eq!(date_label(&yesterday, &now), "Yesterday");
        assert_eq!(date_label(&two_days_ago, &now), "Monday, November 23rd");
        assert_eq!(date_label(&six_days_ago, &now), "Thursday, November 19th");
        assert_eq!(
            date_label(&seven_days_ago, &now),
            "Wednesday, November 18th"
        );
        assert_eq!(
            date_label(&older_same_year, &now),
            "Wednesday, October 14th"
        );
        assert_eq!(date_label(&prior_year, &now), "November 8th, 2025");
        assert_eq!(date_label(&future_same_year, &now), "Friday, November 27th");
        assert_eq!(date_label(&future_next_year, &now), "January 2nd, 2027");

        // list_stamp_at: today -> clock, 1 day -> Yesterday, 2..=7 -> weekday, >7 or future -> date_label
        assert_eq!(list_stamp_at(&today, &now), "9:05 AM");
        assert_eq!(list_stamp_at(&yesterday, &now), "Yesterday");
        assert_eq!(list_stamp_at(&two_days_ago, &now), "Monday");
        assert_eq!(list_stamp_at(&six_days_ago, &now), "Thursday");
        assert_eq!(list_stamp_at(&seven_days_ago, &now), "Wednesday");
        assert_eq!(
            list_stamp_at(&older_same_year, &now),
            "Wednesday, October 14th"
        );
        assert_eq!(list_stamp_at(&prior_year, &now), "November 8th, 2025");
        // Future timestamps must NOT collapse to bare weekday (guards negative delta bug!)
        assert_eq!(
            list_stamp_at(&future_same_year, &now),
            "Friday, November 27th"
        );
        assert_eq!(list_stamp_at(&future_next_year, &now), "January 2nd, 2027");

        // file_day_at
        assert_eq!(file_day_at(&today, &now), "today");
        assert_eq!(file_day_at(&yesterday, &now), "yesterday");
        assert_eq!(file_day_at(&two_days_ago, &now), "on November 23rd");
        assert_eq!(file_day_at(&older_same_year, &now), "on October 14th");
        assert_eq!(file_day_at(&prior_year, &now), "on November 8th, 2025");
        assert_eq!(file_day_at(&future_same_year, &now), "on November 27th");
        assert_eq!(file_day_at(&future_next_year, &now), "on January 2nd, 2027");

        assert_eq!(
            last_reply_at(6 * 3_600 + 25 * 60, &today, &now, false),
            "today at 9:05 AM"
        );
        assert_eq!(
            last_reply_at(18 * 3_600 + 15 * 60, &yesterday, &now, true),
            "18 hours ago"
        );
        assert_eq!(
            last_reply_at(49 * 3_600 + 30 * 60, &two_days_ago, &now, false),
            "2 days ago"
        );

        // card_stamp_at: Slack's search and thread stamps, honoring clock_24h in every branch.
        for (time, twelve, twenty_four) in [
            (&today, "Today at 9:05 AM", "Today at 09:05"),
            (&yesterday, "Yesterday at 9:15 PM", "Yesterday at 21:15"),
            (&two_days_ago, "Nov 23rd at 2:00 PM", "Nov 23rd at 14:00"),
            (&six_days_ago, "Nov 19th at 8:30 AM", "Nov 19th at 08:30"),
            (&seven_days_ago, "Nov 18th at 6:45 PM", "Nov 18th at 18:45"),
            (
                &prior_year,
                "Nov 8th, 2025 at 1:20 PM",
                "Nov 8th, 2025 at 13:20",
            ),
            (
                &future_same_year,
                "Nov 27th at 4:00 PM",
                "Nov 27th at 16:00",
            ),
        ] {
            assert_eq!(card_stamp_at(time, &now, false), twelve);
            assert_eq!(card_stamp_at(time, &now, true), twenty_four);
        }

        // day_and_time_at
        assert_eq!(day_and_time_at(&today, &now, false), "Today at 9:05 AM");
        assert_eq!(day_and_time_at(&today, &now, true), "Today at 09:05");

        // short_date_at & date_label_absolute
        assert_eq!(short_date_at(&today, &now), "Nov 25th");
        assert_eq!(short_date_at(&older_same_year, &now), "Oct 14th");
        assert_eq!(short_date_at(&prior_year, &now), "Nov 8th, 2025");
        assert_eq!(short_date_at(&future_next_year, &now), "Jan 2nd, 2027");
        assert_eq!(date_label_absolute(&today), "Nov 25");
        assert_eq!(date_label_absolute(&future_next_year), "Jan 2");
    }

    #[test]
    fn reply_bar_wording_by_age_and_count() {
        let now_day = core_time::days_from_civil(2026, 12, 16);
        let now = civil(now_day, 2, 15);
        let today = civil(now_day, 1, 5);
        let earlier = civil(now_day - 1, 16, 15);

        // (case, elapsed_secs, time, clock_24h, expected `last_reply_at`)
        let age_cases = [
            ("same day 12h", 4_200, &today, false, "today at 1:05 AM"),
            ("same day 24h", 4_200, &today, true, "today at 01:05"),
            (
                "under 45s across midnight",
                30,
                &earlier,
                false,
                "< 1 minute ago",
            ),
            ("1 minute", 60, &earlier, false, "1 minute ago"),
            ("25 minutes", 25 * 60, &earlier, false, "25 minutes ago"),
            (
                "44.5 minutes rounds to 45",
                44 * 60 + 30,
                &earlier,
                false,
                "45 minutes ago",
            ),
            ("1 hour", 60 * 60, &earlier, false, "1 hour ago"),
            (
                "10 hours across midnight",
                10 * 3_600,
                &earlier,
                false,
                "10 hours ago",
            ),
            (
                "23.5 hours rounds to 24 hours ago (Slack toTimeAgo)",
                23 * 3_600 + 1_800,
                &earlier,
                false,
                "24 hours ago",
            ),
            ("1 day", 30 * 3_600, &earlier, false, "1 day ago"),
            ("5 days", 5 * 86_400, &earlier, false, "5 days ago"),
            (
                "29.5 days rounds to 30 days ago (Slack toTimeAgo)",
                29 * 86_400 + 43_200,
                &earlier,
                false,
                "30 days ago",
            ),
            ("1 month", 35 * 86_400, &earlier, false, "1 month ago"),
            ("3 months", 95 * 86_400, &earlier, false, "3 months ago"),
            (
                "350 days rounds to 12 months ago (Slack toTimeAgo)",
                350 * 86_400,
                &earlier,
                false,
                "12 months ago",
            ),
            (
                "364 days stays 12 months ago (Slack toTimeAgo)",
                364 * 86_400,
                &earlier,
                false,
                "12 months ago",
            ),
            ("1 year", 400 * 86_400, &earlier, false, "1 year ago"),
            ("2 years", 800 * 86_400, &earlier, false, "2 years ago"),
        ];
        for (case, elapsed, time, clock_24h, expected) in age_cases {
            assert_eq!(
                last_reply_at(elapsed, time, &now, clock_24h),
                expected,
                "{case}"
            );
        }

        for (case, reply_count, latest, expected) in [
            (
                "single reply today",
                1,
                Some("today at 7:21 PM"),
                "Today at 7:21 PM",
            ),
            (
                "single reply relative",
                1,
                Some("10 hours ago"),
                "10 hours ago",
            ),
            (
                "multiple replies today",
                4,
                Some("today at 7:21 PM"),
                "Last reply today at 7:21 PM",
            ),
            (
                "11 replies 10h ago",
                11,
                Some("10 hours ago"),
                "Last reply 10 hours ago",
            ),
            ("missing latest_reply", 3, None, "View thread"),
        ] {
            assert_eq!(reply_bar_meta_text(reply_count, latest), expected, "{case}");
        }
    }

    /// Restores the automatic system zone when dropped.
    struct RestoreZone;
    impl Drop for RestoreZone {
        fn drop(&mut self) {
            set_timezone_override(None);
        }
    }

    #[test]
    fn timezone_override_affects_local_utc_offset_iso_date_and_format_clock() {
        let _guard = RestoreZone;

        // UTC
        set_timezone_override(Some("UTC"));
        assert_eq!(local_utc_offset(0), 0);
        assert_eq!(iso_date(0), "1970-01-01");
        let ts = Ts::from("1709812800.000000"); // 2024-03-07 12:00:00 UTC
        assert_eq!(format_clock(&ts), "12:00 PM");
        assert_eq!(format_clock_with(&ts, true), "12:00");

        // Tokyo (+09:00): 2024-03-07 12:00 UTC -> 21:00 JST, and 2024-03-07 20:00 UTC -> 2024-03-08
        set_timezone_override(Some("Asia/Tokyo"));
        assert_eq!(local_utc_offset(0), 9 * 3_600);
        assert_eq!(format_clock(&ts), "9:00 PM");
        assert_eq!(format_clock_with(&ts, true), "21:00");
        assert_eq!(iso_date(1_709_841_600), "2024-03-08");

        // Los Angeles (PST, -08:00): 1970-01-01 00:00 UTC -> 1969-12-31
        set_timezone_override(Some("America/Los_Angeles"));
        assert_eq!(iso_date(0), "1969-12-31");
        assert_eq!(format_clock_with(&Ts::from("0.000000"), true), "16:00");

        // An unknown name shows UTC.
        set_timezone_override(Some("Mars/Olympus"));
        assert_eq!(local_utc_offset(0), 0);
    }

    #[test]
    fn named_zone_override_follows_daylight_saving_transitions() {
        let _guard = RestoreZone;
        let at = |(y, m, d): (i64, u32, u32), h: i64, min: i64, s: i64| {
            core_time::days_from_civil(y, m, d) * 86_400 + h * 3_600 + min * 60 + s
        };
        set_timezone_override(Some("America/New_York"));
        // Clocks spring forward from 02:00 EST on 2024-03-10 and fall back from 02:00 EDT on
        // 2024-11-03; a fixed -05:00 override (the old preference) would get summer wrong.
        for (secs, offset, wall_clock, date) in [
            (
                at((2024, 1, 10), 21, 0, 0),
                -18_000,
                "4:00 PM",
                "2024-01-10",
            ),
            (
                at((2024, 3, 10), 6, 59, 59),
                -18_000,
                "1:59 AM",
                "2024-03-10",
            ),
            (at((2024, 3, 10), 7, 0, 0), -14_400, "3:00 AM", "2024-03-10"),
            (at((2024, 7, 8), 22, 0, 0), -14_400, "6:00 PM", "2024-07-08"),
            (
                at((2024, 11, 3), 5, 59, 59),
                -14_400,
                "1:59 AM",
                "2024-11-03",
            ),
            (at((2024, 11, 3), 6, 0, 0), -18_000, "1:00 AM", "2024-11-03"),
        ] {
            assert_eq!(local_utc_offset(secs), offset, "at {secs}");
            assert_eq!(clock(secs, None), wall_clock, "at {secs}");
            assert_eq!(iso_date(secs), date, "at {secs}");
        }
    }
}
