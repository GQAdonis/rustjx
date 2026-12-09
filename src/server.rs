use std::{future::Future, io, net::SocketAddr, time::Duration};

use tokio::{net::TcpListener, sync::oneshot};
use url::Url;

use crate::{App, metadata::public_url_allowed, transport::Connections};

/// Stack size for SSR workers. Boa also needs this stack on the host blocking pool.
pub const SSR_STACK_SIZE: usize = 8 * 1024 * 1024;

impl App {
    /// Process-lifetime entry point. Tokio installs process-wide signal handlers on Unix.
    pub fn serve(self) -> io::Result<()> {
        let address = self.default_address;
        self.serve_at(address)
    }

    /// Use an explicit listen address. RUSTJX_ADDR takes precedence at startup.
    pub fn serve_at(self, default_address: &str) -> io::Result<()> {
        if Self::is_static_build() {
            return tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(SSR_STACK_SIZE)
                .enable_all()
                .build()?
                .block_on(self.run_static_build());
        }
        let app = match std::env::var_os("RUSTJX_STATIC_DIR") {
            Some(dir) => self.with_static_dir(dir),
            None => self,
        };
        app.run(async {
            let (listener, url) = bind_configured(default_address).await?;
            Ok(Some((listener, url, shutdown_signal()?)))
        })
    }

    /// True when the CLI is running this executable solely to export HTML.
    pub fn is_static_build() -> bool {
        matches!(
            std::env::args_os()
                .nth(1)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
            Some("--rustjx-build-html" | "--rustjx-prerender")
        )
    }

    /// Build-time entry point for custom async hosts. Call before binding a listener.
    pub async fn run_static_build(self) -> io::Result<()> {
        let mut args = std::env::args_os().skip(1);
        let mode = args.next();
        let automatic = mode.as_deref() == Some(std::ffi::OsStr::new("--rustjx-build-html"));
        if !automatic && mode.as_deref() != Some(std::ffi::OsStr::new("--rustjx-prerender")) {
            return Err(io::Error::other("expected a RustJX static build command"));
        }
        let usage = "expected --rustjx-prerender DIRECTORY PUBLIC_URL PATH...";
        let directory = args.next().ok_or_else(|| io::Error::other(usage))?;
        let url = args
            .next()
            .and_then(|s| s.into_string().ok())
            .ok_or_else(|| io::Error::other(usage))?;
        let paths: Vec<_> = args
            .map(|s| {
                s.into_string()
                    .map_err(|_| io::Error::other("expected UTF-8 page path"))
            })
            .collect::<io::Result<_>>()?;
        if paths.is_empty() && !automatic {
            return Err(io::Error::other(usage));
        }
        let discovered = if automatic {
            self.static_paths()
        } else {
            Vec::new()
        };
        if automatic {
            std::fs::write(std::path::Path::new(&directory).join("building"), b"")?;
        }
        self.export(
            Url::parse(&url).map_err(io::Error::other)?,
            paths.into_iter().collect(),
            discovered.into_iter().collect(),
            std::path::Path::new(&directory),
        )
        .await
    }

    /// Run on a private SSR runtime with a caller-owned shutdown future.
    /// This entry point installs no process signal handlers.
    pub fn serve_with_shutdown(
        self,
        default_address: &str,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        if Self::is_static_build() {
            return tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(SSR_STACK_SIZE)
                .enable_all()
                .build()?
                .block_on(self.run_static_build());
        }
        self.run(start_until_shutdown(
            bind_configured(default_address),
            shutdown,
        ))
    }

    /// Await the built-in server from a Tokio host, including a current-thread runtime.
    pub async fn serve_async_with_shutdown(
        self,
        address: impl Into<String>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        if Self::is_static_build() {
            return self.run_static_build().await;
        }
        self.serve_async(bind_configured(address.into()), shutdown)
            .await
    }

    async fn serve_async(
        self,
        bind: impl Future<Output = io::Result<(TcpListener, Url)>> + Send + 'static,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let (cancel, cancelled) = oneshot::channel::<()>();
        let (done, result) = oneshot::channel();
        std::thread::Builder::new()
            .name("rustjx-server".into())
            .spawn(move || {
                let shutdown = async move {
                    tokio::select! {
                        _ = cancelled => {},
                        _ = shutdown => {},
                    }
                };
                let result = self.run_private(start_until_shutdown(bind, shutdown));
                let _ = done.send(result);
            })?;
        // Dropping this future closes the cancellation channel, including during startup.
        let result = result.await.map_err(io::Error::other)?;
        drop(cancel);
        result
    }

    fn run<F>(
        self,
        startup: impl Future<Output = io::Result<Option<(TcpListener, Url, F)>>>,
    ) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(io::Error::other(
                "use App::serve_async_with_shutdown or App::into_router inside a Tokio runtime",
            ));
        }
        self.run_private(startup)
    }

    fn run_private<F>(
        self,
        startup: impl Future<Output = io::Result<Option<(TcpListener, Url, F)>>>,
    ) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .thread_stack_size(SSR_STACK_SIZE)
            .enable_all()
            .build()?;
        let result = runtime.block_on(async {
            let Some((listener, url, shutdown)) = startup.await? else {
                return Ok(());
            };
            let local = listener.local_addr()?;
            let cache = self.revalidator();
            let timeout = self.drain_timeout;
            let (stop, stopping) = oneshot::channel();
            let router = self.try_into_router(url)?;
            println!("RustJX http://{local}");
            let connections = Connections::default();
            let server = axum::serve(connections.listen(listener), router)
                .with_graceful_shutdown(async {
                    let _ = stopping.await;
                })
                .into_future();
            tokio::pin!(server);
            tokio::select! {
                result = &mut server => return result,
                _ = shutdown => {}
            }
            cache.close_streams();
            let _ = stop.send(());
            // The runtime's I/O and timer drivers can both be occupied by a
            // handler poll. Wake the serving thread independently at the deadline.
            let (cancel, cancelled) = std::sync::mpsc::channel::<()>();
            let (expired, deadline) = oneshot::channel();
            let timer = std::thread::Builder::new()
                .name("rustjx-drain".into())
                .spawn(move || {
                    if cancelled.recv_timeout(timeout)
                        == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    {
                        let _ = expired.send(());
                    }
                });
            if let Err(error) = timer {
                connections.close();
                return Err(error);
            }
            let result = tokio::select! {
                biased;
                result = &mut server => result,
                _ = deadline => {
                    connections.close();
                    Err(io::Error::new(io::ErrorKind::TimedOut, "server drain deadline expired"))
                }
            };
            drop(cancel);
            result
        });
        // A handler or blocking worker may still be running after transport cutoff.
        runtime.shutdown_timeout(Duration::ZERO);
        result
    }
}

async fn bind_configured(default_address: impl Into<String>) -> io::Result<(TcpListener, Url)> {
    let address = std::env::var("RUSTJX_ADDR").unwrap_or_else(|_| default_address.into());
    let listener = TcpListener::bind(address).await?;
    let url = public_origin(
        listener.local_addr()?,
        std::env::var("RUSTJX_PUBLIC_URL").ok(),
    )?;
    Ok((listener, url))
}

async fn start_until_shutdown<F: Future<Output = ()>>(
    bind: impl Future<Output = io::Result<(TcpListener, Url)>>,
    shutdown: F,
) -> io::Result<Option<(TcpListener, Url, std::pin::Pin<Box<F>>)>> {
    let mut shutdown = Box::pin(shutdown);
    tokio::select! {
        biased;
        _ = &mut shutdown => Ok(None),
        result = bind => {
            let (listener, url) = result?;
            Ok(Some((listener, url, shutdown)))
        }
    }
}

fn public_origin(local: SocketAddr, configured: Option<String>) -> io::Result<Url> {
    let origin = match configured {
        Some(origin) => origin,
        None if local.ip().is_unspecified() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "set RUSTJX_PUBLIC_URL when binding to a wildcard address",
            ));
        }
        None => format!("http://{local}"),
    };
    let url = Url::parse(&origin).map_err(io::Error::other)?;
    if !public_url_allowed(&url) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a credential-free HTTP(S) public URL with a concrete host",
        ));
    }
    Ok(url)
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
    })
}

#[cfg(windows)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let mut close = tokio::signal::windows::ctrl_break()?;
    Ok(async move {
        tokio::select! { _ = interrupt.recv() => {}, _ = close.recv() => {} }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_app() -> App {
        App::new(
            "en",
            crate::Assets {
                server: "",
                client: "",
                styles: "",
                pages: &[],
            },
        )
    }

    async fn bind_loopback(bound: oneshot::Sender<SocketAddr>) -> io::Result<(TcpListener, Url)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        bound.send(addr).unwrap();
        Ok((listener, public_origin(addr, None)?))
    }

    #[test]
    fn embedded_server_releases_its_listener_on_shutdown_or_abort() {
        let host = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        host.block_on(async {
            let deadline = Duration::from_secs(5);
            for abort in [false, true] {
                let (bound, address) = oneshot::channel();
                let (stop, shutdown) = oneshot::channel();
                let task = tokio::spawn(test_app().serve_async(bind_loopback(bound), async {
                    let _ = shutdown.await;
                }));
                let address = tokio::time::timeout(deadline, address)
                    .await
                    .unwrap()
                    .unwrap();
                drop(tokio::net::TcpStream::connect(address).await.unwrap());
                let work = tokio::time::timeout(deadline, tokio::task::spawn_blocking(|| 42)).await;
                if abort {
                    task.abort();
                    assert!(task.await.unwrap_err().is_cancelled());
                } else {
                    stop.send(()).unwrap();
                    tokio::time::timeout(deadline, task)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                }
                tokio::time::timeout(deadline, async {
                    while std::net::TcpListener::bind(address).is_err() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("shutdown should release the actual bound listener");
                assert_eq!(work.unwrap().unwrap(), 42);
            }
        });
    }

    #[tokio::test]
    async fn caller_shutdown_and_task_abort_cancel_pending_bind() {
        for abort in [false, true] {
            let (entered, waiting) = oneshot::channel();
            let (release, stalled) = oneshot::channel::<()>();
            let (stop, shutdown) = oneshot::channel();
            let bind = async {
                entered.send(()).unwrap();
                stalled.await.unwrap();
                panic!("cancelled startup resumed");
            };
            let task = tokio::spawn(test_app().serve_async(bind, async {
                let _ = shutdown.await;
            }));
            waiting.await.unwrap();
            if abort {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                stop.send(()).unwrap();
                task.await.unwrap().unwrap();
            }
            let mut release = release;
            tokio::time::timeout(Duration::from_secs(5), release.closed())
                .await
                .unwrap();
            assert!(release.send(()).is_err());
        }
    }

    #[test]
    fn wildcard_listeners_require_a_concrete_public_origin() {
        for bind in ["0.0.0.0:8080", "[::]:8080"] {
            let local = bind.parse().unwrap();
            assert!(
                public_origin(local, None)
                    .unwrap_err()
                    .to_string()
                    .contains("RUSTJX_PUBLIC_URL")
            );
            let base = public_origin(local, Some("https://blog.example".into())).unwrap();
            let metadata = crate::Metadata {
                canonical: Some("/posts".into()),
                ..Default::default()
            };
            assert!(metadata.head(&base).contains("https://blog.example/posts"));
            assert!(public_origin(local, Some(format!("http://{local}"))).is_err());
        }
        let local = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(
            public_origin(local, None).unwrap().as_str(),
            "http://127.0.0.1:8080/"
        );
    }
}
