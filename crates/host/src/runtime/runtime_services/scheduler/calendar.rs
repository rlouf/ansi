//! Where a cron expression falls on the calendar of a timezone.
//!
//! A wall-clock time can occur twice when clocks fall back and not at all
//! when they spring forward; choosing the previous and next occurrence
//! across those transitions is what keeps a schedule from firing twice or
//! being skipped, and it is kept apart from the journaling of ticks.

use std::str::FromStr;

use croner::Cron;
use jiff::fmt::temporal::DateTimePrinter;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ZonedDateTime};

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

pub(super) fn parse_timezone(timezone: Option<&str>) -> Result<TimeZone, SchedulerError> {
    let Some(timezone) = timezone else {
        return Ok(TimeZone::UTC);
    };
    TimeZone::get(timezone).map_err(|error| {
        SchedulerError::new(
            SchedulerErrorKind::UnknownTimezone,
            format!("unknown timezone {timezone:?}: {error}"),
        )
    })
}

pub(super) fn scheduler_now(now_ms: i64) -> Result<Timestamp, SchedulerError> {
    Timestamp::from_millisecond(now_ms).map_err(|_error| {
        SchedulerError::new(
            SchedulerErrorKind::Calendar,
            format!("Unix millisecond time {now_ms} is out of range"),
        )
    })
}

pub(super) fn previous_schedule_time(
    schedule: &CompiledSchedule,
    now: Timestamp,
) -> Result<ZonedDateTime, SchedulerError> {
    let base = now
        .to_zoned_datetime(TimeZone::UTC)
        .with()
        .second(59)
        .subsec_nanosecond(999_999_999)
        .build()
        .map_err(|_error| {
            SchedulerError::new(
                SchedulerErrorKind::Calendar,
                format!(
                    "cannot align current time for cron {:?}",
                    schedule.declaration.cron
                ),
            )
        })?
        .with_time_zone(schedule.timezone.clone());
    let previous = schedule
        .cron
        .find_previous_occurrence(&base, false)
        .map_err(|error| calendar_search_error(schedule, "previous", error))?;
    let next = schedule
        .cron
        .find_next_occurrence(&previous, false)
        .map_err(|error| calendar_search_error(schedule, "next", error))?;
    let mut selected: Option<ZonedDateTime> = None;
    for candidate in [previous, next] {
        for candidate in physical_occurrences(&schedule.timezone, candidate) {
            if candidate.timestamp() > base.timestamp() {
                continue;
            }
            match &selected {
                Some(current) if current.timestamp() >= candidate.timestamp() => {}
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
    now: Timestamp,
) -> Result<ZonedDateTime, SchedulerError> {
    let current = now.to_zoned_datetime(schedule.timezone.clone());
    let previous = schedule
        .cron
        .find_previous_occurrence(&current, false)
        .map_err(|error| calendar_search_error(schedule, "previous", error))?;
    let next = schedule
        .cron
        .find_next_occurrence(&current, false)
        .map_err(|error| calendar_search_error(schedule, "next", error))?;
    let mut selected: Option<ZonedDateTime> = None;
    for candidate in [previous, next] {
        for candidate in physical_occurrences(&schedule.timezone, candidate) {
            if candidate.timestamp() <= current.timestamp() {
                continue;
            }
            match &selected {
                Some(current) if current.timestamp() <= candidate.timestamp() => {}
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

fn physical_occurrences(timezone: &TimeZone, candidate: ZonedDateTime) -> Vec<ZonedDateTime> {
    let ambiguous = timezone.to_ambiguous_zoned_datetime(candidate.datetime());
    match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { .. } => ambiguous
            .unambiguous()
            .map(|resolved| vec![resolved])
            .unwrap_or_else(|_| vec![candidate]),
        AmbiguousOffset::Fold { .. } => match (ambiguous.clone().earlier(), ambiguous.later()) {
            (Ok(earlier), Ok(later)) => vec![earlier, later],
            _ => vec![candidate],
        },
        AmbiguousOffset::Gap { .. } => vec![candidate],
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

pub(super) fn format_schedule_time(time: &ZonedDateTime) -> String {
    DateTimePrinter::new()
        .precision(Some(0))
        .timestamp_with_offset_to_string(&time.timestamp(), time.offset())
}
