//! One `Range` request, read into owned state and resolved against a length.
//!
//! Camber answers a single byte range (RFC 9110 §14). It ignores every other
//! form of the field and answers the whole representation: several ranges, a
//! reversed or malformed range, another unit, and any request that also
//! carries `If-Range`. Camber issues no validator, so it cannot evaluate
//! `If-Range`. A whole answer is always a correct answer to a range request.

use super::request::Request;

/// What one entry point does with the request's `Range` field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RangeSelection {
    /// The entry point does not answer ranges, and does not advertise them.
    Unranged,
    /// The entry point answers ranges, and this request gets the whole file.
    Whole,
    /// The entry point answers ranges, and this request named one.
    Single(ByteRange),
}

/// One `range-spec` from a `bytes` range set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ByteRange {
    /// `first-last`, both inclusive, with `first <= last`.
    Bounded { first: u64, last: u64 },
    /// `first-`: from `first` to the end.
    From { first: u64 },
    /// `-length`: the final `length` bytes.
    Suffix { length: u64 },
}

/// What one selection asks of a representation of a known length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Resolved {
    /// Answer the whole representation.
    Whole,
    /// Answer exactly this window.
    Window(ByteWindow),
    /// The named range holds no byte of the representation.
    Unsatisfiable,
}

/// A non-empty window of a representation, as both ends and its length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ByteWindow {
    first: u64,
    last: u64,
    length: u64,
}

impl RangeSelection {
    /// Read `req`'s range fields into owned state, for a ranged entry point.
    ///
    /// Exactly one `Range` field and no `If-Range` field select a range. Any
    /// other combination, and any value [`ByteRange::parse`] refuses, answers
    /// the whole file.
    pub(super) fn of(req: &Request) -> Self {
        let mut ranges = fields(req, "range");
        let selected = match (fields(req, "if-range").next(), ranges.next(), ranges.next()) {
            (None, Some(value), None) => ByteRange::parse(value),
            _ => None,
        };
        match selected {
            Some(range) => Self::Single(range),
            None => Self::Whole,
        }
    }

    /// Whether the answer advertises `Accept-Ranges: bytes`.
    pub(super) fn advertised(self) -> bool {
        !matches!(self, Self::Unranged)
    }

    /// What this selection asks of a representation `length` bytes long, when
    /// at most `ceiling` bytes may be answered.
    pub(super) fn resolve(self, length: u64, ceiling: u64) -> Resolved {
        match self {
            Self::Unranged | Self::Whole => Resolved::Whole,
            Self::Single(range) => Resolved::named(range.window(length, ceiling)),
        }
    }
}

impl Resolved {
    /// The answer to a named range: its window, or unsatisfiable without one.
    fn named(window: Option<ByteWindow>) -> Self {
        match window {
            Some(window) => Self::Window(window),
            None => Self::Unsatisfiable,
        }
    }
}

impl ByteRange {
    /// Parse one `Range` field value, or `None` when it must be ignored.
    ///
    /// The unit matches without case. Optional whitespace may surround each
    /// list element, and empty elements are skipped. Every other deviation —
    /// another unit, several ranges, a reversed range, a sign, a missing
    /// number — answers `None`. A position past `u64::MAX` reads as
    /// `u64::MAX`, which lies past the end of every file.
    fn parse(value: &str) -> Option<Self> {
        let (unit, set) = value.trim_matches(OWS).split_once('=')?;
        let mut specs = set
            .split(',')
            .map(|spec| spec.trim_matches(OWS))
            .filter(|spec| !spec.is_empty());
        match (
            unit.eq_ignore_ascii_case("bytes"),
            specs.next(),
            specs.next(),
        ) {
            (true, Some(spec), None) => Self::parse_spec(spec),
            _ => None,
        }
    }

    /// Parse one `range-spec`.
    fn parse_spec(spec: &str) -> Option<Self> {
        match spec.split_once('-')? {
            ("", length) => Some(Self::Suffix {
                length: decimal(length)?,
            }),
            (first, "") => Some(Self::From {
                first: decimal(first)?,
            }),
            (first, last) => Self::bounded(decimal(first)?, decimal(last)?),
        }
    }

    /// `first-last`, or `None` when the range is reversed.
    fn bounded(first: u64, last: u64) -> Option<Self> {
        (first <= last).then_some(Self::Bounded { first, last })
    }

    /// The window this range names in `length` bytes, at most `ceiling` long.
    ///
    /// `None` when the window holds no byte: a start at or past the end, any
    /// range of an empty representation, and a zero-length suffix. A last
    /// position past the end, and a suffix longer than the representation,
    /// both stop at its end.
    fn window(self, length: u64, ceiling: u64) -> Option<ByteWindow> {
        let (start, end) = match self {
            Self::Bounded { first, last } => (first, last.saturating_add(1).min(length)),
            Self::From { first } => (first, length),
            Self::Suffix { length: suffix } => (length.saturating_sub(suffix), length),
        };
        ByteWindow::between(start, end.min(start.saturating_add(ceiling)))
    }
}

impl ByteWindow {
    /// The window from `start` up to, not including, `end`; `None` when empty.
    fn between(start: u64, end: u64) -> Option<Self> {
        let length = end.checked_sub(start).filter(|length| *length > 0)?;
        let last = end.checked_sub(1)?;
        Some(Self {
            first: start,
            last,
            length,
        })
    }

    /// The offset of this window's first byte.
    pub(super) fn first(self) -> u64 {
        self.first
    }

    /// How many bytes this window holds.
    pub(super) fn length(self) -> u64 {
        self.length
    }

    /// The `Content-Range` value for this window of `complete` bytes.
    pub(super) fn content_range(self, complete: u64) -> String {
        format!("bytes {}-{}/{complete}", self.first, self.last)
    }
}

/// The `Content-Range` value a 416 carries for `complete` bytes.
pub(super) fn unsatisfied_range(complete: u64) -> String {
    format!("bytes */{complete}")
}

/// Optional whitespace, as RFC 9110 spells it.
const OWS: [char; 2] = [' ', '\t'];

/// Every value `req` carries for the field `name`.
fn fields<'a>(req: &'a Request, name: &'a str) -> impl Iterator<Item = &'a str> {
    req.headers()
        .filter(move |(field, _)| field.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// One non-empty run of ASCII digits, saturating at `u64::MAX`.
fn decimal(digits: &str) -> Option<u64> {
    match digits.is_empty() {
        true => None,
        false => digits.chars().try_fold(0_u64, |total, digit| {
            let value = digit.to_digit(10)?;
            Some(total.saturating_mul(10).saturating_add(u64::from(value)))
        }),
    }
}
