//! Audio output: each output device gets a `Sink` (a queue at that device's
//! sample rate, with its own resampler) and a cpal stream that drains it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::Shared;

struct Resampler {
    pos: f64,
    pending: Vec<f32>,
}


/// Queue plus adaptive jitter buffer. After running dry, playback stays silent
/// until `target` samples are queued again; every underrun raises `target`
/// (up to 500 ms), and it creeps back down while delivery is steady. That keeps
/// bursty internet delivery smooth while staying low-latency on a good link.
struct Queue {
    buf: VecDeque<f32>,
    primed: bool,
    target: usize,
    /// Samples played since the last underrun.
    steady: usize,
}

pub struct Sink {
    rate: u32,
    queue: Mutex<Queue>,
    rs: Mutex<Resampler>,
    /// Volume as f32 bits, so the GUI can change it without locking.
    volume: std::sync::atomic::AtomicU32,
}

impl Sink {
    fn new(rate: u32) -> Self {
        Sink {
            rate,
            queue: Mutex::new(Queue {
                buf: VecDeque::with_capacity(rate as usize),
                primed: false,
                target: Self::min_target(rate),
                steady: 0,
            }),
            rs: Mutex::new(Resampler { pos: 0.0, pending: Vec::new() }),
            volume: std::sync::atomic::AtomicU32::new(1.0f32.to_bits()),
        }
    }

    fn min_target(rate: u32) -> usize {
        rate as usize * 8 / 100 // 80 ms
    }

    fn max_target(&self) -> usize {
        self.rate as usize / 2 // 500 ms
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Current jitter-buffer size in milliseconds (for the status display).
    pub fn buffer_ms(&self) -> u32 {
        (self.queue.lock().unwrap().target as u64 * 1000 / self.rate as u64) as u32
    }

    pub fn reset(&self) {
        {
            let mut q = self.queue.lock().unwrap();
            q.buf.clear();
            q.primed = false;
        }
        let mut rs = self.rs.lock().unwrap();
        rs.pos = 0.0;
        rs.pending.clear();
    }

    /// Linear-resample `input` (mono, at `in_rate`) to this sink's rate and queue it.
    pub fn push(&self, input: &[f32], in_rate: f64) {
        let mut rs = self.rs.lock().unwrap();
        rs.pending.extend_from_slice(input);
        let step = in_rate / self.rate as f64;
        let mut out = Vec::with_capacity((rs.pending.len() as f64 / step) as usize + 2);
        while rs.pos + 1.0 < rs.pending.len() as f64 {
            let i = rs.pos as usize;
            let f = (rs.pos - i as f64) as f32;
            out.push(rs.pending[i] * (1.0 - f) + rs.pending[i + 1] * f);
            rs.pos += step;
        }
        let consumed = rs.pos as usize;
        rs.pending.drain(..consumed);
        rs.pos -= consumed as f64;
        drop(rs);

        // Keep latency bounded: if far more than the target is queued (e.g. after a
        // network stall delivered a big burst), skip ahead to the target.
        let mut q = self.queue.lock().unwrap();
        q.buf.extend(out);
        let limit = q.target + self.rate as usize * 4 / 10;
        if q.buf.len() > limit {
            let excess = q.buf.len() - q.target;
            q.buf.drain(..excess);
        }
    }

    fn fill<T: Copy>(&self, out: &mut [T], channels: usize, conv: impl Fn(f32) -> T) {
        let vol = f32::from_bits(self.volume.load(std::sync::atomic::Ordering::Relaxed));
        let (min_t, max_t) = (Self::min_target(self.rate), self.max_target());
        let mut q = self.queue.lock().unwrap();
        for frame in out.chunks_mut(channels) {
            if !q.primed && q.buf.len() >= q.target {
                q.primed = true;
            }
            let raw = if q.primed { q.buf.pop_front() } else { None };
            match raw {
                Some(_) => {
                    q.steady += 1;
                    // Every 5 s without an underrun, shrink the buffer by 10 ms.
                    if q.steady >= self.rate as usize * 5 {
                        q.steady = 0;
                        q.target = (q.target.saturating_sub(self.rate as usize / 100)).max(min_t);
                    }
                }
                None if q.primed => {
                    // Underrun while playing: wait for more next time (+60 ms).
                    q.primed = false;
                    q.steady = 0;
                    q.target = (q.target + self.rate as usize * 6 / 100).min(max_t);
                }
                None => {}
            }
            let s = (raw.unwrap_or(0.0) * vol).clamp(-1.0, 1.0);
            let v = conv(s);
            for x in frame.iter_mut() {
                *x = v;
            }
        }
    }
}
/// A running output stream. Dropping it stops the audio and unregisters the sink.
pub struct Output {
    _stream: cpal::Stream,
    pub sink: Arc<Sink>,
    shared: Arc<Shared>,
}

impl Drop for Output {
    fn drop(&mut self) {
        self.shared
            .sinks
            .lock()
            .unwrap()
            .retain(|s| !Arc::ptr_eq(s, &self.sink));
    }
}

pub fn output_device_names() -> Vec<String> {
    let host = cpal::default_host();
    host.output_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

pub fn default_output_name() -> Option<String> {
    cpal::default_host().default_output_device().and_then(|d| d.name().ok())
}

pub fn open_output(name: &str, shared: Arc<Shared>) -> Result<Output> {
    let host = cpal::default_host();
    let device = host
        .output_devices()?
        .find(|d| d.name().map(|n| n == name).unwrap_or(false))
        .ok_or_else(|| anyhow!("device not found: {name}"))?;
    let config = device.default_output_config()?;
    let channels = config.channels() as usize;
    let sink = Arc::new(Sink::new(config.sample_rate().0));
    let cfg: cpal::StreamConfig = config.clone().into();
    let err_fn = |e| eprintln!("audio stream error: {e}");

    let s = sink.clone();
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &cfg,
            move |out: &mut [f32], _| s.fill(out, channels, |x| x),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            &cfg,
            move |out: &mut [i16], _| s.fill(out, channels, |x| (x * 32767.0) as i16),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_output_stream(
            &cfg,
            move |out: &mut [u16], _| s.fill(out, channels, |x| (x * 32767.0 + 32768.0) as u16),
            err_fn,
            None,
        )?,
        f => return Err(anyhow!("unsupported sample format {f:?}")),
    };
    stream.play()?;
    shared.sinks.lock().unwrap().push(sink.clone());
    Ok(Output { _stream: stream, sink, shared })
}
