//! Synchronous React SSR with request-local JavaScript state.
//! The application bundle must provide a global `rustjxRender(props)` function.

mod app;
mod assets;
mod metadata;
mod redirect;
mod revalidation;
mod server;
mod static_pages;
mod transport;
#[cfg(feature = "v8")]
mod v8_renderer;

pub use app::{App, Assets, Page, Site};
pub use metadata::Metadata;
pub use redirect::RedirectKind;
pub use revalidation::{InvalidRevalidationPath, Revalidator};
pub use server::SSR_STACK_SIZE;

#[cfg(all(feature = "boa", not(feature = "v8")))]
use boa_engine::{Context, JsValue, Source, js_string};
use serde::Serialize;

// Axum retains the original URI when nesting strips a prefix from the request.
fn mount_path<'a>(
    original: Option<&'a axum::extract::OriginalUri>,
    uri: &axum::http::Uri,
) -> &'a str {
    let Some(original) = original else { return "" };
    let path = original.0.path();
    let prefix = if uri.path() == "/" {
        path.trim_end_matches('/')
    } else {
        path.strip_suffix(uri.path()).unwrap_or("")
    };
    if prefix.starts_with("//") || prefix.contains('\\') {
        ""
    } else {
        prefix
    }
}

/// Matcher identity for a whole-segment capture in a generated page route.
fn capture_shape(segment: &str) -> Option<&'static str> {
    let capture = segment.strip_prefix('{')?.strip_suffix('}')?;
    let (name, shape) = match capture.strip_prefix('*') {
        Some(name) => (name, "{*}"),
        None => (capture, "{}"),
    };
    if name.is_empty() || name.contains(['{', '}']) {
        return None;
    }
    Some(shape)
}

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("could not serialize page props: {0}")]
    Props(#[from] serde_json::Error),
    #[error("server bundle failed: {0}")]
    Bundle(String),
}

pub struct RenderedPage {
    pub html: String,
    /// Serialized initial props suitable for the text of an application/json script.
    pub props_json: String,
}

/// Render a trusted bundle once in a fresh V8 isolate. Applications built with
/// `App` reuse compiled code across requests on dedicated workers.
#[cfg(feature = "v8")]
pub fn render(bundle: &str, props: &impl Serialize) -> Result<RenderedPage, RenderError> {
    v8_renderer::Runtime::new(bundle)?.render(props)
}

/// Render a trusted bundle in a fresh Boa context. Run this synchronous work
/// on a blocking thread with enough stack to parse the bundle (see `SSR_STACK_SIZE`).
#[cfg(all(feature = "boa", not(feature = "v8")))]
pub fn render(bundle: &str, props: &impl Serialize) -> Result<RenderedPage, RenderError> {
    let data = serde_json::to_value(props)?;
    let mut context = Context::default();
    let bundle_error = |error: boa_engine::JsError| RenderError::Bundle(error.to_string());
    context
        .eval(Source::from_bytes(bundle))
        .map_err(bundle_error)?;
    let component = context
        .global_object()
        .get(js_string!("rustjxRender"), &mut context)
        .map_err(bundle_error)?;
    let render_fn = component
        .as_callable()
        .ok_or_else(|| RenderError::Bundle("missing rustjxRender function".into()))?;
    let argument = JsValue::from_json(&data, &mut context).map_err(bundle_error)?;
    let value = render_fn
        .call(&JsValue::undefined(), &[argument], &mut context)
        .map_err(bundle_error)?;
    let html = value
        .as_string()
        .ok_or_else(|| RenderError::Bundle("rustjxRender must return a string".into()))?;
    Ok(RenderedPage {
        html: html.to_std_string_lossy(),
        props_json: serde_json::to_string(&data)?.replace('<', "\\u003c"),
    })
}

#[cfg(not(any(feature = "v8", feature = "boa")))]
pub fn render(_: &str, _: &impl Serialize) -> Result<RenderedPage, RenderError> {
    compile_error!("enable a RustJX renderer: use the default v8 feature or enable boa")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_props_roundtrip_as_data() {
        let value = "</script> & London ☂";
        let page = render("globalThis.rustjxRender = (value) => value", &value).unwrap();
        assert_eq!(page.html, value);
        assert!(!page.props_json.contains('<'));
        assert_eq!(
            serde_json::from_str::<String>(&page.props_json).unwrap(),
            value
        );
    }

    #[test]
    fn reports_component_exceptions() {
        let result = render(
            "globalThis.rustjxRender = () => { throw Error('missing item') }",
            &(),
        );
        assert!(
            matches!(result, Err(RenderError::Bundle(message)) if message.contains("missing item"))
        );
    }
}
