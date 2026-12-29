//! Byte-limited serialization shared by the HTTP and streaming APIs.

use crate::RuntimeError;
use std::io::{self, Write};

struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Write for BoundedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.exceeded || buf.len() > self.limit - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("JSON exceeds byte limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serialize once, refusing a write that would cross the encoded UTF-8 byte limit.
///
/// # Errors
/// Returns `InvalidArgument` for oversized output or a serialization failure.
/// A failed encoding never exposes its partial result.
pub fn json_with_limit<T: serde::Serialize + ?Sized>(
    value: &T,
    max_bytes: usize,
) -> Result<String, RuntimeError> {
    let mut writer = BoundedWriter {
        bytes: Vec::new(),
        limit: max_bytes,
        exceeded: false,
    };
    let encoded = serde_json::to_writer(&mut writer, value);
    if writer.exceeded {
        return Err(RuntimeError::InvalidArgument(
            format!("JSON exceeds {max_bytes} bytes").into_boxed_str(),
        ));
    }
    encoded.map_err(|error| {
        RuntimeError::InvalidArgument(
            format!("json serialization failed: {error}").into_boxed_str(),
        )
    })?;
    String::from_utf8(writer.bytes)
        .map_err(|_| RuntimeError::InvalidArgument("invalid JSON UTF-8".into()))
}
