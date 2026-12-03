//! HTTPS server the phone connects to.
//!
//! Audio arrives as small HTTPS POSTs (`/audio?sid=..&rate=..`, body = 16-bit
//! little-endian mono PCM) rather than a WebSocket: iPhone Safari refuses
//! WebSockets to a self-signed certificate even after the user accepts the
//! page's certificate warning, but same-origin fetch() works.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::response::Html;
use axum::routing::{get, post};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;

use crate::Shared;

const INDEX_HTML: &str = include_str!("../static/index.html");
const WORKLET_JS: &str = include_str!("../static/worklet.js");

/// Runs the server forever on its own thread; errors are reported into `shared.error`.
pub fn spawn(shared: Arc<Shared>, port: u16, ips: Vec<IpAddr>) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(run(shared.clone(), port, ips)) {
            *shared.error.lock().unwrap() = Some(format!("Server failed: {e:#}"));
        }
    });
}

type Peer = ConnectInfo<SocketAddr>;

async fn run(shared: Arc<Shared>, port: u16, ips: Vec<IpAddr>) -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (cert, key) = load_or_make_cert(&ips)?;
    let tls = RustlsConfig::from_pem(cert, key).await?;

    let app = Router::new()
        .route(
            "/",
            get(|State(s): State<Arc<Shared>>, ConnectInfo(a): Peer| async move {
                s.note(a.ip().to_string(), "opened the page (waiting for Start mic)");
                Html(INDEX_HTML)
            }),
        )
        .route(
            "/event",
            post(|State(s): State<Arc<Shared>>, ConnectInfo(a): Peer, body: String| async move {
                s.note(a.ip().to_string(), body.chars().take(200).collect::<String>());
            }),
        )
        .route(
            "/worklet.js",
            get(|| async { ([("content-type", "application/javascript")], WORKLET_JS) }),
        )
        .route("/audio", post(audio))
        .with_state(shared.clone());
    let shared2 = shared;

    // Plain-HTTP test page on port 8080: no certificate involved, so if the phone can
    // open this but not the HTTPS page, the network is fine and TLS is the problem.
    let test_shared = shared2.clone();
    tokio::spawn(async move {
        let app = Router::new()
            .fallback(move |State(s): State<Arc<Shared>>, ConnectInfo(a): Peer, headers: axum::http::HeaderMap| async move {
                s.note(a.ip().to_string(), "opened the plain test page (port 8080): network is OK");
                let host = headers
                    .get("host")
                    .and_then(|h| h.to_str().ok())
                    .map(|h| h.split(':').next().unwrap_or(h).to_string())
                    .unwrap_or_default();
                Html(format!(
                    "<!DOCTYPE html><meta name=viewport content='width=device-width,initial-scale=1'>\
                     <body style='font-family:system-ui;background:#111;color:#eee;text-align:center;padding:40px'>\
                     <h1 style='color:#4d4'>Phone reached the PC</h1>\
                     <p>The network works. Now open the mic page:</p>\
                     <p><a style='color:#6af;font-size:22px' href='https://{host}:{port}/'>https://{host}:{port}</a></p>"
                ))
            })
            .with_state(test_shared.clone());
        match tokio::net::TcpListener::bind(("0.0.0.0", 8080)).await {
            Ok(l) => {
                let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
            }
            Err(e) => test_shared.note("this PC".into(), format!("test page port 8080 unavailable: {e}")),
        }
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let acceptor = LogAcceptor { inner: axum_server::tls_rustls::RustlsAcceptor::new(tls), shared: shared2 };
    axum_server::bind(addr)
        .acceptor(acceptor)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .map_err(|e| anyhow!("port {port}: {e}"))
}

async fn audio(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(addr): Peer,
    Query(q): Query<HashMap<String, String>>,
    data: Bytes,
) {
    let sid = q.get("sid").cloned().unwrap_or_default();
    let rate: f64 = q.get("rate").and_then(|r| r.parse().ok()).unwrap_or(48000.0);

    {
        // Only one phone streams at a time; the newest session takes over.
        let mut cur = shared.session.lock().unwrap();
        if *cur != sid {
            *cur = sid;
            for s in shared.sinks.lock().unwrap().iter() {
                s.reset();
            }
            shared.note(addr.ip().to_string(), "connected");
        }
    }
    *shared.last_packet.lock().unwrap() = Some(Instant::now());
    shared.phone_rate.store(rate as u32, Ordering::Relaxed);

    let samples: Vec<f32> = data
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
        .collect();
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let prev = f32::from_bits(shared.peak.load(Ordering::Relaxed));
    shared.peak.store(prev.max(peak).to_bits(), Ordering::Relaxed);
    shared.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
    let sinks = shared.sinks.lock().unwrap().clone();
    for s in sinks {
        s.push(&samples, rate);
    }
}

/// Keep the self-signed cert between runs so the phone only warns once.
/// It is remade when this PC's IP addresses change or it is close to expiry.
fn load_or_make_cert(ips: &[IpAddr]) -> Result<(Vec<u8>, Vec<u8>)> {
    use time::{Duration, OffsetDateTime};

    let dir = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("phonemic");
    std::fs::create_dir_all(&dir)?;
    let (cp, kp, sp) = (dir.join("cert.pem"), dir.join("key.pem"), dir.join("cert-info.txt"));

    let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    sans.extend(ips.iter().map(|i| i.to_string()));
    let sans_line = sans.join(",");
    let now = OffsetDateTime::now_utc();

    // cert-info.txt: "<sans>\n<expiry unix seconds>"
    if let (Ok(c), Ok(k), Ok(info)) = (std::fs::read(&cp), std::fs::read(&kp), std::fs::read_to_string(&sp)) {
        let mut lines = info.lines();
        let same_sans = lines.next() == Some(sans_line.as_str());
        let expires = lines.next().and_then(|l| l.parse::<i64>().ok()).unwrap_or(0);
        if same_sans && expires - now.unix_timestamp() > 30 * 86400 {
            return Ok((c, k));
        }
    }

    // Apple platforms reject server certs valid for more than 825 days or without
    // the serverAuth extended key usage: Safari just drops the connection.
    let mut params = rcgen::CertificateParams::new(sans)?;
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(800);
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Phone Mic (this PC)");
    let key = rcgen::KeyPair::generate()?;
    let expiry = params.not_after.unix_timestamp();
    let cert = params.self_signed(&key)?;

    let c = cert.pem().into_bytes();
    let k = key.serialize_pem().into_bytes();
    std::fs::write(&cp, &c)?;
    std::fs::write(&kp, &k)?;
    std::fs::write(&sp, format!("{sans_line}\n{expiry}"))?;
    Ok((c, k))
}

/// Wraps the TLS acceptor to report every incoming connection and any TLS
/// failure in the app window, so network vs. certificate problems are visible.
#[derive(Clone)]
struct LogAcceptor {
    inner: axum_server::tls_rustls::RustlsAcceptor,
    shared: Arc<Shared>,
}

impl<S: Send + 'static> axum_server::accept::Accept<tokio::net::TcpStream, S> for LogAcceptor {
    type Stream = <axum_server::tls_rustls::RustlsAcceptor as axum_server::accept::Accept<
        tokio::net::TcpStream,
        S,
    >>::Stream;
    type Service = S;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<(Self::Stream, S)>> + Send>,
    >;

    fn accept(&self, stream: tokio::net::TcpStream, service: S) -> Self::Future {
        let ip = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
        let shared = self.shared.clone();
        let loopback = ip.starts_with("127.");
        if !loopback {
            shared.note(ip.clone(), "reached this PC, setting up secure connection...");
        }
        let fut = self.inner.accept(stream, service);
        Box::pin(async move {
            match fut.await {
                Ok(x) => {
                    if !loopback {
                        shared.note(ip, "secure connection OK");
                    }
                    Ok(x)
                }
                Err(e) => {
                    shared.note(ip, format!("secure connection FAILED: {e}"));
                    Err(e)
                }
            }
        })
    }
}