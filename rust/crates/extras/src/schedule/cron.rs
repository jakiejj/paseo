//! Five-field cron with the same wildcard-day rule as Paseo's TS scheduler.
use jiff::{Timestamp, tz::TimeZone};

#[derive(Clone, Copy)]
struct Field {
    wildcard: bool,
    bits: u64,
}

impl Field {
    fn contains(self, value: i8) -> bool {
        (self.bits & (1 << value)) != 0
    }
}

const BOUNDS: [(i8, i8, &str); 5] = [
    (0, 59, "minute"),
    (0, 23, "hour"),
    (1, 31, "day-of-month"),
    (1, 12, "month"),
    (0, 6, "day-of-week"),
];

fn number(source: &str) -> Option<i8> {
    if !source.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    source.parse().ok()
}

fn parse_field(source: &str, (min, max, name): (i8, i8, &str)) -> Result<Field, String> {
    let mut bits = 0;
    for part in source.split(',') {
        if part.is_empty() {
            return Err(format!("Invalid cron {name} field"));
        }
        let (base, step) = match part.split_once('/') {
            Some((base, source)) => {
                let step = source
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == source)
                    .ok_or_else(|| format!("Invalid cron {name} step"))?;
                (base, step)
            }
            None => (part, 1),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((start, end)) = base.split_once('-') {
            match (number(start), number(end)) {
                (Some(a), Some(b)) if min <= a && a <= b && b <= max => (a, b),
                _ => return Err(format!("Invalid cron {name} range")),
            }
        } else {
            let value = number(base)
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| format!("Invalid cron {name} value"))?;
            if part.contains('/') {
                return Err(format!(
                    "Invalid cron {name} step: use * or a range before /"
                ));
            }
            (value, value)
        };
        for value in (start..=end).step_by(step) {
            bits |= 1 << value;
        }
    }
    Ok(Field {
        wildcard: source.starts_with('*'),
        bits,
    })
}

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
// Leap years and weekdays repeat every 400 years in the Gregorian calendar.
const GREGORIAN_CYCLE_DAYS: i64 = 146_097;

/// Month (1-12), day of month and Sunday-zero weekday of a UTC day.
fn civil_from_millis(time: i64) -> (i8, i8, i8) {
    let days = time.div_euclid(DAY_MS);
    let weekday = (days + 4).rem_euclid(7) as i8;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as i8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as i8;
    (month, day, weekday)
}

pub fn next(expression: &str, timezone: Option<&str>, after: i64) -> Result<i64, String> {
    let parts: Vec<_> = expression.split_whitespace().collect();
    let [minute, hour, dom, month, dow] = parts.as_slice() else {
        return Err("Cron expressions must have 5 fields".into());
    };
    let [minute, hour, dom, month, dow] = [
        parse_field(minute, BOUNDS[0])?,
        parse_field(hour, BOUNDS[1])?,
        parse_field(dom, BOUNDS[2])?,
        parse_field(month, BOUNDS[3])?,
        parse_field(dow, BOUNDS[4])?,
    ];
    let zone = match timezone {
        None | Some("UTC") => None,
        Some(zone) => {
            Some(TimeZone::get(zone).map_err(|_| format!("Invalid cron time zone: {zone}"))?)
        }
    };
    let unable = || format!("Unable to compute next run time for cron expression: {expression}");
    // Cron observes whole local minutes.
    let read_offset = |time: i64| -> Result<i64, String> {
        let Some(zone) = &zone else { return Ok(0) };
        let instant = Timestamp::from_millisecond(time).map_err(|_| unable())?;
        Ok(i64::from(zone.to_offset(instant).seconds()).div_euclid(60) * MINUTE_MS)
    };
    let wildcard_day = dom.wildcard || dow.wildcard;
    let matches_utc_date = |time: i64| {
        let (m, d, w) = civil_from_millis(time);
        let (d, w) = (dom.contains(d), dow.contains(w));
        month.contains(m) && if wildcard_day { d && w } else { d || w }
    };
    let matching_minutes: Vec<i64> = (0..24)
        .filter(|h| hour.contains(*h))
        .flat_map(|h| {
            (0..60)
                .filter(|m| minute.contains(*m))
                .map(move |m| (i64::from(h) * 60 + i64::from(m)) * MINUTE_MS)
        })
        .collect();
    // First matching instant in [start, end), where the zone offset is constant.
    let find_match = |start: i64, end: i64, offset: i64| -> Option<i64> {
        let (local_start, local_end) = (start + offset, end + offset);
        let mut day = local_start.div_euclid(DAY_MS) * DAY_MS;
        while day < local_end {
            if matches_utc_date(day)
                && let Some(minute) = matching_minutes
                    .iter()
                    .find(|value| day + **value >= local_start)
                && day + minute < local_end
            {
                return Some(day + minute - offset);
            }
            day += DAY_MS;
        }
        None
    };

    let first_minute = (after.div_euclid(MINUTE_MS) + 1) * MINUTE_MS;
    let first_day = first_minute.div_euclid(DAY_MS) * DAY_MS;
    let limit = first_day + (GREGORIAN_CYCLE_DAYS + 2) * DAY_MS;
    let mut day = first_day;
    while day < limit {
        // A UTC day can contain parts of the preceding and following local dates.
        if !matches_utc_date(day)
            && (zone.is_none()
                || (!matches_utc_date(day - DAY_MS) && !matches_utc_date(day + DAY_MS)))
        {
            day += DAY_MS;
            continue;
        }
        let start = day.max(first_minute);
        let end = day + DAY_MS;
        let start_offset = read_offset(start)?;
        let end_offset = read_offset(end - MINUTE_MS)?;
        // IANA offset transitions are spaced more than a day apart.
        let change = if start_offset != end_offset {
            let (mut low, mut high) = (start, end - MINUTE_MS);
            while high - low > MINUTE_MS {
                let middle = (low + high).div_euclid(2 * MINUTE_MS) * MINUTE_MS;
                if read_offset(middle)? == start_offset {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            high
        } else {
            end
        };
        if let Some(found) = find_match(start, change, start_offset) {
            return Ok(found);
        }
        if change < end
            && let Some(found) = find_match(change, end, end_offset)
        {
            return Ok(found);
        }
        day += DAY_MS;
    }
    Err(unable())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_cron_day_and_timezone_cases() -> anyhow::Result<()> {
        for (expression, zone, after, expected) in [
            (
                "0 9 1 * 1",
                None,
                "2026-10-17T00:00:00Z",
                "2026-10-19T09:00:00Z",
            ),
            (
                "0 9 */2 * 1",
                None,
                "2026-10-19T09:00:00Z",
                "2026-11-09T09:00:00Z",
            ),
            (
                "0 9 1-31 * 1",
                None,
                "2026-10-17T00:00:00Z",
                "2026-10-17T09:00:00Z",
            ),
            (
                "0 9 1 * 1",
                Some("America/New_York"),
                "2026-10-17T00:00:00Z",
                "2026-10-19T13:00:00Z",
            ),
            (
                "30 1 1 11 *",
                Some("America/New_York"),
                "2026-11-01T05:29:30Z",
                "2026-11-01T05:30:00Z",
            ),
            (
                "30 1 1 11 *",
                Some("America/New_York"),
                "2026-11-01T05:30:00Z",
                "2026-11-01T06:30:00Z",
            ),
        ] {
            assert_eq!(
                next(
                    expression,
                    zone,
                    after.parse::<Timestamp>()?.as_millisecond()
                )
                .map_err(anyhow::Error::msg)?,
                expected.parse::<Timestamp>()?.as_millisecond(),
                "{expression}, {after}"
            );
        }
        assert_eq!(
            next("*/5/2 * * * *", None, 0).err().as_deref(),
            Some("Invalid cron minute step")
        );
        assert_eq!(
            next("0 9 * * *", Some("Not/AZone"), 0).err().as_deref(),
            Some("Invalid cron time zone: Not/AZone")
        );
        Ok(())
    }

    fn at(value: &str) -> anyhow::Result<i64> {
        Ok(value.parse::<Timestamp>()?.as_millisecond())
    }

    #[test]
    fn finds_sparse_and_leap_day_runs_beyond_the_following_year() -> anyhow::Result<()> {
        for (expression, zone, after, expected) in [
            (
                "0 0 */31 4 1",
                Some("UTC"),
                "2030-04-01T00:00:00Z",
                "2041-04-01T00:00:00Z",
            ),
            (
                "0 0 29 2 */7",
                Some("UTC"),
                "2032-02-29T00:00:00Z",
                "2060-02-29T00:00:00Z",
            ),
            (
                "0 0 29 2 */7",
                Some("UTC"),
                "2088-02-29T00:00:00Z",
                "2128-02-29T00:00:00Z",
            ),
            (
                "0 0 29 2 *",
                None,
                "2026-10-17T00:00:00Z",
                "2028-02-29T00:00:00Z",
            ),
            (
                "0 0 29 2 *",
                None,
                "2028-02-29T00:00:00Z",
                "2032-02-29T00:00:00Z",
            ),
            (
                "0 0 29 2 *",
                None,
                "2096-02-29T00:00:00Z",
                "2104-02-29T00:00:00Z",
            ),
            (
                "0 0 29 2 *",
                Some("America/New_York"),
                "2026-10-17T00:00:00Z",
                "2028-02-29T05:00:00Z",
            ),
            (
                "0 0 29 2 *",
                Some("Pacific/Kiritimati"),
                "2026-10-17T00:00:00Z",
                "2028-02-28T10:00:00Z",
            ),
            (
                "30 2 14 3 *",
                Some("America/New_York"),
                "2026-03-14T06:30:00Z",
                "2028-03-14T06:30:00Z",
            ),
            (
                "0 0 1 1 *",
                Some("Pacific/Kiritimati"),
                "2026-12-30T23:59:00Z",
                "2026-12-31T10:00:00Z",
            ),
            (
                "0 0 1 1 *",
                Some("Etc/GMT+12"),
                "2026-12-31T23:59:00Z",
                "2027-01-01T12:00:00Z",
            ),
            (
                "0 0 31 2,4,6,9,11,12 *",
                Some("America/New_York"),
                "2026-10-17T00:00:00Z",
                "2026-12-31T05:00:00Z",
            ),
        ] {
            assert_eq!(
                next(expression, zone, at(after)?).map_err(anyhow::Error::msg)?,
                at(expected)?,
                "{expression} {zone:?} after {after}"
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_calendar_dates_and_wall_clock_times_that_never_occur() -> anyhow::Result<()> {
        for (expression, zone, after) in [
            ("0 0 30 2 *", None, "2026-10-17T00:00:00Z"),
            (
                "30 2 8-14 3 */7",
                Some("America/New_York"),
                "2026-01-01T00:00:00Z",
            ),
            (
                "0 0 31 2,4,6,9,11 *",
                Some("America/New_York"),
                "2026-10-17T00:00:00Z",
            ),
            (
                "0 0 31 2,4,6,9,11 */2",
                Some("America/New_York"),
                "2026-10-17T00:00:00Z",
            ),
        ] {
            assert_eq!(
                next(expression, zone, at(after)?).err(),
                Some(format!(
                    "Unable to compute next run time for cron expression: {expression}"
                )),
                "{expression}"
            );
        }
        Ok(())
    }
}
