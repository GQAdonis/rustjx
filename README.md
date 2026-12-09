# RustJX

RustJX is a Rust framework for server-rendered React. Write pages and layouts in TSX, load their data in Rust, and deploy the app as a single executable. The server sends HTML on the first request, and React handles navigation in the browser.

## Getting started

Install stable Rust, then run these commands to create and start your first app.

```sh
cargo install cargo-rustjx --locked
cargo rustjx new my-app
cd my-app
cargo run
```

The CLI downloads the pinned standalone esbuild and starter React packages, verifies their checksums, and compiles your app. For projects with additional npm dependencies, install them with your preferred package manager before building.

Open [localhost:3000](http://localhost:3000). To change the home page, edit `app/page.tsx` and restart `cargo rustjx dev`.

## Static HTML generation

With the matching CLI and engine, `cargo rustjx build` generates static HTML by default. It runs the application's production route handlers at build time and embeds the resulting documents in the release executable. Concrete file routes without a Rust loader are discovered automatically, including variants for configured locales. Redirects keep their HTTP redirect behavior. Dev mode renders on request.

For a production origin, set `RUSTJX_PUBLIC_URL=https://example.com` both when building and serving. By default the build uses the configured local server address. The runtime falls back to SSR if the deployment origin or build ID differs. A static GET or HEAD bypasses the page loader and V8. Navigation JSON, query strings, mounted routes and unlisted paths keep their normal behavior.

To render all pages on request, set this top-level option in `.rustjx.config` and rebuild:

```toml
static_html = false
```

You can also start an existing executable with `RUSTJX_STATIC_HTML=0` to bypass its static documents. Restart without the override to serve them again.

Use the optional top-level `static_paths = ["/pricing", "/blog/hello"]` list for public, concrete URLs backed by a loader or a parameterized route. A custom loader must use `page.session_independent()` and return a successful document. Keep authentication and visitor-specific redirects outside the exported handler. The generator rejects cookies, no-store responses and variation on request headers other than Accept.

The built-in server handles the build command automatically. A custom Axum host can attach generated HTML with `let app = rustjx::built_html!(app);` and dispatch the CLI before binding its listener:

```rust,ignore
if rustjx::App::is_static_build() {
    return app.run_static_build().await;
}
let router = app.try_into_router(public_url)?;
```

For external build pipelines, `app.prerender(public_url, paths, directory).await?` and `app.with_static_dir(directory)` generate and serve a manifest and HTML files alongside the executable.

## Server-side rendering

The default V8 renderer uses one snapshot worker. It evaluates a deterministic server bundle once and captures its initialized state. Each dynamic HTML request restores a fresh JavaScript context from that state and supplies fresh request props. When embedded static documents are available, the default worker starts on the first request that needs HTML rendering.

Module-level values are captured at worker startup. Read the current time, generate random values, and construct native resources such as Intl formatters during rendering when they must be fresh or cannot be serialized by V8. Use `App::with_v8_workers(1)` to run module initialization per request. Use `App::with_v8_snapshot_workers(count)` to set the snapshot worker count explicitly. Each worker owns a V8 isolate. Snapshot workers limit the young generation to 48 MiB per isolate.

The first V8 build downloads a native archive for your target. See the [rusty_v8 build instructions](https://github.com/denoland/rusty_v8#build-v8-from-source) for other targets.

### Boa for low-traffic applications

If idle memory use is a priority and HTML requests are infrequent, choose Boa. It creates a JavaScript context and parses the bundle for each HTML render. Add these settings to your existing `[dependencies.rustjx]` entry in `Cargo.toml` and rebuild:

```toml
default-features = false
features = ["boa"]
```

This configuration builds without V8 and requires no changes to page handlers. Cargo combines features across dependencies, so if another dependency enables `rustjx/v8`, V8 takes precedence. The standalone `rustjx::render` function uses the same build-time selection and creates a fresh engine context for each call.

## Documentation

Learn how to add routes, load data, configure the server, and deploy your app in the [RustJX documentation](https://rustjx.com/docs).

## Contributing

See the [contribution guide](CONTRIBUTING.md) to set up the engine and run its tests. To report a vulnerability, follow the [security policy](SECURITY.md).

RustJX is available under the [MIT license](LICENSE).
