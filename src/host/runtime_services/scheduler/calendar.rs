//! Where a cron expression falls on the calendar of a timezone.
//!
//! A wall-clock time can occur twice when clocks fall back and not at all
//! when they spring forward; choosing the previous and next occurrence
//! across those transitions is what keeps a schedule from firing twice or
//! being skipped, and it is kept apart from the journaling of ticks.

use std::str::FromStr;

use chrono::{DateTime, LocalResult, SecondsFormat, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use croner::Cron;

use super::{CompiledSchedule, SchedulerError, SchedulerErrorKind};

pub(super) fn compile_cron(expression: &str) -> Result<Cron, SchedulerError> {
    let mut field_count = 0;
    for _field in expression.split_whitespace() {
        field_count += 1;
    }
    if field_count != 5 {
        return Err(SchedulerError::new(
            SchedulerErrorKind::InvalidCron,
            format!("unsupported cron expression {expression:?}"),
        ));
    }
    Cron::from_str(expression).map_err(|error| {
        SchedulerError::new(
            SchedulerErrorKind::InvalidCron,
            format!("invalid cron expression {expression:?}: {error}"),
        )
    })
}

pub(super) fn parse_timezone(timezone: Option<&str>) -> Result<Tz, SchedulerError> {
    let Some(timezone) = timezone else {
        return Ok(chrono_tz::UTC);
    };
    Tz::from_str(timezone).map_err(|error| {
        SchedulerError::new(
            SchedulerErrorKind::UnknownTimezone,
            format!("unknown timezone {timezone:?}: {error}"),
        )
    })
}

pub(super) fn scheduler_now(now_ms: i64) -> Result<DateTime<Utc>, SchedulerError> {
    let LocalResult::Single(now) = Utc.timestamp_millis_opt(now_ms) else {
        return Err(SchedulerError::new(
            SchedulerErrorKind::Calendar,
            format!("Unix millisecond time {now_ms} is out of range"),
        ));
    };
    Ok(now)
}

pub(super) fn previous_schedule_time(
    schedule: &CompiledSchedule,
    now: DateTime<Utc>,
) -> Result<DateTime<Tz>, SchedulerError> {
    let base = now
        .with_second(59)
        .and_then(|current| current.with_nanosecond(999_999_999))
        .ok_or_else(|| {
            SchedulerError::new(
                SchedulerErrorKind::Calendar,
                format!(
                    "cannot align current time for cron {:?}",
                    schedule.declaration.cron
                ),
            )
        })?
        .with_timezone(&schedule.timezone);
    let previous = schedule
        .cron
        .find_previous_occurrence(&base, false)
        .map_err(|error| calendar_search_error(schedule, "previous", error))?;
    let next = schedule
        .cron
        .find_next_occurrence(&previous, false)
        .map_err(|error| calendar_search_error(schedule, "next", error))?;
    let mut selected = None;
    for candidate in [previous, next] {
        for candidate in physical_occurrences(schedule.timezone, candidate) {
            if candidate > base {
                continue;
            }
            match selected {
                Some(current) if current >= candidate => {}
                Some(_current) => selected = Some(candidate),
                None => selected = Some(candidate),
            }
        }
    }
    let Some(selected) = selected else {
        return Err(SchedulerError::new(
            SchedulerErrorKind::Calendar,
            format!(
                "cannot select previous occurrence for cron {:?}",
                schedule.declaration.cron
            ),
        ));
    };
    Ok(selected)
}

pub(super) fn next_schedule_time(
    schedule: &CompiledSchedule,
    now: DateTime<Utc>,
) -> Result<DateTime<Tz>, SchedulerError> {
    let current = now.with_timezone(&schedule.timezone);
    let previous = schedule
        .cron
        .find_previous_occurrence(&current, false)
        .map_err(|error| calendar_search_error(schedule, "previous", error))?;
    let next = schedule
        .cron
        .find_next_occurrence(&current, false)
        .map_err(|error| calendar_search_error(schedule, "next", error))?;
    let mut selected = None;
    for candidate in [previous, next] {
        for candidate in physical_occurrences(schedule.timezone, candidate) {
            if candidate <= current {
                continue;
            }
            match selected {
                Some(current) if current <= candidate => {}
                Some(_current) => selected = Some(candidate),
                None => selected = Some(candidate),
            }
        }
    }
    let Some(selected) = selected else {
        return Err(SchedulerError::new(
            SchedulerErrorKind::Calendar,
            format!(
                "cannot select next occurrence for cron {:?}",
                schedule.declaration.cron
            ),
        ));
    };
    Ok(selected)
}

fn physical_occurrences(timezone: Tz, candidate: DateTime<Tz>) -> Vec<DateTime<Tz>> {
    match timezone.from_local_datetime(&candidate.naive_local()) {
        LocalResult::Single(candidate) => vec![candidate],
        LocalResult::Ambiguous(earlier, later) => vec![earlier, later],
        LocalResult::None => vec![candidate],
    }
}

fn calendar_search_error(
    schedule: &CompiledSchedule,
    direction: &str,
    error: croner::errors::CronError,
) -> SchedulerError {
    SchedulerError::new(
        SchedulerErrorKind::Calendar,
        format!(
            "cannot find {direction} occurrence for cron {:?}: {error}",
            schedule.declaration.cron
        ),
    )
}

pub(super) fn format_schedule_time(time: DateTime<Tz>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, false)
}
