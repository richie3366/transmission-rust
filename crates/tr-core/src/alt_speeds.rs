//! Turns the alternative speed limits on and off at certain times.

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use tr_base::types::Timestamp;

use crate::settings::AltSpeedSettings;

const MINUTES_PER_DAY: usize = 24 * 60;
const MINUTES_PER_WEEK: usize = 7 * MINUTES_PER_DAY;

#[derive(Debug, Default)]
pub struct AltSpeeds {
    settings: AltSpeedSettings,
    /// What the schedule asked for last. The user can overrule it until the next change.
    last_scheduled: Option<bool>,
}

fn is_scheduled_at(settings: &AltSpeedSettings, minute_of_week: usize) -> bool {
    let begin = settings.begin;
    // The end may be on the next day.
    let end = if settings.end > begin { settings.end } else { settings.end + MINUTES_PER_DAY };
    let length = end.saturating_sub(begin);
    (0..7).filter(|day| settings.days.0 & (1 << day) != 0).any(|day| {
        let start = (day * MINUTES_PER_DAY + begin) % MINUTES_PER_WEEK;
        (minute_of_week + MINUTES_PER_WEEK - start) % MINUTES_PER_WEEK < length
    })
}

fn minute_of_week(time: DateTime) -> usize {
    let day = usize::try_from(time.weekday().to_sunday_zero_offset()).unwrap_or(0);
    let hour = usize::try_from(time.hour()).unwrap_or(0);
    let minute = usize::try_from(time.minute()).unwrap_or(0);
    day * MINUTES_PER_DAY + hour * 60 + minute
}

fn local_time(now: Timestamp) -> DateTime {
    let time = jiff::Timestamp::from_second(now).unwrap_or_default();
    time.to_zoned(TimeZone::system()).datetime()
}

impl AltSpeeds {
    #[must_use]
    pub fn settings(&self) -> &AltSpeedSettings {
        &self.settings
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.settings.is_active
    }

    /// Turns the limits on or off by hand. Returns whether this is a change.
    pub fn set_active(&mut self, is_active: bool) -> bool {
        std::mem::replace(&mut self.settings.is_active, is_active) != is_active
    }

    /// Takes new settings. Returns whether the limits were turned on or off by them.
    pub fn set_settings(&mut self, settings: AltSpeedSettings, now: Timestamp) -> bool {
        let was_active = self.is_active();
        let schedule = |settings: &AltSpeedSettings| {
            (settings.is_scheduled, settings.days, settings.begin, settings.end)
        };
        // The schedule must not undo at once what the user has just changed.
        if schedule(&self.settings) != schedule(&settings) {
            self.last_scheduled = None;
        }
        self.settings = settings;
        self.check(now);
        self.is_active() != was_active
    }

    /// Follows the schedule. Call this every second. Returns whether something has changed.
    pub fn check(&mut self, now: Timestamp) -> bool {
        self.check_at(local_time(now))
    }

    fn check_at(&mut self, time: DateTime) -> bool {
        if !self.settings.is_scheduled {
            return false;
        }
        let is_scheduled = is_scheduled_at(&self.settings, minute_of_week(time));
        if self.last_scheduled == Some(is_scheduled) {
            return false;
        }
        log::info!("Time to turn {} turtle mode", if is_scheduled { "on" } else { "off" });
        self.last_scheduled = Some(is_scheduled);
        self.set_active(is_scheduled)
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use tr_base::types::sched_day;

    use super::*;
    use crate::settings::Weekdays;

    /// The first of January 2023 was a Sunday.
    fn time(day: i8, hour: i8, minute: i8) -> DateTime {
        date(2023, 1, day).at(hour, minute, 0, 0)
    }

    fn scheduled(begin: usize, end: usize, days: u8) -> AltSpeeds {
        let days = Weekdays(days);
        let settings =
            AltSpeedSettings { is_scheduled: true, begin, end, days, ..Default::default() };
        AltSpeeds { settings, last_scheduled: None }
    }

    #[test]
    fn the_schedule_is_followed() {
        let mut speeds = scheduled(60, 120, sched_day::ALL);
        for (hour, minute, has_changed, is_active) in [
            (0, 0, false, false),
            (0, 59, false, false),
            (1, 0, true, true),
            (1, 59, false, true),
            (2, 0, true, false),
        ] {
            assert_eq!(speeds.check_at(time(1, hour, minute)), has_changed, "{hour}:{minute}");
            assert_eq!(speeds.is_active(), is_active);
        }
    }

    #[test]
    fn the_user_can_overrule_the_schedule() {
        let mut speeds = scheduled(60, 120, sched_day::ALL);
        speeds.check_at(time(1, 1, 0));
        assert!(speeds.set_active(false));
        assert!(!speeds.check_at(time(1, 1, 30)));
        assert!(!speeds.is_active());
        speeds.check_at(time(1, 2, 0));
        assert!(speeds.check_at(time(2, 1, 0)));
    }

    #[test]
    fn schedules_can_cross_midnight() {
        let settings = scheduled(23 * 60, 60, sched_day::SATURDAY).settings;
        let is_active = |time| is_scheduled_at(&settings, minute_of_week(time));
        assert!(!is_active(time(7, 22, 59)));
        assert!(is_active(time(7, 23, 0)));
        // The week begins on Sunday.
        assert!(is_active(time(8, 0, 59)));
        assert!(!is_active(time(8, 1, 0)));
        assert!(!is_active(time(9, 0, 30)));
        // Equal times mean the whole day.
        let settings = scheduled(60, 60, sched_day::MONDAY).settings;
        let count =
            (0..MINUTES_PER_WEEK).filter(|minute| is_scheduled_at(&settings, *minute)).count();
        assert_eq!(count, MINUTES_PER_DAY);
    }
}
