//! Static files, read under one ceiling and off every Tokio worker.
//!
//! Serving a file is blocking work with an unbounded input: the filesystem
//! answers when it answers, and a file is as large as whoever wrote it made it.
//! Both facts belong to the public operation rather than to its callers, so
//! every entry point here is `async` and fallible. It offloads the filesystem
//! to [`spawn_blocking`](tokio::task::spawn_blocking) and reads through
//! [`checked_collect`](super::checked_collect), the same owner an outbound
//! client response and a buffered proxy answer are collected by.
//!
//! The worker owns copies of the paths it was given, not borrows of the
//! caller's. A caller that stops waiting — a cancelled request, an expired
//! deadline, a shutdown — takes nothing away from it: the worker keeps its
//! paths and its buffer until it returns, and Camber simply stops listening.
//!
//! The worker measures the file it opened, not the path it resolved, so the
//! length a range is resolved against describes the bytes it reads. A whole
//! file is still read to its end under the ceiling: a file that grew after it
//! was measured crosses on the chunk that carries it past the maximum. A range
//! reads exactly its window, and a file that shrank under it is a failed read.

use super::Response;
use super::boundary::ByteBoundary;
use super::byte_range::{ByteWindow, RangeSelection, Resolved, unsatisfied_range};
use super::checked_collect::CheckedCollector;
use super::encoding::{percent_decode_text, percent_escapes_well_formed};
use super::mock::{BlockingWorkerEdge, BlockingWorkerObserver, StaticFileEvent, StaticFileStep};
use super::request::Request;
use crate::RuntimeError;
use bytes::Bytes;
use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The maximum a static file is read and retained under when no caller names
/// one: eight MiB, the same ceiling Camber's ordinary buffered collections use.
pub const DEFAULT_STATIC_FILE_LIMIT: usize = 8 * 1024 * 1024;

/// The largest window one read step takes from a file at a time.
const READ_WINDOW: usize = 64 * 1024;

/// The maximum a static-file entry point freezes before it owns anything.
///
/// The one place a caller-stated maximum becomes a value the reader trusts.
/// Zero is refused here, ahead of the path copy, the runtime check, and the
/// worker — so a zero ceiling can never reach the filesystem, and zero is never
/// a spelling of unbounded.
///
/// # Errors
///
/// Returns [`RuntimeError::InvalidArgument`] naming `max_bytes` when the stated
/// maximum is zero.
pub fn frozen_static_file_limit(max_bytes: usize) -> Result<Option<usize>, RuntimeError> {
    match max_bytes {
        0 => Err(RuntimeError::InvalidArgument(
            "static file max_bytes must be greater than zero".into(),
        )),
        finite => Ok(Some(finite)),
    }
}

/// Serve a static file from `base_dir` using the URL path `file_path`.
///
/// [`static_file`] under its defaults, without ranges: the whole file is read
/// into memory under a maximum of eight MiB. This is for small assets — HTML,
/// CSS, JS, images — not for streaming large files. Use
/// [`serve_file_with_limit`] to name a different maximum, [`static_file`] to
/// answer `Range` requests, or a dedicated file server or CDN for large
/// content.
///
/// Answers 400 for a path with a malformed percent escape. Answers 404 for a
/// missing path, a path that does not decode to a file name, a
/// directory-traversal attempt, and anything under the root that is not a
/// regular file. Content-Type is chosen from the file extension.
///
/// # Errors
///
/// Returns [`RuntimeError::NoRuntime`] when no Tokio runtime is entered,
/// [`RuntimeError::LimitExceeded`] naming [`ByteBoundary::StaticFile`] when the
/// file crosses the maximum, and [`RuntimeError::Io`] when a file that opened
/// cannot be read.
pub async fn serve_file(base_dir: &Path, file_path: &str) -> Result<Response, RuntimeError> {
    static_file(base_dir, file_path).serve().await
}

/// Serve a static file under a maximum of exactly `max_bytes`.
///
/// [`serve_file`] with the ceiling named rather than defaulted. Everything else
/// — path decoding and confinement, MIME selection, 404 behavior, and
/// off-worker reading — is identical.
///
/// # Errors
///
/// Returns [`RuntimeError::InvalidArgument`] when `max_bytes` is zero, before
/// any filesystem work, and otherwise the errors [`serve_file`] returns.
pub async fn serve_file_with_limit(
    base_dir: &Path,
    file_path: &str,
    max_bytes: usize,
) -> Result<Response, RuntimeError> {
    static_file(base_dir, file_path)
        .max_bytes(max_bytes)?
        .serve()
        .await
}

/// Serve a static file with no maximum at all.
///
/// The explicit opt-out, and the only spelling that removes the ceiling. The
/// whole file is retained in memory whatever its size, so this belongs to
/// content the process itself controls — assets shipped with the service, or a
/// root written only by the operator. Pointing it at a directory anything
/// untrusted can write to makes the file's author the author of this process's
/// memory use.
///
/// # Errors
///
/// Returns the errors [`serve_file`] returns, except the ceiling refusal this
/// entry point has opted out of.
pub async fn serve_file_unbounded(
    base_dir: &Path,
    file_path: &str,
) -> Result<Response, RuntimeError> {
    static_file(base_dir, file_path).unbounded().serve().await
}

/// Describe one static file under `base_dir`, named by the URL path `url_path`.
///
/// The description starts with the eight-MiB default maximum and without
/// ranges. Nothing touches the filesystem until [`StaticFile::serve`].
///
/// `url_path` is decoded once, segment by segment, before it is confined to
/// `base_dir`: `%20` names a space, and `%25` names a `%`. `+` stays a `+`. A
/// path holding a malformed escape (`%zz`, `%4`, a trailing `%`) breaks the URI
/// grammar, and the answer is 400. A segment that does not decode to UTF-8
/// text, or decodes to `..` or to a name holding `/`, `\`, or NUL, names no
/// file, and the answer is 404.
pub fn static_file(base_dir: &Path, url_path: &str) -> StaticFile {
    StaticFile {
        base_dir: base_dir.into(),
        url_path: url_path.into(),
        limit: Some(DEFAULT_STATIC_FILE_LIMIT),
        selection: RangeSelection::Unranged,
    }
}

/// One static file to serve, and how to serve it.
///
/// A consuming description: each setter takes the description and returns it,
/// and [`serve`](Self::serve) is the async terminal. It owns copies of its
/// paths and of the request's range fields, so it borrows nothing from the
/// request it answers.
#[derive(Debug)]
#[must_use = "a static file description reads nothing until it is served"]
pub struct StaticFile {
    base_dir: Box<Path>,
    url_path: Box<str>,
    /// The maximum to retain under, or `None` for the explicit opt-out.
    limit: Option<usize>,
    selection: RangeSelection,
}

impl StaticFile {
    /// Read under a maximum of exactly `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidArgument`] when `max_bytes` is zero.
    pub fn max_bytes(self, max_bytes: usize) -> Result<Self, RuntimeError> {
        Ok(self.under(frozen_static_file_limit(max_bytes)?))
    }

    /// Read with no maximum at all.
    ///
    /// The explicit opt-out: the whole file is retained in memory whatever its
    /// size, and a range is never clamped. It belongs to a root the operator
    /// controls, as for [`serve_file_unbounded`].
    pub fn unbounded(self) -> Self {
        self.under(None)
    }

    /// Answer the single byte range `req` names.
    ///
    /// Reads `Range` and `If-Range` now, into owned state. The answer then
    /// carries `Accept-Ranges: bytes`. One satisfiable range (`bytes=a-b`,
    /// `bytes=a-`, or `bytes=-n`) answers 206 with exactly that window and its
    /// `Content-Range`; a last position past the end stops at the end. A range
    /// that holds no byte of the file answers 416 with `Content-Range: bytes
    /// */len`. Several ranges, a malformed or reversed range, and any request
    /// with `If-Range` answer 200 with the whole file.
    ///
    /// A window longer than the maximum is clamped to it, and `Content-Range`
    /// states the clamped window. A whole file over the maximum is still
    /// refused.
    pub fn ranges(self, req: &Request) -> Self {
        Self {
            selection: RangeSelection::of(req),
            ..self
        }
    }

    /// Freeze an already validated maximum.
    pub(super) fn under(self, limit: Option<usize>) -> Self {
        Self { limit, ..self }
    }

    /// Serve this file, on a thread that is not a Tokio worker.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::NoRuntime`] before any filesystem work when no
    /// Tokio runtime is entered, [`RuntimeError::LimitExceeded`] naming
    /// [`ByteBoundary::StaticFile`] when a whole file crosses the maximum, and
    /// [`RuntimeError::Io`] when a file that opened cannot be read. A range
    /// that the file no longer holds when it is read is an `Io` error of kind
    /// [`UnexpectedEof`](std::io::ErrorKind::UnexpectedEof).
    pub async fn serve(self) -> Result<Response, RuntimeError> {
        let executor =
            tokio::runtime::Handle::try_current().map_err(|_| RuntimeError::NoRuntime)?;
        match percent_escapes_well_formed(&self.url_path) {
            false => Ok(bad_request()),
            true => self.read_on(&executor).await,
        }
    }

    /// Read this file on one of `executor`'s blocking threads.
    async fn read_on(self, executor: &tokio::runtime::Handle) -> Result<Response, RuntimeError> {
        let worker = StaticFileWorker::owning(self);
        match executor.spawn_blocking(move || worker.answer()).await {
            Ok(answered) => answered,
            Err(joined) => Err(super::blocking_worker_failed(joined)),
        }
    }
}

/// One static-file read, and everything it owns while it runs.
///
/// Assembled on the awaiting side and moved whole to the blocking worker. The
/// description holds copies rather than borrows, which is what lets a caller
/// stop waiting without taking anything the worker is still using.
struct StaticFileWorker {
    file: StaticFile,
    /// The root-scoped observer, when a test registered one, and the thread
    /// awaiting this read. Inert otherwise.
    ///
    /// The shared blocking-worker context, held by every owner that answers off
    /// a Tokio worker: it resolves its script where the read runs and states the
    /// entry-and-return order once for all of them.
    observer: BlockingWorkerObserver,
}

impl StaticFileWorker {
    /// Take the description this read serves, and the awaiting thread.
    ///
    /// Everything except the script, which [`Self::answer`] resolves once it is
    /// running where nothing it looks up is lent back to the awaiting worker.
    fn owning(file: StaticFile) -> Self {
        Self {
            observer: BlockingWorkerObserver::awaiting(),
            file,
        }
    }

    /// Resolve, measure, and read this worker's file, from the blocking thread.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::LimitExceeded`] naming
    /// [`ByteBoundary::StaticFile`] when the file crosses the maximum, and
    /// [`RuntimeError::Io`] when a file that opened cannot be read.
    fn answer(mut self) -> Result<Response, RuntimeError> {
        self.observer
            .resolve(super::mock::static_file_script(&self.file.base_dir));
        self.observer.spanning(
            StaticFileEvent::WorkerEntered,
            StaticFileEvent::WorkerReturned,
            BlockingWorkerEdge::StaticFileWorkerEntered,
            || self.read(),
        )
    }

    /// Run one filesystem step, reporting the thread it ran on.
    fn step<T>(&self, step: StaticFileStep, work: impl FnOnce() -> T) -> T {
        self.observer.publish(StaticFileEvent::Step {
            step,
            off_caller: self.observer.ran_off_caller(),
        });
        work()
    }

    /// This worker's answer, once it is running where it may block.
    fn read(&self) -> Result<Response, RuntimeError> {
        let canonical = match self.confine() {
            Some(canonical) => canonical,
            None => return Ok(not_found()),
        };
        let (opened, length) = match self.open(&canonical) {
            Some(measured) => measured,
            None => return Ok(not_found()),
        };

        let collected = CheckedCollector::new(
            ByteBoundary::StaticFile,
            self.file.limit,
            self.observer.shared(),
        );
        // Read back off the collector rather than from the description, so what
        // is reported, and what a range is clamped to, is the number this read
        // is actually measured against.
        self.observer
            .publish(StaticFileEvent::CeilingFrozen(collected.ceiling()));
        let resolved = self
            .file
            .selection
            .resolve(length, ceiling_bytes(collected.ceiling()));
        let content_type = content_type_for(canonical.extension());
        let answer = match resolved {
            Resolved::Unsatisfiable => unsatisfiable(length),
            Resolved::Whole => whole(self.collect(collected, opened, length, None)?, content_type),
            Resolved::Window(window) => {
                let body = self.collect(collected, opened, window.length(), Some(window))?;
                partial(exactly(body, window)?, window, length, content_type)
            }
        };
        Ok(self.advertise(answer))
    }

    /// The canonical regular file this request names inside the served root.
    ///
    /// `None` is every way the request does not name one: a URL path that does
    /// not decode, an unresolvable path or root, a resolved path that escaped
    /// the root, and a target that is not a regular file. The type is checked
    /// here, before the file is opened, because opening a FIFO blocks until a
    /// writer appears.
    fn confine(&self) -> Option<PathBuf> {
        self.step(StaticFileStep::Canonicalize, || {
            let requested = decoded_path(&self.file.base_dir, &self.file.url_path)?;
            let file = canonical_or_warn(&requested, "requested path")?;
            let root = canonical_or_warn(&self.file.base_dir, "base directory")?;
            let confined = file.starts_with(&root).then_some(file)?;
            regular_length(std::fs::metadata(&confined), &confined)?;
            Some(confined)
        })
    }

    /// Open this file and measure the handle that was opened.
    ///
    /// `None` when the file cannot be opened, or when what was opened is not a
    /// regular file: a path replaced after it was confined is measured as what
    /// it became.
    fn open(&self, canonical: &Path) -> Option<(File, u64)> {
        let opened = open_or_warn(canonical)?;
        let length = self.step(StaticFileStep::Metadata, || {
            regular_length(opened.metadata(), canonical)
        })?;
        Some((opened, length))
    }

    /// Admit `declared` bytes, then read the window of `opened` this answer
    /// carries, or all of it.
    ///
    /// A whole file declares its measured length, and a window declares its
    /// own. The declaration is a preflight: a whole file over the maximum is
    /// refused before a byte is read.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::LimitExceeded`] when the declared or read total
    /// crosses the maximum, and [`RuntimeError::Io`] when the file cannot be
    /// positioned or read.
    fn collect(
        &self,
        mut collected: CheckedCollector,
        opened: File,
        declared: u64,
        window: Option<ByteWindow>,
    ) -> Result<Bytes, RuntimeError> {
        collected.admit_declared(Some(declared))?;
        self.observer
            .hold_at(BlockingWorkerEdge::StaticFileMetadataObserved);
        self.fill(&mut collected, opened, window)?;
        Ok(collected.finish())
    }

    /// Read the window of `opened` this answer carries into `collected`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::LimitExceeded`] on the read that carries the
    /// total past the maximum, and [`RuntimeError::Io`] when the file cannot be
    /// positioned or read.
    fn fill(
        &self,
        collected: &mut CheckedCollector,
        opened: File,
        window: Option<ByteWindow>,
    ) -> Result<(), RuntimeError> {
        self.step(StaticFileStep::Read, || match window {
            None => drain(collected, opened),
            Some(window) => drain(collected, positioned(opened, window)?),
        })
    }

    /// Add `Accept-Ranges: bytes` when this entry point answers ranges.
    fn advertise(&self, answer: Response) -> Response {
        match self.file.selection.advertised() {
            true => answer.with_static_header("Accept-Ranges", Cow::Borrowed("bytes")),
            false => answer,
        }
    }
}

/// Read `source` to its end into `collected`, one window at a time.
///
/// The window is reused, so the bytes that cross the maximum are left in a
/// buffer this worker overwrites and drops rather than copied into the answer
/// first.
fn drain(collected: &mut CheckedCollector, mut source: impl Read) -> Result<(), RuntimeError> {
    let mut window = vec![0_u8; read_window(collected.ceiling())].into_boxed_slice();
    while let Some(chunk) = next_chunk(&mut source, &mut window)? {
        collected.retain_slice(chunk)?;
    }
    Ok(())
}

/// The next chunk `source` reads into `window`, or `None` at its end.
///
/// # Errors
///
/// Returns [`RuntimeError::Io`] when `source` cannot be read, or when it
/// reports more bytes than `window` holds.
fn next_chunk<'w>(
    source: &mut impl Read,
    window: &'w mut [u8],
) -> Result<Option<&'w [u8]>, RuntimeError> {
    loop {
        match source.read(window) {
            Ok(0) => return Ok(None),
            Ok(read) => return window.get(..read).map(Some).ok_or_else(overread),
            // A signal reached this thread; the file was not read and was not
            // refused. The profiling feature arms a process-wide `SIGPROF`
            // timer that fires on every thread, so a hand-rolled loop that
            // treated this as an IO failure would answer 500 for a readable
            // file under exactly the load an operator turns the profiler on for.
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(RuntimeError::Io(error)),
        }
    }
}

/// The failure a reader reports when it claims more bytes than it was lent.
fn overread() -> RuntimeError {
    RuntimeError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "static file read reported more bytes than its buffer holds",
    ))
}

/// `opened`, positioned at `window`'s first byte and ending after its last.
fn positioned(mut opened: File, window: ByteWindow) -> Result<std::io::Take<File>, RuntimeError> {
    opened
        .seek(SeekFrom::Start(window.first()))
        .map_err(RuntimeError::Io)?;
    Ok(opened.take(window.length()))
}

/// `body`, when it holds exactly `window`; a short read otherwise.
///
/// A range answer states its window in `Content-Range` before the peer reads
/// a byte, so a body that falls short of it is a failed read, never a smaller
/// window.
fn exactly(body: Bytes, window: ByteWindow) -> Result<Bytes, RuntimeError> {
    match u64::try_from(body.len()) {
        Ok(delivered) if delivered == window.length() => Ok(body),
        _ => Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "static file ended inside the requested range",
        ))),
    }
}

/// The 200 that carries a whole file.
fn whole(body: Bytes, content_type: &str) -> Response {
    Response::bytes_raw(200, body).with_content_type(content_type)
}

/// The 206 that carries one window of a file `length` bytes long.
fn partial(body: Bytes, window: ByteWindow, length: u64, content_type: &str) -> Response {
    Response::bytes_raw(206, body)
        .with_content_type(content_type)
        .with_static_header("Content-Range", Cow::Owned(window.content_range(length)))
}

/// The 416 for a range that holds no byte of a file `length` bytes long.
fn unsatisfiable(length: u64) -> Response {
    Response::empty_raw(416)
        .with_static_header("Content-Range", Cow::Owned(unsatisfied_range(length)))
}

/// The maximum a window may span, at the width a file is measured in.
///
/// A ceiling wider than `u64` bounds no window a file can hold, so it reads as
/// `u64::MAX`.
fn ceiling_bytes(ceiling: usize) -> u64 {
    u64::try_from(ceiling).unwrap_or(u64::MAX)
}

/// The path `url_path` names under `base_dir`, decoded one segment at a time.
///
/// `None` when any segment names no file. Empty segments are skipped, so a
/// leading `/` still names a path under the root.
fn decoded_path(base_dir: &Path, url_path: &str) -> Option<PathBuf> {
    url_path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .try_fold(base_dir.to_path_buf(), |mut path, segment| {
            path.push(decoded_segment(segment)?.as_ref());
            Some(path)
        })
}

/// One URL path segment, decoded into the single file name it names.
///
/// `None` for a segment that does not decode, and for one that decodes to `..`
/// or to a name holding a separator or NUL: each would name something other
/// than one file inside its parent.
fn decoded_segment(segment: &str) -> Option<Cow<'_, str>> {
    let name = percent_decode_text(segment)?;
    let one_name = name != ".." && !name.contains(['/', '\\', '\0']);
    one_name.then_some(name)
}

/// How large a window one read step takes from a file at a time.
///
/// Sized from the ceiling this read is measured against, never from what the
/// file stated. A file replaced or rewritten after it was measured states a
/// length that no longer describes it, and a window sized from that length
/// reads a large file in thousands of tiny steps on a blocking thread.
///
/// No larger than the ceiling, so a file that grew after it was measured is
/// still refused on the step after the last one the ceiling covered: the first
/// window is admitted whole and the one behind it carries the total past the
/// maximum. Never larger than [`READ_WINDOW`], because the ceiling may be the
/// opt-out's maximum and is not an allocation to make, and never zero, because
/// a zero-length read never ends.
fn read_window(ceiling: usize) -> usize {
    ceiling.clamp(1, READ_WINDOW)
}

/// Canonicalize one path, reporting the resolve failure operators need.
fn canonical_or_warn(path: &Path, resolving: &'static str) -> Option<PathBuf> {
    match path.canonicalize() {
        Ok(canonical) => Some(canonical),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                resolving,
                "static file resolve failed",
            );
            None
        }
    }
}

/// The length of a regular file, from metadata already taken of `path`.
///
/// `None` for anything that is not a regular file, which is how a directory
/// under the root becomes a 404 rather than a read that fails.
fn regular_length(metadata: std::io::Result<std::fs::Metadata>, path: &Path) -> Option<u64> {
    match metadata {
        Ok(metadata) if metadata.is_file() => Some(metadata.len()),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "static file measurement failed",
            );
            None
        }
    }
}

/// Open one file, or report why it could not be opened.
fn open_or_warn(canonical: &Path) -> Option<File> {
    match File::open(canonical) {
        Ok(opened) => Some(opened),
        Err(error) => {
            tracing::warn!(
                path = %canonical.display(),
                %error,
                "static file open failed",
            );
            None
        }
    }
}

/// The answer every request that names no servable file receives.
fn not_found() -> Response {
    Response::text_raw(404, "not found")
}

/// The answer to a URL path that breaks the percent-escape grammar.
///
/// Judged over the whole path before any segment is decoded, so the answer
/// does not depend on which segment a reader would have looked at first.
fn bad_request() -> Response {
    Response::text_raw(400, "bad request")
}

/// The content type of a file whose extension is not in [`CONTENT_TYPES`].
const UNKNOWN_CONTENT_TYPE: &str = "application/octet-stream";

/// The content type each known extension is served as.
const CONTENT_TYPES: [(&str, &str); 28] = [
    ("html", "text/html"),
    ("css", "text/css"),
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("cjs", "text/javascript"),
    ("json", "application/json"),
    ("map", "application/json"),
    ("txt", "text/plain"),
    ("csv", "text/csv"),
    ("xml", "application/xml"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("svg", "image/svg+xml"),
    ("ico", "image/x-icon"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("wasm", "application/wasm"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
    ("pbf", "application/x-protobuf"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
    ("mp3", "audio/mpeg"),
    ("pdf", "application/pdf"),
];

/// The content type a file with this extension is served as, matched without
/// case.
fn content_type_for(extension: Option<&OsStr>) -> &'static str {
    let known = extension.and_then(OsStr::to_str).and_then(|extension| {
        CONTENT_TYPES
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(extension))
    });
    match known {
        Some((_, content_type)) => content_type,
        None => UNKNOWN_CONTENT_TYPE,
    }
}
