use super::middleware::{Next, ResponseFuture};
use super::request::Request;
use super::response::{HeaderPair, Response};
use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use std::borrow::Cow;
use std::io::Write;

/// Minimum response body size (in bytes) to apply compression.
const MIN_COMPRESS_SIZE: usize = 1024;

/// Whether the request lists `gzip` in `Accept-Encoding`.
fn accepts_gzip(req: &Request) -> bool {
    match req.header("accept-encoding") {
        Some(val) => val
            .split(',')
            .any(|enc| enc.trim().eq_ignore_ascii_case("gzip")),
        None => false,
    }
}

/// Create middleware that applies gzip compression to eligible responses.
///
/// Compression is enabled only when the request lists `gzip` in
/// `Accept-Encoding`, and the response has no `Content-Encoding`, a text
/// content type (`text/*`, `application/json`, or `application/xml`), and a
/// body of at least 1 KiB. A compressed response keeps its status and its
/// other headers. It loses `Content-Length` and gains
/// `Content-Encoding: gzip` and `Vary: Accept-Encoding`.
pub fn auto() -> impl Fn(&Request, Next) -> ResponseFuture + Send + Sync + 'static {
    move |req, next| {
        let accepts_gzip = accepts_gzip(req);

        let resp_fut = next.call(req);

        Box::pin(async move {
            let resp = resp_fut.await;
            match accepts_gzip {
                false => resp,
                true => try_compress(resp),
            }
        })
    }
}

/// Single-pass scan of headers returning (is_compressible, is_already_encoded).
fn compression_eligibility(headers: &[HeaderPair]) -> (bool, bool) {
    let mut compressible = false;
    let mut encoded = false;

    for (k, v) in headers {
        match () {
            () if k.eq_ignore_ascii_case("Content-Type") => {
                let ct: &str = v.as_ref();
                compressible = ct.starts_with("text/")
                    || ct.starts_with("application/json")
                    || ct.starts_with("application/xml");
            }
            () if k.eq_ignore_ascii_case("Content-Encoding") => {
                encoded = true;
            }
            () => {}
        }
    }

    (compressible, encoded)
}

fn try_compress(resp: Response) -> Response {
    let (compressible, encoded) = compression_eligibility(resp.headers());

    match (
        compressible,
        encoded,
        resp.body_bytes().len() >= MIN_COMPRESS_SIZE,
    ) {
        (true, false, true) => compress_gzip(resp),
        _ => resp,
    }
}

/// Gzip one body.
fn gzip(body: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(body.len() / 2), Compression::fast());
    encoder.write_all(body)?;
    encoder.finish()
}

/// Encode the body in place, so the response keeps its status and provenance.
///
/// `Content-Length` is dropped because the encoded body has a different
/// length. Every other header stays as the response set it.
fn compress_gzip(resp: Response) -> Response {
    match gzip(resp.body_bytes()) {
        Ok(compressed) => resp
            .with_body(Bytes::from(compressed))
            .without_header("Content-Length")
            .with_static_header("Content-Encoding", Cow::Borrowed("gzip"))
            .with_static_header("Vary", Cow::Borrowed("Accept-Encoding")),
        Err(err) => {
            tracing::error!(%err, "gzip compression failed");
            resp
        }
    }
}
