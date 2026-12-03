//! HTTPS + WebSocket server the phone connects to.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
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

async fn run(shared: Arc<Shared>, port: u16, ips: Vec<IpAddr>) -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (cert, key) = load_or_make_cert(&ips)?;
    let tls = RustlsConfig::from_pem(cert, key).await?;

    let app = Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route(
            "/worklet.js",
            get(|| async { ([("content-type", "application/javascript")], WORKLET_JS) }),
        )
        .route("/ws", get(ws_handler))
        .with_state(shared);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    axum_server::bind_rustls(addr, tls)
        .serve(app.into_make_service())
        .await
        .map_err(|e| anyhow!("port {port}: {e}"))
}

/// Keep the self-signed cert between runs so the phone only warns once,
/// unless this PC's IP addresses changed.
fn load_or_make_cert(ips: &[IpAddr]) -> Result<(Vec<u8>, Vec<u8>)> {
    let dir = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("phonemic");
    std::fs::create_dir_all(&dir)?;
    let (cp, kp, sp) = (dir.join("cert.pem"), dir.join("key.pem"), dir.join("sans.txt"));

    let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    sans.extend(ips.iter().map(|i| i.to_string()));
    let sans_line = sans.join(",");

    if let (Ok(c), Ok(k), Ok(s)) = (std::fs::read(&cp), std::fs::read(&kp), std::fs::read_to_string(&sp)) {
        if s == sans_line {
            return Ok((c, k));
        }
    }
    let cert = rcgen::generate_simple_self_signed(sans)?;
    let c = cert.cert.pem().into_bytes();
    let k = cert.key_pair.serialize_pem().into_bytes();
    std::fs::write(&cp, &c)?;
    std::fs::write(&kp, &k)?;
    std::fs::write(&sp, sans_line)?;
    Ok((c, k))
}

async fn ws_handler(ws: WebSocketUpgrade, State(shared): State<Arc<Shared>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, shared))
}

async fn handle_socket(mut socket: WebSocket, shared: Arc<Shared>) {
    // Only one phone streams at a time; a new connection replaces the old one.
    let my_gen = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
    for s in shared.sinks.lock().unwrap().iter() {
        s.reset();
    }
    shared.connected.store(true, Ordering::SeqCst);
    let mut in_rate = 48000.0f64;

    while let Some(Ok(msg)) = socket.recv().await {
        if shared.generation.load(Ordering::SeqCst) != my_gen {
            return; // a newer phone connection took over; it owns `connected`
        }
        match msg {
            Message::Text(t) => {
                // {"rate":48000}
                if let Some(r) = t
                    .split("\"rate\":")
                    .nth(1)
                    .and_then(|s| s.trim_end_matches('}').trim().parse::<f64>().ok())
                {
                    in_rate = r;
                    shared.phone_rate.store(r as u32, Ordering::Relaxed);
                }
            }
            Message::Binary(data) => {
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
                    s.push(&samples, in_rate);
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    if shared.generation.load(Ordering::SeqCst) == my_gen {
        shared.connected.store(false, Ordering::SeqCst);
    }
}
