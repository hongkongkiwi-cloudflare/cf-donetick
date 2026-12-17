use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FrequencyMetadata {
    #[serde(default)]
    pub days: Option<Vec<String>>,
    #[serde(default)]
    pub months: Option<Vec<String>>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub time: String,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub week_pattern: Option<String>,
    #[serde(default)]
    pub week_numbers: Option<Vec<i64>>,
    #[serde(default)]
    pub occurrences: Option<Vec<i64>>,
    #[serde(default)]
    pub schedule_bounds: Option<ScheduleBounds>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScheduleBounds {
    #[serde(default)]
    pub active_period: Option<ActivePeriod>,
    #[serde(default)]
    pub stop_repeating: Option<StopRepeating>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ActivePeriod {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub end: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StopRepeating {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub completion_limit: Option<i64>,
}

fn tz_of(meta: Option<&FrequencyMetadata>) -> Tz {
    meta.map(|m| m.timezone.as_str())
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<Tz>().ok())
        .unwrap_or(chrono_tz::UTC)
}

fn last_day_of_month(year: i32, month: u32) -> u32 {
    let first_next = if month == 12 {
        chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    first_next.and_then(|d| d.pred_opt()).map(|d| d.day()).unwrap_or(28)
}

fn add_months<Tz2: TimeZone>(dt: &DateTime<Tz2>, months: i32) -> DateTime<Tz2> {
    let total = dt.year() * 12 + (dt.month() as i32 - 1) + months;
    let year = total.div_euclid(12);
    let month = (total.rem_euclid(12) + 1) as u32;
    let day = dt.day().min(last_day_of_month(year, month));
    dt.with_day(day)
        .and_then(|d| d.with_year(year))
        .and_then(|d| d.with_month(month))
        .unwrap_or_else(|| dt.clone())
}

fn add_years<Tz2: TimeZone>(dt: &DateTime<Tz2>, years: i32) -> DateTime<Tz2> {
    add_months(dt, years * 12)
}

fn weekday_name(d: &DateTime<Tz>) -> String {
    match d.weekday() {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
    .to_string()
}

fn month_name(m: u32) -> &'static str {
    match m {
        1 => "january", 2 => "february", 3 => "march", 4 => "april",
        5 => "may", 6 => "june", 7 => "july", 8 => "august",
        9 => "september", 10 => "october", 11 => "november",
        _ => "december",
    }
}

fn occurrence_in_month(d: &DateTime<Tz>, weekday: Weekday) -> i64 {
    let mut count = 0;
    for day in 1..=d.day() {
        if let Some(nd) = d.with_day(day) {
            if nd.weekday() == weekday {
                count += 1;
            }
        }
    }
    count
}

fn is_last_in_month(d: &DateTime<Tz>, _weekday: Weekday) -> bool {
    let next_week = *d + Duration::days(7);
    next_week.month() != d.month()
}

fn quarter_of(month: u32) -> u32 {
    (month - 1) / 3 + 1
}

fn quarter_start_month(month: u32) -> u32 {
    (quarter_of(month) - 1) * 3 + 1
}

fn is_last_in_quarter(d: &DateTime<Tz>, weekday: Weekday) -> bool {
    let next_week = *d + Duration::days(7);
    if quarter_of(next_week.month()) != quarter_of(d.month()) || next_week.year() != d.year() {
        return true;
    }
    // next week is in the same quarter
    let _ = weekday;
    false
}

fn get_occurrences(meta: &FrequencyMetadata) -> Vec<String> {
    if let Some(occs) = &meta.occurrences {
        if !occs.is_empty() {
            return occs
                .iter()
                .map(|n| if *n == -1 { "last".to_string() } else { n.to_string() })
                .collect();
        }
    }
    if let Some(wn) = &meta.week_numbers {
        if !wn.is_empty() {
            return wn.iter().map(|n| n.to_string()).collect();
        }
    }
    Vec::new()
}

fn find_next_occurrence(
    base: DateTime<Tz>,
    days: &[String],
    occurrences: &[String],
    is_monthly: bool,
) -> Option<DateTime<Tz>> {
    let wanted: Vec<String> = days.iter().map(|d| d.to_lowercase()).collect();
    let mut current = base.date_naive();
    for _ in 0..=400 {
        let dt = current.and_hms_opt(base.hour(), base.minute(), base.second())?;
        let aware: DateTime<Tz> = tz_choose(&base, dt)?;
        if wanted.iter().any(|d| d == &weekday_name(&aware)) {
            let occ = occurrence_in_month(&aware, aware.weekday());
            let occ_str = occ.to_string();
            let is_last = is_last_in_month(&aware, aware.weekday());
            if is_monthly {
                if occurrences.iter().any(|o| o == &occ_str || (o == "last" && is_last)) {
                    return Some(aware);
                }
            } else {
                let occ = occurrence_in_quarter(&aware, aware.weekday());
                let occ_str = occ.to_string();
                let is_last = is_last_in_quarter(&aware, aware.weekday());
                if occurrences.iter().any(|o| o == &occ_str || (o == "last" && is_last)) {
                    return Some(aware);
                }
            }
        }
        current = current.succ_opt()?;
    }
    None
}

fn occurrence_in_quarter(d: &DateTime<Tz>, weekday: Weekday) -> i64 {
    let start_month = quarter_start_month(d.month());
    let mut count = 0;
    let year = d.year();
    let Some(mut date) = chrono::NaiveDate::from_ymd_opt(year, start_month, 1) else {
        return 0;
    };
    let end = d.date_naive();
    while date <= end {
        if date.weekday() == weekday {
            count += 1;
        }
        match date.succ_opt() {
            Some(next) => date = next,
            None => break,
        }
    }
    count
}

use std::str::FromStr;
fn tz_choose(base: &DateTime<Tz>, naive: chrono::NaiveDateTime) -> Option<DateTime<Tz>> {
    // Retain the timezone offset of the base instant via the tz name.
    let tz: Tz = base.timezone();
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(d) => Some(d),
        chrono::LocalResult::Ambiguous(d, _) => Some(d),
        chrono::LocalResult::None => {
            // DST gap: move forward one hour.
            tz.from_local_datetime(&(naive + Duration::hours(1))).single()
        }
    }
}

fn parse_meta_time(meta: &FrequencyMetadata) -> Option<chrono::DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&meta.time).ok().map(|d| d.with_timezone(&Utc))
}

fn civil_day(d: &DateTime<Tz>) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn day_matches_stop(candidate: &DateTime<Tz>, stop_date: &str) -> bool {
    // stop_date is YYYY-MM-DD; compare lexicographically as civil dates.
    civil_day(candidate) > stop_date.to_string()
}

fn in_active_period(candidate: &DateTime<Tz>, period: &ActivePeriod) -> (bool, Option<DateTime<Tz>>) {
    match period.kind.as_str() {
        "always" | "" => (true, None),
        "starts" => {
            if period.start.is_empty() || civil_day(candidate) >= period.start {
                (true, None)
            } else {
                (false, None)
            }
        }
        "seasonal" => {
            // MM-DD windows, possibly wrapping the year boundary.
            let md = format!("{:02}-{:02}", candidate.month(), candidate.day());
            let start = period.start.strip_prefix("0000-").unwrap_or(&period.start);
            let end = period.end.strip_prefix("0000-").unwrap_or(&period.end);
            let inside = if start <= end {
                md.as_str() >= start && md.as_str() <= end
            } else {
                md.as_str() >= start || md.as_str() <= end
            };
            (inside, None)
        }
        _ => (true, None),
    }
}

/// Compute the next due date for a chore from the given completion date.
/// Mirrors `internal/chore/scheduler.go`.
pub fn next_due_date(
    frequency_type: &str,
    frequency: i64,
    meta: Option<&FrequencyMetadata>,
    current_next: Option<DateTime<Utc>>,
    is_rolling: bool,
    completed: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let raw = raw_next_due_date(frequency_type, frequency, meta, current_next, is_rolling, completed)?;
    apply_bounds(frequency_type, frequency, meta, raw)
}

pub fn raw_next_due_date(
    frequency_type: &str,
    frequency: i64,
    meta: Option<&FrequencyMetadata>,
    current_next: Option<DateTime<Utc>>,
    is_rolling: bool,
    completed: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match frequency_type {
        "once" | "no_repeat" | "trigger" | "always" => return None,
        _ => {}
    }
    let tz = tz_of(meta);
    let mut base = current_next.unwrap_or(completed).with_timezone(&tz);
    if is_rolling {
        base = completed.with_timezone(&tz);
    }

    let tref = meta.and_then(parse_meta_time);
    if let Some(t) = tref {
        if matches!(frequency_type, "day_of_the_month" | "days_of_the_week" | "interval") {
            let local = t.with_timezone(&tz);
            let naive = chrono::NaiveDate::from_ymd_opt(base.year(), base.month(), base.day())?
                .and_hms_opt(local.hour(), local.minute(), local.second())?;
            if let Some(dt) = tz_choose(&base, naive) {
                base = dt;
            }
        }
    }

    let result: DateTime<Tz> = match frequency_type {
        "daily" => base + Duration::days(1),
        "weekly" => base + Duration::days(7),
        "monthly" => add_months(&base, 1),
        "yearly" => add_years(&base, 1),
        "adaptive" => {
            let prev = current_next?;
            let diff = completed.signed_duration_since(prev);
            let dt = completed.with_timezone(&tz) + diff;
            return Some(dt.with_timezone(&Utc));
        }
        "interval" => {
            let m = meta?;
            match m.unit.as_deref().unwrap_or("days") {
                "hours" => base + Duration::hours(frequency),
                "days" => base + Duration::days(frequency),
                "weeks" => base + Duration::days(frequency * 7),
                "months" => add_months(&base, frequency as i32),
                "years" => add_years(&base, frequency as i32),
                _ => return None,
            }
        }
        "days_of_the_week" => {
            let m = meta?;
            let days = m.days.clone().unwrap_or_default();
            if days.is_empty() {
                return None;
            }
            let pattern = m.week_pattern.clone().unwrap_or_default();
            if pattern.is_empty() || pattern == "every_week" {
                for i in 1..=7 {
                    let candidate = base + Duration::days(i);
                    let name = weekday_name(&candidate);
                    if days.iter().any(|d| d.to_lowercase() == name) {
                        return Some(candidate.with_timezone(&Utc));
                    }
                }
                return None;
            }
            let occurrences = get_occurrences(m);
            if occurrences.is_empty() {
                return None;
            }
            let next = if pattern == "week_of_month" {
                find_next_occurrence(base, &days, &occurrences, true)
            } else if pattern == "week_of_quarter" {
                find_next_occurrence(base, &days, &occurrences, false)
            } else {
                None
            }?;
            return Some(next.with_timezone(&Utc));
        }
        "day_of_the_month" => {
            let m = meta?;
            if let Some(prev) = current_next {
                if is_rolling {
                    let second_after = prev.with_timezone(&tz) + Duration::seconds(1);
                    if completed < second_after.with_timezone(&Utc) {
                        base = second_after;
                    }
                }
            }
            let months = m.months.clone().unwrap_or_default();
            if months.is_empty() || frequency < 1 || frequency > 31 {
                return None;
            }
            let current_month = base.month();
            let start_from = if current_next.is_some()
                && base.month() == current_next?.with_timezone(&tz).month()
            {
                1
            } else {
                0
            };
            for i in start_from..(12 + start_from) {
                let shifted = add_months(&base, i as i32);
                let year = shifted.year();
                let month = shifted.month();
                let target_day = (frequency as u32).min(last_day_of_month(year, month));
                let naive = chrono::NaiveDate::from_ymd_opt(year, month, target_day)?
                    .and_hms_opt(shifted.hour(), shifted.minute(), 0)?;
                let candidate = tz_choose(&base, naive)?;
                let name = month_name(month);
                if months.iter().any(|mm| mm.to_lowercase() == name) {
                    return Some(candidate.with_timezone(&Utc));
                }
            }
            return None;
        }
        _ => return None,
    };
    Some(result.with_timezone(&Utc))
}

fn apply_bounds(
    frequency_type: &str,
    frequency: i64,
    meta: Option<&FrequencyMetadata>,
    next: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let Some(bounds) = meta.and_then(|m| m.schedule_bounds.as_ref()) else {
        return Some(next);
    };
    let tz = tz_of(meta);
    let has_stop = bounds
        .stop_repeating
        .as_ref()
        .and_then(|s| if s.kind == "date" && !s.date.is_empty() { Some(s.date.clone()) } else { None });

    if frequency_type == "adaptive" {
        if let Some(stop) = &has_stop {
            if day_matches_stop(&next.with_timezone(&tz), stop) {
                return None;
            }
        }
        return Some(next);
    }

    let mut candidate = next;
    let horizon = next + Duration::days(3660);
    for _ in 0..10000 {
        let local = candidate.with_timezone(&tz);
        if let Some(stop) = &has_stop {
            // Once the stop date has passed there is no next due date.
            if day_matches_stop(&local, stop) {
                return None;
            }
        }
        let inside = bounds
            .active_period
            .as_ref()
            .map(|p| in_active_period(&local, p).0)
            .unwrap_or(true);
        if inside {
            return Some(candidate);
        }
        let Some(advanced) = raw_next_due_date(frequency_type, frequency, meta, Some(candidate), false, candidate) else {
            return Some(next);
        };
        if advanced <= candidate || advanced > horizon {
            return Some(next);
        }
        candidate = advanced;
    }
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    fn meta(unit: Option<&str>) -> FrequencyMetadata {
        FrequencyMetadata {
            unit: unit.map(|s| s.to_string()),
            timezone: "UTC".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn daily_and_weekly_use_current_next() {
        let done = utc(2026, 1, 1, 8);
        let next = utc(2026, 1, 1, 9);
        assert_eq!(next_due_date("daily", 1, None, Some(next), false, done), Some(utc(2026, 1, 2, 9)));
        assert_eq!(next_due_date("weekly", 1, None, Some(next), false, done), Some(utc(2026, 1, 8, 9)));
        assert_eq!(next_due_date("once", 1, None, Some(next), false, done), None);
    }

    #[test]
    fn rolling_uses_completion_time() {
        let done = utc(2026, 1, 5, 8);
        let next = utc(2026, 1, 1, 9);
        assert_eq!(next_due_date("daily", 1, None, Some(next), true, done), Some(utc(2026, 1, 6, 8)));
    }

    #[test]
    fn interval_adds_its_unit() {
        let done = utc(2026, 1, 1, 8);
        let next = utc(2026, 1, 1, 9);
        let m = meta(Some("days"));
        assert_eq!(next_due_date("interval", 3, Some(&m), Some(next), false, done), Some(utc(2026, 1, 4, 9)));
        let m = meta(Some("weeks"));
        assert_eq!(next_due_date("interval", 2, Some(&m), Some(next), false, done), Some(utc(2026, 1, 15, 9)));
        let m = meta(Some("hours"));
        assert_eq!(next_due_date("interval", 6, Some(&m), Some(next), false, done), Some(utc(2026, 1, 1, 15)));
    }

    #[test]
    fn monthly_clamps_to_last_day() {
        let done = utc(2026, 1, 31, 8);
        let next = utc(2026, 1, 31, 9);
        assert_eq!(next_due_date("monthly", 1, None, Some(next), false, done), Some(utc(2026, 2, 28, 9)));
    }

    #[test]
    fn stop_date_keeps_last_due() {
        let mut m = meta(Some("days"));
        m.schedule_bounds = Some(ScheduleBounds {
            active_period: None,
            stop_repeating: Some(StopRepeating {
                kind: "date".to_string(),
                date: "2026-01-02".to_string(),
                completion_limit: None,
            }),
        });
        let done = utc(2026, 1, 1, 8);
        let next = utc(2026, 1, 1, 9);
        // Jan 2 is on the stop date, so it is allowed. The next step is Jan 3.
        assert_eq!(next_due_date("daily", 1, Some(&m), Some(next), false, done), Some(utc(2026, 1, 2, 9)));
        let next = utc(2026, 1, 2, 9);
        // Passing the stop date clears the next due date.
        assert_eq!(next_due_date("daily", 1, Some(&m), Some(next), false, utc(2026, 1, 2, 8)), None);
    }
}
