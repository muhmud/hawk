//! Schedules: functions a store runs when they are due, whose last run it keeps, so
//! that a program that stops and starts again does not run them twice.
//!
//! Glossary:
//!   when     an interval, e.g. `"30d"`, or a cron expression of five fields, minute,
//!            hour, day of month, month and day of week, in UTC, e.g. `"0 2 1 * *"`
//!            for 02:00 on the first of each month. A field is `*`, a number, a range
//!            `1-5`, a list `1,15`, or any of them with a step, e.g. `*/15`. Sunday is
//!            0 or 7. As in cron, when both days are restricted, either one matching
//!            is enough
//!   missed   a cron run that was due more than `GRACE` before a check, as while no
//!            program had the store open. It is skipped unless the schedule catches
//!            up, which runs it once. An interval that is overdue runs at once
//!
//! A schedule is checked when it is made, after each write, and, while a program
//! serves, every second; see `run_due()`. A schedule does not keep a program running.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::Weak;

use anyhow::{bail, Context, Result};

use super::locked::Word;
use super::Store;

/// How late a cron run may be and still not be missed, in microseconds.
pub const GRACE: i64 = 60_000_000;

const MINUTE: i64 = 60_000_000;

/// When a schedule is due; see the glossary.
#[derive(Clone, Debug)]
pub enum When {
    /// An interval, in microseconds.
    Every(i64),
    Cron(Box<Cron>),
}

/// A cron expression's fields, as the values each allows.
#[derive(Clone, Debug)]
pub struct Cron {
    minutes: [bool; 60],
    hours: [bool; 24],
    days: [bool; 32],
    months: [bool; 13],
    weekdays: [bool; 7],
    /// Whether the day of month and the day of week are `*`.
    any_day: bool,
    any_weekday: bool,
}

impl When {
    /// The schedule `text` gives: a duration, as `duration` reads it, or a cron
    /// expression.
    pub fn parse(text: &str, duration: impl Fn(&str) -> Result<i64, String>) -> Result<When> {
        if let Ok(every) = duration(text) {
            if every <= 0 {
                bail!("{text:?} is not a schedule, as it is no time at all");
            }
            return Ok(When::Every(every));
        }
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields.as_slice() else {
            bail!("{text:?} is not a schedule, e.g. \"30d\" or \"0 2 1 * *\"");
        };
        let mut cron = Cron {
            minutes: [false; 60],
            hours: [false; 24],
            days: [false; 32],
            months: [false; 13],
            weekdays: [false; 7],
            any_day: *day == "*",
            any_weekday: *weekday == "*",
        };
        let context = || format!("{text:?} is not a cron expression");
        allow(minute, 0, 59, &mut cron.minutes).with_context(context)?;
        allow(hour, 0, 23, &mut cron.hours).with_context(context)?;
        allow(day, 1, 31, &mut cron.days).with_context(context)?;
        allow(month, 1, 12, &mut cron.months).with_context(context)?;
        let mut weekdays = [false; 8];
        allow(weekday, 0, 7, &mut weekdays).with_context(context)?;
        for (day, allowed) in weekdays.iter().enumerate() {
            cron.weekdays[day % 7] |= allowed;
        }
        Ok(When::Cron(Box::new(cron)))
    }

    /// The first time this is due after `time`, in microseconds since 1970.
    pub fn after(&self, time: i64) -> i64 {
        match self {
            When::Every(every) => time.saturating_add(*every),
            When::Cron(cron) => cron.after(time),
        }
    }
}

impl Cron {
    fn after(&self, time: i64) -> i64 {
        let mut minute = time.div_euclid(MINUTE) + 1;
        // Every combination of the fields comes round within 28 years.
        for _ in 0..28 * 366 * 24 * 60 {
            let day = minute.div_euclid(24 * 60);
            let (_, month, date) = civil(day);
            let weekday = (day + 4).rem_euclid(7) as usize;
            let of_day = minute.rem_euclid(24 * 60);
            let dated = match (self.any_day, self.any_weekday) {
                (true, true) => true,
                (false, true) => self.days[date],
                (true, false) => self.weekdays[weekday],
                (false, false) => self.days[date] || self.weekdays[weekday],
            };
            if !self.months[month] || !dated {
                minute = (day + 1) * 24 * 60;
                continue;
            }
            if !self.hours[(of_day / 60) as usize] {
                minute = minute - of_day % 60 + 60;
                continue;
            }
            if self.minutes[(of_day % 60) as usize] {
                return minute * MINUTE;
            }
            minute += 1;
        }
        i64::MAX
    }
}

/// Sets in `allowed` the values from `low` to `high` that the cron field `field` allows.
fn allow(field: &str, low: usize, high: usize, allowed: &mut [bool]) -> Result<()> {
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<usize>()?),
            None => (part, 1),
        };
        if step == 0 {
            bail!("a step of 0");
        }
        let (start, end) = match range {
            "*" => (low, high),
            range => match range.split_once('-') {
                Some((start, end)) => (start.parse()?, end.parse()?),
                None if part.contains('/') => (range.parse()?, high),
                None => (range.parse()?, range.parse()?),
            },
        };
        if start < low || end > high || start > end {
            bail!("{part} is not within {low}-{high}");
        }
        for value in (start..=end).step_by(step) {
            allowed[value] = true;
        }
    }
    Ok(())
}

/// The year, month and day of the `day`th day since 1970-01-01.
fn civil(day: i64) -> (i64, usize, usize) {
    let shifted = day + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let date = (of_year - (153 * shifted_month + 2) / 5 + 1) as usize;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as usize;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, date)
}

/// What a schedule runs.
pub type Run = Arc<dyn Fn() -> Result<()> + Send + Sync>;

/// A schedule of a store; see `Store::schedule()`.
pub struct Scheduled {
    pub name: String,
    pub when: When,
    pub run: Run,
    /// When it is next due, in microseconds since 1970.
    pub next: Word<i64>,
}

thread_local! {
    /// The stores with schedules, which `run_due()` checks.
    static WATCHED: RefCell<Vec<Weak<Store>>> = const { RefCell::new(Vec::new()) };
}

/// Makes `run_due()` check the schedules of `store`.
pub fn watch(store: &Arc<Store>) {
    WATCHED.with(|watched| {
        let mut watched = watched.borrow_mut();
        watched.retain(|store| store.strong_count() > 0);
        if !watched.iter().any(|known| known.ptr_eq(&Arc::downgrade(store))) {
            watched.push(Arc::downgrade(store));
        }
    });
}

/// Runs the schedules that are due in every store `watch()` was given, and gives the
/// errors of those that failed.
pub fn run_due() -> Vec<anyhow::Error> {
    let stores: Vec<Arc<Store>> = WATCHED.with(|watched| watched.borrow().iter().filter_map(Weak::upgrade).collect());
    stores.iter().filter_map(|store| store.run_due().err()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        text.parse::<jiff::Timestamp>().unwrap().as_microsecond()
    }

    fn shown(time: i64) -> String {
        jiff::Timestamp::from_microsecond(time).unwrap().to_string()
    }

    fn cron(text: &str) -> When {
        When::parse(text, |_| Err(String::new())).unwrap()
    }

    #[test]
    fn a_cron_expression_is_due_at_the_next_time_its_fields_allow() {
        let cases = [
            ("0 2 1 * *", "2026-12-17T10:00:00Z", "2027-01-01T02:00:00Z"),
            ("*/15 * * * *", "2026-12-17T10:07:30Z", "2026-12-17T10:15:00Z"),
            ("30 9 * * 1-5", "2026-12-18T09:30:00Z", "2026-12-21T09:30:00Z"),
            ("0 0 29 2 *", "2026-03-01T00:00:00Z", "2028-02-29T00:00:00Z"),
            ("0 12 13 * 5", "2026-12-17T10:00:00Z", "2026-12-18T12:00:00Z"),
            ("0 0 * * 7", "2026-12-17T10:00:00Z", "2026-12-20T00:00:00Z"),
        ];
        for (text, from, due) in cases {
            assert_eq!(shown(cron(text).after(at(from))), due, "{text} after {from}");
        }
    }

    #[test]
    fn a_schedule_that_is_not_one_says_so() {
        for text in ["0 2 1 *", "61 * * * *", "*/0 * * * *", "a b c d e"] {
            assert!(When::parse(text, |_| Err(String::new())).is_err(), "{text}");
        }
    }
}
