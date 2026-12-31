use chrono::{DateTime, Datelike, Days, Duration, Months, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use sluice_config::Window;

/// `[start, end)` in Unix milliseconds of the window containing `now_ms`.
pub fn window_bounds(w: Window, now_ms: i64, tz: Tz) -> (i64, i64) {
    let local = DateTime::<Utc>::from_timestamp_millis(now_ms).unwrap_or_default().with_timezone(&tz);
    let date = local.date_naive();
    let (a, b) = match w {
        Window::Total => return (0, i64::MAX),
        Window::Hour => {
            // Offset-preserving truncation keeps repeated DST hours distinct.
            let into = Duration::minutes(local.minute() as i64)
                + Duration::seconds(local.second() as i64)
                + Duration::milliseconds(local.timestamp_subsec_millis().min(999) as i64);
            let start = (local - into).timestamp_millis();
            return (start, start + 3_600_000);
        }
        Window::Day => (date, date.checked_add_days(Days::new(1))),
        Window::Week => {
            let d = date.week(chrono::Weekday::Mon).first_day();
            (d, d.checked_add_days(Days::new(7)))
        }
        Window::Month => {
            let d = date.with_day(1).unwrap_or(date);
            (d, d.checked_add_months(Months::new(1)))
        }
    };
    (midnight(a, tz), b.map_or(i64::MAX, |b| midnight(b, tz)))
}

/// First instant of a local date, even where midnight is skipped by DST.
fn midnight(d: NaiveDate, tz: Tz) -> i64 {
    let mut t = NaiveDateTime::new(d, NaiveTime::MIN);
    for _ in 0..8 {
        if let Some(x) = tz.from_local_datetime(&t).earliest() {
            return x.timestamp_millis();
        }
        t += Duration::minutes(30);
    }
    t.and_utc().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
    }

    #[test]
    fn respects_timezone() {
        let tz: Tz = "Asia/Jakarta".parse().unwrap();
        // 18:00 UTC is already the next day in Jakarta (+07:00).
        let (a, b) = window_bounds(Window::Day, at("2026-01-31T18:00:00Z"), tz);
        assert_eq!((a, b), (at("2026-02-01T00:00:00+07:00"), at("2026-02-02T00:00:00+07:00")));
        let (a, b) = window_bounds(Window::Month, at("2026-01-31T18:00:00Z"), tz);
        assert_eq!((a, b), (at("2026-02-01T00:00:00+07:00"), at("2026-03-01T00:00:00+07:00")));
        let (a, _) = window_bounds(Window::Week, at("2026-12-30T00:00:00Z"), tz);
        assert_eq!(a, at("2026-12-28T00:00:00+07:00"));
    }

    #[test]
    fn handles_dst() {
        let tz: Tz = "America/New_York".parse().unwrap();
        let (a, b) = window_bounds(Window::Day, at("2026-03-08T12:00:00Z"), tz);
        assert_eq!(b - a, 23 * 3_600_000);
        // Midnight does not exist on this date in Beirut.
        let tz: Tz = "Asia/Beirut".parse().unwrap();
        let (a, b) = window_bounds(Window::Day, at("2026-03-29T12:00:00Z"), tz);
        assert!(a < at("2026-03-29T12:00:00Z") && b > a);
    }
}
