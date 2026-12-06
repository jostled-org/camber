use crate::runtime_support as common;

use camber::RuntimeError;
use camber::http::ClientResponse;
use camber::http::mock::{self, BlockingWorkerEdge};
use camber::http::{self, HeaderPair, Request, Response, Router};
use camber::runtime;
use std::io::Write;
use std::path::Path;

fn temp_dir_with_files(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in files {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }
    dir
}

/// The same file, taken from the direct owner every routed request delegates to.
///
/// Each row below states its claim twice: once through the route a peer reaches
/// and once through the async fallible entry point that answers it. Path
/// confinement, MIME selection, and not-found behavior belong to that owner, so
/// a row that only asked the router could not say which of the two decided.
async fn served_directly(base: &Path, file_path: &str) -> Response {
    http::serve_file(base, file_path)
        .await
        .expect("a file under the default maximum")
}

/// The first value one answer carries for `name`, however it was spelled.
fn header<'a>(headers: &'a [HeaderPair], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_ref())
}

/// The Content-Type one answer carries, however it was spelled.
fn content_type(headers: &[HeaderPair]) -> Option<&str> {
    header(headers, "content-type")
}

/// A request carrying exactly these header fields, for the ranged entry point.
fn request_with(fields: &[(&str, &str)]) -> Request {
    fields
        .iter()
        .fold(Request::builder(), |builder, (name, value)| {
            builder.header(name, value)
        })
        .finish()
        .expect("a valid request")
}

/// One file served through the ranged description under its default maximum.
async fn served_ranged(base: &Path, file_path: &str, fields: &[(&str, &str)]) -> Response {
    http::static_file(base, file_path)
        .ranges(&request_with(fields))
        .serve()
        .await
        .expect("a ranged file under the default maximum")
}

/// What one ranged answer said about its window: status, body, and the two
/// range fields.
#[derive(Debug, PartialEq, Eq)]
struct RangedAnswer<'a> {
    status: u16,
    body: &'a [u8],
    content_range: Option<&'a str>,
    accept_ranges: Option<&'a str>,
}

impl<'a> RangedAnswer<'a> {
    fn of(response: &'a Response) -> Self {
        Self {
            status: response.status(),
            body: response.body_bytes(),
            content_range: header(response.headers(), "content-range"),
            accept_ranges: header(response.headers(), "accept-ranges"),
        }
    }

    fn partial(body: &'a [u8], content_range: &'a str) -> Self {
        Self {
            status: 206,
            body,
            content_range: Some(content_range),
            accept_ranges: Some("bytes"),
        }
    }

    fn unsatisfiable(content_range: &'a str) -> Self {
        Self {
            status: 416,
            body: b"",
            content_range: Some(content_range),
            accept_ranges: Some("bytes"),
        }
    }

    fn whole(body: &'a [u8]) -> Self {
        Self {
            status: 200,
            body,
            content_range: None,
            accept_ranges: Some("bytes"),
        }
    }
}

#[camber::test]
async fn static_files_serves_file_content() {
    let dir = temp_dir_with_files(&[("hello.txt", "hello from file")]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let resp: ClientResponse = http::get(&format!("http://{addr}/assets/hello.txt"))
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().unwrap(), "hello from file");

    let direct = served_directly(dir.path(), "hello.txt").await;
    assert_eq!(direct.status(), 200);
    assert_eq!(direct.body(), "hello from file");

    runtime::request_shutdown();
}

#[camber::test]
async fn static_files_serves_index_at_root() {
    let dir = temp_dir_with_files(&[("index.html", "<h1>home</h1>")]);
    let mut router = Router::new();
    router.static_files("", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let resp: ClientResponse = http::get(&format!("http://{addr}/")).await.unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().unwrap(), "<h1>home</h1>");

    // The bare prefix asks the same owner for the index by name.
    let direct = served_directly(dir.path(), "index.html").await;
    assert_eq!(direct.status(), 200);
    assert_eq!(direct.body(), "<h1>home</h1>");

    runtime::request_shutdown();
}

#[camber::test]
async fn static_files_sets_content_type() {
    let dir = temp_dir_with_files(&[("style.css", "body {}"), ("data.json", "{}")]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);

    let css: ClientResponse = http::get(&format!("http://{addr}/assets/style.css"))
        .await
        .unwrap();
    let json: ClientResponse = http::get(&format!("http://{addr}/assets/data.json"))
        .await
        .unwrap();

    assert_eq!(
        css.header("content-type")
            .and_then(|v| std::str::from_utf8(v).ok()),
        Some("text/css"),
    );
    assert_eq!(
        json.header("content-type")
            .and_then(|v| std::str::from_utf8(v).ok()),
        Some("application/json"),
    );

    assert_eq!(
        content_type(served_directly(dir.path(), "style.css").await.headers()),
        Some("text/css"),
    );
    assert_eq!(
        content_type(served_directly(dir.path(), "data.json").await.headers()),
        Some("application/json"),
    );

    runtime::request_shutdown();
}

#[camber::test]
async fn static_files_returns_404_for_missing() {
    let dir = temp_dir_with_files(&[]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let resp: ClientResponse = http::get(&format!("http://{addr}/assets/nonexistent.txt"))
        .await
        .unwrap();

    assert_eq!(resp.status(), 404);

    // A missing file is an answer, not a failure: the fallible signature
    // reports 404 through `Ok` and keeps its errors for the runtime, the
    // maximum, and a read that broke.
    assert_eq!(
        served_directly(dir.path(), "nonexistent.txt")
            .await
            .status(),
        404
    );

    runtime::request_shutdown();
}

#[camber::test]
async fn static_files_blocks_directory_traversal() {
    let dir = temp_dir_with_files(&[("safe.txt", "safe content")]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let resp: ClientResponse = http::get(&format!("http://{addr}/assets/../../../etc/passwd"))
        .await
        .unwrap();

    assert_eq!(resp.status(), 404);

    // Confinement is the owner's, so it holds for a caller that never went
    // through a route at all.
    assert_eq!(
        served_directly(dir.path(), "../../../etc/passwd")
            .await
            .status(),
        404,
    );

    runtime::request_shutdown();
}

/// What one file under a fresh root is served as, through the owner.
async fn served_type(file_name: &str) -> Option<String> {
    let dir = temp_dir_with_files(&[(file_name, "x")]);
    let served = served_directly(dir.path(), file_name).await;
    assert_eq!(served.status(), 200, "{file_name} is served");
    content_type(served.headers()).map(str::to_owned)
}

#[camber::test]
async fn static_file_types_follow_the_extension_in_any_case() {
    let table = [
        ("index.html", "text/html"),
        ("site.css", "text/css"),
        ("app.js", "text/javascript"),
        ("module.mjs", "text/javascript"),
        ("common.cjs", "text/javascript"),
        ("data.json", "application/json"),
        ("notes.txt", "text/plain"),
        ("logo.png", "image/png"),
        ("photo.jpg", "image/jpeg"),
        ("photo.jpeg", "image/jpeg"),
        ("anim.gif", "image/gif"),
        ("icon.svg", "image/svg+xml"),
        ("favicon.ico", "image/x-icon"),
        ("module.wasm", "application/wasm"),
        ("app.js.map", "application/json"),
        ("photo.webp", "image/webp"),
        ("photo.avif", "image/avif"),
        ("font.woff", "font/woff"),
        ("font.woff2", "font/woff2"),
        ("font.ttf", "font/ttf"),
        ("font.otf", "font/otf"),
        ("tile.pbf", "application/x-protobuf"),
        ("clip.mp4", "video/mp4"),
        ("clip.webm", "video/webm"),
        ("song.mp3", "audio/mpeg"),
        ("paper.pdf", "application/pdf"),
        ("feed.xml", "application/xml"),
        ("table.csv", "text/csv"),
        ("APP.JS", "text/javascript"),
        ("Module.MJS", "text/javascript"),
        ("LOGO.PNG", "image/png"),
        ("Font.WOFF2", "font/woff2"),
        ("archive.tar", "application/octet-stream"),
        ("no_extension", "application/octet-stream"),
    ];
    for (file_name, expected) in table {
        assert_eq!(
            served_type(file_name).await.as_deref(),
            Some(expected),
            "{file_name}",
        );
    }
}

/// Write one file whose name holds bytes that are not UTF-8.
fn write_raw_name(dir: &Path, name: &[u8], contents: &str) {
    use std::os::unix::ffi::OsStrExt;
    std::fs::write(dir.join(std::ffi::OsStr::from_bytes(name)), contents).unwrap();
}

#[camber::test]
async fn static_file_paths_are_percent_decoded_exactly_once() {
    let dir = temp_dir_with_files(&[
        ("with space.txt", "spaced"),
        ("café.txt", "accented"),
        ("100%.txt", "percent"),
        ("a%41.txt", "escaped once"),
        ("aA.txt", "escaped twice"),
        ("a+b.txt", "plus"),
    ]);
    let served = [
        ("with%20space.txt", "spaced"),
        ("caf%C3%A9.txt", "accented"),
        ("caf%c3%a9.txt", "accented"),
        ("100%25.txt", "percent"),
        ("a%2541.txt", "escaped once"),
        ("a+b.txt", "plus"),
    ];
    for (url_path, expected) in served {
        let answer = served_directly(dir.path(), url_path).await;
        assert_eq!(answer.status(), 200, "{url_path}");
        assert_eq!(answer.body(), expected, "{url_path}");
    }
}

#[camber::test]
async fn static_file_paths_refuse_escapes_that_name_no_servable_file() {
    let outer = temp_dir_with_files(&[("secret.txt", "outside the root")]);
    let root = outer.path().join("public");
    std::fs::create_dir(&root).unwrap();
    // Each literal name below is what the undecoded request would have named,
    // so a refusal here is the decoder's and not a missing file's.
    std::fs::write(root.join("%FF.txt"), "invalid literal").unwrap();
    std::fs::write(root.join("sub%2Finner.txt"), "slash literal").unwrap();
    std::fs::write(root.join("sub%5Cinner.txt"), "backslash literal").unwrap();
    std::fs::write(root.join("inner%00.txt"), "nul literal").unwrap();
    write_raw_name(&root, b"\xff.txt", "invalid bytes");
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub").join("inner.txt"), "inner").unwrap();

    let refused = [
        "..%2Fsecret.txt",
        "..%2fsecret.txt",
        "%2e%2e/secret.txt",
        "%2E%2E/secret.txt",
        "sub%2Finner.txt",
        "sub%5Cinner.txt",
        "inner%00.txt",
        "%FF.txt",
    ];
    for url_path in refused {
        assert_eq!(
            served_directly(&root, url_path).await.status(),
            404,
            "{url_path}",
        );
    }
    assert_eq!(served_directly(&root, "sub/inner.txt").await.status(), 200);
}

#[camber::test]
async fn static_file_paths_with_malformed_escapes_are_bad_requests() {
    let dir = temp_dir_with_files(&[]);
    // Each literal name below is what the undecoded request would have named,
    // so a 400 here is the syntax check's and not a missing file's.
    for literal in ["%zz.txt", "%4.txt", "trailing%"] {
        std::fs::write(dir.path().join(literal), "literal").unwrap();
    }

    // The syntax of the whole path is judged before any segment's meaning, so
    // a segment that names no file never hides a later malformed escape.
    let malformed = [
        "%zz.txt",
        "%4.txt",
        "trailing%",
        "%2e%2e/%zz.txt",
        "missing/%zz.txt",
        "%zz.txt/..",
    ];
    for url_path in malformed {
        assert_eq!(
            served_directly(dir.path(), url_path).await.status(),
            400,
            "{url_path}",
        );
    }
}

#[camber::test]
async fn static_files_route_answers_a_malformed_escape_with_400() {
    let dir = temp_dir_with_files(&[("%zz.txt", "literal")]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let refused: ClientResponse = http::get(&format!("http://{addr}/assets/%zz.txt"))
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);

    runtime::request_shutdown();
}

#[camber::test]
async fn static_files_route_decodes_the_captured_path() {
    let dir = temp_dir_with_files(&[("with space.txt", "spaced")]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let decoded: ClientResponse = http::get(&format!("http://{addr}/assets/with%20space.txt"))
        .await
        .unwrap();
    assert_eq!(decoded.status(), 200);
    assert_eq!(decoded.text().unwrap(), "spaced");

    runtime::request_shutdown();
}

/// The ten-byte file every range row reads.
const DIGITS: &str = "0123456789";

#[camber::test]
async fn static_file_ranges_answer_one_satisfiable_window() {
    let dir = temp_dir_with_files(&[("digits.txt", DIGITS)]);
    let rows: [(&str, &[u8], &str); 8] = [
        ("bytes=2-5", b"2345", "bytes 2-5/10"),
        ("bytes=7-", b"789", "bytes 7-9/10"),
        ("bytes=-3", b"789", "bytes 7-9/10"),
        ("bytes=-30", DIGITS.as_bytes(), "bytes 0-9/10"),
        ("bytes=8-100", b"89", "bytes 8-9/10"),
        (
            "bytes=0-99999999999999999999999",
            DIGITS.as_bytes(),
            "bytes 0-9/10",
        ),
        ("bytes=0-0", b"0", "bytes 0-0/10"),
        ("Bytes=1-2, ", b"12", "bytes 1-2/10"),
    ];
    for (range, body, content_range) in rows {
        let served = served_ranged(dir.path(), "digits.txt", &[("range", range)]).await;
        assert_eq!(
            RangedAnswer::of(&served),
            RangedAnswer::partial(body, content_range),
            "{range}",
        );
        assert_eq!(
            content_type(served.headers()),
            Some("text/plain"),
            "{range}"
        );
    }
}

#[camber::test]
async fn static_file_ranges_refuse_a_window_the_file_cannot_hold() {
    let dir = temp_dir_with_files(&[("digits.txt", DIGITS), ("empty.txt", "")]);
    let rows = [
        ("digits.txt", "bytes=10-", "bytes */10"),
        ("digits.txt", "bytes=10-12", "bytes */10"),
        ("digits.txt", "bytes=99999999999999999999999-", "bytes */10"),
        ("digits.txt", "bytes=-0", "bytes */10"),
        ("empty.txt", "bytes=0-", "bytes */0"),
        ("empty.txt", "bytes=-5", "bytes */0"),
    ];
    for (file_name, range, content_range) in rows {
        let served = served_ranged(dir.path(), file_name, &[("range", range)]).await;
        assert_eq!(
            RangedAnswer::of(&served),
            RangedAnswer::unsatisfiable(content_range),
            "{file_name} {range}",
        );
    }
}

#[camber::test]
async fn static_file_ranges_ignore_a_range_they_cannot_honor() {
    let dir = temp_dir_with_files(&[("digits.txt", DIGITS)]);
    let ignored: [&[(&str, &str)]; 10] = [
        &[],
        &[("range", "bytes=0-1,4-5")],
        &[("range", "bytes=5-2")],
        &[("range", "items=0-1")],
        &[("range", "bytes=abc")],
        &[("range", "bytes=+1-2")],
        &[("range", "bytes=")],
        &[("range", "bytes=-")],
        &[("range", "bytes=0-1"), ("if-range", "\"tag\"")],
        &[("range", "bytes=0-1"), ("range", "bytes=2-3")],
    ];
    for fields in ignored {
        let served = served_ranged(dir.path(), "digits.txt", fields).await;
        assert_eq!(
            RangedAnswer::of(&served),
            RangedAnswer::whole(DIGITS.as_bytes()),
            "{fields:?}",
        );
    }
}

#[camber::test]
async fn static_file_unranged_wrappers_never_advertise_ranges() {
    let dir = temp_dir_with_files(&[("digits.txt", DIGITS)]);
    let answers = [
        http::serve_file(dir.path(), "digits.txt").await.unwrap(),
        http::serve_file_with_limit(dir.path(), "digits.txt", 64)
            .await
            .unwrap(),
        http::serve_file_unbounded(dir.path(), "digits.txt")
            .await
            .unwrap(),
    ];
    for answer in &answers {
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.body(), DIGITS);
        assert_eq!(header(answer.headers(), "accept-ranges"), None);
        assert_eq!(header(answer.headers(), "content-range"), None);
    }
}

#[camber::test]
async fn static_file_ranges_clamp_the_window_to_the_ceiling() {
    let dir = temp_dir_with_files(&[("digits.txt", DIGITS)]);
    let ranged = |range: &'static str| {
        http::static_file(dir.path(), "digits.txt").ranges(&request_with(&[("range", range)]))
    };

    let clamped = ranged("bytes=2-")
        .max_bytes(4)
        .unwrap()
        .serve()
        .await
        .unwrap();
    assert_eq!(
        RangedAnswer::of(&clamped),
        RangedAnswer::partial(b"2345", "bytes 2-5/10"),
    );

    let opted_out = ranged("bytes=2-").unbounded().serve().await.unwrap();
    assert_eq!(
        RangedAnswer::of(&opted_out),
        RangedAnswer::partial(b"23456789", "bytes 2-9/10"),
    );

    let whole = ranged("bytes=0-1,3-4")
        .max_bytes(4)
        .unwrap()
        .serve()
        .await
        .expect_err("a whole file over its ceiling");
    assert!(
        matches!(
            whole,
            RuntimeError::LimitExceeded(http::ByteBoundary::StaticFile)
        ),
        "a whole answer keeps the ceiling refusal, got {whole:?}",
    );

    let zero = http::static_file(dir.path(), "digits.txt").max_bytes(0);
    assert!(
        matches!(zero, Err(RuntimeError::InvalidArgument(_))),
        "a zero maximum is refused",
    );
}

#[camber::test]
async fn static_file_range_short_read_is_an_io_failure() {
    let dir = temp_dir_with_files(&[("shrinking.txt", DIGITS)]);
    let controller = mock::static_file_worker(dir.path()).expect("one observer per root");
    controller
        .worker
        .pause_once(BlockingWorkerEdge::StaticFileMetadataObserved)
        .expect("one armed metadata checkpoint");

    let base = dir.path().to_path_buf();
    let reading = tokio::spawn(async move {
        http::static_file(&base, "shrinking.txt")
            .ranges(&request_with(&[("range", "bytes=2-7")]))
            .serve()
            .await
    });
    controller
        .worker
        .wait_until_paused(BlockingWorkerEdge::StaticFileMetadataObserved)
        .await
        .expect("the worker measured the file");
    // Truncates the opened file in place: the measured length now overstates it.
    std::fs::write(dir.path().join("shrinking.txt"), "0123").unwrap();
    controller
        .worker
        .release(BlockingWorkerEdge::StaticFileMetadataObserved)
        .expect("the measured worker resumes");

    let refusal = reading
        .await
        .expect("the read task")
        .expect_err("a window the file no longer holds");
    assert!(
        matches!(
            &refusal,
            RuntimeError::Io(error) if error.kind() == std::io::ErrorKind::UnexpectedEof
        ),
        "expected a short read to be an unexpected end, got {refusal:?}",
    );
}

/// Send one GET carrying a `Range` field through the public client.
async fn get_range(url: &str, range: &str) -> ClientResponse {
    http::client()
        .request("GET", url)
        .unwrap()
        .header("range", range)
        .unwrap()
        .send()
        .await
        .unwrap()
}

#[camber::test]
async fn static_files_route_honors_one_range() {
    let dir = temp_dir_with_files(&[("digits.txt", DIGITS)]);
    let mut router = Router::new();
    router.static_files("/assets", dir.path().to_str().unwrap());

    let addr = common::spawn_server(router);
    let url = format!("http://{addr}/assets/digits.txt");

    let partial = get_range(&url, "bytes=2-5").await;
    assert_eq!(partial.status(), 206);
    assert_eq!(partial.body_bytes(), b"2345");
    assert_eq!(partial.header("content-range"), Some(&b"bytes 2-5/10"[..]));
    assert_eq!(partial.header("accept-ranges"), Some(&b"bytes"[..]));

    let refused = get_range(&url, "bytes=10-").await;
    assert_eq!(refused.status(), 416);
    assert_eq!(refused.header("content-range"), Some(&b"bytes */10"[..]));

    let whole: ClientResponse = http::get(&url).await.unwrap();
    assert_eq!(whole.status(), 200);
    assert_eq!(whole.text().unwrap(), DIGITS);
    assert_eq!(whole.header("accept-ranges"), Some(&b"bytes"[..]));

    runtime::request_shutdown();
}
