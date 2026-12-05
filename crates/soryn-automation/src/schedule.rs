//! The cron-like schedule language behind `Trigger::Schedule` (D3.4).
//!
//! Five fields — minute, hour, day-of-month, month, day-of-week — with
//! `*`, single values, lists, ranges, and step values (`*/15`, `1-5/2`).
//! Day-of-month and day-of-week follow vixie-cron semantics: when both
//! are restricted, a fire time matching *either* counts.
//!
//! Everything here is a pure function of the expression and a Unix
//! timestamp: machine-local time, no timezone database, no wall clock in
//! this module (the soryn-lab determinism rule). The scheduler owns the
//! clock; tests supply arbitrary timestamps directly.

use std::fmt;

/// Why an expression was refused. Typed, so a bad schedule is a load /
/// validation error the settings surface can show — never a silently
/// never-firing automation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    /// The expression did not have exactly five whitespace-separated
    /// fields.
    #[error(
        "schedule must have 5 fields (minute hour dom month dow), got {found}: {expression:?}"
    )]
    FieldCount { expression: String, found: usize },
    /// A field held a token no parser rule accepts.
    #[error("schedule field {field} ({value:?}) is not a valid expression")]
    InvalidField { field: &'static str, value: String },
    /// A value or bound fell outside the field's range.
    #[error("schedule field {field} value {value} is out of range {min}-{max}")]
    OutOfRange {
        field: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },
    /// A range's lower bound exceeded its upper bound.
    #[error("schedule field {field} range {start}-{end} is inverted")]
    InvertedRange {
        field: &'static str,
        start: u32,
        end: u32,
    },
}

/// One parsed schedule: the accepted value sets per cron field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    // One accepted-value table per field, sized to the widest (minute,
    // 0..=59); every other field indexes well under the bound.
    minutes: [bool; 64],
    hours: [bool; 64],
    days_of_month: [bool; 64],
    months: [bool; 64],
    days_of_week: [bool; 64],
    /// vixie-cron: when both day fields are restricted, either may fire.
    dom_restricted: bool,
    dow_restricted: bool,
    /// The original expression, for audit records and the settings UI.
    expression: String,
}

impl Schedule {
    /// The expression this was parsed from.
    pub fn expression(&self) -> &str {
        &self.expression
    }

    /// The next fire time strictly after `after_unix`, or `None` when no
    /// minute in the following two years matches (e.g. an impossible
    /// February 30 day-of-month).
    pub fn next_fire_after(&self, after_unix: u64) -> Option<u64> {
        // Step minute by minute from the next whole minute. The two-year
        // cap bounds the worst case (a day-of-month no month has) at
        // ~1.05M cheap iterations, and keeps this total: no loop without
        // an exit.
        const CAP_MINUTES: u64 = 366 * 2 * 24 * 60;
        let start = after_unix - after_unix % 60 + 60;
        for offset in 0..CAP_MINUTES {
            let candidate = start + offset * 60;
            let (year, month, day, hour, minute, weekday) = civil_parts(candidate);
            if self.matches(year, month, day, hour, minute, weekday) {
                return Some(candidate);
            }
        }
        None
    }

    /// Every fire time in `(start_exclusive, end_inclusive]`, oldest
    /// first. Bounded by [`Schedule::next_fire_after`]'s two-year cap per
    /// step; the scheduler only ever asks over a bounded window.
    pub fn occurrences_between(&self, start_exclusive: u64, end_inclusive: u64) -> Vec<u64> {
        let mut occurrences = Vec::new();
        let mut cursor = start_exclusive;
        while let Some(next) = self.next_fire_after(cursor) {
            if next > end_inclusive {
                break;
            }
            occurrences.push(next);
            cursor = next;
        }
        occurrences
    }

    /// Does the given civil time fire this schedule? Exposed for tests
    /// and the settings preview; the scheduler works in Unix seconds.
    pub fn matches(
        &self,
        year: i64,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        weekday: u32,
    ) -> bool {
        let month_ok = self.months[month as usize];
        let dom_ok = self.days_of_month[day as usize];
        let dow_ok = self.days_of_week[weekday as usize];
        let day_ok = match (self.dom_restricted, self.dow_restricted) {
            (true, true) => dom_ok || dow_ok,
            (true, false) => dom_ok,
            (false, _) => dow_ok,
        };
        month_ok && day_ok && self.hours[hour as usize] && self.minutes[minute as usize] && year > 0
    }
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.expression)
    }
}

/// Parse a cron-like expression. Whitespace-separated, exactly five
/// fields; `7` in the day-of-week field normalizes to Sunday (`0`).
pub fn parse(expression: &str) -> Result<Schedule, ScheduleError> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(ScheduleError::FieldCount {
            expression: expression.to_string(),
            found: fields.len(),
        });
    }
    let minutes = parse_field(fields[0], "minute", 0, 59)?;
    let hours = parse_field(fields[1], "hour", 0, 23)?;
    let days_of_month = parse_field(fields[2], "day-of-month", 1, 31)?;
    let months = parse_field(fields[3], "month", 1, 12)?;
    // 7 is accepted as Sunday, vixie-cron style, and folded onto 0.
    let mut raw_dow = parse_field(fields[4], "day-of-week", 0, 7)?;
    if raw_dow[7] {
        raw_dow[0] = true;
    }
    raw_dow[7] = false;
    Ok(Schedule {
        minutes,
        hours,
        days_of_month,
        months,
        days_of_week: raw_dow,
        dom_restricted: fields[2] != "*",
        dow_restricted: fields[4] != "*",
        expression: expression.to_string(),
    })
}

/// Parse one field into an accepted-value table over `min..=max`.
fn parse_field(
    field: &str,
    name: &'static str,
    min: u32,
    max: u32,
) -> Result<[bool; 64], ScheduleError> {
    let mut table = [false; 64];
    for part in field.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((range, step)) => (range, step),
            None => (part, "1"),
        };
        let step: u32 = step.parse().map_err(|_| ScheduleError::InvalidField {
            field: name,
            value: part.to_string(),
        })?;
        if step == 0 {
            return Err(ScheduleError::InvalidField {
                field: name,
                value: part.to_string(),
            });
        }
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((first, last)) = range_part.split_once('-') {
            let first: u32 = first.parse().map_err(|_| ScheduleError::InvalidField {
                field: name,
                value: part.to_string(),
            })?;
            let last: u32 = last.parse().map_err(|_| ScheduleError::InvalidField {
                field: name,
                value: part.to_string(),
            })?;
            (first, last)
        } else {
            let single: u32 = range_part
                .parse()
                .map_err(|_| ScheduleError::InvalidField {
                    field: name,
                    value: part.to_string(),
                })?;
            // A bare value with a step (`5/15`) means "from 5, every 15",
            // vixie-cron style; without a step it means exactly 5.
            if step == 1 {
                (single, single)
            } else {
                (single, max)
            }
        };
        if start < min || end > max {
            return Err(ScheduleError::OutOfRange {
                field: name,
                value: if start < min { start } else { end },
                min,
                max,
            });
        }
        if start > end {
            return Err(ScheduleError::InvertedRange {
                field: name,
                start,
                end,
            });
        }
        for value in (start..=end).step_by(step as usize) {
            table[value as usize] = true;
        }
    }
    Ok(table)
}

/// Civil time for a Unix timestamp: `(year, month, day, hour, minute,
/// weekday)` with weekday 0 = Sunday. Machine-local naive time — the
/// pure date math, no timezone database.
fn civil_parts(unix: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix / 86_400) as i64;
    let secs_of_day = unix % 86_400;
    let (year, month, day) = civil_from_days(days);
    // 1970-01-01 was a Thursday (4) in the Sunday=0 convention.
    let weekday = ((days + 4).rem_euclid(7)) as u32;
    (
        year,
        month,
        day,
        (secs_of_day / 3600) as u32,
        ((secs_of_day % 3600) / 60) as u32,
        weekday,
    )
}

/// Days since the epoch → `(year, month, day)`. Howard Hinnant's
/// `civil_from_days` — branch-light integer math, correct over the full
/// `i64` day range.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe as i64 + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Monday 09:00:00 UTC (2026-06-15, verified with `date -u`).
    const MONDAY_9AM: u64 = 1_781_514_000;

    #[test]
    fn every_five_minutes_fires_on_boundaries() {
        let schedule = parse("*/5 * * * *").unwrap();
        // 09:03 → next is 09:05.
        let next = schedule.next_fire_after(MONDAY_9AM + 180).unwrap();
        assert_eq!(next, MONDAY_9AM + 300);
        // Exactly on a boundary → strictly after.
        let next = schedule.next_fire_after(MONDAY_9AM + 300).unwrap();
        assert_eq!(next, MONDAY_9AM + 600);
    }

    #[test]
    fn daily_schedule_rolls_over_days() {
        let schedule = parse("0 9 * * *").unwrap();
        // 09:00 exactly → next fire is tomorrow 09:00.
        let next = schedule.next_fire_after(MONDAY_9AM).unwrap();
        assert_eq!(next, MONDAY_9AM + 86_400);
        // 08:59 → today 09:00.
        let before = schedule.next_fire_after(MONDAY_9AM - 60).unwrap();
        assert_eq!(before, MONDAY_9AM);
    }

    #[test]
    fn day_of_week_restricts_to_that_weekday() {
        // Monday only.
        let schedule = parse("0 9 * * 1").unwrap();
        assert_eq!(
            schedule.next_fire_after(MONDAY_9AM).unwrap(),
            MONDAY_9AM + 7 * 86_400
        );
        // The previous Monday is in the past — 6 days earlier, not a
        // fire time after the anchor.
        let saturday = MONDAY_9AM - 2 * 86_400;
        assert_eq!(schedule.next_fire_after(saturday).unwrap(), MONDAY_9AM);
    }

    #[test]
    fn sunday_is_both_zero_and_seven() {
        // Semantic equality: both forms accept the same weekdays (the
        // display expression differs by spelling, by design).
        let as_zero = parse("0 0 * * 0").unwrap();
        let as_seven = parse("0 0 * * 7").unwrap();
        for weekday in 0..7 {
            assert_eq!(
                as_zero.matches(2026, 6, 15, 0, 0, weekday),
                as_seven.matches(2026, 6, 15, 0, 0, weekday),
                "weekday {weekday} disagrees"
            );
        }
        assert!(as_zero.matches(2026, 6, 14, 0, 0, 0));
        assert!(as_seven.matches(2026, 6, 14, 0, 0, 0));
    }

    #[test]
    fn lists_ranges_and_steps_compose() {
        // 8:00, 8:20, 8:40, 9:00, ... on weekdays. Monday 2026-06-15.
        let schedule = parse("0,20,40 8-9 * * 1-5").unwrap();
        let (year, month, day, _, _, _) = civil_parts(MONDAY_9AM);
        assert!(schedule.matches(year, month, day, 8, 40, 1));
        assert!(!schedule.matches(year, month, day, 8, 50, 1));
        assert!(!schedule.matches(year, month, day, 10, 0, 1));
    }

    #[test]
    fn both_day_fields_restricted_means_either() {
        // The 13th falling on a Friday — vixie-cron OR semantics.
        let schedule = parse("0 12 13 * 5").unwrap();
        // 2026-06-13 is a Saturday; 2026-07-13 is a Monday — neither
        // fires. A Friday the 13th: 2026-11-13, 12:00 UTC (verified
        // with `date -u`).
        let friday_13th = 1_794_571_200;
        let (_, month, day, _, _, weekday) = civil_parts(friday_13th);
        assert_eq!(weekday, 5);
        assert_eq!(day, 13);
        assert!(schedule.matches(2026, month, day, 12, 0, weekday));
        // A Saturday the 13th (2026-06-13): day matches, weekday does
        // not — still fires under OR semantics.
        assert!(schedule.matches(2026, 6, 13, 12, 0, 6));
        // A Thursday that is not the 13th (2026-08-20): neither day
        // field matches, so it does not fire.
        assert!(!schedule.matches(2026, 8, 20, 12, 0, 4));
    }

    #[test]
    fn impossible_day_of_month_is_capped_not_infinite() {
        // February 30th never exists.
        let schedule = parse("0 0 30 2 *").unwrap();
        assert_eq!(schedule.next_fire_after(0), None);
    }

    #[test]
    fn malformed_expressions_are_typed() {
        for (expression, expected) in [
            ("*/5 * * *", "field-count"),
            ("* * * * * *", "field-count"),
            ("60 * * * *", "out-of-range"),
            ("* 24 * * *", "out-of-range"),
            ("* * 0 * *", "out-of-range"),
            ("* * * 13 *", "out-of-range"),
            ("* * * * 8", "out-of-range"),
            ("5-2 * * * *", "inverted-range"),
            ("banana * * * *", "invalid-field"),
            ("*/0 * * * *", "invalid-field"),
        ] {
            let err = parse(expression).unwrap_err();
            let kind = match &err {
                ScheduleError::FieldCount { .. } => "field-count",
                ScheduleError::InvalidField { .. } => "invalid-field",
                ScheduleError::OutOfRange { .. } => "out-of-range",
                ScheduleError::InvertedRange { .. } => "inverted-range",
            };
            assert_eq!(kind, expected, "{expression:?}");
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn occurrence_window_is_exclusive_start_inclusive_end() {
        let schedule = parse("*/5 * * * *").unwrap();
        let occurrences = schedule.occurrences_between(MONDAY_9AM, MONDAY_9AM + 900);
        assert_eq!(
            occurrences,
            vec![MONDAY_9AM + 300, MONDAY_9AM + 600, MONDAY_9AM + 900,]
        );
        assert!(schedule
            .occurrences_between(MONDAY_9AM, MONDAY_9AM)
            .is_empty());
    }

    #[test]
    fn leap_day_schedule_fires_on_february_29() {
        let schedule = parse("0 0 29 2 *").unwrap();
        // From mid-June 2026, the next February 29 is in 2028 — within
        // the two-year scan cap, unlike an anchor in early 2026.
        let next = schedule.next_fire_after(MONDAY_9AM).unwrap();
        let (year, month, day, _, _, _) = civil_parts(next);
        assert_eq!((year, month, day), (2028, 2, 29));
    }

    #[test]
    fn display_round_trips_the_expression() {
        let schedule = parse("30 6 1 * *").unwrap();
        assert_eq!(schedule.to_string(), "30 6 1 * *");
        assert_eq!(schedule.expression(), "30 6 1 * *");
    }
}
