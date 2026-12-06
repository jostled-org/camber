//! Configuration renderings that keep credentials out of `Debug` output.

use std::borrow::Cow;

/// `url` with everything after its scheme up to its last `@` replaced by
/// `<redacted>`.
///
/// The rendering runs before validation, so a password may hold an unencoded
/// `/`, `?`, or `#`. Redacting through the last `@` hides it anyway; a path
/// that holds `@` is over-redacted, which costs only detail. A URL without
/// `@` after its scheme is borrowed unchanged.
pub(crate) fn without_userinfo(url: &str) -> Cow<'_, str> {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, url),
    };
    match (rest.rsplit_once('@'), scheme) {
        (None, _) => Cow::Borrowed(url),
        (Some((_, kept)), Some(scheme)) => Cow::Owned(format!("{scheme}://<redacted>@{kept}")),
        (Some((_, kept)), None) => Cow::Owned(format!("<redacted>@{kept}")),
    }
}
