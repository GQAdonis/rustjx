use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Extension, Router,
    extract::{FromRequestParts, Request, State},
    handler::Handler,
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{Html, IntoResponse, Response},
    routing::{MethodRouter, any, get},
};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use url::Url;

use crate::{
    Metadata, RedirectKind, Revalidator,
    assets::{self, ClientAssets},
    metadata::{escape, public_url_allowed},
    redirect::Rule,
    revalidation::{PageStamp, events},
};

#[derive(Clone, Copy)]
pub struct Assets {
    pub server: &'static str,
    pub client: &'static str,
    pub styles: &'static str,
    pub pages: &'static [&'static str],
}

/// Embed the React build for an application with explicitly registered handlers.
#[macro_export]
macro_rules! assets {
    () => {{
        // Earlier build snapshots contain only the asset tuple.
        #[allow(unused_macros)]
        macro_rules! __rustjx_snapshot {
            ($assets:expr, $routes:expr, $default:expr, $supported:expr) => {
                $assets
            };
            ($assets:expr, $routes:expr) => {
                $assets
            };
        }
        let (server, client, styles, pages) =
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/dist/assets.rs"));
        $crate::Assets {
            server,
            client,
            pages,
            styles,
        }
    }};
}

/// Attach CLI-generated HTML to an explicitly constructed application.
#[macro_export]
macro_rules! built_html {
    ($app:expr) => {{
        let attach: fn($crate::App) -> $crate::App =
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/dist/static-html.rs"));
        attach($app)
    }};
}

/// Create an application with GET routes discovered from app/**/page.tsx.
/// A sibling page.rs can define a load handler for its page.
#[macro_export]
macro_rules! app {
    () => { $crate::app!(@build None) };
    ($lang:expr) => { $crate::app!(@build Some($lang)) };
    (@build $override:expr) => {{
        #[allow(unused_macros)]
        macro_rules! __rustjx_built_html {
            ($app:expr) => { $crate::built_html!($app) };
        }
        macro_rules! __rustjx_snapshot {
            ($assets:expr, $routes:expr) => {
                __rustjx_snapshot!($assets, $routes, "en", &[])
            };
            ($assets:expr, $routes:expr, $default:expr, $supported:expr) => {{
                let (server, client, styles, pages) = $assets;
                let register: fn($crate::App) -> $crate::App = $routes;
                let supported: &[&str] = $supported;
                let lang: Option<&str> = $override;
                let app = $crate::App::new(lang.unwrap_or($default), $crate::Assets {
                    server, client, styles, pages
                });
                register(app.supported_locales(supported))
            }};
        }
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/dist/assets.rs"))
    }};
}

#[derive(Clone)]
struct PageRoute(String);

#[derive(Clone)]
struct PageLocale(String);

pub struct App {
    file_paths: BTreeSet<String>,
    pub(crate) built_html: Option<crate::static_pages::BuiltHtml>,
    pub(crate) static_dir: Option<std::path::PathBuf>,
    #[cfg(feature = "v8")]
    v8: Option<crate::v8_renderer::Pool>,
    pub(crate) default_address: &'static str,
    schema_version: String,
    engine: Router<Site>,
    client_assets: ClientAssets,
    pub(crate) drain_timeout: Duration,
    page_concurrency: usize,
    page_queue_capacity: Option<usize>,
    page_queue_timeout: Duration,
    stream_limit: usize,
    revalidator: Revalidator,
    redirects: Router,
    router: Router<Site>,
    patterns: BTreeMap<String, String>,
    lang: String,
    supported_locales: BTreeSet<String>,
    assets: Assets,
    metadata: BTreeMap<String, Metadata>,
    client_cache: Duration,
}

impl App {
    pub fn new(lang: &str, assets: Assets) -> Self {
        Self {
            file_paths: BTreeSet::new(),
            built_html: None,
            static_dir: None,
            #[cfg(feature = "v8")]
            v8: None,
            default_address: "127.0.0.1:3000",
            schema_version: String::new(),
            engine: Router::new()
                .route(assets::EVENTS, get(events))
                .route(assets::VERSIONED, get(assets::versioned))
                .route(
                    assets::CLIENT,
                    get(move || async move {
                        (
                            [
                                (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                                (header::CACHE_CONTROL, "no-cache"),
                            ],
                            assets.client,
                        )
                    }),
                )
                .route(
                    assets::STYLES,
                    get(move || async move {
                        (
                            [
                                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                                (header::CACHE_CONTROL, "no-cache"),
                            ],
                            assets.styles,
                        )
                    }),
                ),
            client_assets: ClientAssets::new(assets),
            drain_timeout: Duration::from_secs(30),
            page_concurrency: std::thread::available_parallelism().map_or(1, |n| n.get()),
            page_queue_capacity: None,
            page_queue_timeout: Duration::from_secs(15),
            stream_limit: 256,
            router: Router::new(),
            patterns: BTreeMap::new(),
            revalidator: Revalidator::new(),
            redirects: Router::new(),
            lang: lang.into(),
            supported_locales: BTreeSet::new(),
            assets,
            metadata: BTreeMap::new(),
            client_cache: Duration::ZERO,
        }
    }

    #[doc(hidden)]
    pub fn with_build_address(mut self, address: &'static str) -> Self {
        self.default_address = address;
        self
    }

    /// Set the language tags accepted by a [locale] page segment.
    /// The default language passed to the constructor is always supported.
    pub fn supported_locales(mut self, locales: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        self.supported_locales = locales
            .into_iter()
            .map(|tag| tag.as_ref().to_owned())
            .collect();
        self
    }

    /// Obtain the same handle that request handlers can extract.
    pub fn revalidator(&self) -> Revalidator {
        self.revalidator.clone()
    }

    /// Default lifetime of visited pages in the client router. Disabled by default.
    pub fn client_cache(mut self, lifetime: Duration) -> Self {
        self.client_cache = lifetime;
        self
    }

    /// Use ordinary V8 workers for per-request module initialization. Each worker compiles the trusted server
    /// bundle once and runs it in a fresh JavaScript context for every request.
    /// Returns an error if a worker fails to start or the bundle cannot compile.
    #[cfg(feature = "v8")]
    pub fn with_v8_workers(mut self, count: usize) -> std::io::Result<Self> {
        self.v8 = Some(crate::v8_renderer::Pool::new(self.assets.server, count)?);
        Ok(self)
    }

    /// Initialize a deterministic server bundle once per worker, then restore
    /// that template into a fresh V8 context for each HTML render. Module-level
    /// initializers must be snapshot-compatible and independent of request time.
    #[cfg(feature = "v8")]
    pub fn with_v8_snapshot_workers(mut self, count: usize) -> std::io::Result<Self> {
        self.v8 = Some(crate::v8_renderer::Pool::from_snapshot(
            self.assets.server,
            count,
        )?);
        Ok(self)
    }

    #[doc(hidden)]
    pub fn with_built_html(
        mut self,
        manifest: &'static [u8],
        files: &'static [(&'static str, &'static [u8])],
    ) -> Self {
        self.built_html = Some(crate::static_pages::BuiltHtml { manifest, files });
        self
    }

    /// Maximum simultaneous extracted pages, including data loading and rendering.
    pub fn page_concurrency(mut self, limit: usize) -> Self {
        self.page_concurrency = limit;
        self
    }

    /// Allow up to `capacity` page requests to wait for an active slot in FIFO order.
    /// By default, waiting requests share a FIFO queue with no count limit.
    /// Each request can wait up to 15 seconds to start. A full configured queue
    /// or an expired wait returns HTTP 503. Set either value to zero to disable waiting.
    pub fn page_queue(mut self, capacity: usize, timeout: Duration) -> Self {
        self.page_queue_capacity = Some(capacity);
        self.page_queue_timeout = timeout;
        self
    }

    /// Maximum number of live revalidation subscriptions per server instance.
    pub fn stream_limit(mut self, limit: usize) -> Self {
        self.stream_limit = limit;
        self
    }

    /// Change this when Rust changes a props contract independently of the React assets.
    pub fn schema_version(mut self, version: impl Into<String>) -> Self {
        self.schema_version = version.into();
        self
    }

    /// Also serve the content-addressed script and stylesheet of another release.
    pub fn retain_assets(mut self, assets: Assets) -> Self {
        self.client_assets.insert(assets);
        self
    }

    /// Maximum time to drain connections after a built-in server begins shutdown.
    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Register defaults at "/" or a section, e.g. "/blog".
    pub fn layout_metadata(mut self, route: &str, metadata: Metadata) -> Self {
        self.metadata.insert(route.to_owned(), metadata);
        self
    }

    // Axum can merge different HTTP methods only when capture names also agree.
    fn register_pattern(&mut self, route: &str) {
        let shape = route
            .split('/')
            .map(|segment| crate::capture_shape(segment).unwrap_or(segment))
            .collect::<Vec<_>>()
            .join("/");
        let registered = self
            .patterns
            .entry(shape)
            .or_insert_with(|| route.to_owned());
        assert!(
            registered == route,
            "conflicting route patterns {registered} and {route}: use the same parameter names for all methods"
        );
    }

    /// Concrete loader-free routes, including known locale variants.
    pub fn static_paths(&self) -> Vec<String> {
        let mut paths = BTreeSet::new();
        for route in &self.file_paths {
            let rest = route.replace("{locale}", "");
            if rest.contains(['{', '}']) {
                continue;
            }
            if route.contains("{locale}") {
                for locale in std::iter::once(&self.lang).chain(&self.supported_locales) {
                    paths.insert(route.replace("{locale}", locale));
                }
            } else {
                paths.insert(route.clone());
            }
        }
        paths.into_iter().collect()
    }

    #[doc(hidden)]
    pub fn file_page(mut self, route: &str) -> Self {
        self.file_paths.insert(route.to_owned());
        self.page(route, |page: Page, axum::extract::Path(params): axum::extract::Path<BTreeMap<String, String>>| async move {
            let mut response = page.render(serde_json::json!({ "params": params }), Metadata::default()).await;
            if response.status() == StatusCode::OK {
                response.extensions_mut().insert(crate::static_pages::RenderedDocument);
            }
            response
        })
    }

    pub fn page<H, T>(mut self, route: &str, handler: H) -> Self
    where
        H: Handler<T, Site>,
        T: 'static,
    {
        assert!(
            !matches!(route, assets::EVENTS | assets::CLIENT | assets::STYLES)
                && !assets::versioned_path(route),
            "GET {route} is reserved by RustJX"
        );
        assert!(
            self.assets.pages.contains(&route),
            "missing React page for {route}"
        );
        self.register_pattern(route);
        let page = if let Some(index) = route.split('/').position(|part| part == "{locale}") {
            get(move |State(site): State<Site>, mut request: Request| {
                let handler = handler.clone();
                async move {
                    // Axum strips the parent prefix when this router is mounted.
                    let segment = request
                        .uri()
                        .path()
                        .split('/')
                        .nth(index)
                        .unwrap_or_default();
                    let locale = percent_encoding::percent_decode_str(segment)
                        .decode_utf8()
                        .ok();
                    if let Some(tag) = locale.filter(|tag| {
                        tag.as_ref() == site.0.lang
                            || site.0.supported_locales.contains(tag.as_ref())
                    }) {
                        let locale = PageLocale(tag.into_owned());
                        request.extensions_mut().insert(locale);
                        return handler.call(request, site).await;
                    }
                    let (mut parts, _) = request.into_parts();
                    match Page::from_request_parts(&mut parts, &site).await {
                        Ok(page) => page.not_found().await,
                        Err(status) => status.into_response(),
                    }
                }
            })
        } else {
            get(handler)
        };
        self.router = self
            .router
            .route(route, page.layer(Extension(PageRoute(route.into()))));
        self
    }

    #[track_caller]
    pub fn api(mut self, route: &str, methods: MethodRouter<Site>) -> Self {
        assert!(
            !assets::versioned_path(route),
            "{route} is reserved for RustJX assets"
        );
        if matches!(route, assets::EVENTS | assets::CLIENT | assets::STYLES) {
            // Axum checks method overlap here and reports the reserved method and path.
            self.engine = self.engine.route(route, methods);
            return self;
        }
        self.register_pattern(route);
        self.router = self.router.route(route, methods);
        self
    }

    pub fn redirect(mut self, source: &str, destination: &str, kind: RedirectKind) -> Self {
        let rule = Rule::new(source, destination, kind);
        self.redirects = self.redirects.route(
            source,
            any(
                move |original: axum::extract::OriginalUri, uri: axum::http::Uri| async move {
                    rule.respond(&uri, crate::mount_path(Some(&original), &uri))
                },
            ),
        );
        self
    }

    pub(crate) fn build_id(&self) -> String {
        self.assets.compatibility_id(
            &self.schema_version,
            &self.lang,
            self.supported_locales.iter().map(String::as_str),
        )
    }

    /// Build an Axum router. Panics if V8 workers cannot start or the URL is invalid.
    /// Use `try_into_router` to handle startup errors. Boa hosts should configure
    /// their Tokio runtime with `thread_stack_size(rustjx::SSR_STACK_SIZE)`.
    pub fn into_router(self, public_url: Url) -> Router {
        self.try_into_router(public_url)
            .expect("could not start RustJX router")
    }

    /// Build an Axum router, reporting invalid URLs and renderer startup errors.
    pub fn try_into_router(self, public_url: Url) -> std::io::Result<Router> {
        if !public_url_allowed(&public_url) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected a credential-free HTTP(S) public URL",
            ));
        }
        let assets = self.assets;
        let build_id = self.build_id();
        let documents = if std::env::var("RUSTJX_STATIC_HTML").as_deref() == Ok("0") {
            None
        } else if let Some(dir) = self.static_dir.as_ref() {
            Some(crate::static_pages::Documents::open(
                dir,
                &public_url,
                &build_id,
            )?)
        } else if let Some(built) = self.built_html {
            built.documents(&public_url, &build_id)?
        } else {
            None
        };
        let site = Site(Arc::new(Settings {
            build_id,
            client_assets: self.client_assets,
            revalidator: self.revalidator,
            #[cfg(feature = "v8")]
            v8: match self.v8 {
                Some(pool) => pool.into(),
                None if documents.is_some() || assets.server.is_empty() => {
                    tokio::sync::OnceCell::new()
                }
                None => crate::v8_renderer::Pool::from_snapshot(assets.server, 1)?.into(),
            },
            #[cfg(not(feature = "v8"))]
            initialized: Mutex::new(false),
            render_slots: Arc::new(Semaphore::new(self.page_concurrency)),
            queue_slots: if self.page_concurrency == 0 {
                Some(Semaphore::new(0))
            } else {
                self.page_queue_capacity.map(Semaphore::new)
            },
            queue_timeout: self.page_queue_timeout,
            blocking_slots: Arc::new(Semaphore::new(self.page_concurrency)),
            bundle: assets.server,
            public_url,
            lang: self.lang,
            supported_locales: self.supported_locales,
            metadata: self.metadata,
            client_cache: self.client_cache,
        }));
        let router = match documents {
            Some(documents) => self.router.layer(axum::middleware::from_fn_with_state(
                documents,
                crate::static_pages::serve,
            )),
            None => self.router,
        };
        let pages = router
            .fallback(|page: Page| async move { page.not_found().await })
            .with_state(site.clone());
        Ok(self
            .engine
            .layer(Extension(Arc::new(Semaphore::new(self.stream_limit))))
            .with_state(site)
            .fallback_service(self.redirects.fallback_service(pages)))
    }
}

struct Settings {
    build_id: String,
    client_assets: ClientAssets,
    revalidator: Revalidator,
    #[cfg(feature = "v8")]
    v8: tokio::sync::OnceCell<crate::v8_renderer::Pool>,
    #[cfg(not(feature = "v8"))]
    initialized: Mutex<bool>,
    render_slots: Arc<Semaphore>,
    queue_slots: Option<Semaphore>,
    queue_timeout: Duration,
    blocking_slots: Arc<Semaphore>,
    bundle: &'static str,
    public_url: Url,
    lang: String,
    supported_locales: BTreeSet<String>,
    metadata: BTreeMap<String, Metadata>,
    client_cache: Duration,
}

#[derive(Clone)]
pub struct Site(Arc<Settings>);

impl Site {
    async fn submit_page(
        self,
        html: bool,
        work: impl FnOnce(Option<HtmlWorker>) + Send + 'static,
    ) -> std::io::Result<()> {
        if !html {
            tokio::task::spawn_blocking(move || work(None));
            return Ok(());
        }
        #[cfg(feature = "v8")]
        {
            self.0
                .v8
                .get_or_try_init(|| async {
                    let bundle = self.0.bundle;
                    tokio::task::spawn_blocking(move || {
                        crate::v8_renderer::Pool::from_snapshot(bundle, 1)
                    })
                    .await?
                })
                .await?
                .submit(move |runtime| work(Some(HtmlWorker::V8(runtime))))
        }
        #[cfg(not(feature = "v8"))]
        {
            tokio::task::spawn_blocking(move || {
                work(Some(HtmlWorker::Boa(self.0.bundle, &self.0.initialized)))
            });
            Ok(())
        }
    }

    async fn acquire_page_slot(&self) -> Result<OwnedSemaphorePermit, StatusCode> {
        let slots = &self.0.render_slots;
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            return Ok(permit);
        }
        if self.0.queue_timeout.is_zero() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let _waiting = self
            .0
            .queue_slots
            .as_ref()
            .map(Semaphore::try_acquire)
            .transpose()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        tokio::time::timeout(self.0.queue_timeout, slots.clone().acquire_owned())
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }

    pub(crate) fn client_assets(&self) -> &ClientAssets {
        &self.0.client_assets
    }

    pub fn revalidator(&self) -> Revalidator {
        self.0.revalidator.clone()
    }
}

pub(crate) const PAGE_MEDIA_TYPE: &str = "application/vnd.rustjx.page+json";

/// Extract in an Axum page handler alongside Path, Query or other extractors.
pub struct Page {
    extra_head: String,
    locale: String,
    mount: String,
    session_independent: bool,
    permit: OwnedSemaphorePermit,
    cache_control: HeaderValue,
    stamp: PageStamp,
    client_cache: Duration,
    wants_data: bool,
    site: Site,
    route: String,
}

impl FromRequestParts<Site> for Page {
    type Rejection = StatusCode;
    async fn from_request_parts(parts: &mut Parts, site: &Site) -> Result<Self, Self::Rejection> {
        let permit = site.acquire_page_slot().await?;
        let route = parts
            .extensions
            .get::<PageRoute>()
            .map(|r| r.0.as_str())
            .unwrap_or("/");
        Ok(Self {
            extra_head: String::new(),
            locale: parts
                .extensions
                .get::<PageLocale>()
                .map_or(&site.0.lang, |locale| &locale.0)
                .clone(),
            mount: crate::mount_path(parts.extensions.get(), &parts.uri).to_owned(),
            session_independent: false,
            permit,
            cache_control: HeaderValue::from_static("private"),
            stamp: site.0.revalidator.stamp(parts.uri.path(), route),
            wants_data: parts.headers.get(header::ACCEPT).is_some_and(|accept| {
                accept
                    .as_bytes()
                    .eq_ignore_ascii_case(PAGE_MEDIA_TYPE.as_bytes())
            }),
            site: site.clone(),
            client_cache: site.0.client_cache,
            route: route.into(),
        })
    }
}

impl Page {
    /// The language selected for this request, including the default on unprefixed pages.
    pub fn locale(&self) -> &str {
        &self.locale
    }

    /// Add a named meta tag to this page's HTML and client navigation head.
    pub fn meta_name(mut self, name: &str, content: &str) -> Self {
        self.extra_head.push_str(&format!(
            r#"<meta data-rustjx-head name="{}" content="{}">"#,
            escape(name),
            escape(content)
        ));
        self
    }

    /// Add a property meta tag, such as an Open Graph property.
    pub fn meta_property(mut self, property: &str, content: &str) -> Self {
        self.extra_head.push_str(&format!(
            r#"<meta data-rustjx-head property="{}" content="{}">"#,
            escape(property),
            escape(content)
        ));
        self
    }

    /// Embed structured data as inert JSON. Escape less-than signs for HTML script parsing.
    pub fn json_ld(mut self, data: &serde_json::Value) -> Self {
        let json = data.to_string().replace('<', "\\u003c");
        self.extra_head.push_str(&format!(
            r#"<script data-rustjx-head type="application/ld+json">{json}</script>"#
        ));
        self
    }

    /// Declare that this entire representation is the same across sessions.
    /// A positive client cache lifetime can then enable reuse by URL.
    pub fn session_independent(mut self) -> Self {
        self.session_independent = true;
        self
    }

    /// HTTP policy for the HTML and navigation representations of this page.
    pub fn cache_control(mut self, value: HeaderValue) -> Self {
        self.cache_control = value;
        self
    }

    /// Override this response's client cache lifetime. Zero disables reuse.
    pub fn client_cache(mut self, lifetime: Duration) -> Self {
        self.client_cache = lifetime;
        self
    }

    pub async fn render(
        self,
        props: impl Serialize + Send + 'static,
        metadata: Metadata,
    ) -> Response {
        self.document(props, metadata, StatusCode::OK).await
    }

    pub async fn not_found(mut self) -> Response {
        self.route = "#not-found".into();
        self.document(
            (),
            Metadata {
                robots: Some("noindex".into()),
                ..Metadata::title("404")
            },
            StatusCode::NOT_FOUND,
        )
        .await
    }

    async fn document(
        self,
        props: impl Serialize + Send + 'static,
        metadata: Metadata,
        status: StatusCode,
    ) -> Response {
        let settings = &self.site.0;
        let mut resolved = settings.metadata.get("/").cloned().unwrap_or_default();
        let mut prefix = String::new();
        for segment in self.route.split('/').filter(|s| !s.is_empty()) {
            prefix.push('/');
            prefix.push_str(segment);
            if let Some(layer) = settings.metadata.get(&prefix) {
                resolved.inherit(layer);
            }
        }
        resolved.inherit(&metadata);
        if status == StatusCode::NOT_FOUND {
            resolved.canonical = None;
        }
        let mut head = resolved.head(&settings.public_url);
        if status.is_success() {
            head.push_str(&self.extra_head);
        }
        let lang = escape(&self.locale);
        #[derive(Serialize)]
        struct Input<T> {
            lang: String,
            #[serde(rename = "buildId")]
            build_id: String,
            mount: String,
            #[serde(rename = "sessionIndependent")]
            session_independent: bool,
            view: String,
            props: T,
            #[serde(rename = "cacheSeconds")]
            cache_seconds: u64,
            revalidation: PageStamp,
        }
        let mount = escape(&self.mount);
        let input = Input {
            lang: self.locale,
            build_id: settings.build_id.clone(),
            mount: self.mount,
            session_independent: self.session_independent,
            view: self.route,
            revalidation: self.stamp,
            cache_seconds: if self.session_independent && status == StatusCode::OK {
                self.client_cache.as_secs()
            } else {
                0
            },
            props,
        };
        let site = self.site;
        let dispatcher = site.clone();
        let html_request = !self.wants_data;
        // A cancelled request frees page admission even if its worker cannot dequeue the job yet.
        // Keep a separate slot until the submitted closure actually exits.
        let submission = site
            .0
            .blocking_slots
            .clone()
            .acquire_owned()
            .await
            .expect("render submission semaphore is never closed");
        let (tx, rx) = oneshot::channel();
        let respond = move |tx: oneshot::Sender<Response>, worker: Option<HtmlWorker>| {
            let permit = self.permit;
            if tx.is_closed() {
                return;
            }
            let result = match worker {
                None => {
                    #[derive(Serialize)]
                    struct Navigation<T> {
                        #[serde(flatten)]
                        page: Input<T>,
                        head: String,
                    }
                    serde_json::to_vec(&Navigation { page: input, head })
                        .map(|body| {
                            (status, [(header::CONTENT_TYPE, PAGE_MEDIA_TYPE)], body)
                                .into_response()
                        })
                        .map_err(server_error)
                }
                Some(worker) => {
                    let Some(result) = worker.render(&input, &tx) else {
                        return;
                    };
                    let script = &site.0.client_assets.script;
                    let stylesheet = &site.0.client_assets.stylesheet;
                    result.map(|page| (status, Html(format!(
                        r#"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">{head}<link rel="stylesheet" href="{mount}{stylesheet}"></head><body><div id="root">{}</div><script type="application/json" id="props">{}</script><script defer src="{mount}{script}"></script></body></html>"#,
                        page.html, page.props_json
                    ))).into_response()).map_err(server_error)
                }
            };
            let response = match result {
                Ok(mut response) => {
                    if html_request && self.session_independent && status == StatusCode::OK {
                        response
                            .extensions_mut()
                            .insert(crate::static_pages::RenderedDocument);
                    }
                    response
                        .headers_mut()
                        .insert(header::VARY, HeaderValue::from_static("Accept"));
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, self.cache_control);
                    response
                }
                Err(response) => response,
            };
            drop(permit);
            let _ = tx.send(response);
        };
        let job = Arc::new(Mutex::new(Some(respond)));
        // Until a worker claims the closure, the request owns its permit and props.
        let queued = Arc::downgrade(&job);
        let execute = move |worker: Option<HtmlWorker>| {
            let _submission = submission;
            if let Some(job) = queued.upgrade() {
                let work = job.lock().unwrap().take();
                if let Some(work) = work {
                    work(tx, worker);
                }
            }
        };
        if let Err(error) = dispatcher.submit_page(html_request, execute).await {
            return server_error(error);
        }
        let result = rx.await.unwrap_or_else(server_error);
        drop(job);
        result
    }
}

enum HtmlWorker<'a> {
    #[cfg(not(feature = "v8"))]
    Boa(&'a str, &'a Mutex<bool>),
    #[cfg(feature = "v8")]
    V8(&'a mut crate::v8_renderer::Runtime),
}

impl HtmlWorker<'_> {
    fn render(
        self,
        props: &impl Serialize,
        _tx: &oneshot::Sender<Response>,
    ) -> Option<Result<crate::RenderedPage, crate::RenderError>> {
        match self {
            #[cfg(not(feature = "v8"))]
            Self::Boa(bundle, initialized) => {
                // Initialize Boa's shared React symbols before parallel renders.
                let mut initialized = initialized.lock().unwrap_or_else(|err| err.into_inner());
                if _tx.is_closed() {
                    return None;
                }
                if *initialized {
                    drop(initialized);
                    return Some(crate::render(bundle, props));
                }
                let first = crate::render(bundle, props);
                *initialized = first.is_ok();
                Some(first)
            }
            #[cfg(feature = "v8")]
            Self::V8(runtime) => Some(runtime.render(props)),
        }
    }
}

fn server_error(error: impl std::fmt::Display) -> Response {
    eprintln!("RustJX SSR: {error}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ASSETS: Assets = Assets {
        server: "globalThis.rustjxRender = () => 'ready'",
        client: "",
        styles: "",
        pages: &["/"],
    };

    fn site() -> Site {
        Site(Arc::new(Settings {
            build_id: ASSETS.compatibility_id("", "en", []),
            client_assets: ClientAssets::new(ASSETS),
            revalidator: Revalidator::new(),
            #[cfg(feature = "v8")]
            v8: crate::v8_renderer::Pool::new(ASSETS.server, 1)
                .unwrap()
                .into(),
            #[cfg(not(feature = "v8"))]
            initialized: Mutex::new(false),
            render_slots: Arc::new(Semaphore::new(1)),
            queue_slots: Some(Semaphore::new(1)),
            queue_timeout: Duration::from_millis(50),
            blocking_slots: Arc::new(Semaphore::new(1)),
            bundle: ASSETS.server,
            public_url: Url::parse("https://example.test").unwrap(),
            lang: "en".into(),
            supported_locales: BTreeSet::new(),
            metadata: BTreeMap::new(),
            client_cache: Duration::ZERO,
        }))
    }

    fn page(site: &Site) -> Page {
        Page {
            extra_head: String::new(),
            locale: site.0.lang.clone(),
            mount: String::new(),
            session_independent: false,
            permit: site.0.render_slots.clone().try_acquire_owned().unwrap(),
            cache_control: HeaderValue::from_static("private"),
            stamp: site.0.revalidator.stamp("/", "/"),
            client_cache: Duration::ZERO,
            wants_data: false,
            site: site.clone(),
            route: "/".into(),
        }
    }

    #[test]
    fn supplemental_metadata_encodes_text_in_its_html_context() {
        let markup = page(&site())
            .meta_name("example", "A & B")
            .meta_property("example:label", "A < B")
            .json_ld(&serde_json::json!({"headline": "</script>"}))
            .extra_head;
        assert!(markup.contains("A &amp; B"));
        assert!(markup.contains("A &lt; B"));
        assert!(markup.contains(r"\u003c/script>"));
        assert_eq!(markup.matches("</script>").count(), 1);
    }

    #[test]
    #[should_panic(expected = "credential-free")]
    fn router_rejects_credentials_before_serving_requests() {
        let _ = App::new("en", ASSETS)
            .into_router(Url::parse("https://user:sample@example.test").unwrap());
    }

    const ROUTE_ASSETS: Assets = Assets {
        pages: &["/release%20notes/{id}"],
        ..ASSETS
    };

    #[test]
    #[should_panic(expected = "use the same parameter names")]
    fn registering_conflicting_capture_names_reports_the_contract() {
        App::new("en", ROUTE_ASSETS)
            .api("/release%20notes/{slug}", axum::routing::post(|| async {}))
            .page("/release%20notes/{id}", || async {});
    }

    #[test]
    fn encoded_page_and_api_share_one_pattern_and_dispatch_by_method() {
        use tower::ServiceExt;
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let app = App::new("en", ROUTE_ASSETS)
                .page("/release%20notes/{id}", |page: Page| async move {
                    page.render("article", Metadata::default()).await
                })
                .api(
                    "/release%20notes/{id}",
                    axum::routing::post(|| async { "updated" }),
                )
                .into_router(Url::parse("https://example.test").unwrap());
            for (method, accept, expected) in [
                ("GET", "text/html", "<!doctype html>"),
                ("GET", PAGE_MEDIA_TYPE, "/release%20notes/{id}"),
                ("POST", "text/plain", "updated"),
            ] {
                let req = axum::http::Request::builder()
                    .method(method)
                    .uri("/release%20notes/42")
                    .header(header::ACCEPT, accept)
                    .body(axum::body::Body::empty())
                    .unwrap();
                let res = app.clone().oneshot(req).await.unwrap();
                assert_eq!(res.status(), StatusCode::OK);
                let body = axum::body::to_bytes(res.into_body(), 10000).await.unwrap();
                assert!(std::str::from_utf8(&body).unwrap().contains(expected));
            }
        });
    }

    #[test]
    fn dropping_a_queued_page_releases_its_permit_before_the_worker_runs() {
        check_cancelled_page(site());
    }

    fn check_cancelled_page(site: Site) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (entered, waiting) = oneshot::channel();
            let (release, stalled) = std::sync::mpsc::channel();
            site.clone().submit_page(true, move |_| {
                entered.send(()).unwrap();
                stalled.recv_timeout(Duration::from_secs(5)).unwrap();
            }).await.unwrap();
            waiting.await.unwrap();
            struct Cancelled(Arc<AtomicUsize>);
            impl Serialize for Cancelled {
                fn serialize<S: serde::Serializer>(
                    &self,
                    serializer: S,
                ) -> Result<S::Ok, S::Error> {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    serializer.serialize_unit()
                }
            }
            let calls = Arc::new(AtomicUsize::new(0));
            for _ in 0..128 {
                let mut request =
                    Box::pin(page(&site).render(Cancelled(calls.clone()), Metadata::default()));
                tokio::select! { biased; _ = &mut request => panic!("worker is occupied"), _ = std::future::ready(()) => {} }
                assert_eq!(site.0.render_slots.available_permits(), 0);
                drop(request);
                assert_eq!(site.0.render_slots.available_permits(), 1);
                assert_eq!(site.0.blocking_slots.available_permits(), 0);
                // Only Settings and the single queued worker own the submission semaphore.
                assert_eq!(Arc::strong_count(&site.0.blocking_slots), 2);
            }
            let mut live = Box::pin(page(&site).render((), Metadata::default()));
            tokio::select! { biased; _ = &mut live => panic!("worker is occupied"), _ = std::future::ready(()) => {} }
            release.send(()).unwrap();
            assert_eq!(live.await.status(), StatusCode::OK);
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn navigation_serialization_errors_have_an_error_status_and_no_page_media_type() {
        struct Invalid;
        impl Serialize for Invalid {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("invalid test data"))
            }
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut request = page(&site());
            request.wants_data = true;
            let response = request.render(Invalid, Metadata::default()).await;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(!response.headers().contains_key(header::CONTENT_TYPE));
        });
    }

    #[test]
    fn graceful_shutdown_drains_an_open_http_stream() {
        use std::io::{BufRead, BufReader, Read, Write};
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = App::new("en", ASSETS);
            let cache = app.revalidator();
            let (stop, stopping) = oneshot::channel::<()>();
            let router = app.into_router(Url::parse("https://example.test").unwrap());
            let server = tokio::spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        stopping.await.unwrap();
                        cache.close_streams();
                    })
                    .await
                    .unwrap()
            });
            tokio::task::spawn_blocking(move || {
                let mut client = std::net::TcpStream::connect(address).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                client
                    .write_all(b"GET /_rustjx/revalidation HTTP/1.0\r\nHost: localhost\r\n\r\n")
                    .unwrap();
                let mut reader = BufReader::new(client);
                let mut line = String::new();
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line.starts_with("data: reset") {
                        break;
                    }
                }
                stop.send(()).unwrap();
                reader.read_to_end(&mut Vec::new()).unwrap();
            })
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn first_render_can_retry_after_a_serializer_panic() {
        struct Broken;
        impl Serialize for Broken {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                panic!("test serializer");
            }
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let site = site();
            for wants_data in [false, true] {
                let mut request = page(&site);
                request.wants_data = wants_data;
                let failed = request.render(Broken, Metadata::default()).await;
                assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
                assert!(!failed.headers().contains_key(header::CONTENT_TYPE));
                let mut next = page(&site);
                next.wants_data = wants_data;
                assert_eq!(
                    next.render((), Metadata::default()).await.status(),
                    StatusCode::OK
                );
            }
            let next = page(&site).render((), Metadata::default()).await;
            assert_eq!(next.status(), StatusCode::OK);
        });
    }

    fn request(path: &str, accept: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .uri(path)
            .header(header::ACCEPT, accept)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    #[test]
    fn busy_pages_queue_in_order_and_leave_apis_responsive() {
        use futures_util::FutureExt;
        use tower::ServiceExt;
        // One async worker makes inline serialization observable.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                struct Paused(std::sync::mpsc::Receiver<()>, oneshot::Sender<()>);
                // Serde borrows its input. Move the one-shot notifications out once.
                struct Props(Mutex<Option<Paused>>);
                impl Serialize for Props {
                    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                        let Paused(release, started) = self.0.lock().unwrap().take().unwrap();
                        started.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(5)).unwrap();
                        s.serialize_unit()
                    }
                }
                let (started, running) = oneshot::channel();
                let (release, wait) = std::sync::mpsc::channel();
                let gate = Arc::new(Mutex::new(Some(Paused(wait, started))));
                let calls = Arc::new(AtomicUsize::new(0));
                let count = calls.clone();
                let app = App::new("en", ASSETS)
                    .page_concurrency(1)
                    .page_queue(2, Duration::from_secs(5))
                    .page("/", move |page: Page| {
                        count.fetch_add(1, Ordering::SeqCst);
                        let paused = gate.lock().unwrap().take();
                        async move {
                            if let Some(paused) = paused {
                                page.render(Props(Mutex::new(Some(paused))), Metadata::default())
                                    .await
                            } else {
                                page.render((), Metadata::default()).await
                            }
                        }
                    })
                    .api("/health", get(|| async { "ok" }))
                    .into_router(Url::parse("https://example.test").unwrap());
                let first = tokio::spawn(app.clone().oneshot(request("/", PAGE_MEDIA_TYPE)));
                running.await.unwrap();
                let mut second = Box::pin(app.clone().oneshot(request("/", "text/html")));
                let mut third = Box::pin(app.clone().oneshot(request("/", PAGE_MEDIA_TYPE)));
                assert!(second.as_mut().now_or_never().is_none());
                assert!(third.as_mut().now_or_never().is_none());
                for accept in ["text/html", PAGE_MEDIA_TYPE] {
                    assert_eq!(
                        app.clone()
                            .oneshot(request("/", accept))
                            .now_or_never()
                            .expect("full page queue must reject immediately")
                            .unwrap()
                            .status(),
                        StatusCode::SERVICE_UNAVAILABLE
                    );
                }
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert_eq!(
                    app.clone()
                        .oneshot(request("/health", "text/plain"))
                        .await
                        .unwrap()
                        .status(),
                    StatusCode::OK
                );
                release.send(()).unwrap();
                assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);
                assert!(third.as_mut().now_or_never().is_none());
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert_eq!(second.await.unwrap().status(), StatusCode::OK);
                assert_eq!(third.await.unwrap().status(), StatusCode::OK);
                assert_eq!(calls.load(Ordering::SeqCst), 3);
            });
    }

    #[tokio::test]
    async fn default_queue_admits_a_hundred_simultaneous_pages() {
        use futures_util::FutureExt;
        use tower::ServiceExt;

        let gate = Arc::new(Semaphore::new(0));
        let handler_gate = gate.clone();
        let router = App::new("en", ASSETS)
            .page_concurrency(1)
            .page("/", move |page: Page| {
                let gate = handler_gate.clone();
                async move {
                    let _gate = gate.acquire().await.unwrap();
                    drop(page);
                    StatusCode::OK
                }
            })
            .into_router(Url::parse("https://example.test").unwrap());

        let mut pending = Vec::new();
        for _ in 0..100 {
            let mut response = Box::pin(router.clone().oneshot(request("/", "text/html")));
            assert!(response.as_mut().now_or_never().is_none());
            pending.push(response);
        }
        gate.add_permits(1);
        for response in pending {
            assert_eq!(response.await.unwrap().status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn cancelled_and_expired_waits_release_queue_capacity() {
        use futures_util::FutureExt;
        let site = site();
        let active = site.acquire_page_slot().await.unwrap();
        let mut cancelled = Box::pin(site.acquire_page_slot());
        assert!(cancelled.as_mut().now_or_never().is_none());
        drop(cancelled);

        let mut expiring = Box::pin(site.acquire_page_slot());
        assert!(expiring.as_mut().now_or_never().is_none());
        assert_eq!(expiring.await.unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);

        let mut next = Box::pin(site.acquire_page_slot());
        assert!(next.as_mut().now_or_never().is_none());
        drop(active);
        assert!(next.await.is_ok());
    }

    #[test]
    fn subscription_capacity_tracks_open_bodies_independently_of_pages() {
        use tower::ServiceExt;
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let app = App::new("en", ASSETS)
                .stream_limit(1)
                .page("/", |page: Page| async move {
                    page.render((), Metadata::default()).await
                })
                .into_router(Url::parse("https://example.test").unwrap());
            let subscribe = || {
                app.clone()
                    .oneshot(request("/_rustjx/revalidation", "text/event-stream"))
            };
            let open = subscribe().await.unwrap();
            assert_eq!(open.status(), StatusCode::OK);
            assert_eq!(
                subscribe().await.unwrap().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(
                app.clone()
                    .oneshot(request("/", PAGE_MEDIA_TYPE))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::OK
            );
            drop(open);
            assert_eq!(subscribe().await.unwrap().status(), StatusCode::OK);
        });
    }

    #[test]
    fn both_page_representations_are_private_unless_explicitly_shared() {
        use axum::http::HeaderMap;
        use tower::ServiceExt;
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let app = App::new("en", ASSETS)
                .page("/", |page: Page, headers: HeaderMap| async move {
                    let session = headers
                        .get(header::COOKIE)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned();
                    let page = if session == "guest" {
                        page.cache_control(HeaderValue::from_static("public, max-age=30"))
                    } else {
                        page
                    };
                    page.render(session, Metadata::default()).await
                })
                .into_router(Url::parse("https://example.test").unwrap());
            for accept in ["text/html", PAGE_MEDIA_TYPE] {
                for session in ["sid=alice", "sid=bob", "guest"] {
                    let mut req = request("/", accept);
                    req.headers_mut()
                        .insert(header::COOKIE, HeaderValue::from_static(session));
                    let res = app.clone().oneshot(req).await.unwrap();
                    assert_eq!(
                        res.headers()[header::CACHE_CONTROL],
                        if session == "guest" {
                            "public, max-age=30"
                        } else {
                            "private"
                        }
                    );
                    assert_eq!(res.headers()[header::VARY], "Accept");
                    let body = axum::body::to_bytes(res.into_body(), 8192).await.unwrap();
                    assert!(std::str::from_utf8(&body).unwrap().contains(session));
                }
            }
        });
    }
}
