//! phonemic: use your phone's microphone as a PC microphone.
//!
//! The phone opens a page served by this app (over a Cloudflare tunnel, or
//! directly on the LAN) and streams its mic as small HTTPS POSTs. The app
//! plays that audio into a virtual cable ("CABLE Input"),
//! so other apps can pick "CABLE Output" as their microphone, and can also
//! play it to your speakers/headphones so you can hear it.

#![windows_subsystem = "windows"]

mod audio;
mod server;
mod tunnel;

use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

pub const PORT: u16 = 8443;

/// State shared between the GUI, the server and the audio callbacks.
pub struct Shared {
    pub sinks: Mutex<Vec<Arc<audio::Sink>>>,
    /// Current phone session id, and when its last audio packet arrived.
    pub session: Mutex<String>,
    pub last_packet: Mutex<Option<Instant>>,
    pub phone_rate: AtomicU32,
    /// Highest |sample| since the GUI last looked, as f32 bits.
    pub peak: AtomicU32,
    pub bytes: AtomicU64,
    pub error: Mutex<Option<String>>,
    /// Last thing we heard from a phone: (its IP, when, what happened).
    pub last_event: Mutex<Option<(String, Instant, String)>>,
    /// Secret path segment for the public tunnel URL, so only someone with the
    /// link (the QR code) can reach the page.
    pub token: String,
    /// Loopback port the tunnel forwards to (0 until the server is up).
    pub tunnel_port: AtomicU32,
}

impl Shared {
    pub fn note(&self, ip: String, msg: impl Into<String>) {
        let msg = msg.into();
        // Keep a history on disk: the window only shows the latest event.
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(tunnel::local_copy().with_file_name("events.log"))
        {
            use std::io::Write;
            let now = time::OffsetDateTime::now_utc();
            let _ = writeln!(
                f,
                "{} {:02}:{:02}:{:02}Z {ip} {msg}",
                now.date(),
                now.hour(),
                now.minute(),
                now.second()
            );
        }
        *self.last_event.lock().unwrap() = Some((ip, Instant::now(), msg));
    }
}

fn main() -> eframe::Result {
    let shared = Arc::new(Shared {
        sinks: Mutex::new(Vec::new()),
        session: Mutex::new(String::new()),
        last_packet: Mutex::new(None),
        phone_rate: AtomicU32::new(0),
        peak: AtomicU32::new(0),
        bytes: AtomicU64::new(0),
        error: Mutex::new(None),
        last_event: Mutex::new(None),
        token: random_token(),
        tunnel_port: AtomicU32::new(0),
    });

    let ips = lan_ips();
    server::spawn(shared.clone(), PORT, ips.iter().map(|(_, ip)| *ip).collect());

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Phone Mic")
            .with_inner_size([440.0, 700.0])
            .with_min_inner_size([380.0, 560.0])
            // cpal (WASAPI) needs COM in multithreaded mode; OLE drag-and-drop would claim STA.
            .with_drag_and_drop(false),
        ..Default::default()
    };
    eframe::run_native(
        "Phone Mic",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(shared, ips)))),
    )
}

pub fn random_token() -> String {
    let mut b = [0u8; 12];
    getrandom::fill(&mut b).expect("random token");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Exists when the user last chose local Wi-Fi mode.
fn mode_file() -> std::path::PathBuf {
    tunnel::local_copy().with_file_name("local-mode")
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Internet,
    Local,
}

/// LAN IPv4 addresses, most likely home-network address first.
fn lan_ips() -> Vec<(String, IpAddr)> {
    let mut v: Vec<(String, IpAddr)> = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, ip)| match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local(),
            _ => false,
        })
        .collect();
    let rank = |ip: &IpAddr| match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            match (o[0], o[1]) {
                // iPhone Personal Hotspot (172.20.10.0/28): phone and PC talk directly,
                // bypassing a router that blocks Wi-Fi devices from reaching the PC.
                (172, 20) if o[2] == 10 => -1,
                (192, 168) => 0,
                (10, _) => 1,
                (172, 16..=31) => 2,
                (100, 64..=127) => 4, // Tailscale / CGNAT
                _ => 3,
            }
        }
        _ => 5,
    };
    v.sort_by_key(|(_, ip)| rank(ip));
    v.dedup_by_key(|(_, ip)| *ip);
    v
}

struct App {
    shared: Arc<Shared>,
    mode: Mode,
    tunnel: tunnel::Tunnel,
    written_link: String,
    ips: Vec<(String, IpAddr)>,
    ip_idx: usize,
    devices: Vec<String>,

    cable: Option<audio::Output>,
    cable_choice: String,

    listen: bool,
    listen_choice: String,
    listen_volume: f32,
    monitor: Option<audio::Output>,

    level: f32,
    last_bytes: u64,
    rate_kbps: f32,
    last_tick: Instant,
    audio_error: Option<String>,
}

impl App {
    fn new(shared: Arc<Shared>, ips: Vec<(String, IpAddr)>) -> Self {
        let devices = audio::output_device_names();
        let cable_choice = devices
            .iter()
            .find(|d| d.to_lowercase().starts_with("cable input"))
            .cloned()
            .unwrap_or_default();
        let listen_choice = audio::default_output_name()
            .filter(|d| *d != cable_choice)
            .or_else(|| devices.iter().find(|d| **d != cable_choice).cloned())
            .unwrap_or_default();
        // Start the Cloudflare tunnel as soon as the local server has its port.
        let tunnel = tunnel::Tunnel::new();
        let start = Instant::now();
        while shared.tunnel_port.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let port = shared.tunnel_port.load(Ordering::SeqCst) as u16;
        if port != 0 {
            tunnel.start(port);
        }
        let mut app = App {
            shared,
            mode: if mode_file().exists() { Mode::Local } else { Mode::Internet },
            tunnel,
            written_link: String::new(),
            ips,
            ip_idx: 0,
            devices,
            cable: None,
            cable_choice,
            listen: false,
            listen_choice,
            listen_volume: 1.0,
            monitor: None,
            level: 0.0,
            last_bytes: 0,
            rate_kbps: 0.0,
            last_tick: Instant::now(),
            audio_error: None,
        };
        app.apply_cable();
        app
    }

    fn apply_cable(&mut self) {
        self.cable = None;
        if self.cable_choice.is_empty() {
            return;
        }
        match audio::open_output(&self.cable_choice, self.shared.clone()) {
            Ok(o) => self.cable = Some(o),
            Err(e) => self.audio_error = Some(format!("{}: {e}", self.cable_choice)),
        }
    }

    fn apply_monitor(&mut self) {
        self.monitor = None;
        if !self.listen || self.listen_choice.is_empty() {
            return;
        }
        match audio::open_output(&self.listen_choice, self.shared.clone()) {
            Ok(o) => {
                o.sink.set_volume(self.listen_volume);
                self.monitor = Some(o);
            }
            Err(e) => self.audio_error = Some(format!("{}: {e}", self.listen_choice)),
        }
    }

    /// Re-scan devices; fill in any empty choice and reopen outputs.
    fn refresh_devices(&mut self) {
        self.devices = audio::output_device_names();
        self.audio_error = None;
        if self.cable_choice.is_empty() || !self.devices.contains(&self.cable_choice) {
            self.cable_choice = self
                .devices
                .iter()
                .find(|d| d.to_lowercase().starts_with("cable input"))
                .cloned()
                .unwrap_or_default();
        }
        if self.listen_choice.is_empty() || !self.devices.contains(&self.listen_choice) {
            self.listen_choice = audio::default_output_name()
                .filter(|d| *d != self.cable_choice)
                .or_else(|| self.devices.iter().find(|d| **d != self.cable_choice).cloned())
                .unwrap_or_default();
        }
        self.apply_cable();
        self.apply_monitor();
    }

    /// The Cloudflare tunnel part of the window.
    fn internet_section(&mut self, ui: &mut egui::Ui) {
        let port = self.shared.tunnel_port.load(Ordering::SeqCst) as u16;
        match self.tunnel.state() {
            tunnel::State::Ready(base) => {
                let url = format!("{base}/{}/", self.shared.token);
                if self.written_link != url {
                    let _ = std::fs::write(tunnel::local_copy().with_file_name("link.txt"), &url);
                    self.written_link = url.clone();
                }
                ui.vertical_centered(|ui| {
                    draw_qr(ui, &url, 200.0);
                    ui.label(RichText::new(&url).monospace().size(11.0));
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() - 150.0).max(0.0) / 2.0);
                        if ui.button("Copy link").clicked() {
                            ui.ctx().copy_text(url.clone());
                        }
                        if ui.button("New link").clicked() {
                            self.tunnel.start(port);
                        }
                    });
                });
                ui.label(
                    RichText::new(
                        "Works over mobile data or any Wi-Fi. No certificate warning. Audio passes \
                         through Cloudflare; the link is secret, so don't share it.",
                    )
                    .small()
                    .weak(),
                );
            }
            tunnel::State::Starting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Creating your link. This can take up to 30 seconds; the QR code will appear here.");
                });
            }
            tunnel::State::Downloading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Downloading cloudflared...");
                });
            }
            tunnel::State::Missing => {
                ui.label(
                    "The internet link needs Cloudflare's free tunnel program (cloudflared). \
                     It is downloaded once from Cloudflare's official GitHub releases (~65 MB).",
                );
                if ui.button("Download cloudflared").clicked() && port != 0 {
                    self.tunnel.download_and_start(port);
                }
            }
            tunnel::State::Failed(e) => {
                ui.colored_label(Color32::LIGHT_RED, format!("Internet link failed: {e}"));
                ui.label(RichText::new("Check this PC's internet connection.").small().weak());
                if ui.button("Retry").clicked() {
                    self.tunnel.start(port);
                }
            }
        }
    }

    fn url(&self) -> String {
        match self.ips.get(self.ip_idx) {
            Some((_, ip)) => format!("https://{ip}:{PORT}"),
            None => format!("https://<this-pc-ip>:{PORT}"),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        // ---- stats ----
        let peak = f32::from_bits(self.shared.peak.swap(0, Ordering::Relaxed));
        self.level = peak.max(self.level * 0.85);
        let dt = self.last_tick.elapsed().as_secs_f32();
        if dt >= 1.0 {
            let b = self.shared.bytes.load(Ordering::Relaxed);
            self.rate_kbps = (b - self.last_bytes) as f32 * 8.0 / 1000.0 / dt;
            self.last_bytes = b;
            self.last_tick = Instant::now();
        }
        let connected = self.shared.last_packet.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
        let receiving = connected && self.rate_kbps > 50.0;

        egui::CentralPanel::default().show(root, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.heading("Phone Mic");

            if let Some(err) = self.shared.error.lock().unwrap().clone() {
                ui.colored_label(Color32::LIGHT_RED, err);
            }
            if let Some(err) = &self.audio_error {
                ui.colored_label(Color32::LIGHT_RED, format!("Audio: {err}"));
            }

            // ---- status ----
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                let (text, color) = if receiving {
                    (
                        format!(
                            "Receiving audio from phone ({} Hz)",
                            self.shared.phone_rate.load(Ordering::Relaxed)
                        ),
                        Color32::from_rgb(80, 200, 120),
                    )
                } else if connected {
                    ("Phone connected, waiting for audio...".to_string(), Color32::YELLOW)
                } else {
                    ("Waiting for phone to connect".to_string(), Color32::GRAY)
                };
                ui.label(RichText::new(text).color(color).strong().size(16.0));
                if !receiving {
                    match self.shared.last_event.lock().unwrap().as_ref() {
                        Some((ip, when, msg)) => {
                            ui.label(format!(
                                "Last from phone {ip} ({}s ago): {msg}",
                                when.elapsed().as_secs()
                            ));
                        }
                        None => {
                            ui.label(
                                RichText::new(
                                    "No phone has connected yet. Scan the QR code below with your phone.",
                                )
                                .weak(),
                            );
                        }
                    }
                }
                if receiving {
                    if let Some(o) = &self.cable {
                        ui.label(
                            RichText::new(format!("Smoothing buffer: {} ms", o.sink.buffer_ms())).small().weak(),
                        );
                    }
                }
                if receiving && !self.listen {
                    ui.label(
                        RichText::new("Audio is going to the virtual mic. Tick Listen below to hear it.")
                            .color(Color32::from_rgb(120, 180, 255)),
                    );
                }
                let bar = egui::ProgressBar::new(self.level.min(1.0))
                    .desired_height(14.0)
                    .fill(if self.level > 0.9 { Color32::RED } else { Color32::from_rgb(80, 200, 120) });
                ui.add(bar);
            });

            // ---- phone connection ----
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("1. On your phone, scan or open:").strong());
                if self.mode == Mode::Internet {
                    self.internet_section(ui);
                    // Deliberately small: many routers block this path.
                    if ui.small_button("Advanced: connect over local Wi-Fi instead").clicked() {
                        self.mode = Mode::Local;
                        let _ = std::fs::write(mode_file(), "");
                    }
                    return;
                }
                ui.colored_label(
                    Color32::YELLOW,
                    "Local Wi-Fi mode. Many routers block this. If your phone shows an error, go back.",
                );
                if ui.button("Back to the internet link (recommended)").clicked() {
                    self.mode = Mode::Internet;
                    let _ = std::fs::remove_file(mode_file());
                }
                let url = self.url();
                ui.vertical_centered(|ui| {
                    draw_qr(ui, &url, 180.0);
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() - 260.0).max(0.0) / 2.0);
                        ui.label(RichText::new(&url).monospace().size(15.0));
                        if ui.small_button("Copy").clicked() {
                            ui.ctx().copy_text(url.clone());
                        }
                    });
                });
                if self.ips.len() > 1 {
                    egui::ComboBox::from_label("Network")
                        .selected_text(format!("{} ({})", self.ips[self.ip_idx].1, self.ips[self.ip_idx].0))
                        .show_ui(ui, |ui| {
                            for (i, (name, ip)) in self.ips.iter().enumerate() {
                                ui.selectable_value(&mut self.ip_idx, i, format!("{ip} ({name})"));
                            }
                        });
                }
                ui.label(
                    RichText::new(
                        "Same Wi-Fi as this PC. Accept the certificate warning \
                         (Advanced > Proceed), tap Start mic, allow the microphone.",
                    )
                    .small()
                    .weak(),
                );
            });

            // ---- virtual mic output ----
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("2. Send to virtual mic").strong());
                let before = self.cable_choice.clone();
                device_combo(ui, "cable", &mut self.cable_choice, &self.devices, true);
                if self.cable_choice != before {
                    self.audio_error = None;
                    self.apply_cable();
                }
                if self.cable_choice.to_lowercase().starts_with("cable input") {
                    ui.label(
                        RichText::new("In Discord / OBS / Zoom, choose \"CABLE Output\" as your microphone.")
                            .color(Color32::from_rgb(120, 180, 255)),
                    );
                } else if !self.devices.iter().any(|d| d.to_lowercase().starts_with("cable input")) {
                    ui.colored_label(
                        Color32::YELLOW,
                        "VB-Audio Virtual Cable not found (or disabled). Install it to use the phone as a mic in other apps:",
                    );
                    ui.hyperlink("https://vb-audio.com/Cable/");
                }
            });

            // ---- monitor ----
            ui.group(|ui| {
                ui.set_width(ui.available_width());
                let mut changed = ui
                    .checkbox(&mut self.listen, RichText::new("3. Listen (hear the phone mic on this PC)").strong())
                    .changed();
                ui.add_enabled_ui(self.listen, |ui| {
                    let before = self.listen_choice.clone();
                    device_combo(ui, "listen", &mut self.listen_choice, &self.devices, false);
                    changed |= self.listen_choice != before;
                    if ui
                        .add(egui::Slider::new(&mut self.listen_volume, 0.0..=2.0).text("Volume"))
                        .changed()
                    {
                        if let Some(m) = &self.monitor {
                            m.sink.set_volume(self.listen_volume);
                        }
                    }
                });
                if changed {
                    self.audio_error = None;
                    self.apply_monitor();
                }
                if self.listen_choice.is_empty() {
                    ui.colored_label(
                        Color32::YELLOW,
                        "No speakers or headphones found. Connect headphones (or enable your \
                         speakers in Windows Sound settings), then click Refresh devices.",
                    );
                }
                ui.label(
                    RichText::new("Use headphones, or the phone will hear its own sound (feedback).")
                        .small()
                        .weak(),
                );
            });

            if ui.button("Refresh devices").clicked() {
                self.refresh_devices();
            }
        });

        ctx.request_repaint_after(Duration::from_millis(40));
    }
}

fn device_combo(ui: &mut egui::Ui, id: &str, choice: &mut String, devices: &[String], allow_none: bool) {
    let shown = if choice.is_empty() { "(none)".to_string() } else { choice.clone() };
    egui::ComboBox::from_id_salt(id)
        .width(ui.available_width() - 10.0)
        .selected_text(shown)
        .show_ui(ui, |ui| {
            if allow_none {
                ui.selectable_value(choice, String::new(), "(none)");
            }
            for d in devices {
                ui.selectable_value(choice, d.clone(), d);
            }
        });
}

fn draw_qr(ui: &mut egui::Ui, text: &str, size: f32) {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else { return };
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 2;
    let cells = w + quiet * 2;
    let cell = (size / cells as f32).floor();
    let total = cell * cells as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(total, total), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 4.0, Color32::WHITE);
    for y in 0..w {
        for x in 0..w {
            if colors[y * w + x] == qrcode::Color::Dark {
                let min = rect.min + egui::vec2((x + quiet) as f32 * cell, (y + quiet) as f32 * cell);
                p.rect_filled(egui::Rect::from_min_size(min, egui::vec2(cell, cell)), 0.0, Color32::BLACK);
            }
        }
    }
}
