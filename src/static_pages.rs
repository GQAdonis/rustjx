//! Build-time HTML for explicitly selected public URLs.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    body::{Body, to_bytes},
    extract::{OriginalUri, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use url::Url;

use crate::{App, app::PAGE_MEDIA_TYPE};

#[derive(Clone)]
pub(crate) struct RenderedDocument;

#[derive(Serialize, Deserialize)]
struct Manifest {
    build_id: String,
    public_url: String,
    pages: BTreeMap<String, Document>,
}

#[derive(Serialize, Deserialize)]
struct Document {
    digest: String,
    headers: Vec<(String, Vec<u8>)>,
}

fn reusable_headers(headers: &HeaderMap) -> bool {
    let varies_by_request = headers.get_all(header::VARY).iter().any(|value| {
        value.to_str().map_or(true, |fields| {
            fields
                .split(',')
                .any(|field| !field.trim().eq_ignore_ascii_case("accept"))
        })
    });
    let no_store = headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().map_or(true, |directives| {
            directives
                .split(',')
                .any(|d| d.trim().eq_ignore_ascii_case("no-store"))
        })
    });
    !headers.contains_key(header::SET_COOKIE) && !varies_by_request && !no_store
}

fn publish(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut options = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        options.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = options.tempfile_in(dir)?;
    file.write_all(bytes)?;
    file.persist(dir.join(name))?;
    Ok(())
}

impl App {
    /// Render the listed public, request-independent paths with their real handlers.
    /// Run at build time. A failed build leaves the previous manifest usable.
    pub async fn prerender(
        self,
        public_url: Url,
        paths: impl IntoIterator<Item = impl AsRef<str>>,
        directory: impl AsRef<Path>,
    ) -> io::Result<()> {
        let paths = paths.into_iter().map(|p| p.as_ref().to_owned()).collect();
        self.export(public_url, paths, BTreeSet::new(), directory.as_ref())
            .await
    }

    pub(crate) async fn export(
        self,
        public_url: Url,
        requested: BTreeSet<String>,
        discovered: BTreeSet<String>,
        dir: &Path,
    ) -> io::Result<()> {
        let mut app = self;
        app.static_dir = None;
        app.built_html = None;
        let mut manifest = Manifest {
            build_id: app.build_id(),
            public_url: public_url.to_string(),
            pages: BTreeMap::new(),
        };
        let router = app.try_into_router(public_url)?;
        fs::create_dir_all(dir)?;
        for path in discovered.union(&requested) {
            let path = path.as_str();
            let uri = path.parse::<Uri>().map_err(io::Error::other)?;
            if !path.starts_with('/')
                || path.starts_with("//")
                || uri.path() != path
                || path.contains(['#', '{', '}'])
            {
                return Err(io::Error::other(format!(
                    "expected a concrete page path: {path}"
                )));
            }
            let request = Request::builder()
                .uri(uri)
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .map_err(io::Error::other)?;
            let response = router.clone().oneshot(request).await.unwrap();
            let (parts, body) = response.into_parts();
            if parts.status.is_redirection() && !requested.contains(path) {
                continue;
            }
            if parts.status != StatusCode::OK
                || parts.extensions.get::<RenderedDocument>().is_none()
                || !reusable_headers(&parts.headers)
            {
                return Err(io::Error::other(format!(
                    "cannot prerender {path}: expected a successful, session-independent HTML document without cookies or request-specific headers (status {})",
                    parts.status
                )));
            }
            let bytes = to_bytes(body, usize::MAX).await.map_err(io::Error::other)?;
            let digest = format!("{:x}", Sha256::digest(&bytes));
            publish(dir, &format!("{digest}.html"), &bytes)?;
            let headers = parts
                .headers
                .iter()
                .filter(|(name, _)| **name != header::CONTENT_LENGTH)
                .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
                .collect();
            manifest
                .pages
                .insert(path.to_owned(), Document { digest, headers });
        }
        publish(dir, "manifest.json", &serde_json::to_vec(&manifest)?)
    }

    /// Serve generated documents before the page loader. Navigation data, query
    /// requests and mounted apps keep their normal request-specific behavior.
    pub fn with_static_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.static_dir = Some(directory.into());
        self
    }
}

#[derive(Clone)]
pub(crate) struct Documents(Arc<BTreeMap<String, (HtmlSource, HeaderMap, u64)>>);

enum HtmlSource {
    File(PathBuf),
    Embedded(&'static [u8]),
}

pub(crate) struct BuiltHtml {
    pub manifest: &'static [u8],
    pub files: &'static [(&'static str, &'static [u8])],
}

impl BuiltHtml {
    pub fn documents(&self, url: &Url, build_id: &str) -> io::Result<Option<Documents>> {
        let manifest: Manifest = serde_json::from_slice(self.manifest)?;
        if manifest.build_id != build_id || manifest.public_url != url.as_str() {
            return Ok(None);
        }
        let files: BTreeMap<_, _> = self.files.iter().copied().collect();
        Documents::load(manifest, |digest| {
            let bytes = *files
                .get(digest)
                .ok_or_else(|| io::Error::other("missing embedded HTML"))?;
            Ok((HtmlSource::Embedded(bytes), bytes.len() as u64))
        })
        .map(Some)
    }
}

impl Documents {
    pub(crate) fn open(dir: &Path, url: &Url, build_id: &str) -> io::Result<Self> {
        let manifest: Manifest = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
        if manifest.build_id != build_id || manifest.public_url != url.as_str() {
            return Err(io::Error::other(
                "static documents belong to a different build or public URL",
            ));
        }
        Self::load(manifest, |digest| {
            let file = dir.join(format!("{digest}.html"));
            let size = fs::metadata(&file)?.len();
            Ok((HtmlSource::File(file), size))
        })
    }

    fn load(
        manifest: Manifest,
        source: impl Fn(&str) -> io::Result<(HtmlSource, u64)>,
    ) -> io::Result<Self> {
        let mut pages = BTreeMap::new();
        for (path, doc) in manifest.pages {
            if doc.digest.len() != 64 || !doc.digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other("invalid static document digest"));
            }
            let (file, size) = source(&doc.digest)?;
            let mut headers = HeaderMap::new();
            for (k, v) in doc.headers {
                headers.append(
                    HeaderName::from_bytes(k.as_bytes()).map_err(io::Error::other)?,
                    HeaderValue::from_bytes(&v).map_err(io::Error::other)?,
                );
            }
            pages.insert(path, (file, headers, size));
        }
        Ok(Self(Arc::new(pages)))
    }
}

pub(crate) async fn serve(
    State(documents): State<Documents>,
    request: Request,
    next: Next,
) -> Response {
    let uri = request.uri();
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && uri.query().is_none()
        && crate::mount_path(request.extensions().get::<OriginalUri>(), uri).is_empty()
        && !request.headers().get(header::ACCEPT).is_some_and(|v| {
            v.as_bytes()
                .eq_ignore_ascii_case(PAGE_MEDIA_TYPE.as_bytes())
        })
        && let Some((file, headers, size)) = documents.0.get(uri.path())
    {
        let body = if request.method() == Method::HEAD {
            Body::empty()
        } else {
            match file {
                HtmlSource::Embedded(bytes) => Body::from(*bytes),
                HtmlSource::File(path) => match tokio::fs::read(path).await {
                    Ok(bytes) => Body::from(bytes),
                    Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                },
            }
        };
        let mut response = Response::new(body);
        *response.headers_mut() = headers.clone();
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, (*size).into());
        return response;
    }
    next.run(request).await
}
