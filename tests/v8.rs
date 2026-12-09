#![cfg(feature = "v8")]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use rustjx::{App, Assets, Metadata, Page};
use tower::ServiceExt;
use url::Url;

const BUNDLE: &str = r#"
    let count = 0;
    globalThis.rustjxRender = ({props}) => {
        globalThis.seen = (globalThis.seen ?? 0) + 1;
        if (props === "throw") throw new Error("render failed");
        if (props === "invalid") return 42;
        return '<article>' + (++count) + '/' + globalThis.seen + '</article>';
    };
"#;

fn app(bundle: &'static str) -> App {
    App::new(
        "en",
        Assets {
            server: bundle,
            client: "",
            styles: "",
            pages: &["/{id}"],
        },
    )
}

fn router(app: App) -> Router {
    app.page_concurrency(4)
        .page(
            "/{id}",
            |page: Page, axum::extract::Path(id): axum::extract::Path<String>| async move {
                page.render(id, Metadata::default()).await
            },
        )
        .into_router(Url::parse("https://example.test/").unwrap())
}

async fn get(app: &Router, path: &str, accept: &str) -> (StatusCode, String) {
    let request = Request::get(path)
        .header("accept", accept)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn v8_isolates_requests_and_keeps_navigation_and_hydration_compatible() {
    for app in [
        app(BUNDLE),
        app(BUNDLE).with_v8_workers(2).unwrap(),
        app(BUNDLE).with_v8_snapshot_workers(1).unwrap(),
    ] {
        let pages = router(app);
        let requests = (0..12).map(|_| get(&pages, "/a%3Cb", "text/html"));
        for (status, html) in futures_util::future::join_all(requests).await {
            assert_eq!(status, StatusCode::OK);
            assert!(html.contains("<article>1/1</article>"));
            assert!(html.contains(r#""props":"a\u003cb""#));
        }
        for path in ["/throw", "/invalid"] {
            assert_eq!(
                get(&pages, path, "text/html").await.0,
                StatusCode::INTERNAL_SERVER_ERROR
            );
        }
        let (status, json) = get(&pages, "/throw", "application/vnd.rustjx.page+json").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["props"],
            "throw"
        );
        assert_eq!(get(&pages, "/ok", "text/html").await.0, StatusCode::OK);
    }
}

#[test]
fn default_worker_initializes_modules_before_serving() {
    let source = "throw new Error('module init')";
    let err = app(source)
        .try_into_router(Url::parse("https://example.test/").unwrap())
        .err()
        .unwrap();
    assert!(err.to_string().contains("module init"));
    assert!(app(source).with_v8_workers(1).is_ok());
}

#[test]
fn rejects_empty_pools_and_invalid_scripts_at_startup() {
    assert!(app(BUNDLE).with_v8_workers(0).is_err());
    assert!(app(BUNDLE).with_v8_snapshot_workers(0).is_err());
    let url = Url::parse("https://example.test/").unwrap();
    for error in [
        app("function {").try_into_router(url).err().unwrap(),
        app("function {").with_v8_workers(1).err().unwrap(),
        app("function {").with_v8_snapshot_workers(1).err().unwrap(),
    ] {
        assert!(error.to_string().contains("SyntaxError"), "{error}");
    }
}

#[test]
fn snapshot_reports_initializer_errors_and_missing_renderer() {
    for (source, message) in [
        ("throw new Error('init failed')", "init failed"),
        ("globalThis.rustjxRender = 12", "missing rustjxRender"),
    ] {
        let error = app(source).with_v8_snapshot_workers(1).err().unwrap();
        assert!(error.to_string().contains(message), "{error}");
    }
}

#[tokio::test]
async fn apps_use_their_own_compiled_bundle() {
    let first = router(app("globalThis.rustjxRender=()=>'first bundle'"));
    let second = router(app("globalThis.rustjxRender=()=>'second bundle'"));
    for (app, expected) in [
        (&first, "first bundle"),
        (&second, "second bundle"),
        (&first, "first bundle"),
    ] {
        assert!(get(app, "/ok", "text/html").await.1.contains(expected));
    }
}

#[tokio::test]
async fn a_serializer_panic_leaves_the_worker_available() {
    struct Broken;
    impl serde::Serialize for Broken {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            panic!("test serializer")
        }
    }

    let pages = app(BUNDLE)
        .with_v8_workers(1)
        .unwrap()
        .page(
            "/{id}",
            |page: Page, axum::extract::Path(id): axum::extract::Path<String>| async move {
                if id == "broken" {
                    page.render(Broken, Metadata::default()).await
                } else {
                    page.render(id, Metadata::default()).await
                }
            },
        )
        .into_router(Url::parse("https://example.test/").unwrap());
    assert_eq!(
        get(&pages, "/broken", "text/html").await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(get(&pages, "/ok", "text/html").await.0, StatusCode::OK);
}

#[tokio::test]
async fn mixed_workers_can_start_while_a_snapshot_worker_serves_requests() {
    let pages = router(app(BUNDLE).with_v8_snapshot_workers(1).unwrap());
    let start = std::sync::Arc::new(std::sync::Barrier::new(4));
    let mut tasks = Vec::new();
    for snapshot in [true, false, true, false] {
        let start = start.clone();
        tasks.push(tokio::task::spawn_blocking(move || {
            start.wait();
            let worker = if snapshot {
                app(BUNDLE).with_v8_snapshot_workers(1)
            } else {
                app(BUNDLE).with_v8_workers(1)
            };
            router(worker.unwrap())
        }));
    }
    for _ in 0..8 {
        assert!(
            get(&pages, "/ok", "text/html")
                .await
                .1
                .contains("<article>1/1</article>")
        );
    }
    for task in tasks {
        let worker = task.await.unwrap();
        assert!(
            get(&worker, "/ok", "text/html")
                .await
                .1
                .contains("<article>1/1</article>")
        );
    }
}
