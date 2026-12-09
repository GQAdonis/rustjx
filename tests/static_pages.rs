use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    routing::post,
};
use rustjx::{App, Assets, Metadata, Page};
use tower::ServiceExt;

const ASSETS: Assets = Assets {
    client: "client",
    styles: "body{}",
    pages: &["/", "/{slug}"],
    server: "globalThis.rustjxRender = page => 'built ' + page.props",
};

fn app(count: Arc<AtomicUsize>) -> App {
    App::new("en", ASSETS)
        .file_page("/")
        .page("/{slug}", move |page: Page| {
            let n = count.fetch_add(1, Ordering::SeqCst);
            async move {
                page.session_independent()
                    .render(n, Metadata::default())
                    .await
            }
        })
        .api("/submit", post(|| async { "posted" }))
}

#[tokio::test]
async fn static_documents_bypass_loaders_and_keep_dynamic_routes_and_navigation() {
    let dir = tempfile::tempdir().unwrap();
    let url = "https://example.test".parse::<url::Url>().unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    app(runs.clone())
        .prerender(url.clone(), ["/", "/docs"], dir.path())
        .await
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // A failed subsequent build must leave the previous complete release available.
    assert!(
        app(runs.clone())
            .prerender(url.clone(), ["/", "/bad/path"], dir.path())
            .await
            .is_err()
    );
    assert!(
        app(runs.clone())
            .with_static_dir(dir.path())
            .try_into_router("https://other.test".parse().unwrap())
            .is_err()
    );
    let router = app(runs.clone())
        .with_static_dir(dir.path())
        .into_router(url);
    let req = |path, accept| {
        Request::get(path)
            .header(header::ACCEPT, accept)
            .body(Body::empty())
            .unwrap()
    };
    let doc = router
        .clone()
        .oneshot(req("/docs", "text/html"))
        .await
        .unwrap();
    assert_eq!(doc.headers()[header::VARY], "Accept");
    let bytes = to_bytes(doc.into_body(), 8192).await.unwrap();
    assert!(std::str::from_utf8(&bytes).unwrap().contains("built 0"));
    let head = router
        .clone()
        .oneshot(Request::head("/docs").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        head.headers()[header::CONTENT_LENGTH],
        bytes.len().to_string()
    );
    assert!(to_bytes(head.into_body(), 8192).await.unwrap().is_empty());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let data = router
        .clone()
        .oneshot(req("/docs", "application/vnd.rustjx.page+json"))
        .await
        .unwrap();
    assert_eq!(
        data.headers()[header::CONTENT_TYPE],
        "application/vnd.rustjx.page+json"
    );
    for path in ["/docs?q=1", "/another"] {
        assert_eq!(
            router
                .clone()
                .oneshot(req(path, "text/html"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(runs.load(Ordering::SeqCst), 4);
    let mounted = axum::Router::new().nest("/nested", router.clone());
    let doc = mounted
        .oneshot(req("/nested/docs", "text/html"))
        .await
        .unwrap();
    let bytes = to_bytes(doc.into_body(), 8192).await.unwrap();
    assert!(
        std::str::from_utf8(&bytes)
            .unwrap()
            .contains("/nested/assets/")
    );
    assert_eq!(
        router
            .oneshot(Request::post("/submit").body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn request_specific_loader_requires_explicit_opt_in() {
    let app = App::new("en", ASSETS).page("/", |page: Page| async move {
        page.render("private", Metadata::default()).await
    });
    let dir = tempfile::tempdir().unwrap();
    assert!(
        app.prerender("https://example.test".parse().unwrap(), ["/"], dir.path())
            .await
            .is_err()
    );
    assert!(!dir.path().join("manifest.json").exists());
}

#[test]
fn discovery_only_lists_concrete_loader_free_pages() {
    let assets = Assets {
        pages: &["/", "/{locale}/about", "/news/{slug}", "/private"],
        ..ASSETS
    };
    let app = App::new("en", assets)
        .supported_locales(["en", "tr"])
        .file_page("/")
        .file_page("/{locale}/about")
        .file_page("/news/{slug}")
        .page("/private", |page: Page| async {
            page.render((), Metadata::default()).await
        });
    assert_eq!(app.static_paths(), ["/", "/en/about", "/tr/about"]);
}
