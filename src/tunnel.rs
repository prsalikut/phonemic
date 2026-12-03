//! Cloudflare quick tunnel: `cloudflared` connects *out* from this PC to
//! Cloudflare and gives us a public `https://<random>.trycloudflare.com` URL
//! that forwards to the local phone page. The phone can then connect over any
//! network (mobile data, a router that isolates devices, ...), and Cloudflare's
//! real certificate means no browser warnings.

use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const DOWNLOAD_URL: &str =
    "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe";

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Missing,
    Downloading,
    Starting,
    Ready(String),
    Failed(String),
}

pub struct Tunnel {
    pub state: Arc<Mutex<State>>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Where we keep our own copy of cloudflared.
pub fn local_copy() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("phonemic")
        .join("cloudflared.exe")
}

fn find_cloudflared() -> Option<PathBuf> {
    let mut candidates = vec![local_copy()];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("cloudflared.exe"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|p| p.join("cloudflared.exe")));
    }
    candidates.push(PathBuf::from(r"C:\Program Files (x86)\cloudflared\cloudflared.exe"));
    candidates.push(PathBuf::from(r"C:\Program Files\cloudflared\cloudflared.exe"));
    candidates.into_iter().find(|p| p.is_file())
}

impl Tunnel {
    pub fn new() -> Self {
        Tunnel { state: Arc::new(Mutex::new(State::Missing)), child: Arc::new(Mutex::new(None)) }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Start (or restart) the tunnel to `http://127.0.0.1:<port>`.
    pub fn start(&self, port: u16) {
        self.stop();
        let Some(exe) = find_cloudflared() else {
            *self.state.lock().unwrap() = State::Missing;
            return;
        };
        *self.state.lock().unwrap() = State::Starting;
        let spawned = Command::new(&exe)
            .args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                *self.state.lock().unwrap() = State::Failed(format!("could not run cloudflared: {e}"));
                return;
            }
        };
        let stderr = child.stderr.take().unwrap();
        *self.child.lock().unwrap() = Some(child);

        let state = self.state.clone();
        std::thread::spawn(move || {
            let mut last_err = String::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(url) = find_url(&line) {
                    // Only show the link once its name resolves (asked of Cloudflare's own
                    // DNS, so the ISP's resolver can't cache a premature "not found").
                    let state = state.clone();
                    std::thread::spawn(move || {
                        let host = url.trim_start_matches("https://").to_string();
                        for _ in 0..30 {
                            if resolves(&host) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(1));
                        }
                        let mut s = state.lock().unwrap();
                        if *s == State::Starting {
                            *s = State::Ready(url);
                        }
                    });
                } else if line.contains(" ERR ") {
                    last_err = line.split(" ERR ").nth(1).unwrap_or(&line).trim().to_string();
                }
            }
            // cloudflared exited.
            let mut s = state.lock().unwrap();
            if !matches!(*s, State::Missing | State::Downloading) {
                *s = State::Failed(if last_err.is_empty() {
                    "cloudflared stopped".into()
                } else {
                    last_err
                });
            }
        });
    }

    /// Download cloudflared (official Cloudflare build) with Windows' built-in curl, then start.
    pub fn download_and_start(&self, port: u16) {
        *self.state.lock().unwrap() = State::Downloading;
        let state = self.state.clone();
        let child = self.child.clone();
        std::thread::spawn(move || {
            let dest = local_copy();
            let _ = std::fs::create_dir_all(dest.parent().unwrap());
            let tmp = dest.with_extension("download");
            let ok = Command::new("curl.exe")
                .args(["-sSL", "--fail", "-o"])
                .arg(&tmp)
                .arg(DOWNLOAD_URL)
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok || std::fs::rename(&tmp, &dest).is_err() {
                let _ = std::fs::remove_file(&tmp);
                *state.lock().unwrap() = State::Failed("download of cloudflared failed".into());
                return;
            }
            let t = Tunnel { state, child };
            t.start(port);
            std::mem::forget(t); // the App's Tunnel owns the shared child handle
        });
    }
}

fn find_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
    let url = &rest[..end];
    (url.ends_with(".trycloudflare.com") && !url.contains("api.trycloudflare")).then(|| url.to_string())
}

/// Does `host` resolve, according to Cloudflare's 1.1.1.1 resolver?
fn resolves(host: &str) -> bool {
    Command::new("nslookup")
        .args([host, "1.1.1.1"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| {
            let out = String::from_utf8_lossy(&o.stdout);
            // The answer section follows "Name:"; the first "Address:" is the DNS server itself.
            out.split_once("Name:").is_some_and(|(_, ans)| ans.contains("Address"))
        })
        .unwrap_or(false)
}