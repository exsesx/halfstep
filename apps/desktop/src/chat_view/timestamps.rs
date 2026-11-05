//! When a message was sent, as its hover actions show it: "Today 23:55",
//! "Yesterday 09:10", "Sunday 15:18", then a date. Times follow the system's
//! 12- or 24-hour clock.

use halfstep_macos::LocalTime;

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The message's time, relative to `now` within the last week.
pub(super) fn message_time(at: LocalTime, now: LocalTime, clock_24h: bool) -> String {
    let time = clock_time(at, clock_24h);
    let days_ago = days_from_epoch(now) - days_from_epoch(at);

    match days_ago {
        // A clock set back can date a message after now; it is still today's.
        ..=0 => format!("Today {time}"),
        1 => format!("Yesterday {time}"),
        2..=6 => {
            let weekday = WEEKDAYS
                .get(at.weekday.saturating_sub(1) as usize)
                .copied()
                .unwrap_or_default();

            format!("{weekday} {time}")
        }
        _ => {
            let month = MONTHS
                .get(at.month.saturating_sub(1) as usize)
                .copied()
                .unwrap_or_default();

            if at.year == now.year {
                format!("{} {month} {time}", at.day)
            } else {
                format!("{} {month} {} {time}", at.day, at.year)
            }
        }
    }
}

/// "23:55", or "11:55 PM" on a 12-hour clock.
pub(super) fn clock_time(at: LocalTime, clock_24h: bool) -> String {
    if clock_24h {
        return format!("{:02}:{:02}", at.hour, at.minute);
    }

    let period = if at.hour < 12 { "AM" } else { "PM" };
    let hour = match at.hour % 12 {
        0 => 12,
        hour => hour,
    };

    format!("{hour}:{:02} {period}", at.minute)
}

/// Days since 1970-01-01 of the date's Gregorian day, after Howard Hinnant's
/// `days_from_civil`.
/// The day alone, for a divider above a day's first message: "Today",
/// "Yesterday", a weekday within the week, then a date.
pub(super) fn day_label(at: LocalTime, now: LocalTime) -> String {
    let days_ago = days_from_epoch(now) - days_from_epoch(at);

    match days_ago {
        ..=0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        2..=6 => WEEKDAYS
            .get(at.weekday.saturating_sub(1) as usize)
            .copied()
            .unwrap_or_default()
            .to_owned(),
        _ => full_date(at, now.year),
    }
}

/// "3 Nov", with the year when it is not `current_year`.
fn full_date(at: LocalTime, current_year: i32) -> String {
    let month = MONTHS
        .get(at.month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or_default();

    if at.year == current_year {
        format!("{} {month}", at.day)
    } else {
        format!("{} {month} {}", at.day, at.year)
    }
}

/// An absolute date and time for exports: "3 Nov 2026 18:42".
pub(super) fn export_time(at: LocalTime, clock_24h: bool) -> String {
    format!("{} {}", full_date(at, i32::MIN), clock_time(at, clock_24h))
}

/// Whether two times fall on the same calendar day.
pub(super) fn same_day(a: LocalTime, b: LocalTime) -> bool {
    days_from_epoch(a) == days_from_epoch(b)
}

fn days_from_epoch(date: LocalTime) -> i64 {
    let month = i64::from(date.month);
    let year = i64::from(date.year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + i64::from(date.day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_labels_name_recent_days_then_dates() {
        let now = at(2026, 11, 3, 3, 18, 0);

        assert_eq!(day_label(at(2026, 11, 3, 3, 9, 0), now), "Today");
        assert_eq!(day_label(at(2026, 11, 2, 2, 9, 0), now), "Yesterday");
        assert_eq!(day_label(at(2026, 10, 30, 6, 9, 0), now), "Friday");
        assert_eq!(day_label(at(2026, 10, 20, 3, 9, 0), now), "20 Oct");
        assert_eq!(day_label(at(2025, 12, 31, 4, 9, 0), now), "31 Dec 2025");
        assert_eq!(
            export_time(at(2026, 11, 3, 3, 18, 42), true),
            "3 Nov 2026 18:42"
        );
    }

    #[test]
    fn same_day_compares_calendar_days_not_hours() {
        assert!(same_day(
            at(2026, 11, 3, 3, 0, 1),
            at(2026, 11, 3, 3, 23, 59)
        ));
        assert!(!same_day(
            at(2026, 11, 3, 3, 23, 59),
            at(2026, 11, 4, 4, 0, 0)
        ));
        assert!(!same_day(
            at(2025, 11, 3, 2, 12, 0),
            at(2026, 11, 3, 3, 12, 0)
        ));
    }

    fn at(year: i32, month: u32, day: u32, weekday: u32, hour: u32, minute: u32) -> LocalTime {
        LocalTime {
            year,
            month,
            day,
            weekday,
            hour,
            minute,
        }
    }

    #[test]
    fn days_count_from_the_epoch_across_months_and_leap_years() {
        assert_eq!(days_from_epoch(at(1970, 1, 1, 5, 0, 0)), 0);
        assert_eq!(days_from_epoch(at(2000, 3, 1, 4, 0, 0)), 11_017);
        assert_eq!(days_from_epoch(at(2026, 11, 3, 3, 0, 0)), 20_760);
    }

    #[test]
    fn recent_messages_read_relative_and_older_ones_by_date() {
        // Tuesday, 3 November 2026.
        let now = at(2026, 11, 3, 3, 1, 5);

        assert_eq!(
            message_time(at(2026, 11, 3, 3, 0, 7), now, true),
            "Today 00:07"
        );
        assert_eq!(
            message_time(at(2026, 11, 2, 2, 23, 55), now, true),
            "Yesterday 23:55"
        );
        assert_eq!(
            message_time(at(2026, 11, 1, 1, 15, 18), now, true),
            "Sunday 15:18"
        );
        assert_eq!(
            message_time(at(2026, 10, 27, 3, 9, 30), now, true),
            "27 Oct 09:30"
        );
        assert_eq!(
            message_time(at(2025, 12, 31, 4, 18, 0), now, true),
            "31 Dec 2025 18:00"
        );
        assert_eq!(
            message_time(at(2026, 11, 4, 4, 8, 0), now, true),
            "Today 08:00"
        );
    }

    #[test]
    fn a_12_hour_clock_names_noon_and_midnight_twelve() {
        let now = at(2026, 11, 3, 3, 23, 59);

        assert_eq!(
            message_time(at(2026, 11, 3, 3, 0, 7), now, false),
            "Today 12:07 AM"
        );
        assert_eq!(
            message_time(at(2026, 11, 3, 3, 12, 30), now, false),
            "Today 12:30 PM"
        );
        assert_eq!(
            message_time(at(2026, 11, 1, 1, 15, 18), now, false),
            "Sunday 3:18 PM"
        );
    }
}
