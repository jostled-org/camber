use crate::runtime_support as common;

use camber::http::{self, Request, Response, Router};
use camber::{RuntimeError, runtime, spawn};
use std::io::Write;

fn spawn_host_server(host_router: http::HostRouter) -> std::net::SocketAddr {
    let listener = camber::net::listen("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().tcp().unwrap();
    spawn(move || -> Result<(), RuntimeError> { http::serve_hosts(listener, host_router) });
    addr
}

fn get_with_host(addr: std::net::SocketAddr, path: &str, host: &str) -> crate::http::HttpResponse {
    // A raw request is required because Host selection is the wire contract.
    let mut stream = crate::http::connect(addr).unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    crate::http::read_http_response_bounded(&mut stream).unwrap()
}

#[test]
fn host_routing_dispatches_by_host_header() {
    common::test_runtime()
        .run(|| {
            let mut router_a = Router::new();
            router_a.get("/hello", |_req: &Request| async {
                Response::text(200, "from-a")
            });

            let mut router_b = Router::new();
            router_b.get("/hello", |_req: &Request| async {
                Response::text(200, "from-b")
            });

            let mut host_router = http::HostRouter::new();
            host_router.add("a.test", router_a);
            host_router.add("b.test", router_b);

            let addr = spawn_host_server(host_router);

            let response_a = get_with_host(addr, "/hello", "a.test");
            assert_eq!(response_a.status, 200);
            assert_eq!(response_a.body.as_ref(), b"from-a");

            let response_b = get_with_host(addr, "/hello", "b.test");
            assert_eq!(response_b.status, 200);
            assert_eq!(response_b.body.as_ref(), b"from-b");

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_routing_falls_back_to_default() {
    common::test_runtime()
        .run(|| {
            let mut router_a = Router::new();
            router_a.get("/hello", |_req: &Request| async {
                Response::text(200, "from-a")
            });

            let mut default_router = Router::new();
            default_router.get("/hello", |_req: &Request| async {
                Response::text(200, "default")
            });

            let mut host_router = http::HostRouter::new();
            host_router.add("a.test", router_a);
            host_router.set_default(default_router);

            let addr = spawn_host_server(host_router);

            let response = get_with_host(addr, "/hello", "unknown.test");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"default");

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_routing_returns_404_without_default() {
    common::test_runtime()
        .run(|| {
            let mut router_a = Router::new();
            router_a.get("/hello", |_req: &Request| async {
                Response::text(200, "from-a")
            });

            let mut host_router = http::HostRouter::new();
            host_router.add("a.test", router_a);

            let addr = spawn_host_server(host_router);

            let response = get_with_host(addr, "/hello", "unknown.test");
            assert_eq!(response.status, 404);

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_matches_correct_host_after_freeze() {
    common::test_runtime()
        .run(|| {
            // Register 5 hosts in non-sorted order
            let hosts = [
                "delta.test",
                "alpha.test",
                "echo.test",
                "bravo.test",
                "charlie.test",
            ];
            let mut host_router = http::HostRouter::new();

            for host in &hosts {
                let mut router = Router::new();
                let tag: Box<str> = (*host).into();
                router.get("/id", move |_req: &Request| {
                    let tag = tag.clone();
                    async move { Response::text(200, tag.as_ref()) }
                });
                host_router.add(host, router);
            }

            let addr = spawn_host_server(host_router);

            // Dispatch requests for each host and verify correct routing
            for host in &hosts {
                let response = get_with_host(addr, "/id", host);
                assert_eq!(response.status, 200, "expected 200 for host {host}");
                assert_eq!(
                    response.body.as_ref(),
                    host.as_bytes(),
                    "wrong router matched for host {host}"
                );
            }

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_returns_fallback_for_unknown_host() {
    common::test_runtime()
        .run(|| {
            let hosts = ["alpha.test", "bravo.test", "charlie.test"];
            let mut host_router = http::HostRouter::new();

            for host in &hosts {
                let mut router = Router::new();
                router.get("/id", |_req: &Request| async {
                    Response::text(200, "named")
                });
                host_router.add(host, router);
            }

            let mut fallback = Router::new();
            fallback.get("/id", |_req: &Request| async {
                Response::text(200, "fallback")
            });
            host_router.set_default(fallback);

            let addr = spawn_host_server(host_router);

            let response = get_with_host(addr, "/id", "unknown.test");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"fallback");

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_routing_strips_port_from_host_header() {
    common::test_runtime()
        .run(|| {
            let mut router_a = Router::new();
            router_a.get("/hello", |_req: &Request| async {
                Response::text(200, "from-a")
            });

            let mut host_router = http::HostRouter::new();
            host_router.add("a.test", router_a);

            let addr = spawn_host_server(host_router);

            let response = get_with_host(addr, "/hello", "a.test:8080");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"from-a");

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_matches_uppercase_host_header() {
    common::test_runtime()
        .run(|| {
            let mut router = Router::new();
            router.get("/hello", |_req: &Request| async {
                Response::text(200, "from-example")
            });

            let mut host_router = http::HostRouter::new();
            host_router.add("example.com", router);

            let addr = spawn_host_server(host_router);

            let response = get_with_host(addr, "/hello", "EXAMPLE.COM");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"from-example");

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_matches_mixed_case_host_header_with_port() {
    common::test_runtime()
        .run(|| {
            let mut router = Router::new();
            router.get("/hello", |_req: &Request| async {
                Response::text(200, "from-app")
            });

            let mut host_router = http::HostRouter::new();
            host_router.add("app.example.com", router);

            let addr = spawn_host_server(host_router);

            let response = get_with_host(addr, "/hello", "App.Example.Com:8080");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"from-app");

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn malformed_authorities_are_rejected_before_default_routing() {
    common::test_runtime()
        .run(|| {
            let mut fallback = Router::new();
            fallback.get("/hello", |_req: &Request| async {
                Response::text(200, "default")
            });
            let mut host_router = http::HostRouter::new();
            host_router.set_default(fallback);
            let addr = spawn_host_server(host_router);

            for authority in ["example.com:not-a-port", "[::1", "user@example.com"] {
                let response = get_with_host(addr, "/hello", authority);
                assert_eq!(
                    response.status, 400,
                    "malformed authority reached the default router: {authority}"
                );
            }

            runtime::request_shutdown();
        })
        .unwrap();
}

/// A child router that answers `/hello` with `body`.
fn answering(body: &'static str) -> Router {
    let mut router = Router::new();
    router.get("/hello", move |_req: &Request| async move {
        Response::text(200, body)
    });
    router
}

/// A host router that registers `first` and then `second`.
fn hosts(first: &str, second: &str) -> http::HostRouter {
    let mut host_router = http::HostRouter::new();
    host_router.add(first, answering("first"));
    host_router.add(second, answering("second"));
    host_router
}

/// Serve `host_router` at an address this test still holds, and return the refusal.
///
/// The address stays bound for the whole call. A terminal that tried to bind
/// it would fail with `Io`, so an `InvalidArgument` here proves the refusal
/// came before any listener was bound.
fn refused_before_bind(host_router: http::HostRouter) -> Box<str> {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = held.local_addr().unwrap().to_string();
    let result = http::server_hosts(host_router).serve(&addr);
    drop(held);
    match result {
        Err(RuntimeError::InvalidArgument(message)) => message,
        other => panic!("expected a host refusal before bind, got {other:?}"),
    }
}

/// Serve `host_router` on a listener the caller bound, and return the refusal.
fn refused_on_listener(host_router: http::HostRouter) -> Box<str> {
    let listener = camber::net::listen("127.0.0.1:0").unwrap();
    match http::serve_hosts(listener, host_router) {
        Err(RuntimeError::InvalidArgument(message)) => message,
        other => panic!("expected a host refusal, got {other:?}"),
    }
}

#[test]
fn host_router_refuses_the_same_host_added_twice() {
    common::test_runtime()
        .run(|| {
            let message = refused_before_bind(hosts("dup.test", "dup.test"));
            assert!(
                message.contains("dup.test"),
                "refusal names no host: {message}"
            );

            let message = refused_on_listener(hosts("dup.test", "dup.test"));
            assert!(
                message.contains("dup.test"),
                "refusal names no host: {message}"
            );

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_refuses_hosts_equal_after_case_normalization() {
    common::test_runtime()
        .run(|| {
            let message = refused_before_bind(hosts("Dup.Test", "dup.TEST"));
            assert!(
                message.contains("dup.test"),
                "refusal names no host: {message}"
            );

            let message = refused_on_listener(hosts("Dup.Test", "dup.TEST"));
            assert!(
                message.contains("dup.test"),
                "refusal names no host: {message}"
            );

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_serves_hosts_that_differ_after_normalization() {
    common::test_runtime()
        .run(|| {
            let addr = spawn_host_server(hosts("Api.Test", "api.test.internal"));

            let response = get_with_host(addr, "/hello", "api.test");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"first");

            let response = get_with_host(addr, "/hello", "API.TEST.INTERNAL:8080");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"second");

            runtime::request_shutdown();
        })
        .unwrap();
}

/// A host router with one child under `host`.
fn single(host: &str) -> http::HostRouter {
    let mut host_router = http::HostRouter::new();
    host_router.add(host, answering("first"));
    host_router
}

#[test]
fn host_router_refuses_hosts_lookup_can_never_select() {
    common::test_runtime()
        .run(|| {
            for host in [
                "a.test:8080",
                "[::1]:8080",
                "",
                "[::1",
                "user@a.test",
                "a.test/path",
                "a test",
            ] {
                let message = refused_before_bind(single(host));
                assert!(
                    message.contains(&format!("{host:?}")),
                    "refusal does not name {host:?}: {message}"
                );

                let message = refused_on_listener(single(host));
                assert!(
                    message.contains(&format!("{host:?}")),
                    "refusal does not name {host:?}: {message}"
                );
            }

            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn host_router_serves_a_bracketed_ipv6_host() {
    common::test_runtime()
        .run(|| {
            let addr = spawn_host_server(single("[::1]"));

            let response = get_with_host(addr, "/hello", "[::1]:8080");
            assert_eq!(response.status, 200);
            assert_eq!(response.body.as_ref(), b"first");

            runtime::request_shutdown();
        })
        .unwrap();
}
