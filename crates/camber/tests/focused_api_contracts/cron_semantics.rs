//! What a cron expression means: the occurrence `schedule::cron` waits for
//! after a given instant.
//!
//! Every row reads the production parse and lookup through
//! `cron_next_after`, so the table proves the rule a live schedule fires by,
//! whichever parser is underneath.
//!
//! Weekdays are numbered Quartz-style: 1 is Sunday and 7 is Saturday, and 0
//! is refused. A day-of-month and a day-of-week both set must both match.

use camber::__private::cron_next_after;
use camber::RuntimeError;

/// 2026-01-01T00:00:00Z, a Thursday.
const THURSDAY: u64 = 1_767_225_600;
const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// One expression, the instant the lookup starts after, and the occurrence
/// it must find.
struct Row {
    case: &'static str,
    expr: &'static str,
    after: u64,
    next: Option<u64>,
}

const ROWS: &[Row] = &[
    Row {
        case: "1 is Sunday",
        expr: "0 0 * * 1",
        after: THURSDAY,
        next: Some(THURSDAY + 3 * DAY),
    },
    Row {
        case: "7 is Saturday",
        expr: "0 0 * * 7",
        after: THURSDAY,
        next: Some(THURSDAY + 2 * DAY),
    },
    Row {
        case: "a weekday name",
        expr: "0 0 * * SUN",
        after: THURSDAY,
        next: Some(THURSDAY + 3 * DAY),
    },
    Row {
        case: "a weekday range, 2-6 is Monday to Friday",
        expr: "0 9 * * 2-6",
        after: THURSDAY,
        next: Some(THURSDAY + 9 * HOUR),
    },
    Row {
        case: "the 13th and a Friday must both match",
        expr: "0 0 13 * 6",
        after: THURSDAY,
        next: Some(THURSDAY + 43 * DAY),
    },
    Row {
        case: "a month name",
        expr: "0 0 1 FEB *",
        after: THURSDAY,
        next: Some(THURSDAY + 31 * DAY),
    },
    Row {
        case: "a 5-field expression fires at second 0",
        expr: "*/5 * * * *",
        after: THURSDAY + 1,
        next: Some(THURSDAY + 5 * MINUTE),
    },
    Row {
        case: "the occurrence is strictly after the instant",
        expr: "0 0 * * 5",
        after: THURSDAY,
        next: Some(THURSDAY + 7 * DAY),
    },
    Row {
        case: "a 6-field expression leads with seconds",
        expr: "30 * * * * *",
        after: THURSDAY,
        next: Some(THURSDAY + 30),
    },
    Row {
        case: "a 7-field expression ends with the year",
        expr: "0 0 0 1 1 * 2027",
        after: THURSDAY,
        next: Some(THURSDAY + 365 * DAY),
    },
    Row {
        case: "a year already past names no occurrence",
        expr: "0 0 0 1 1 * 2000",
        after: THURSDAY,
        next: None,
    },
];

#[test]
fn cron_expressions_name_their_occurrences() {
    for row in ROWS {
        let found = cron_next_after(row.expr, row.after);
        assert!(
            matches!(&found, Ok(next) if *next == row.next),
            "{}: `{}` after {} found {found:?}, expected {:?}",
            row.case,
            row.expr,
            row.after,
            row.next
        );
    }
}

#[test]
fn malformed_expressions_are_schedule_errors() {
    for (case, expr) in [
        ("0 is not a weekday", "0 0 * * 0"),
        ("not cron at all", "not a cron"),
        ("too few fields", "0 0 *"),
    ] {
        let refused = cron_next_after(expr, THURSDAY);
        assert!(
            matches!(refused, Err(RuntimeError::Schedule(_))),
            "{case}: `{expr}` returned {refused:?}"
        );
    }
}
