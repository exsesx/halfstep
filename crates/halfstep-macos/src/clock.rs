//! Local calendar time, for timestamps shown in the interface.

use objc2::rc::Retained;
use objc2_foundation::{
    NSCalendar, NSCalendarIdentifierGregorian, NSCalendarUnit, NSDate, NSDateFormatter, NSLocale,
    NSTimeZone, ns_string,
};

thread_local! {
    /// Building a calendar is far costlier than reading one, and timestamps are
    /// read several times per transcript row each frame. Calendars are not safe
    /// to share between threads, so each thread keeps its own.
    static GREGORIAN: Retained<NSCalendar> = {
        // SAFETY: NSCalendarIdentifierGregorian is an immutable Foundation constant.
        let identifier = unsafe { NSCalendarIdentifierGregorian };

        NSCalendar::calendarWithIdentifier(identifier).unwrap_or_else(NSCalendar::currentCalendar)
    };
}

/// A moment as the Gregorian calendar shows it in the user's current time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    /// 1 to 12.
    pub month: u32,
    /// 1 to 31.
    pub day: u32,
    /// 1 is Sunday, as Foundation numbers Gregorian weekdays.
    pub weekday: u32,
    pub hour: u32,
    pub minute: u32,
}

/// The local time of `unix_ms`, milliseconds since the Unix epoch.
///
/// The calendar is always Gregorian, so day arithmetic on the result holds
/// whatever calendar the user prefers; the time zone is the system's current one.
pub fn local_time(unix_ms: u64) -> LocalTime {
    GREGORIAN.with(|calendar| read_local_time(calendar, unix_ms))
}

fn read_local_time(calendar: &NSCalendar, unix_ms: u64) -> LocalTime {
    // A new calendar takes the default time zone when it is made; a kept one
    // follows it here, so a change of time zone still shows.
    let zone = NSTimeZone::defaultTimeZone();
    if !calendar.timeZone().isEqualToTimeZone(&zone) {
        calendar.setTimeZone(&zone);
    }

    // Milliseconds stay exact in an f64 for the next 285,000 years.
    let date = NSDate::dateWithTimeIntervalSince1970(unix_ms as f64 / 1000.);
    let part = |unit| {
        let value = calendar.component_fromDate(unit, &date);

        u32::try_from(value).unwrap_or_default()
    };

    LocalTime {
        year: i32::try_from(calendar.component_fromDate(NSCalendarUnit::Year, &date))
            .unwrap_or_default(),
        month: part(NSCalendarUnit::Month),
        day: part(NSCalendarUnit::Day),
        weekday: part(NSCalendarUnit::Weekday),
        hour: part(NSCalendarUnit::Hour),
        minute: part(NSCalendarUnit::Minute),
    }
}

/// Whether the user's locale, or the "24-hour time" choice in System Settings,
/// shows times on a 24-hour clock. The choice can change at any time, so read it
/// again when the user may have changed it, such as when a window becomes active.
/// Without an answer from Foundation, the 24-hour clock.
pub fn uses_24_hour_clock() -> bool {
    let locale = NSLocale::currentLocale();
    // "j" asks for the locale's preferred hour field; a 12-hour clock adds "a",
    // the AM/PM marker.
    let format =
        NSDateFormatter::dateFormatFromTemplate_options_locale(ns_string!("j"), 0, Some(&locale));

    format.is_none_or(|format| !format.to_string().contains('a'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_reads_a_whole_calendar_date() {
        // 2026-11-03 00:00 UTC: November 2 or 3 in every time zone.
        let time = local_time(1_793_664_000_000);

        assert_eq!(time.year, 2026);
        assert_eq!(time.month, 11);
        assert!((2..=3).contains(&time.day), "{time:?}");
        assert!((1..=7).contains(&time.weekday));
        assert!(time.hour < 24 && time.minute < 60);
    }

    #[test]
    fn the_kept_calendar_follows_a_change_of_time_zone() {
        let original = NSTimeZone::defaultTimeZone();
        // 2026-11-03 12:00 UTC.
        let noon = 1_793_707_200_000;

        NSTimeZone::setDefaultTimeZone(&NSTimeZone::timeZoneForSecondsFromGMT(0));
        let in_utc = local_time(noon);
        NSTimeZone::setDefaultTimeZone(&NSTimeZone::timeZoneForSecondsFromGMT(3 * 3600));
        let three_ahead = local_time(noon);
        NSTimeZone::setDefaultTimeZone(&original);

        assert_eq!(in_utc.hour, 12);
        assert_eq!(three_ahead.hour, 15);
    }
}
