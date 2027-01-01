//! Web server for the phone page.
//!
//! The same routes are served twice:
//! - on the LAN over HTTPS (self-signed cert) at `https://<pc-ip>:8443/`, and
//! - on a private `127.0.0.1` port over plain HTTP under `/<secret token>/`, which
//!   the Cloudflare tunnel publishes as `https://<random>.trycloudflare.com/<token>/`.
//!
//! Audio arrives as small POSTs (`audio?sid=..&rate=..`, body = 16-bit
//! little-endian mono PCM). The page uses relative URLs so it works under both.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;

use crate::Shared;

const INDEX_HTML: &str = include_str!("../static/index.html");
const WORKLET_JS: &str = include_str!("../static/worklet.js");

/// Runs the servers forever on their own thread; errors are reported into `shared.error`.
pub fn spawn(shared: Arc<Shared>, port: u16, ips: Vec<IpAddr>) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(run(shared.clone(), port, ips)) {
            *shared.error.lock().unwrap() = Some(format!("Server failed: {e:#}"));
        }
    });
}

type Peer = ConnectInfo<SocketAddr>;

/// The phone's address: Cloudflare passes it in a header; otherwise the TCP peer.
fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .map(|s| format!("{s} (via Cloudflare)"))
        .unwrap_or_else(|| peer.ip().to_string())
}

/// Routes for the phone page, mounted at `base` ("" or "/<token>").
fn phone_routes(base: &str) -> Router<Arc<Shared>> {
    let r = Router::new()
        .route(
            &format!("{base}/"),
            get(|State(s): State<Arc<Shared>>, ConnectInfo(a): Peer, h: HeaderMap| async move {
                s.note(client_ip(&h, a), "opened the page (waiting for Start mic)");
                Html(INDEX_HTML)
            }),
        )
        .route(
            &format!("{base}/event"),
            post(|State(s): State<Arc<Shared>>, ConnectInfo(a): Peer, h: HeaderMap, body: String| async move {
                s.note(client_ip(&h, a), body.chars().take(200).collect::<String>());
            }),
        )
        .route(
            &format!("{base}/worklet.js"),
            get(|| async { ([("content-type", "application/javascript")], WORKLET_JS) }),
        )
        .route(&format!("{base}/audio"), post(audio))
        .route(&format!("{base}/ws"), get(ws_handler));
    if base.is_empty() {
        r
    } else {
        // The page uses relative URLs, so it must be loaded with the trailing slash.
        let to = format!("{base}/");
        r.route(base, get(move || async move { Redirect::permanent(&to) }))
    }
}

async fn run(shared: Arc<Shared>, port: u16, ips: Vec<IpAddr>) -> Result<()> {
    // ---- tunnel side: plain HTTP on a private loopback port, behind the secret token ----
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    shared.tunnel_port.store(listener.local_addr()?.port() as u32, Ordering::SeqCst);
    let tunnel_app = phone_routes(&format!("/{}", shared.token)).with_state(shared.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, tunnel_app.into_make_service_with_connect_info::<SocketAddr>()).await;
    });

    // ---- LAN side: HTTPS with a self-signed certificate ----
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (cert, key) = load_or_make_cert(&ips)?;
    let tls = RustlsConfig::from_pem(cert, key).await?;
    let lan_app = phone_routes("").with_state(shared.clone());

    // Plain-HTTP page with no certificate, to tell a network problem from a TLS one.
    let http_shared = shared.clone();
    tokio::spawn(async move {
        match tokio::net::TcpListener::bind(("0.0.0.0", HTTP_PORT)).await {
            Ok(l) => {
                let app = Router::new().fallback(http_test_page).with_state((http_shared, port));
                let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).await;
            }
            Err(e) => http_shared.note("this PC".into(), format!("test page port {HTTP_PORT} unavailable: {e}")),
        }
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let acceptor = LogAcceptor { inner: axum_server::tls_rustls::RustlsAcceptor::new(tls), shared };
    axum_server::bind(addr)
        .acceptor(acceptor)
        .serve(lan_app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .map_err(|e| anyhow!("port {port}: {e}"))
}

const HTTP_PORT: u16 = 8088;

async fn http_test_page(
    State((shared, port)): State<(Arc<Shared>, u16)>,
    ConnectInfo(a): Peer,
    headers: HeaderMap,
) -> Html<String> {
    shared.note(a.ip().to_string(), "opened the plain test page: the network is OK");
    // Only echo the Host header back if it is a bare IP address.
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split(':').next())
        .and_then(|h| h.parse::<std::net::Ipv4Addr>().ok())
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "localhost".into());
    Html(format!(
        "<!DOCTYPE html><meta name=viewport content='width=device-width,initial-scale=1'>\
         <body style='font-family:system-ui;background:#111;color:#eee;text-align:center;padding:40px'>\
         <h1 style='color:#4d4'>Phone reached the PC</h1>\
         <p><a style='color:#6af;font-size:22px' href='https://{host}:{port}/'>Open the mic page</a></p>"
    ))
}

/// Audio as one POST per batch (fallback when WebSockets are unavailable).
async fn audio(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(addr): Peer,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    data: Bytes,
) {
    let sid = q.get("sid").cloned().unwrap_or_default();
    let rate: f64 = q.get("rate").and_then(|r| r.parse().ok()).unwrap_or(48000.0);
    ingest(&shared, &client_ip(&headers, addr), &sid, rate, &data);
}

/// Audio as a continuous WebSocket stream: first a text message `{"rate":48000}`,
/// then binary PCM chunks. Smoother than POSTs over the internet.
async fn ws_handler(
    ws: WebSocketUpgrade,
    State(shared): State<Arc<Shared>>,
    ConnectInfo(addr): Peer,
    headers: HeaderMap,
) -> impl IntoResponse {
    let ip = client_ip(&headers, addr);
    ws.on_upgrade(move |mut socket: WebSocket| async move {
        let sid = format!("ws-{}", crate::random_token());
        let mut rate = 48000.0f64;
        while let Some(Ok(msg)) = socket.recv().await {
            match msg {
                Message::Text(t) => {
                    if let Some(r) = t
                        .split("\"rate\":")
                        .nth(1)
                        .and_then(|s| s.trim_end_matches('}').trim().parse::<f64>().ok())
                    {
                        rate = r;
                    }
                }
                Message::Binary(data) => ingest(&shared, &ip, &sid, rate, &data),
                Message::Close(_) => break,
                _ => {}
            }
        }
    })
}

/// Queue one chunk of 16-bit little-endian mono PCM from the phone.
fn ingest(shared: &Shared, ip: &str, sid: &str, rate: f64, data: &[u8]) {
    {
        // Only one phone streams at a time; the newest session takes over.
        let mut cur = shared.session.lock().unwrap();
        if *cur != sid {
            *cur = sid.to_string();
            for s in shared.sinks.lock().unwrap().iter() {
                s.reset();
            }
            let how = if sid.starts_with("ws-") { "streaming" } else { "streaming (fallback mode)" };
            shared.note(ip.to_string(), format!("connected, {how}"));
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
