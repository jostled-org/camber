use std::borrow::Cow;
use std::sync::OnceLock;

/// Borrow these bytes as text, decoding lossily once when they are not UTF-8.
///
/// One definition for both directions: a request body and a response body are
/// the same question — bytes a peer sent that an application wants to read as a
/// string — and two spellings of it are two places the caching rule can drift.
/// Bytes that are already UTF-8 are borrowed out of their own storage and cost
/// nothing; the cache holds only the replacement-decoded copy, so it is filled
/// exactly once and only for a body that needed it.
pub(super) fn lossy_text<'a>(bytes: &'a [u8], cache: &'a OnceLock<Box<str>>) -> &'a str {
    match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => cache.get_or_init(|| String::from_utf8_lossy(bytes).into()),
    }
}

/// Percent-decode `input` once, keeping each malformed escape's `%` as a byte.
///
/// For a caller that compares the decoded bytes against a fixed spelling and
/// must not refuse an input another component would still accept. Returns the
/// input itself when it holds no `%`.
pub(super) fn percent_decode_lenient(input: &[u8]) -> Cow<'_, [u8]> {
    match input.contains(&b'%') {
        false => Cow::Borrowed(input),
        true => Cow::Owned(
            PercentUnits::over(input)
                .map(PercentUnit::lenient)
                .collect(),
        ),
    }
}

/// Percent-decode `input` once into text, or `None` when it is not valid.
///
/// Strict in both layers: a malformed escape (`%zz`, `%4`, a trailing `%`)
/// refuses the whole input, and so do decoded bytes that are not UTF-8. `+` is
/// a literal byte. Returns the input itself when it holds no `%`.
pub(super) fn percent_decode_text(input: &str) -> Option<Cow<'_, str>> {
    match input.contains('%') {
        false => Some(Cow::Borrowed(input)),
        true => strictly_decoded_text(input.as_bytes()).map(Cow::Owned),
    }
}

/// Whether every `%` in `input` begins a valid `%XX` escape.
///
/// This is the URI grammar's `pct-encoded` rule (RFC 3986, section 2.1), and
/// nothing about what the decoded bytes mean.
pub(super) fn percent_escapes_well_formed(input: &str) -> bool {
    PercentUnits::over(input.as_bytes()).all(|unit| !matches!(unit, PercentUnit::Malformed))
}

/// Decode one `application/x-www-form-urlencoded` name or value.
///
/// The WHATWG URL standard's rule: a literal `+` is a space, each valid escape
/// names its byte, a malformed escape keeps its `%`, and bytes that are not
/// UTF-8 decode lossily. `scratch` is reused across calls so a query of many
/// pairs allocates its working buffer once.
pub(super) fn form_decode_into(encoded: &str, scratch: &mut Vec<u8>) -> Box<str> {
    scratch.clear();
    scratch.extend(PercentUnits::over(encoded.as_bytes()).map(PercentUnit::form));
    String::from_utf8_lossy(scratch).into()
}

/// Every escape in `input` decoded, as UTF-8 text, or `None`.
///
/// Decoded bytes that are not UTF-8 name no text, so the conversion error is
/// this function's `None` and nothing else.
fn strictly_decoded_text(input: &[u8]) -> Option<String> {
    let decoded = PercentUnits::over(input)
        .map(PercentUnit::strict)
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(decoded).ok()
}

/// One step of a percent-encoded input, read left to right.
enum PercentUnit {
    /// A byte written as itself.
    Literal(u8),
    /// The byte one valid `%XX` escape names.
    Escaped(u8),
    /// A `%` that does not begin a valid escape. Only the `%` is consumed.
    Malformed,
}

impl PercentUnit {
    /// This step as a byte, with a malformed escape kept as its literal `%`.
    fn lenient(self) -> u8 {
        match self {
            Self::Literal(byte) | Self::Escaped(byte) => byte,
            Self::Malformed => b'%',
        }
    }

    /// This step as a byte, or `None` for a malformed escape.
    fn strict(self) -> Option<u8> {
        match self {
            Self::Literal(byte) | Self::Escaped(byte) => Some(byte),
            Self::Malformed => None,
        }
    }

    /// This step as a form byte: [`Self::lenient`], except that a literal `+`
    /// names a space. An escaped `%2B` stays a `+`.
    fn form(self) -> u8 {
        match self {
            Self::Literal(b'+') => b' ',
            unit => unit.lenient(),
        }
    }
}

/// The one percent-decoding walk every decoder above shares.
///
/// It works on bytes, so a decoded byte is never widened into a `char`: an
/// escaped multi-byte UTF-8 sequence stays the bytes it names.
struct PercentUnits<'a> {
    rest: &'a [u8],
}

impl<'a> PercentUnits<'a> {
    fn over(input: &'a [u8]) -> Self {
        Self { rest: input }
    }
}

impl Iterator for PercentUnits<'_> {
    type Item = PercentUnit;

    fn next(&mut self) -> Option<PercentUnit> {
        let (unit, rest) = match (self.rest, escaped_byte(self.rest)) {
            ([], _) => return None,
            ([_, _, _, after @ ..], Some(byte)) => (PercentUnit::Escaped(byte), after),
            ([b'%', tail @ ..], _) => (PercentUnit::Malformed, tail),
            ([literal, tail @ ..], _) => (PercentUnit::Literal(*literal), tail),
        };
        self.rest = rest;
        Some(unit)
    }
}

/// The byte a valid `%XX` escape at the start of `input` names.
fn escaped_byte(input: &[u8]) -> Option<u8> {
    match input {
        [b'%', hi, lo, ..] => decode_hex_pair(*hi, *lo),
        _ => None,
    }
}

/// Decode a percent-encoded hex pair (e.g. `4`, `1` from `%41`) into the byte value.
fn decode_hex_pair(hi: u8, lo: u8) -> Option<u8> {
    let h = hex_digit(hi)?;
    let l = hex_digit(lo)?;
    Some(h << 4 | l)
}

/// Convert an ASCII hex digit to its numeric value (0-15).
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
