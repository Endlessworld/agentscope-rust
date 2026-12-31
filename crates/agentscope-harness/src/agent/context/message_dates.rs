//! Shared calendar-date resolution, formatting and timestamp parsing for harness context,
//! mirroring `io.agentscope.harness.agent.context.MessageDates`.

use agentscope_core::agent::RuntimeContext;
use agentscope_core::message::{Msg, MsgRole};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime};
use serde_json::Value;

use crate::agent::memory::compaction::SUMMARY_MSG_NAME;

/// Runtime-context key holding the calendar date frozen at turn start.
pub const TURN_DATE_CONTEXT_KEY: &str = "agentscope.harness.turn_date";

/// Summary metadata key storing the earliest covered calendar date (`yyyy-MM-dd`).
pub const METADATA_COVERED_DATE_START: &str = "agentscope.compaction.covered_date_start";

/// Summary metadata key storing the latest covered calendar date (`yyyy-MM-dd`).
pub const METADATA_COVERED_DATE_END: &str = "agentscope.compaction.covered_date_end";

const ENGLISH_WEEKDAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// Inclusive calendar-date span covered by a summary message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateRange {
    pub start: NaiveDate,
    pub end: NaiveDate,
}

impl DateRange {
    pub fn new(start: NaiveDate, end: NaiveDate) -> Self {
        Self { start, end }
    }

    /// Whether this range spans a single calendar day.
    pub fn is_single_day(&self) -> bool {
        self.start == self.end
    }

    /// Formats this range in canonical English ISO form.
    pub fn format(&self) -> String {
        if self.is_single_day() {
            format_date(self.start)
        } else {
            format!("{} to {}", format_date(self.start), format_date(self.end))
        }
    }
}

/// Formats a calendar date as `yyyy-MM-dd (EEEE)` in English.
pub fn format_date(date: NaiveDate) -> String {
    use chrono::Datelike;
    let weekday = ENGLISH_WEEKDAYS[date.weekday().num_days_from_monday() as usize];
    format!(
        "{:04}-{:02}-{:02} ({})",
        date.year(),
        date.month(),
        date.day(),
        weekday
    )
}

/// Freezes the current calendar date on `ctx` once per agent turn.
pub fn freeze_turn_date(ctx: &mut RuntimeContext) -> NaiveDate {
    let today = Local::now().date_naive();
    ctx.set_extension(TURN_DATE_CONTEXT_KEY, today);
    today
}

/// Returns the frozen turn date on `ctx`, or today when none was frozen.
pub fn resolve_turn_date(ctx: &RuntimeContext) -> NaiveDate {
    ctx.extension::<NaiveDate>(TURN_DATE_CONTEXT_KEY)
        .map(|frozen| *frozen)
        .unwrap_or_else(|| Local::now().date_naive())
}

/// The local system zone as a fixed offset (the harness clock is the system clock).
fn system_zone() -> FixedOffset {
    *Local::now().offset()
}

/// Resolves a summary message's covered [`DateRange`], falling back to its timestamp.
pub fn resolve_summary_date_range(msg: &Msg, zone: Option<&FixedOffset>) -> Option<DateRange> {
    let start = parse_meta_date(msg, METADATA_COVERED_DATE_START, zone)
        .or_else(|| parse_meta_date(msg, METADATA_COVERED_DATE_END, zone));
    let end = parse_meta_date(msg, METADATA_COVERED_DATE_END, zone);
    let fallback = parse_date(&msg.timestamp, zone);
    let lo = start.or(end).or(fallback)?;
    Some(DateRange::new(lo, end.unwrap_or(lo)))
}

fn parse_meta_date(msg: &Msg, key: &str, zone: Option<&FixedOffset>) -> Option<NaiveDate> {
    match msg.metadata.get(key) {
        Some(Value::String(text)) => parse_date(text, zone),
        _ => None,
    }
}

/// Defensively parses canonical local (`yyyy-MM-dd HH:mm:ss[.SSS]`), ISO-8601
/// instant/offset/zoned (converted to `zone`), ISO local datetime, or ISO local date strings.
///
/// Returns `None` for blank or unparseable values.
pub fn parse_date(timestamp: &str, zone: Option<&FixedOffset>) -> Option<NaiveDate> {
    let s = timestamp.trim();
    if s.is_empty() {
        return None;
    }
    let zone = zone.copied().unwrap_or_else(system_zone);
    if s.len() >= 19 && s.as_bytes().get(10) == Some(&b' ') {
        if let Some(date) = parse_local_space_date(s) {
            return Some(date);
        }
        // Rust's `current_timestamp` appends the local offset after the space
        // (`yyyy-MM-dd HH:mm:ss.SSS+08:00`), which the Java-side local-space parser rejects.
        if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%:z") {
            return Some(dt.with_timezone(&zone).date_naive());
        }
    }
    if let Some(t) = s.find(['T', 't']).filter(|t| *t > 0) {
        let mut iso = s.to_string();
        if s.as_bytes()[t] == b't' {
            iso.replace_range(t..=t, "T");
        }
        if iso.ends_with('z') {
            let end = iso.len() - 1;
            iso.replace_range(end.., "Z");
        }
        // A bracketed region suffix (`[Asia/Shanghai]`) only qualifies an explicit offset.
        if iso.ends_with(']') {
            if let Some(bracket) = iso.find('[') {
                iso.truncate(bracket);
            }
        }
        let zoned = iso.ends_with('Z') || iso[t + 1..].contains('+') || iso[t + 1..].contains('-');
        if zoned {
            return DateTime::parse_from_rfc3339(&iso)
                .ok()
                .map(|dt| dt.with_timezone(&zone).date_naive());
        }
        return NaiveDateTime::parse_from_str(&iso, "%Y-%m-%dT%H:%M:%S%.f")
            .ok()
            .map(|dt| dt.date());
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

fn parse_local_space_date(s: &str) -> Option<NaiveDate> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(|dt| dt.date())
}

/// Whether `msg` is a genuine non-synthetic, non-summary USER message.
pub fn is_real_user_message(msg: &Msg) -> bool {
    if msg.role != MsgRole::User || msg.name.as_deref() == Some(SUMMARY_MSG_NAME) {
        return false;
    }
    let synthetic = |key: &str| msg.metadata.get(key).and_then(Value::as_bool) == Some(true);
    !synthetic(Msg::METADATA_SYNTHETIC) && !synthetic("synthetic")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    fn sh() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).unwrap()
    }

    #[test]
    fn parse_date_handles_canonical_iso_offset_zoned_and_invalid_inputs() {
        let _ = chrono::Weekday::Mon;
        assert_eq!(parse_date("   ", Some(&utc())), None);
        assert_eq!(parse_date("not-a-timestamp", Some(&utc())), None);
        assert_eq!(parse_date("2026-13-45 99:00:00", Some(&utc())), None);
        assert_eq!(parse_date("2026-02-29 01:02:03", Some(&utc())), None);
        assert_eq!(parse_date("2026-02-29 01:02:03.456", Some(&utc())), None);
        assert_eq!(parse_date("2026-04-31 09:00:00", Some(&utc())), None);
        assert_eq!(parse_date("2026-12-08 24:00:00", Some(&utc())), None);
        assert_eq!(parse_date("2026-02-29T01:02:03", Some(&utc())), None);
        assert_eq!(parse_date("2026-02-29T01:02:03.456", Some(&utc())), None);
        assert_eq!(parse_date("2026-02-29T01:02:03Z", Some(&utc())), None);
        assert_eq!(parse_date("2026-04-31T09:00:00", Some(&utc())), None);
        assert_eq!(parse_date("2026-04-31T09:00:00+08:00", Some(&utc())), None);
        assert_eq!(parse_date("2026-02-29", Some(&utc())), None);
        assert_eq!(parse_date("2026-04-31", Some(&utc())), None);
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        assert_eq!(
            parse_date("2024-02-29 01:02:03.456", Some(&utc())),
            Some(d(2024, 2, 29))
        );
        assert_eq!(
            parse_date("2024-02-29T01:02:03.456Z", Some(&utc())),
            Some(d(2024, 2, 29))
        );
        assert_eq!(
            parse_date("2026-12-08 09:15:30.123", Some(&sh())),
            Some(d(2026, 12, 8))
        );
        assert_eq!(
            parse_date("2026-12-08 09:15:30", Some(&utc())),
            Some(d(2026, 12, 8))
        );
        assert_eq!(
            parse_date("2026-04-11T23:00:00Z", Some(&sh())),
            Some(d(2026, 4, 12))
        );
        assert_eq!(
            parse_date("2026-04-11T23:00:00Z", Some(&utc())),
            Some(d(2026, 4, 11))
        );
        assert_eq!(
            parse_date("2026-04-11t23:00:00z", Some(&sh())),
            Some(d(2026, 4, 12))
        );
        assert_eq!(
            parse_date("2026-04-11T23:00:00-05:00", Some(&utc())),
            Some(d(2026, 4, 12))
        );
        assert_eq!(
            parse_date("2026-04-11T23:00:00+08:00", Some(&utc())),
            Some(d(2026, 4, 11))
        );
        assert_eq!(
            parse_date("2026-04-12T01:00:00+08:00[Asia/Shanghai]", Some(&utc())),
            Some(d(2026, 4, 11))
        );
        assert_eq!(
            parse_date("2026-12-08T14:20:00", Some(&utc())),
            Some(d(2026, 12, 8))
        );
        assert_eq!(parse_date("2026-12-08", Some(&utc())), Some(d(2026, 12, 8)));
        // The production timestamp carries a local offset after a space.
        assert_eq!(
            parse_date("2026-12-08 09:15:30.123+08:00", Some(&utc())),
            Some(d(2026, 12, 8))
        );
        assert_eq!(
            parse_date("2026-12-08 09:15:30.123+08:00", Some(&sh())),
            Some(d(2026, 12, 8))
        );
    }

    #[test]
    fn format_date_range_turn_date_freeze_and_real_user_checks() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        assert_eq!(DateRange::new(d1, d1).format(), "2026-12-08 (Tuesday)");
        assert_eq!(
            DateRange::new(d1, d2).format(),
            "2026-12-08 (Tuesday) to 2026-12-10 (Thursday)"
        );

        let mut rc = RuntimeContext::new();
        rc.set_extension(TURN_DATE_CONTEXT_KEY, d1);
        assert_eq!(resolve_turn_date(&rc), d1);
        // Freezing overwrites an earlier value with today.
        assert_eq!(freeze_turn_date(&mut rc), Local::now().date_naive());
        // A fresh context resolves to today.
        assert_eq!(
            resolve_turn_date(&RuntimeContext::new()),
            Local::now().date_naive()
        );

        assert!(is_real_user_message(&Msg::user("hi")));
        assert!(!is_real_user_message(&Msg::assistant("hi")));
        let summary = Msg::builder()
            .role(MsgRole::User)
            .name(SUMMARY_MSG_NAME)
            .text_content("s")
            .build();
        assert!(!is_real_user_message(&summary));
        let synthetic = Msg::builder()
            .role(MsgRole::User)
            .text_content("s")
            .metadata_entry(Msg::METADATA_SYNTHETIC, serde_json::json!(true))
            .build();
        assert!(!is_real_user_message(&synthetic));
        let synthetic_other = Msg::builder()
            .role(MsgRole::User)
            .text_content("s")
            .metadata_entry("synthetic", serde_json::json!(true))
            .build();
        assert!(!is_real_user_message(&synthetic_other));

        // Invalid covered-date metadata falls back to `None` for both ends.
        let bad_summary = Msg::builder()
            .role(MsgRole::User)
            .name(SUMMARY_MSG_NAME)
            .text_content("s")
            .timestamp("2026-02-29 01:02:03")
            .metadata_entry(METADATA_COVERED_DATE_START, serde_json::json!("2026-02-29"))
            .metadata_entry(METADATA_COVERED_DATE_END, serde_json::json!("2026-04-31"))
            .build();
        assert_eq!(resolve_summary_date_range(&bad_summary, Some(&utc())), None);
        let spanned = Msg::builder()
            .role(MsgRole::User)
            .name(SUMMARY_MSG_NAME)
            .text_content("s")
            .metadata_entry(METADATA_COVERED_DATE_START, serde_json::json!("2026-12-08"))
            .metadata_entry(METADATA_COVERED_DATE_END, serde_json::json!("2026-12-10"))
            .build();
        assert_eq!(
            resolve_summary_date_range(&spanned, Some(&utc())),
            Some(DateRange::new(d1, d2))
        );
        let timed = Msg::builder()
            .role(MsgRole::User)
            .name(SUMMARY_MSG_NAME)
            .text_content("s")
            .timestamp("2026-12-08 09:15:30")
            .build();
        assert_eq!(
            resolve_summary_date_range(&timed, Some(&utc())),
            Some(DateRange::new(d1, d1))
        );
    }
}
