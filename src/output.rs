//! One AES67 output: an MXL audio flow (routed through IS-05) sent as an
//! AES67 multicast flow, announced with SAP so Dante Controller lists it.
//!
//! Packets follow PTP: one per millisecond of PTP time, stamped with the
//! sample index since the PTP epoch (`mediaclk:direct=0`), sent once the
//! last sample's time has passed. MXL's samples come on this host's TAI
//! clock; a resampling [`Ring`] between them reads at the rate difference
//! the PTP follower measured, corrected by its fill. Without PTP nothing is
//! sent and nothing is announced.
//!
//! The flow is L24 at 48 kHz, 1 ms packets, `channels` (1–8) taken from the
//! routed flow's first channels (silence for those it lacks). Without a
//! route it sends silence (`AES67_OUT_IDLE_SILENCE`), so a receiver stays
//! subscribed.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::aes67::ring::Ring;
use crate::aes67::sdp::{self, OwnFlow};
use crate::aes67::{rtp, FLOW_PORT, PACKET_FRAMES, RATE};
use crate::channel::ChannelSpec;
use crate::config::Config;
use crate::engine::Engine;
use crate::mxlio::{self, Api, AudioReader, Instance, MxlError};
use crate::net::{self, mono_now};
use crate::state::{lock, OutputSlot, Route, Shared};

/// The NMOS label of an output's receiver.
pub fn label(label: &str) -> String {
    format!("{label} Audio")
}

/// A group of 239.69.0.0/16 for the output with key `key`: stable for it,
/// clear of `taken`.
pub fn pick_group(seed: &str, key: &str, taken: &std::collections::HashSet<Ipv4Addr>) -> Ipv4Addr {
    let mut h = net::fnv(&format!("{seed}/{key}"));
    loop {
        let candidate = Ipv4Addr::new(239, 69, (h >> 8) as u8, 1 + (h as u8 % 254));
        if !taken.contains(&candidate) {
            return candidate;
        }
        h = h.wrapping_mul(0x0100_0000_01b3).wrapping_add(1);
    }
}

struct Open {
    reader: AudioReader,
    route: Route,
    inode: Option<u64>,
    /// The next sample index to read
    next: Option<u64>,
}

pub struct Output {
    api: Api,
    engine: Arc<Engine>,
    config: Arc<Config>,
    shared: Arc<Shared>,
    slot: Arc<OutputSlot>,
}

impl Output {
    pub fn new(
        api: &Api,
        engine: Arc<Engine>,
        config: Arc<Config>,
        shared: Arc<Shared>,
        slot: Arc<OutputSlot>,
    ) -> Output {
        Output {
            api: api.clone(),
            engine,
            config,
            shared,
            slot,
        }
    }

    fn stopping(&self) -> bool {
        self.slot.stop.load(Ordering::Relaxed) || self.shared.stopping()
    }

    pub fn run(self) {
        let realtime = net::promote_to_realtime();
        let key = self.slot.key.clone();
        let h = net::fnv(&format!("{}/{key}", self.config.seed));
        let session_id = (h >> 33) & 0x7fff_ffff;
        let ssrc = (h >> 7) as u32;
        let mut sequence = (h >> 17) as u16;
        let mut version = net::unix_seconds();
        let socket: Option<UdpSocket> =
            match net::send_socket(self.engine.iface.address, net::TOS_MEDIA) {
                Ok(s) => Some(s),
                Err(e) => {
                    let mut s = lock(&self.slot.status);
                    s.state = "error".into();
                    s.error = Some(format!("cannot send on {}: {e}", self.engine.iface.name));
                    None
                }
            };
        let Some(socket) = socket else {
            while !self.stopping() {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            return;
        };
        let min_target = self.config.out_latency_ms as usize * RATE as usize / 1000;
        let mut revision = u64::MAX;
        let mut spec: ChannelSpec = self.slot.spec();
        let mut channels = 2usize;
        let mut group = Ipv4Addr::UNSPECIFIED;
        let mut ring = Ring::new(channels, min_target);
        let mut instances: HashMap<PathBuf, Arc<Instance>> = HashMap::new();
        let mut open: Option<Open> = None;
        let mut route: Option<Route> = None;
        let mut retry_at = 0i64;
        let mut checked_at = 0i64;
        let mut announced: Option<String> = None;
        let mut next: Option<(u64, i64)> = None;
        let mut bufs: Vec<Vec<f32>> = Vec::new();
        let mut chunk: Vec<f32> = Vec::new();
        let mut pulled: Vec<f32> = Vec::new();
        let mut peaks: Vec<f32> = Vec::new();
        let mut packet: Vec<u8> = Vec::new();
        let (mut packets, mut gaps, mut late, mut skips, mut worst) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut flow_channels = 0u32;
        let mut error: Option<String> = None;
        let mut status_at = 0i64;
        while !self.stopping() {
            let r = self.slot.revision.load(Ordering::Acquire);
            if r != revision {
                revision = r;
                let new = self.slot.spec();
                let c = new.channels.unwrap_or(2).clamp(1, 8) as usize;
                if c != channels {
                    channels = c;
                    ring = Ring::new(channels, min_target);
                    if let Some(o) = open.as_mut() {
                        o.next = None;
                    }
                }
                let g = new.address.unwrap_or_else(|| {
                    if group.is_unspecified() || spec.address.is_some() {
                        let mut taken = self.engine.groups_in_use();
                        taken.remove(&group);
                        pick_group(&self.config.seed, &key, &taken)
                    } else {
                        group
                    }
                });
                if g != group && !group.is_unspecified() {
                    tracing::info!("{key}: sending to {g} instead of {group}");
                }
                group = g;
                spec = new;
                let route_now = lock(&self.slot.route).clone();
                if route_now != route {
                    route = route_now;
                    open = None;
                    retry_at = 0;
                }
            }
            let now = mono_now();

            // The MXL flow: open the routed one (again, when its writer
            // re-created it).
            if let (Some(rt), None) = (&route, &open) {
                if now >= retry_at {
                    retry_at = now + 1_000_000_000;
                    let inst = match instances.get(&rt.domain) {
                        Some(i) => Ok(i.clone()),
                        None => Instance::new(&self.api, &rt.domain).inspect(|i| {
                            instances.insert(rt.domain.clone(), i.clone());
                        }),
                    };
                    match inst.and_then(|i| {
                        i.audio_reader(rt.flow)
                            .map_err(|e| format!("flow {}: {e}", rt.flow))
                    }) {
                        Ok(reader) => {
                            tracing::info!(
                                "{key}: reading {} ({} channels)",
                                rt.flow,
                                reader.channels
                            );
                            flow_channels = reader.channels as u32;
                            // A new flow: its own chunk size sets the
                            // delay, not the last one's.
                            ring = Ring::new(channels, min_target);
                            open = Some(Open {
                                inode: mxlio::flow_inode(&rt.domain, rt.flow),
                                reader,
                                route: rt.clone(),
                                next: None,
                            });
                            error = None;
                        }
                        Err(e) => {
                            if error.as_deref() != Some(e.as_str()) {
                                tracing::warn!("{key}: {e}");
                            }
                            error = Some(e);
                        }
                    }
                }
            }
            if route.is_none() {
                flow_channels = 0;
            }
            if now >= checked_at + 1_000_000_000 {
                checked_at = now;
                if let Some(o) = &open {
                    if mxlio::flow_inode(&o.route.domain, o.route.flow) != o.inode {
                        tracing::info!("{key}: the flow was re-created; opening it again");
                        open = None;
                        retry_at = 0;
                    }
                }
            }

            let clock = self.engine.clock();
            let sending = spec.enabled
                && clock.is_some()
                && (route.is_some() || self.config.out_idle_silence);
            if !sending {
                if announced.take().is_some() {
                    self.engine.announce(&key, None);
                }
                next = None;
                ring.reset();
                if let Some(o) = open.as_mut() {
                    o.next = None;
                }
                if now >= status_at {
                    status_at = now + 100_000_000;
                    let mut s = lock(&self.slot.status);
                    self.fill_common(
                        &mut s,
                        &spec,
                        group,
                        channels,
                        flow_channels,
                        &route,
                        realtime,
                    );
                    let (state, why) = if !spec.enabled {
                        ("disabled", None)
                    } else if clock.is_none() {
                        ("no_ptp", self.engine.send_problem())
                    } else {
                        ("no_route", None)
                    };
                    s.state = state.into();
                    s.error = why.or_else(|| error.clone());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            }
            let clock = clock.expect("checked");

            // Announced while it sends; a new grandmaster, name or format
            // is a new version.
            if let Some(gm) = self.engine.grandmaster() {
                let text = sdp::describe(&OwnFlow {
                    name: &spec.name,
                    session_id,
                    version,
                    origin: self.engine.iface.address,
                    address: group,
                    port: FLOW_PORT,
                    channels: channels as u32,
                    grandmaster: &gm,
                    domain: self.engine.domain,
                });
                if announced.as_deref() != Some(text.as_str()) {
                    if announced.is_some() {
                        version += 1;
                    }
                    self.engine.announce(&key, Some(text.clone()));
                    announced = Some(text);
                }
            }

            // The next packet's time.
            let frames = PACKET_FRAMES as i64;
            let index = match next {
                Some((epoch, index)) if epoch == clock.epoch => index,
                _ => (rtp::sample_index(clock.model.ptp(now)) / frames + 1) * frames,
            };
            let due = clock.model.local(rtp::sample_time(index + frames));
            net::sleep_until(libc::CLOCK_MONOTONIC, due);
            let after = mono_now() - due;
            if after > 1_000_000 {
                late += 1;
            }
            worst = worst.max((after.max(0) / 1000) as u64);
            if after > 20_000_000 {
                // Too far behind to catch up: start again at the current time.
                skips += 1;
                next = None;
                continue;
            }

            // MXL samples written since the last packet.
            if let Some(o) = open.as_mut() {
                match feed(o, channels, &mut ring, &mut bufs, &mut chunk) {
                    Ok(true) => {}
                    Ok(false) => gaps += 1,
                    Err(e) => {
                        tracing::warn!("{key}: {e}; opening the flow again");
                        error = Some(e.to_string());
                        open = None;
                        retry_at = 0;
                    }
                }
            }
            // MXL runs on TAI, the packets on PTP: read 1/(1 + rate).
            ring.set_hint(-clock.model.rate);
            ring.pull(&mut pulled, PACKET_FRAMES);
            crate::aes67::track_peaks(&mut peaks, channels, &pulled);
            sequence = sequence.wrapping_add(1);
            rtp::packet(sequence, index as u32, ssrc, channels, &pulled, &mut packet);
            if socket
                .send_to(&packet, SocketAddrV4::new(group, FLOW_PORT))
                .is_ok()
            {
                packets += 1;
            }
            next = Some((clock.epoch, index + frames));

            let now = mono_now();
            if now >= status_at {
                status_at = now + 100_000_000;
                let mut s = lock(&self.slot.status);
                self.fill_common(
                    &mut s,
                    &spec,
                    group,
                    channels,
                    flow_channels,
                    &route,
                    realtime,
                );
                s.state = if route.is_none() {
                    "no_route"
                } else if open.is_none() {
                    "waiting"
                } else {
                    "ok"
                }
                .into();
                s.error = error.clone();
                s.packets = packets;
                s.gaps = gaps;
                s.late = late;
                s.skips = skips;
                s.underruns = ring.underruns;
                s.overflows = ring.overflows;
                s.ratio_ppm = ((ring.ratio() - 1.0) * 1e8).round() / 100.0;
                s.buffer_ms = (ring.fill() / 48.0 * 100.0).round() / 100.0;
                s.peak_dbfs = crate::aes67::take_peaks(&mut peaks);
                if status_at / 1_000_000_000 != now / 1_000_000_000 {
                    s.worst_us = worst;
                    worst = 0;
                }
            }
        }
        if announced.is_some() {
            self.engine.announce(&key, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_common(
        &self,
        s: &mut crate::state::OutputStatus,
        spec: &ChannelSpec,
        group: Ipv4Addr,
        channels: usize,
        flow_channels: u32,
        route: &Option<Route>,
        realtime: bool,
    ) {
        s.enabled = spec.enabled;
        s.label = spec.label.clone();
        s.name = spec.name.clone();
        s.address = Some(format!("{group}:{FLOW_PORT}"));
        s.channels = channels as u32;
        s.flow_channels = flow_channels;
        s.route = route.clone();
        s.realtime = realtime;
    }
}

/// Pushes the samples written since the last read into the ring. `false`:
/// some were not there (the reader fell behind or the writer jumped).
fn feed(
    o: &mut Open,
    channels: usize,
    ring: &mut Ring,
    bufs: &mut Vec<Vec<f32>>,
    chunk: &mut Vec<f32>,
) -> Result<bool, MxlError> {
    let head = o.reader.head()?;
    let next = match o.next {
        // Within half a second of the head: go on from there.
        Some(n) if n <= head && head - n <= u64::from(RATE / 2) => n,
        Some(_) => {
            o.next = Some(head);
            return Ok(false);
        }
        None => head,
    };
    let flow_ch = o.reader.channels.max(1);
    bufs.resize(flow_ch, Vec::new());
    let mut at = next;
    let mut complete = true;
    while at < head {
        let n = (head - at).min(4800) as usize;
        if !o.reader.read(at + n as u64, n, bufs)? {
            complete = false;
            at = head;
            break;
        }
        chunk.clear();
        chunk.reserve(n * channels);
        for k in 0..n {
            for c in 0..channels {
                chunk.push(bufs.get(c).and_then(|b| b.get(k)).copied().unwrap_or(0.0));
            }
        }
        ring.push(chunk);
        at += n as u64;
    }
    o.next = Some(at);
    Ok(complete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_stable_and_clear_of_others() {
        let none = Default::default();
        let a = pick_group("seed", "out-pgm", &none);
        assert_eq!(a, pick_group("seed", "out-pgm", &none));
        assert_eq!(a.octets()[..2], [239, 69]);
        assert_ne!(a.octets()[3], 0);
        let taken = [a].into_iter().collect();
        assert_ne!(pick_group("seed", "out-pgm", &taken), a);
    }
}
