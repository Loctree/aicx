use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) fn retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let now = SystemTime::now();
    let seconds = http_date(value, now)?;
    if seconds < 0 {
        return Some(Duration::ZERO);
    }
    let date = UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))?;
    Some(date.duration_since(now).unwrap_or_default())
}

// HTTP-date allows IMF-fixdate and both obsolete wire forms. Keep this
// parser separate so an unrecognized header simply uses ordinary backoff.
fn http_date(value: &str, now: SystemTime) -> Option<i64> {
    let parts: Vec<_> = value.split_ascii_whitespace().collect();
    let (year, month, day, time) = match parts.as_slice() {
        [weekday, day, month, year, time, "GMT"] if weekday.ends_with(',') => {
            (year.parse().ok()?, *month, *day, *time)
        }
        [weekday, date, time, "GMT"] if weekday.ends_with(',') => {
            let (day, rest) = date.split_once('-')?;
            let (month, year) = rest.split_once('-')?;
            let short: i64 = year.parse().ok()?;
            if year.len() != 2 || !(0..100).contains(&short) {
                return None;
            }
            let days = now.duration_since(UNIX_EPOCH).ok()?.as_secs() / 86_400;
            let mut year = 1970 + (days / 365) as i64;
            while days_from_epoch(year, 1, 1) > days as i64 {
                year -= 1;
            }
            let prefix = (year + 50).div_euclid(100) * 100;
            let guessed = prefix + short;
            (
                if guessed > year + 50 {
                    guessed - 100
                } else {
                    guessed
                },
                month,
                day,
                *time,
            )
        }
        [_, month, day, time, year] => (year.parse().ok()?, *month, *day, *time),
        _ => return None,
    };
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| *name == month)? as i64
        + 1;
    let day: i64 = day.parse().ok()?;
    let (hour, time) = time.split_once(':')?;
    let (minute, second) = time.split_once(':')?;
    let (hour, minute, second): (i64, i64, i64) = (
        hour.parse().ok()?,
        minute.parse().ok()?,
        second.parse().ok()?,
    );
    if !(0..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_epoch(year, month, day);
    if days >= days_from_epoch(year + i64::from(month == 12), month % 12 + 1, 1) {
        return None;
    }
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_from_epoch(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month < 3);
    let era = year.div_euclid(400);
    let year_in_era = year.rem_euclid(400);
    let march_month = (month + 9) % 12;
    let day_in_year = (153 * march_month + 2) / 5 + day - 1;
    era * 146_097 + year_in_era * 365 + year_in_era / 4 - year_in_era / 100 + day_in_year - 719_468
}
