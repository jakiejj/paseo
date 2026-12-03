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
        Some(zone) => TimeZone::get(zone).map_err(|_| format!("Invalid cron time zone: {zone}"))?,
        None => TimeZone::UTC,
    };

    // Scan UTC instants so both occurrences of a fall-back minute are visited.
    let mut cursor = after.div_euclid(60_000) * 60_000;
    for _ in 0..366 * 24 * 60 {
        cursor += 60_000;
        let date = Timestamp::from_millisecond(cursor)
            .map_err(|error| error.to_string())?
            .to_zoned_datetime(zone.clone());
        if !minute.contains(date.minute())
            || !hour.contains(date.hour())
            || !month.contains(date.month())
        {
            continue;
        }
        let both = dom.contains(date.day()) && dow.contains(date.weekday().to_sunday_zero_offset());
        let either =
            dom.contains(date.day()) || dow.contains(date.weekday().to_sunday_zero_offset());
        if if dom.wildcard || dow.wildcard {
            both
        } else {
            either
        } {
            return Ok(cursor);
        }
    }
    Err(format!(
        "Unable to compute next run time for cron expression: {expression}"
    ))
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
}
