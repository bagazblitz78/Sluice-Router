//! Listeners, connection handling, and lifecycle.

use crate::api::Peer;
use crate::state::App;
use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::Request;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use sluice_config::{Loaded, Tls};
use sluice_core::{Clock, SystemClock};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tower_service::Service;

pub struct ServeOptions {
    pub loaded: Loaded,
    /// Text the configuration came from, kept for history and rollback.
    pub source: String,
    pub config_path: Option<PathBuf>,
    pub overrides: Vec<String>,
    pub clock: Arc<dyn Clock>,
}

impl ServeOptions {
    pub fn load(path: Option<PathBuf>, overrides: Vec<String>) -> anyhow::Result<Self> {
        let loaded = sluice_config::load(path.as_deref(), &overrides)?;
        let source = path.as_ref().map(std::fs::read_to_string).transpose()?.unwrap_or_default();
        Ok(Self { loaded, source, config_path: path, overrides, clock: Arc::new(SystemClock) })
    }
}

pub struct Running {
    pub app: Arc<App>,
    pub api: SocketAddr,
    pub admin: SocketAddr,
    pub metrics: Option<SocketAddr>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    grace: Duration,
}

fn tls_config(t: &Tls) -> anyhow::Result<TlsAcceptor> {
    let certs: Vec<CertificateDer> =
        CertificateDer::pem_file_iter(&t.cert_path).map_err(|e| anyhow::anyhow!("{}: {e}", t.cert_path))?.collect::<Result<_, _>>()?;
    let key = PrivateKeyDer::from_pem_file(&t.key_path).map_err(|e| anyhow::anyhow!("{}: {e}", t.key_path))?;
    let b = rustls::ServerConfig::builder_with_provider(Arc::new(crate::crypto())).with_safe_default_protocol_versions()?;
    let b = match &t.client_ca_path {
        None => b.with_no_client_auth(),
        Some(p) => {
            let mut roots = rustls::RootCertStore::empty();
            for c in CertificateDer::pem_file_iter(p).map_err(|e| anyhow::anyhow!("{p}: {e}"))? {
                roots.add(c?)?;
            }
            b.with_client_cert_verifier(
                rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), Arc::new(crate::crypto())).build()?,
            )
        }
    };
    let mut c = b.with_single_cert(certs, key)?;
    c.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(c)))
}

type SharedTls = Option<Arc<ArcSwap<TlsAcceptor>>>;

/// Picks up renewed certificates without a restart.
fn watch_certs(app: &Arc<App>, t: Tls, slot: Arc<ArcSwap<TlsAcceptor>>) {
    let stop = app.shutting_down.clone();
    tokio::spawn(async move {
        let stamp = |t: &Tls| {
            [Some(&t.cert_path), Some(&t.key_path), t.client_ca_path.as_ref()]
                .map(|p| p.and_then(|p| std::fs::metadata(p).ok()?.modified().ok()))
        };
        let mut seen = stamp(&t);
        loop {
            tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(30)) => {} }
            let now = stamp(&t);
            if now != seen {
                match tls_config(&t) {
                    Ok(a) => {
                        slot.store(Arc::new(a));
                        seen = now;
                        tracing::info!("TLS certificates reloaded");
                    }
                    Err(e) => tracing::error!(error = %e, "TLS reload failed; keeping the previous certificate"),
                }
            }
        }
    });
}

async fn listen(app: Arc<App>, l: TcpListener, router: axum::Router, tls: SharedTls, conns: Arc<Semaphore>, grace: Duration) {
    let header_timeout = Duration::from_millis(app.snap.load().cfg.server.header_read_timeout_ms);
    let mut b = Builder::new(TokioExecutor::new());
    b.http1().timer(TokioTimer::new()).header_read_timeout(header_timeout);
    b.http2().timer(TokioTimer::new()).keep_alive_interval(Some(Duration::from_secs(30))).max_concurrent_streams(1024);
    let b = Arc::new(b);
    let graceful = GracefulShutdown::new();
    loop {
        let accepted = tokio::select! {
            _ = app.shutting_down.cancelled() => break,
            a = async {
                // Waiting here leaves excess connections in the kernel backlog.
                let p = conns.clone().acquire_owned().await;
                (l.accept().await, p)
            } => a,
        };
        let (Ok((sock, peer)), Ok(permit)) = accepted else {
            // Typically out of file descriptors; give connections time to close.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let _ = sock.set_nodelay(true);
        let (b, router, watcher) = (b.clone(), router.clone(), graceful.watcher());
        let acceptor = tls.as_ref().map(|t| t.load_full());
        tokio::spawn(async move {
            let _permit = permit;
            let svc = hyper_util::service::TowerToHyperService::new(WithPeer(router, Peer(peer)));
            let r = match acceptor {
                None => watcher.watch(b.serve_connection(TokioIo::new(sock), svc).into_owned()).await,
                Some(a) => match tokio::time::timeout(header_timeout, a.accept(sock)).await {
                    Ok(Ok(s)) => watcher.watch(b.serve_connection(TokioIo::new(s), svc).into_owned()).await,
                    _ => return,
                },
            };
            if let Err(e) = r {
                tracing::debug!(error = %e, "connection ended");
            }
        });
    }
    drop(l);
    let _ = tokio::time::timeout(grace, graceful.shutdown()).await;
}

#[derive(Clone)]
struct WithPeer(axum::Router, Peer);
impl<B> Service<Request<B>> for WithPeer
where
    B: http_body_bound::HttpBody,
{
    type Response = axum::response::Response;
    type Error = std::convert::Infallible;
    type Future = <axum::Router as Service<Request<Body>>>::Future;
    fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn call(&mut self, r: Request<B>) -> Self::Future {
        let mut r = r.map(B::boxed);
        r.extensions_mut().insert(self.1);
        self.0.call(r)
    }
}
mod http_body_bound {
    use axum::body::{Body, Bytes};
    /// Bodies the router can accept.
    pub trait HttpBody: Send + 'static {
        fn boxed(self) -> Body;
    }
    impl<B> HttpBody for B
    where
        B: axum::body::HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Into<axum::BoxError>,
    {
        fn boxed(self) -> Body {
            Body::new(self)
        }
    }
}

/// Starts every listener and background task.
pub async fn serve(o: ServeOptions) -> anyhow::Result<Running> {
    let warnings = o.loaded.warnings.clone();
    let app = App::new(o.loaded, o.source, o.config_path, o.overrides, o.clock).await?;
    for w in warnings {
        tracing::warn!(path = w.path, "{}", w.message);
    }
    let cfg = app.snap.load().cfg.clone();
    let s = &cfg.server;
    let bind = async |a: &str| TcpListener::bind(a).await.map_err(|e| anyhow::anyhow!("cannot listen on {a}: {e}"));
    let (api, admin) = (bind(&s.listen).await?, bind(&s.admin_listen).await?);
    let metrics = if cfg.telemetry.enabled && cfg.telemetry.prometheus { Some(bind(&s.metrics_listen).await?) } else { None };
    let tls: SharedTls = match &s.tls {
        None => None,
        Some(t) => {
            let slot = Arc::new(ArcSwap::from_pointee(tls_config(t)?));
            watch_certs(&app, t.clone(), slot.clone());
            Some(slot)
        }
    };
    let addrs = (api.local_addr()?, admin.local_addr()?, metrics.as_ref().map(|m| m.local_addr()).transpose()?);
    let grace = Duration::from_secs(s.graceful_shutdown_seconds);
    let small = || Arc::new(Semaphore::new(256));
    let mut tasks = vec![
        tokio::spawn(listen(
            app.clone(),
            api,
            crate::api::router(app.clone()),
            tls.clone(),
            Arc::new(Semaphore::new(s.max_connections)),
            grace,
        )),
        tokio::spawn(listen(app.clone(), admin, crate::admin::router(app.clone()), tls, small(), grace)),
    ];
    if let Some(m) = metrics {
        tasks.push(tokio::spawn(listen(app.clone(), m, crate::admin::metrics_router(app.clone()), None, small(), grace)));
    }
    app.spawn_background();
    tracing::info!(api = %addrs.0, admin = %addrs.1, metrics = ?addrs.2, version = env!("CARGO_PKG_VERSION"), "sluice is ready");
    Ok(Running { app, api: addrs.0, admin: addrs.1, metrics: addrs.2, tasks, grace })
}

impl Running {
    /// Stops accepting work, lets streams finish within the grace period, then
    /// cancels the rest and waits for them to settle.
    pub async fn shutdown(self) {
        self.app.shutting_down.cancel();
        for t in self.tasks {
            let _ = tokio::time::timeout(self.grace + Duration::from_secs(1), t).await;
        }
        let busy = || !self.app.live.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
        let until = tokio::time::Instant::now() + Duration::from_secs(3);
        while busy() && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if busy() {
            tracing::warn!("some requests did not finish; their reservations will be recovered as uncertain");
        }
        // A round trip through the writer proves queued records are committed.
        let _ = self.app.store.write(|_| Ok(())).await;
        tracing::info!("shutdown complete");
    }
}
