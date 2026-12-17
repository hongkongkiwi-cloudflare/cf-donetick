//! Todoist-style helpers: Quick Add natural-language parsing and the filter
//! query language used by `/api/v1/chores/filter`.
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use serde_json::Value;

pub fn parse_tz(name: &str) -> Tz {
    name.parse::<Tz>().unwrap_or(chrono_tz::UTC)
}

pub fn local_today(tz: Tz) -> NaiveDate {
    Utc::now().with_timezone(&tz).date_naive()
}

pub fn start_of_day_utc(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let naive = date.and_time(NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

pub fn end_of_day_utc(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    start_of_day_utc(date + Duration::days(1), tz)
}

fn local_to_utc(date: NaiveDate, time: NaiveTime, tz: Tz) -> DateTime<Utc> {
    let naive = date.and_time(time);
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

fn weekday_from_name(s: &str) -> Option<Weekday> {
    match s.to_ascii_lowercase().trim_end_matches(',') {
        "mon" | "monday" => Some(Weekday::Mon),
        "tue" | "tues" | "tuesday" => Some(Weekday::Tue),
        "wed" | "wednesday" => Some(Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" => Some(Weekday::Thu),
        "fri" | "friday" => Some(Weekday::Fri),
        "sat" | "saturday" => Some(Weekday::Sat),
        "sun" | "sunday" => Some(Weekday::Sun),
        _ => None,
    }
}

fn next_weekday(from: NaiveDate, target: Weekday) -> NaiveDate {
    let cur = from.weekday().num_days_from_monday() as i64;
    let want = target.num_days_from_monday() as i64;
    let mut diff = (want - cur + 7) % 7;
    if diff == 0 {
        diff = 7;
    }
    from + Duration::days(diff)
}

fn parse_time_token(s: &str) -> Option<NaiveTime> {
    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "noon" => return NaiveTime::from_hms_opt(12, 0, 0),
        "midnight" => return NaiveTime::from_hms_opt(0, 0, 0),
        "morning" => return NaiveTime::from_hms_opt(9, 0, 0),
        "afternoon" => return NaiveTime::from_hms_opt(14, 0, 0),
        "evening" => return NaiveTime::from_hms_opt(19, 0, 0),
        _ => {}
    }
    let (hm, pm) = if let Some(rest) = lower.strip_suffix("pm") {
        (rest, Some(true))
    } else if let Some(rest) = lower.strip_suffix("am") {
        (rest, Some(false))
    } else {
        (lower.as_str(), None)
    };
    let (h_str, m_str) = match hm.split_once(':') {
        Some((h, m)) => (h, Some(m)),
        None => (hm, None),
    };
    let mut h: u32 = h_str.parse().ok()?;
    let m: u32 = match m_str {
        Some(ms) => ms.parse().ok()?,
        None => 0,
    };
    if h > 23 || m > 59 {
        return None;
    }
    if let Some(is_pm) = pm {
        if h == 0 || h > 12 {
            return None;
        }
        if is_pm && h < 12 {
            h += 12;
        } else if !is_pm && h == 12 {
            h = 0;
        }
    }
    NaiveTime::from_hms_opt(h, m, 0)
}

/// Parse `YYYY-MM-DD` or `MM/DD/YYYY`.
fn parse_date_token(s: &str) -> Option<NaiveDate> {
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d);
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%m/%d/%Y") {
        return Some(d);
    }
    None
}

#[derive(Debug, Default)]
pub struct ParsedQuickAdd {
    pub name: String,
    pub due: Option<DateTime<Utc>>,
    pub priority: Option<i64>,
    pub labels: Vec<String>,
    pub project: Option<String>,
    pub reminder_minutes: Option<i64>,
    pub frequency_type: Option<String>,
    pub frequency: Option<i64>,
    pub frequency_unit: Option<String>,
}

fn priority_from_token(tok: &str) -> Option<i64> {
    let lower = tok.to_ascii_lowercase();
    let n = if let Some(rest) = lower.strip_prefix("p") {
        rest
    } else if let Some(rest) = lower.strip_prefix('!') {
        rest
    } else {
        return None;
    };
    match n {
        "1" => Some(4),
        "2" => Some(3),
        "3" => Some(2),
        "4" => Some(1),
        _ => None,
    }
}

/// Parse Todoist-style quick add text. Examples:
/// `Buy milk tomorrow @shopping #Errands p1 at 9am`
/// `Call mom next monday`, `Pay rent in 3 days`, `Review doc 2026-01-05`.
pub fn quick_add_parse(text: &str, user_tz: Tz) -> ParsedQuickAdd {
    let mut out = ParsedQuickAdd::default();
    let mut date: Option<NaiveDate> = None;
    let mut time: Option<NaiveTime> = None;
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut rest: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let raw = tokens[i];
        let tok = raw.trim_matches(|c: char| c == ',' || c == ';');
        let lower = tok.to_ascii_lowercase();

        if let Some(label) = tok.strip_prefix('@') {
            if !label.is_empty() {
                out.labels.push(label.to_string());
                i += 1;
                continue;
            }
        }
        if let Some(project) = tok.strip_prefix('#') {
            if !project.is_empty() {
                out.project = Some(project.to_string());
                i += 1;
                continue;
            }
        }
        if let Some(p) = priority_from_token(tok) {
            out.priority = Some(p);
            i += 1;
            continue;
        }
        // Reminders: ~30m, ~2h, ~1d
        if let Some(rem) = tok.strip_prefix('~') {
            if let Some(mins) = parse_relative_minutes(rem) {
                out.reminder_minutes = Some(mins);
                i += 1;
                continue;
            }
        }
        if let Some(d) = parse_date_token(tok) {
            date = Some(d);
            i += 1;
            continue;
        }
        // Recurrence: "every day", "every 2 weeks", "daily", "weekly".
        if lower == "every" && i + 1 < tokens.len() {
            let mut n: i64 = 1;
            let mut unit_idx = i + 1;
            if let Ok(parsed_n) = tokens[i + 1].parse::<i64>() {
                if parsed_n > 1 && i + 2 < tokens.len() {
                    n = parsed_n;
                    unit_idx = i + 2;
                }
            }
            let unit_raw = tokens[unit_idx].to_ascii_lowercase();
            let unit = unit_raw.trim_end_matches('s');
            let (ftype, plural) = match unit {
                "day" => ("daily", "days"),
                "week" => ("weekly", "weeks"),
                "month" => ("monthly", "months"),
                "year" => ("yearly", "years"),
                _ => ("", ""),
            };
            if !ftype.is_empty() {
                if n == 1 {
                    out.frequency_type = Some(ftype.to_string());
                    out.frequency = Some(1);
                } else {
                    out.frequency_type = Some("interval".to_string());
                    out.frequency = Some(n);
                    out.frequency_unit = Some(plural.to_string());
                }
                i = unit_idx + 1;
                continue;
            }
        }
        match lower.as_str() {
            "daily" => {
                out.frequency_type = Some("daily".to_string());
                out.frequency = Some(1);
                i += 1;
                continue;
            }
            "weekly" => {
                out.frequency_type = Some("weekly".to_string());
                out.frequency = Some(1);
                i += 1;
                continue;
            }
            "monthly" => {
                out.frequency_type = Some("monthly".to_string());
                out.frequency = Some(1);
                i += 1;
                continue;
            }
            "yearly" => {
                out.frequency_type = Some("yearly".to_string());
                out.frequency = Some(1);
                i += 1;
                continue;
            }
            "today" | "tod" => {
                date = Some(local_today(user_tz));
                i += 1;
                continue;
            }
            "tomorrow" | "tmr" | "tom" => {
                date = Some(local_today(user_tz) + Duration::days(1));
                i += 1;
                continue;
            }
            "yesterday" => {
                i += 1;
                continue;
            }
            "next" if i + 1 < tokens.len() => {
                let next = tokens[i + 1].to_ascii_lowercase();
                if next == "week" {
                    date = Some(local_today(user_tz) + Duration::days(7));
                    i += 2;
                    continue;
                }
                if next == "month" {
                    date = Some(local_today(user_tz) + Duration::days(30));
                    i += 2;
                    continue;
                }
                if let Some(wd) = weekday_from_name(&next) {
                    date = Some(next_weekday(local_today(user_tz), wd));
                    i += 2;
                    continue;
                }
            }
            "at" if i + 1 < tokens.len() => {
                if let Some(t) = parse_time_token(tokens[i + 1]) {
                    time = Some(t);
                    i += 2;
                    continue;
                }
            }
            "in" if i + 2 < tokens.len() => {
                if let Ok(n) = tokens[i + 1].parse::<i64>() {
                    let unit = tokens[i + 2].to_ascii_lowercase();
                    let unit = unit.trim_end_matches('s');
                    let days = match unit {
                        "day" => Some(n),
                        "week" => Some(n * 7),
                        "month" => Some(n * 30),
                        "year" => Some(n * 365),
                        _ => None,
                    };
                    if let Some(d) = days {
                        date = Some(local_today(user_tz) + Duration::days(d));
                        i += 3;
                        continue;
                    }
                }
            }
            _ => {}
        }
        if let Some(wd) = weekday_from_name(&lower) {
            if date.is_none() {
                date = Some(next_weekday(local_today(user_tz), wd));
                i += 1;
                continue;
            }
        }
        if let Some(t) = parse_time_token(&lower) {
            // Only treat a bare numeric token as a time if it has am/pm or a colon.
            let looks_like_time = lower.contains("pm")
                || lower.contains("am")
                || lower.contains(':')
                || matches!(lower.as_str(), "noon" | "midnight" | "morning" | "afternoon" | "evening");
            if looks_like_time && time.is_none() {
                time = Some(t);
                i += 1;
                continue;
            }
        }
        rest.push(raw);
        i += 1;
    }

    out.name = rest.join(" ").trim().to_string();
    if let Some(d) = date {
        let t = time.unwrap_or_else(|| NaiveTime::from_hms_opt(9, 0, 0).unwrap());
        out.due = Some(local_to_utc(d, t, user_tz));
    } else if let Some(t) = time {
        out.due = Some(local_to_utc(local_today(user_tz), t, user_tz));
    }
    out
}

fn parse_relative_minutes(s: &str) -> Option<i64> {
    let lower = s.to_ascii_lowercase();
    let (num, unit) = if let Some(n) = lower.strip_suffix("min") {
        (n, "min")
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, "min")
    } else if let Some(n) = lower.strip_suffix('h') {
        (n, "hour")
    } else if let Some(n) = lower.strip_suffix('d') {
        (n, "day")
    } else {
        return None;
    };
    let n: i64 = num.parse().ok()?;
    let mult = match unit {
        "min" => 1,
        "hour" => 60,
        "day" => 1440,
        _ => return None,
    };
    Some(n * mult)
}

/// Does a chore match the Todoist-style filter query?
/// Supported terms: `today`, `tomorrow`, `overdue`, `no date`, `@label`,
/// `#project`, `p1`..`p4`, `search:word`, and plain words (name/description
/// contains). Terms joined by whitespace are AND; `|` is OR.
#[allow(clippy::too_many_arguments)]
pub fn query_matches(
    query: &str,
    name: &str,
    description: &str,
    priority: i64,
    due: Option<DateTime<Utc>>,
    labels: &[String],
    project_name: Option<&str>,
    user_tz: Tz,
) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    // Split on `|` for OR groups; whitespace inside a group is AND.
    let today = local_today(user_tz);
    let start_today = start_of_day_utc(today, user_tz);
    let end_today = end_of_day_utc(today, user_tz);
    let start_tomorrow = end_today;
    let end_tomorrow = end_of_day_utc(today + Duration::days(1), user_tz);
    for group in query.split('|') {
        let normalized = group.to_ascii_lowercase().replace("no date", "nodate");
        let terms: Vec<&str> = normalized.split_whitespace().collect();
        let mut ok = true;
        for term in terms {
            let matched = match term {
                "&" => true,
                "today" => due.map(|d| d >= start_today && d < end_today).unwrap_or(false),
                "tomorrow" => due.map(|d| d >= start_tomorrow && d < end_tomorrow).unwrap_or(false),
                "overdue" => due.map(|d| d < start_today).unwrap_or(false),
                "no_date" | "nodate" => due.is_none(),
                _ => {
                    if let Some(label) = term.strip_prefix('@') {
                        labels.iter().any(|l| l.eq_ignore_ascii_case(label))
                    } else if let Some(project) = term.strip_prefix('#') {
                        project_name
                            .map(|p| p.eq_ignore_ascii_case(project))
                            .unwrap_or(false)
                    } else if let Some(p) = priority_from_token(term) {
                        priority == p
                    } else if let Some(search) = term.strip_prefix("search:") {
                        name.to_ascii_lowercase().contains(search)
                            || description.to_ascii_lowercase().contains(search)
                    } else {
                        let l = term.trim_matches('"');
                        name.to_ascii_lowercase().contains(l)
                            || description.to_ascii_lowercase().contains(l)
                    }
                }
            };
            if !matched {
                ok = false;
                break;
            }
        }
        if ok {
            return true;
        }
    }
    false
}

/// Transfer a JSON due-date value into a DateTime.
pub fn due_of(chore: &Value) -> Option<DateTime<Utc>> {
    chore
        .get("next_due_date")
        .and_then(|v| v.as_str())
        .and_then(crate::db::parse_iso)
}

/// Helper used by view endpoints: due on a given local date.
pub fn due_on_date(chore: &Value, date: NaiveDate, tz: Tz) -> bool {
    let Some(d) = due_of(chore) else { return false };
    d >= start_of_day_utc(date, tz) && d < end_of_day_utc(date, tz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_add_parses_fields_and_due() {
        let tz: Tz = "UTC".parse().unwrap();
        let p = quick_add_parse("Buy milk tomorrow @shopping #Errands p1 at 9am", tz);
        assert_eq!(p.name, "Buy milk");
        assert_eq!(p.labels, vec!["shopping"]);
        assert_eq!(p.project.as_deref(), Some("Errands"));
        assert_eq!(p.priority, Some(4));
        let due = p.due.unwrap();
        let local = due.with_timezone(&tz);
        assert_eq!(local.time(), NaiveTime::from_hms_opt(9, 0, 0).unwrap());
        assert_eq!(local.date_naive(), local_today(tz) + Duration::days(1));
    }

    #[test]
    fn quick_add_relative_date_and_reminder() {
        let tz: Tz = "UTC".parse().unwrap();
        let p = quick_add_parse("Pay rent in 3 days ~30m", tz);
        assert_eq!(p.name, "Pay rent");
        assert_eq!(p.reminder_minutes, Some(30));
        let local = p.due.unwrap().with_timezone(&tz);
        assert_eq!(local.date_naive(), local_today(tz) + Duration::days(3));
    }

    #[test]
    fn quick_add_iso_date_and_next_weekday() {
        let tz: Tz = "UTC".parse().unwrap();
        let p = quick_add_parse("Review doc 2026-01-05", tz);
        assert_eq!(p.name, "Review doc");
        let local = p.due.unwrap().with_timezone(&tz);
        assert_eq!(local.date_naive(), NaiveDate::from_ymd_opt(2026, 1, 5).unwrap());

        let p = quick_add_parse("Call mom next monday", tz);
        assert_eq!(p.name, "Call mom");
        let due = p.due.unwrap().with_timezone(&tz).date_naive();
        assert_eq!(due.weekday(), Weekday::Mon);
        assert!(due > local_today(tz));
    }

    #[test]
    fn filter_matches_dates_and_fields() {
        let tz: Tz = "UTC".parse().unwrap();
        let today = local_today(tz);
        let yesterday = start_of_day_utc(today - Duration::days(1), tz) + Duration::hours(12);
        let later_today = start_of_day_utc(today, tz) + Duration::hours(12);
        let tomorrow = start_of_day_utc(today + Duration::days(1), tz) + Duration::hours(12);
        let labels = vec!["bills".to_string()];

        assert!(query_matches("today", "Pay rent", "", 4, Some(later_today), &labels, Some("Work"), tz));
        assert!(!query_matches("today", "Pay rent", "", 4, Some(yesterday), &labels, Some("Work"), tz));
        assert!(query_matches("tomorrow", "Pay rent", "", 4, Some(tomorrow), &labels, Some("Work"), tz));
        assert!(!query_matches("tomorrow", "Pay rent", "", 4, Some(later_today), &labels, Some("Work"), tz));
        assert!(query_matches("overdue", "Pay rent", "", 4, Some(yesterday), &labels, Some("Work"), tz));
        assert!(query_matches("no date", "Pay rent", "", 4, None, &labels, Some("Work"), tz));
        assert!(!query_matches("no date", "Pay rent", "", 4, Some(tomorrow), &labels, Some("Work"), tz));
        assert!(query_matches("@bills & p1 & #work", "Pay rent", "", 4, Some(tomorrow), &labels, Some("Work"), tz));
        assert!(!query_matches("@bills & p2", "Pay rent", "", 4, Some(tomorrow), &labels, Some("Work"), tz));
        assert!(query_matches("search:rent | today", "Pay rent", "", 1, Some(tomorrow), &labels, Some("Work"), tz));
        assert!(query_matches("", "Pay rent", "", 1, None, &labels, None, tz));
    }

    #[test]
    fn quick_add_parses_recurrence() {
        let tz: Tz = "UTC".parse().unwrap();
        let p = quick_add_parse("Water plants every day", tz);
        assert_eq!(p.name, "Water plants");
        assert_eq!(p.frequency_type.as_deref(), Some("daily"));
        assert_eq!(p.frequency, Some(1));

        let p = quick_add_parse("Clean filters every 3 weeks", tz);
        assert_eq!(p.name, "Clean filters");
        assert_eq!(p.frequency_type.as_deref(), Some("interval"));
        assert_eq!(p.frequency, Some(3));
        assert_eq!(p.frequency_unit.as_deref(), Some("weeks"));

        let p = quick_add_parse("Pay rent monthly", tz);
        assert_eq!(p.name, "Pay rent");
        assert_eq!(p.frequency_type.as_deref(), Some("monthly"));
    }
}

#[allow(dead_code)]
fn _unused(_: NaiveDateTime) {}
