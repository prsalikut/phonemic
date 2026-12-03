//! phonemic — use your phone's microphone as a PC microphone over the LAN.
//!
//! The PC runs an HTTPS + WebSocket server. The phone opens the page in its
//! browser, grants mic access, and streams 16-bit PCM over the WebSocket.
//! The PC plays that audio into an output device — by default the
//! "CABLE Input" of VB-Audio Virtual Cable — so any app can pick
//! "CABLE Output" as its microphone.
//!
//! Usage: phonemic [--port 8443] [--device "CABLE Input"] [--list]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

const INDEX_HTML: &str = include_str!("../static/index.html");
const WORKLET_JS: &str = include_str!("../static/worklet.js");

/// Mono samples waiting to be played, already at the output device's rate.
struct Shared {
    buf: Mutex<VecDeque<f32>>,
    out_rate: u32,
    /// Only one phone streams at a time; a new connection replaces the old one.
    generation: Mutex<u64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut port: u16 = 8443;
    let mut device_name = String::from("CABLE Input");
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" | "-p" => {
                port = args.get(i + 1).context("--port needs a value")?.parse()?;
                i += 1;
            }
            "--device" | "-d" => {
                device_name = args.get(i + 1).context("--device needs a value")?.clone();
                i += 1;
            }
            "--list" | "-l" => {
                list_devices()?;
                return Ok(());
            }
            "--help" | "-h" => {
                println!("phonemic [--port 8443] [--device \"CABLE Input\"] [--list]");
                return Ok(());
            }
            other => return Err(anyhow!("unknown argument: {other}")),
        }
        i += 1;
    }

    // ---- audio output ----
    let host = cpal::default_host();
    let device = pick_device(&host, &device_name)?;
    let dev_label = device.name().unwrap_or_else(|_| "?".into());
    let config = device.default_output_config()?;
    let out_rate = config.sample_rate().0;
    let channels = config.channels() as usize;

    let shared = Arc::new(Shared {
        buf: Mutex::new(VecDeque::with_capacity(out_rate as usize)),
        out_rate,
        generation: Mutex::new(0),
    });

    let stream = build_output_stream(&device, &config, channels, shared.clone())?;
    stream.play()?;

    // ---- TLS (self-signed; browsers need HTTPS for mic access) ----
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow!("failed to install rustls crypto provider"))?;

    let lan_ip = local_ip_address::local_ip().ok();
    let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    if let Some(ip) = lan_ip {
        sans.push(ip.to_string());
    }
    let cert = rcgen::generate_simple_self_signed(sans)?;
    let tls = RustlsConfig::from_pem(
        cert.cert.pem().into_bytes(),
        cert.key_pair.serialize_pem().into_bytes(),
    )
    .await?;

    let app = Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route(
            "/worklet.js",
            get(|| async { ([("content-type", "application/javascript")], WORKLET_JS) }),
        )
        .route("/ws", get(ws_handler))
        .with_state(shared);

    println!("phonemic running");
    println!("  output device : {dev_label} ({out_rate} Hz, {channels} ch)");
    match lan_ip {
        Some(ip) => println!("  on your phone : https://{ip}:{port}"),
        None => println!("  on your phone : https://<this-pc-ip>:{port}"),
    }
    println!("  (accept the certificate warning - it's a self-signed cert made just now)");
    if dev_label.to_lowercase().contains("cable input") {
        println!("  in apps, choose \"CABLE Output\" as the microphone");
    }
    println!("Press Ctrl+C to stop.");

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    axum_server::bind_rustls(addr, tls)
        .serve(app.into_make_service())
        .await?;
    drop(stream);
    Ok(())
}

fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    println!("Output devices:");
    for d in host.output_devices()? {
        println!("  {}", d.name().unwrap_or_default());
    }
    Ok(())
}

fn pick_device(host: &cpal::Host, wanted: &str) -> Result<cpal::Device> {
    let wanted_lc = wanted.to_lowercase();
    for d in host.output_devices()? {
        if let Ok(name) = d.name() {
            if name.to_lowercase().contains(&wanted_lc) {
                return Ok(d);
            }
        }
    }
    eprintln!(
        "warning: no output device matching \"{wanted}\"; using the default speakers \
         (install VB-Audio Virtual Cable to use this as a mic in other apps)"
    );
    host.default_output_device()
        .ok_or_else(|| anyhow!("no output device available"))
}

fn build_output_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    channels: usize,
    shared: Arc<Shared>,
) -> Result<cpal::Stream> {
    let err_fn = |e| eprintln!("audio stream error: {e}");
    let cfg: cpal::StreamConfig = config.clone().into();
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &cfg,
            move |out: &mut [f32], _| fill(out, channels, &shared, |s| s),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            &cfg,
            move |out: &mut [i16], _| fill(out, channels, &shared, |s| (s * 32767.0) as i16),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_output_stream(
            &cfg,
            move |out: &mut [u16], _| {
                fill(out, channels, &shared, |s| ((s * 32767.0) + 32768.0) as u16)
            },
            err_fn,
            None,
        )?,
        f => return Err(anyhow!("unsupported sample format {f:?}")),
    };
    Ok(stream)
}

fn fill<T: Copy>(out: &mut [T], channels: usize, shared: &Shared, conv: impl Fn(f32) -> T) {
    let mut buf = shared.buf.lock().unwrap();
    for frame in out.chunks_mut(channels) {
        let s = buf.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
        let v = conv(s);
        for x in frame.iter_mut() {
            *x = v;
        }
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(shared): State<Arc<Shared>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, shared))
}

async fn handle_socket(mut socket: WebSocket, shared: Arc<Shared>) {
    let my_gen = {
        let mut g = shared.generation.lock().unwrap();
        *g += 1;
        *g
    };
    shared.buf.lock().unwrap().clear();
    println!("phone connected");

    let out_rate = shared.out_rate as f64;
    let mut in_rate = 48000.0f64;
    // Linear resampler state.
    let mut pos = 0.0f64; // fractional read position into `pending`
    let mut pending: Vec<f32> = Vec::new();
    // Keep latency low: if more than this many samples are queued, drop the oldest.
    let max_queue = (shared.out_rate as usize) / 5; // 200 ms

    while let Some(Ok(msg)) = socket.recv().await {
        if *shared.generation.lock().unwrap() != my_gen {
            break; // a newer phone connection took over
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
                    println!("  phone sample rate: {r} Hz");
                }
            }
            Message::Binary(data) => {
                pending.extend(
                    data.chunks_exact(2)
                        .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
                );
                let step = in_rate / out_rate;
                let mut out = Vec::with_capacity((pending.len() as f64 / step) as usize + 1);
                while pos + 1.0 < pending.len() as f64 {
                    let i = pos as usize;
                    let f = (pos - i as f64) as f32;
                    out.push(pending[i] * (1.0 - f) + pending[i + 1] * f);
                    pos += step;
                }
                let consumed = pos as usize;
                pending.drain(..consumed);
                pos -= consumed as f64;

                let mut buf = shared.buf.lock().unwrap();
                buf.extend(out);
                if buf.len() > max_queue {
                    let excess = buf.len() - max_queue / 2;
                    buf.drain(..excess);
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    println!("phone disconnected");
}
