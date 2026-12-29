use camber::http::{self, Response};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Sequence(AtomicUsize);
impl serde::Serialize for Sequence {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq((0..10000).inspect(|_| {
            self.0.fetch_add(1, Ordering::Relaxed);
        }))
    }
}

#[test]
fn bounded_encoding_stops_before_materializing_the_whole_sequence() {
    let values = Sequence(AtomicUsize::new(0));
    assert!(Response::json_with_limit(200, &values, 20).is_err());
    assert!(values.0.load(Ordering::Relaxed) < 20);
    assert_eq!(
        Response::json_with_limit(200, &"é", 4).unwrap().body(),
        "\"é\""
    );
    assert!(Response::json_with_limit(200, &"é", 3).is_err());
    assert!(
        http::client()
            .request("POST", "https://example.com")
            .unwrap()
            .json_with_limit(&values, 20)
            .is_err()
    );
    assert!(values.0.load(Ordering::Relaxed) < 40);
}

#[tokio::test]
async fn sse_refuses_oversize_json_without_an_event_prefix() {
    let mut router = http::Router::new();
    router.get_sse("/sync", |_, writer| {
        assert!(writer.json_with_limit(&"hello", 6).is_err());
        writer.json_with_limit(&"hello", 7)
    });
    router.get_sse_async("/async", |_, writer| async move {
        assert!(writer.json_with_limit(&"hello", 6).await.is_err());
        writer.json_with_limit(&"hello", 7).await
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = http::serve_background(listener, router).unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for path in ["sync", "async"] {
        let reply = client
            .get(format!("http://{addr}/{path}"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.text().await.unwrap(), "data: \"hello\"\n\n");
    }
    server.shutdown_and_join().await.unwrap();
}
