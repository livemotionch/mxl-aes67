//! One AES67 input: a stream on the network written to an MXL audio flow.
//!
//! The thread receives the stream's RTP packets and writes MXL samples once
//! a millisecond of TAI. Between the two sits a resampling [`Ring`]: the
//! stream runs on its sender's PTP clock, MXL on this host's TAI clock. The
//! ring's ratio starts from the rate difference the PTP follower measured
//! and is corrected by its fill, so it holds the delay steady (about
//! `AES67_IN_LATENCY_MS`) without a click, also for a stream clocked by
//! another grandmaster. Receiving needs no PTP.
//!
//! A missing packet (a gap in the sequence) becomes silence of its length,
//! so the audio after it stays in place; a late or repeated one is dropped.
//! Without packets (no stream, a lost stream) the flow gets silence.
//!
//! The MXL flow and its NMOS Source, Flow and Sender exist once the channel
//! count is known: the channel's `channels`, else the stream's (from SAP or
//! the pasted SDP).

use std::net::UdpSocket;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use uuid::Uuid;

use crate::aes67::ring::{Pulled, Ring};
use crate::aes67::sdp::{Encoding, Stream};
use crate::aes67::{rtp, RATE};
use crate::channel::{self, ChannelSpec};
use crate::config::Config;
use crate::engine::{self, Engine};
use crate::mxlio::{self, flowdef, Api, Clock, Instance, RawWriter};
use crate::net::{self, mono_now};
use crate::nmos;
use crate::state::{lock, InputSlot, Shared};

/// The payload type of a stream known only by its address: any.
const ANY_PT: u8 = 255;
const MS: i64 = 1_000_000;

/// The MXL flow id of an input with `channels` channels: a new count is a
/// new flow (a flow's channels never change).
pub fn flow_id(seed: &str, key: &str, channels: usize) -> Uuid {
    mxl_nmos::ids::derive_id(seed, &format!("mxl-flow/{key}/audio/{channels}"))
}

/// The NMOS label of an input's flow and sender.
pub fn label(label: &str) -> String {
    format!("{label} Audio")
}

/// What the input should receive now.
#[derive(Debug, Clone, PartialEq)]
enum Wanted {
    Disabled,
    NoSource,
    /// Not (yet) known: why
    Waiting(String),
    /// Known, but not receivable: why
    Unsupported(String),
    Stream(String, Stream),
}

fn resolve(engine: &Engine, spec: &ChannelSpec) -> Wanted {
    if !spec.enabled {
        return Wanted::Disabled;
    }
    let found = if !spec.sdp.is_empty() {
        match engine::pasted(&spec.sdp) {
            Ok(x) => x,
            Err(e) => return Wanted::Unsupported(e),
        }
    } else if spec.source.is_empty() {
        return Wanted::NoSource;
    } else if let Some((address, port)) = channel::parse_address(&spec.source) {
        match engine.stream_at(address, port) {
            Some(x) => x,
            None => match spec.channels {
                // Not announced: L24 at 48 kHz, as Dante sends, with the
                // channel count given.
                Some(c) => (
                    format!("{address}:{port}"),
                    Stream {
                        address,
                        port,
                        payload_type: ANY_PT,
                        encoding: Encoding::L24,
                        rate: RATE,
                        channels: c,
                        ptime: None,
                    },
                ),
                None => {
                    return Wanted::Waiting(format!(
                        "{address}:{port} is not announced (SAP): give the input its channel count, or paste its SDP"
                    ))
                }
            },
        }
    } else {
        match engine.stream_named(&spec.source) {
            Some(Ok(s)) => (spec.source.clone(), s),
            Some(Err(e)) => return Wanted::Unsupported(format!("{}: {e}", spec.source)),
            None => {
                return Wanted::Waiting(format!(
                    "no stream called {:?} is announced (SAP) on {}",
                    spec.source, engine.iface.name
                ))
            }
        }
    };
    let (name, stream) = found;
    if stream.rate != RATE {
        return Wanted::Unsupported(format!(
            "{name} is sent at {} Hz; the gateway takes 48 kHz streams",
            stream.rate
        ));
    }
    Wanted::Stream(name, stream)
}

/// The socket of a stream being received, and where its sequence is.
struct Rx {
    stream: Stream,
    socket: UdpSocket,
    sequence: Option<u16>,
    timestamp: Option<u32>,
    ssrc: Option<u32>,
    last_packet: i64,
}

struct Writer {
    raw: RawWriter,
    channels: usize,
    id: Uuid,
    /// The next sample index to write
    next: Option<u64>,
}

pub struct Input {
    api: Api,
    engine: Arc<Engine>,
    config: Arc<Config>,
    shared: Arc<Shared>,
    slot: Arc<InputSlot>,
    node: mxl_nmos::Node,
    instance: Arc<Instance>,
}

impl Input {
    pub fn new(
        api: &Api,
        engine: Arc<Engine>,
        config: Arc<Config>,
        shared: Arc<Shared>,
        slot: Arc<InputSlot>,
        node: mxl_nmos::Node,
    ) -> Result<Input, String> {
        let instance = Instance::new(api, &config.output_domain_dir)?;
        Ok(Input {
            api: api.clone(),
            engine,
            config,
            shared,
            slot,
            node,
            instance,
        })
    }

    fn stopping(&self) -> bool {
        self.slot.stop.load(Ordering::Relaxed) || self.shared.stopping()
    }

    /// A writer (and the NMOS resources) for `channels`.
    fn open_writer(&self, spec: &ChannelSpec, channels: usize) -> Result<Writer, String> {
        let id = flow_id(&self.config.seed, &self.slot.key, channels);
        let def = flowdef::audio(
            id,
            &label(&spec.label),
            &format!("AES67 input {}", spec.label),
            &spec.label,
            channels,
        );
        let (raw, _) = self
            .instance
            .writer(&def)
            .map_err(|e| format!("MXL flow: {e}"))?;
        nmos::add_input(
            &self.node,
            &self.config,
            &self.slot.key,
            &spec.label,
            channels,
            id,
        )?;
        tracing::info!("{}: MXL flow {id}, {channels} channel(s)", self.slot.key);
        Ok(Writer {
            raw,
            channels,
            id,
            next: None,
        })
    }

    pub fn run(self) {
        let realtime = net::promote_to_realtime();
        let clock = Clock::new(self.api.clone());
        let rate = mxlio::rational(RATE, 1);
        let min_target = self.config.in_latency_ms as usize * RATE as usize / 1000;
        let mut revision = u64::MAX;
        let mut spec = self.slot.spec();
        let mut wanted = Wanted::NoSource;
        let mut next_resolve = 0i64;
        let mut rx: Option<Rx> = None;
        let mut writer: Option<Writer> = None;
        let mut ring = Ring::new(1, min_target);
        let mut buf = vec![0u8; 9000];
        let mut decoded: Vec<f32> = Vec::new();
        let mut pulled: Vec<f32> = Vec::new();
        let mut peaks: Vec<f32> = Vec::new();
        let mut error: Option<String> = None;
        let mut st = crate::state::InputStatus::default();
        let mut tick = (net::tai_now() / MS + 1) * MS;
        let mut ticks = 0u64;
        while !self.stopping() {
            // The channel changed: resolve again; a new label renames.
            let r = self.slot.revision.load(Ordering::Acquire);
            if r != revision {
                revision = r;
                let new = self.slot.spec();
                if new.label != spec.label {
                    if let Some(w) = &writer {
                        if let Err(e) = nmos::add_input(
                            &self.node,
                            &self.config,
                            &self.slot.key,
                            &new.label,
                            w.channels,
                            w.id,
                        ) {
                            tracing::warn!("{}: NMOS: {e}", self.slot.key);
                        }
                    }
                }
                spec = new;
                next_resolve = 0;
            }
            let now = mono_now();
            if now >= next_resolve {
                next_resolve = now + 1_000_000_000;
                let w = resolve(&self.engine, &spec);
                if w != wanted {
                    match &w {
                        Wanted::Stream(name, s) => tracing::info!(
                            "{}: receiving {name} ({}:{}, {} {} ch)",
                            self.slot.key,
                            s.address,
                            s.port,
                            s.encoding.as_str(),
                            s.channels
                        ),
                        other => tracing::info!("{}: {other:?}", self.slot.key),
                    }
                }
                wanted = w;
                // The socket: (re)opened for a new stream.
                let stream = match &wanted {
                    Wanted::Stream(_, s) => Some(s.clone()),
                    _ => None,
                };
                if rx.as_ref().map(|r| &r.stream) != stream.as_ref() {
                    rx = None;
                    ring.reset();
                    if let Some(s) = stream {
                        match net::multicast_socket(
                            s.address,
                            s.port,
                            self.engine.iface.address,
                            net::TOS_MEDIA,
                            true,
                        ) {
                            Ok(socket) => {
                                let _ = socket.set_nonblocking(true);
                                error = None;
                                rx = Some(Rx {
                                    stream: s,
                                    socket,
                                    sequence: None,
                                    timestamp: None,
                                    ssrc: None,
                                    last_packet: 0,
                                });
                            }
                            Err(e) => {
                                error = Some(format!("{}:{}: {e}", s.address, s.port));
                                tracing::warn!(
                                    "{}: {}",
                                    self.slot.key,
                                    error.as_deref().unwrap_or("")
                                );
                            }
                        }
                    }
                }
                // The flow: once the channel count is known; a new count
                // is a new flow.
                let channels = spec.channels.map(|c| c as usize).or(match &wanted {
                    Wanted::Stream(_, s) => Some(s.channels as usize),
                    _ => None,
                });
                if let Some(c) = channels {
                    if writer.as_ref().is_some_and(|w| w.channels != c) {
                        writer = None;
                        nmos::remove_input(&self.node, &self.slot.key);
                    }
                    if writer.is_none() {
                        match self.open_writer(&spec, c) {
                            Ok(w) => {
                                writer = Some(w);
                                ring = Ring::new(c, min_target);
                            }
                            Err(e) => {
                                tracing::warn!("{}: {e}", self.slot.key);
                                error = Some(e);
                            }
                        }
                    }
                }
            }

            // Packets until the next tick.
            let wait = tick - net::tai_now();
            if let Some(r) = rx.as_mut() {
                if wait > 0 {
                    net::poll(&[&r.socket], wait);
                }
                while let Some((n, at)) = net::recv_timestamped(&r.socket, &mut buf) {
                    let Some((h, payload)) = rtp::parse(&buf[..n]) else {
                        continue;
                    };
                    if r.stream.payload_type != ANY_PT && h.payload_type != r.stream.payload_type {
                        continue;
                    }
                    if r.ssrc != Some(h.ssrc) {
                        // A new sender (or the first): start over.
                        r.ssrc = Some(h.ssrc);
                        r.sequence = None;
                        r.timestamp = None;
                    }
                    if let (Some(seq), Some(ts)) = (r.sequence, r.timestamp) {
                        let ahead = h.sequence.wrapping_sub(seq) as i16;
                        if ahead < 0 {
                            st.late += 1;
                            continue;
                        }
                        if ahead > 0 {
                            st.lost += ahead as u64;
                            let gap = h.timestamp.wrapping_sub(ts) as i32;
                            if gap > 0 && gap < RATE as i32 {
                                ring.push_silence(gap as usize);
                            }
                        }
                    }
                    let frames = rtp::decode(
                        payload,
                        r.stream.encoding,
                        r.stream.channels as usize,
                        ring.channels(),
                        &mut decoded,
                    );
                    ring.push(&decoded);
                    r.sequence = Some(h.sequence.wrapping_add(1));
                    r.timestamp = Some(h.timestamp.wrapping_add(frames as u32));
                    r.last_packet = at;
                    st.packets += 1;
                }
            } else if wait > 0 {
                net::sleep_until(libc::CLOCK_TAI, tick);
            }
            if net::tai_now() < tick {
                continue;
            }
            tick += MS;
            let late = net::tai_now() - tick;
            if late > 20 * MS {
                tick = (net::tai_now() / MS + 1) * MS;
            }

            // The tick: MXL samples up to now.
            ring.set_hint(self.engine.clock().map_or(0.0, |c| c.model.rate));
            if let Some(w) = writer.as_mut() {
                let end = clock.index_now(&rate);
                let start = match w.next {
                    Some(n) if n <= end && end - n <= 4800 => n,
                    _ => end.saturating_sub(48),
                };
                let count = (end - start) as usize;
                if count > 0 {
                    let pull = ring.pull(&mut pulled, count);
                    crate::aes67::track_peaks(&mut peaks, ring.channels(), &pulled);
                    if pull == Pulled::Underrun {
                        tracing::debug!("{}: underrun", self.slot.key);
                    }
                    let ch = w.channels;
                    let r = w.raw.write_samples(end, count, |slices| {
                        for (c, (a, b)) in slices.iter_mut().enumerate().take(ch) {
                            let la = a.len();
                            for (k, v) in a.iter_mut().enumerate() {
                                *v = pulled.get(k * ch + c).copied().unwrap_or(0.0);
                            }
                            for (k, v) in b.iter_mut().enumerate() {
                                *v = pulled.get((la + k) * ch + c).copied().unwrap_or(0.0);
                            }
                        }
                    });
                    match r {
                        Ok(()) => {
                            st.samples_written += count as u64;
                            w.next = Some(end);
                        }
                        Err(e) => {
                            tracing::warn!("{}: MXL write at {end}: {e}", self.slot.key);
                            w.next = None;
                        }
                    }
                }
            }

            // The status, ten times a second.
            ticks += 1;
            if ticks.is_multiple_of(100) {
                let now = mono_now();
                let mut s = lock(&self.slot.status);
                s.enabled = spec.enabled;
                s.label = spec.label.clone();
                s.source = if spec.sdp.is_empty() {
                    spec.source.clone()
                } else {
                    "pasted SDP".into()
                };
                s.realtime = realtime;
                s.packets = st.packets;
                s.lost = st.lost;
                s.late = st.late;
                s.samples_written = st.samples_written;
                s.underruns = ring.underruns;
                s.overflows = ring.overflows;
                s.ratio_ppm = ((ring.ratio() - 1.0) * 1e8).round() / 100.0;
                s.buffer_ms = (ring.fill() / 48.0 * 100.0).round() / 100.0;
                s.peak_dbfs = crate::aes67::take_peaks(&mut peaks);
                s.channels = writer.as_ref().map_or(0, |w| w.channels as u32);
                s.flow = writer.as_ref().map(|w| w.id);
                s.error = error.clone();
                match &wanted {
                    Wanted::Stream(name, st_) => {
                        s.stream = Some(name.clone());
                        s.address = Some(format!("{}:{}", st_.address, st_.port));
                        s.format = Some(format!("{}/{}", st_.encoding.as_str(), st_.rate));
                        s.stream_channels = st_.channels;
                        let fresh = rx.as_ref().is_some_and(|r| {
                            r.last_packet > 0 && now - r.last_packet < 1_000_000_000
                        });
                        s.state = if fresh { "ok" } else { "no_signal" }.into();
                        if !fresh && s.error.is_none() {
                            s.error = Some(format!(
                                "no packets from {}:{} (is the stream sent, and the firewall open?)",
                                st_.address, st_.port
                            ));
                        }
                    }
                    other => {
                        s.stream = None;
                        s.address = None;
                        s.format = None;
                        s.stream_channels = 0;
                        let (state, why) = match other {
                            Wanted::Disabled => ("disabled", None),
                            Wanted::NoSource => ("no_source", None),
                            Wanted::Waiting(w) => ("waiting", Some(w.clone())),
                            Wanted::Unsupported(w) => ("unsupported", Some(w.clone())),
                            Wanted::Stream(..) => unreachable!(),
                        };
                        s.state = state.into();
                        if s.error.is_none() {
                            s.error = why;
                        }
                    }
                }
            }
        }
        drop(writer);
    }
}
