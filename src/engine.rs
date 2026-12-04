//! What the inputs and outputs share: the interface, the PTP follower, and
//! SAP (the streams announced on the network, and the outputs' own
//! announcements).
//!
//! Two threads run for the process's life:
//!
//! - **PTP** listens on ports 319 and 320 and keeps the [`Servo`] fed. It
//!   never writes a system clock: PTP time is a model over the monotonic
//!   clock, which the outputs send by.
//! - **SAP** keeps the list of announced streams, and announces the outputs
//!   while they send, with a deletion when they stop.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::aes67::ptp::{self, Announce, Clock, Masters, PortIdentity, Servo};
use crate::aes67::sap;
use crate::aes67::sdp::{self, Description, Stream};
use crate::net::{self, mono_now, Interface};
use crate::state::lock;

// ---- Status ----

/// Where the PTP follower stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PtpState {
    /// Not running: the PTP ports could not be bound.
    #[default]
    Off,
    /// No grandmaster heard on the domain.
    Listening,
    /// A grandmaster, but not enough measurements yet to send.
    Acquiring,
    /// Following the grandmaster: the outputs send.
    Following,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PtpStatus {
    pub state: PtpState,
    pub domain: u8,
    /// The grandmaster's identity, `00-1D-C1-FF-FE-26-96-7C`.
    pub grandmaster: Option<String>,
    /// Its clock class: 248 is a device's own oscillator, 6 a GPS-locked
    /// clock.
    pub clock_class: Option<u8>,
    pub priority1: Option<u8>,
    /// The grandmaster counts PTP time from 1970 (`ptpTimescale`); a device
    /// without a time source counts from its boot.
    pub ptp_timescale: Option<bool>,
    /// The measured path delay, in microseconds.
    pub path_delay_us: Option<i64>,
    /// How far the measurements scatter, in microseconds: what the host's
    /// timestamps cost.
    pub jitter_us: Option<i64>,
    /// The rate difference to the grandmaster (PTP − this host), in ppm.
    pub rate_ppm: Option<f64>,
    /// Steps since the start: a new grandmaster, or a jump in its time.
    pub steps: u32,
    pub last_step: Option<String>,
    /// Why the follower does not run.
    pub error: Option<String>,
}

/// Where a stream's description came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Sap,
    Pasted,
}

/// A stream on the network, as SAP announced it.
#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    pub name: String,
    /// What the description says of the channels (Dante: their names).
    pub info: Option<String>,
    /// `239.69.146.70:5004`, while it can be received.
    pub address: Option<String>,
    pub channels: Option<u32>,
    /// `L24/48000`.
    pub format: Option<String>,
    /// Why it cannot be received.
    pub problem: Option<String>,
    /// Who announced it.
    pub from: String,
}

// ---- PTP ----

#[derive(Default)]
struct PtpShared {
    servo: Servo,
    masters: Masters,
    following: Option<(PortIdentity, Announce)>,
    ptp_timescale: Option<bool>,
    steps: u32,
    last_step: Option<String>,
    error: Option<String>,
    running: bool,
}

/// The streams heard on SAP, by origin.
#[derive(Default)]
struct Directory {
    heard: HashMap<String, (Description, std::net::IpAddr, Instant)>,
}

pub struct Engine {
    pub iface: Interface,
    pub domain: u8,
    pub host: String,
    stop: Arc<AtomicBool>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    directory: Arc<Mutex<Directory>>,
    ptp: Arc<Mutex<PtpShared>>,
    /// The outputs' descriptions, by output key: announced while present.
    announcements: Arc<Mutex<HashMap<String, String>>>,
}

impl Engine {
    pub fn start(interface: Option<&str>, domain: u8) -> Result<Arc<Engine>, String> {
        let iface = net::resolve(interface)?;
        let stop = Arc::new(AtomicBool::new(false));
        let sap_socket =
            net::multicast_socket(sap::GROUP, sap::PORT, iface.address, net::TOS_MEDIA, false)
                .map_err(|e| format!("SAP on {}: {e}", iface.name))?;
        sap_socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|e| e.to_string())?;
        let engine = Arc::new(Engine {
            iface: iface.clone(),
            domain,
            host: net::hostname(),
            stop: stop.clone(),
            threads: Mutex::new(vec![]),
            directory: Arc::default(),
            ptp: Arc::default(),
            announcements: Arc::default(),
        });
        tracing::info!(
            "AES67 on {} ({}), PTP domain {domain}",
            iface.name,
            iface.address
        );
        let (directory, announcements, s) = (
            engine.directory.clone(),
            engine.announcements.clone(),
            stop.clone(),
        );
        let address = iface.address;
        let t = std::thread::Builder::new()
            .name("sap".into())
            .spawn(move || sap_loop(sap_socket, address, directory, announcements, s))
            .map_err(|e| e.to_string())?;
        lock(&engine.threads).push(t);

        let sockets = net::multicast_socket(
            ptp::GROUP,
            ptp::EVENT_PORT,
            iface.address,
            net::TOS_PTP,
            false,
        )
        .and_then(|event| {
            let general = net::multicast_socket(
                ptp::GROUP,
                ptp::GENERAL_PORT,
                iface.address,
                net::TOS_PTP,
                false,
            )?;
            Ok((event, general))
        });
        match sockets {
            Ok((event, general)) => {
                net::enable_timestamps(&event);
                net::enable_timestamps(&general);
                let mac = iface.mac.unwrap_or_else(|| {
                    let h = net::fnv(&format!("{}{}", engine.host, iface.name)).to_be_bytes();
                    [h[0] | 0x02, h[1], h[2], h[3], h[4], h[5]]
                });
                let mut identity = [0u8; 10];
                identity[..8].copy_from_slice(&ptp::identity_from_mac(mac));
                // A port number of our own, so a ptp4l on the same NIC differs.
                identity[8..].copy_from_slice(&0x6c61u16.to_be_bytes());
                lock(&engine.ptp).running = true;
                let (shared, s) = (engine.ptp.clone(), stop.clone());
                let t = std::thread::Builder::new()
                    .name("ptp".into())
                    .spawn(move || ptp_loop(event, general, domain, identity, shared, s))
                    .map_err(|e| e.to_string())?;
                lock(&engine.threads).push(t);
            }
            Err(error) => {
                let message = if error.kind() == std::io::ErrorKind::PermissionDenied {
                    "the PTP ports 319 and 320 are privileged: the gateway needs CAP_NET_BIND_SERVICE (the image sets it on the executable) to follow PTP and send. Receiving works without it".to_string()
                } else {
                    format!("the PTP ports 319 and 320 could not be opened: {error}")
                };
                tracing::error!("{message}");
                lock(&engine.ptp).error = Some(message);
            }
        }
        Ok(engine)
    }

    /// Stops the threads; SAP withdraws the announcements first.
    pub fn stop(&self) {
        lock(&self.announcements).clear();
        self.stop.store(true, Ordering::Release);
        let threads: Vec<_> = lock(&self.threads).drain(..).collect();
        for t in threads {
            let _ = t.join();
        }
    }

    /// The PTP clock, while it is followed.
    pub fn clock(&self) -> Option<Clock> {
        lock(&self.ptp).servo.clock(mono_now())
    }

    /// The grandmaster's identity, while it is followed.
    pub fn grandmaster(&self) -> Option<String> {
        let ptp = lock(&self.ptp);
        ptp.servo.clock(mono_now())?;
        ptp.following
            .map(|(_, a)| ptp::identity_text(&a.grandmaster))
    }

    /// Why nothing can be sent now, if so.
    pub fn send_problem(&self) -> Option<String> {
        let ptp = lock(&self.ptp);
        if let Some(e) = &ptp.error {
            return Some(e.clone());
        }
        if ptp.servo.clock(mono_now()).is_some() {
            return None;
        }
        Some(if ptp.following.is_some() {
            "still measuring the PTP clock; sending starts in a few seconds".into()
        } else {
            format!(
                "no PTP grandmaster on {} in domain {} (is a Dante device in AES67 mode on this network?)",
                self.iface.name, self.domain
            )
        })
    }

    /// Announce `sdp` for output `key` (`None`: withdraw it).
    pub fn announce(&self, key: &str, sdp: Option<String>) {
        let mut a = lock(&self.announcements);
        match sdp {
            Some(s) => {
                a.insert(key.to_string(), s);
            }
            None => {
                a.remove(key);
            }
        }
    }

    /// The origins of the own announcements, never listed as sources.
    fn own_origins(&self) -> HashSet<String> {
        lock(&self.announcements)
            .values()
            .filter_map(|s| sdp::parse(s).ok().map(|d| d.origin))
            .collect()
    }

    /// Every stream announced on the network (not the own outputs), by name.
    pub fn sources(&self) -> Vec<SourceInfo> {
        let own = self.own_origins();
        let directory = lock(&self.directory);
        let mut list: Vec<SourceInfo> = directory
            .heard
            .values()
            .filter(|(d, ..)| !own.contains(&d.origin))
            .map(|(d, from, _)| {
                let mut s = SourceInfo {
                    name: d.name.clone(),
                    info: d.info.clone(),
                    address: None,
                    channels: None,
                    format: None,
                    problem: None,
                    from: from.to_string(),
                };
                match &d.stream {
                    Ok(st) => {
                        s.address = Some(format!("{}:{}", st.address, st.port));
                        s.channels = Some(st.channels);
                        s.format = Some(format!("{}/{}", st.encoding.as_str(), st.rate));
                    }
                    Err(p) => s.problem = Some(p.clone()),
                }
                s
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// The announced stream at `address`:`port`, with its name.
    pub fn stream_at(&self, address: Ipv4Addr, port: u16) -> Option<(String, Stream)> {
        lock(&self.directory).heard.values().find_map(|(d, ..)| {
            d.stream
                .as_ref()
                .ok()
                .filter(|s| s.address == address && s.port == port)
                .map(|s| (d.name.clone(), s.clone()))
        })
    }

    /// The announced stream called `name` (case does not matter): its
    /// stream, or why it cannot be received.
    pub fn stream_named(&self, name: &str) -> Option<Result<Stream, String>> {
        let own = self.own_origins();
        lock(&self.directory)
            .heard
            .values()
            .filter(|(d, ..)| !own.contains(&d.origin))
            .find(|(d, ..)| d.name.eq_ignore_ascii_case(name))
            .map(|(d, ..)| d.stream.clone())
    }

    /// The multicast groups in use on the network, as announced.
    pub fn groups_in_use(&self) -> HashSet<Ipv4Addr> {
        let mut set: HashSet<Ipv4Addr> = lock(&self.directory)
            .heard
            .values()
            .filter_map(|(d, ..)| d.stream.as_ref().ok().map(|s| s.address))
            .collect();
        set.extend(
            lock(&self.announcements)
                .values()
                .filter_map(|s| sdp::parse(s).ok()?.stream.ok().map(|s| s.address)),
        );
        set
    }

    pub fn ptp_status(&self) -> PtpStatus {
        let now = mono_now();
        let ptp = lock(&self.ptp);
        let clock = ptp.servo.clock(now);
        let mut p = PtpStatus {
            domain: self.domain,
            error: ptp.error.clone(),
            state: if !ptp.running {
                PtpState::Off
            } else if clock.is_some() {
                PtpState::Following
            } else if ptp.following.is_some() && ptp.servo.acquiring(now) {
                PtpState::Acquiring
            } else {
                PtpState::Listening
            },
            ptp_timescale: ptp.ptp_timescale,
            path_delay_us: ptp.servo.path_delay().map(|d| d / 1000),
            jitter_us: ptp.servo.jitter_ns.map(|j| j / 1000),
            rate_ppm: clock.map(|c| (c.model.rate * 1e8).round() / 100.0),
            steps: ptp.steps,
            last_step: ptp.last_step.clone(),
            ..PtpStatus::default()
        };
        if let Some((_, announce)) = ptp.following {
            p.grandmaster = Some(ptp::identity_text(&announce.grandmaster));
            p.clock_class = Some(announce.clock_class);
            p.priority1 = Some(announce.priority1);
        }
        p
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

// ---- Threads ----

fn ptp_loop(
    event: UdpSocket,
    general: UdpSocket,
    domain: u8,
    identity: PortIdentity,
    shared: Arc<Mutex<PtpShared>>,
    stop: Arc<AtomicBool>,
) {
    let group = SocketAddrV4::new(ptp::GROUP, ptp::EVENT_PORT);
    let mut buf = [0u8; 512];
    // The Sync and Follow_Up of one exchange, whichever arrives first.
    let mut sync: Option<(u16, i64, i64)> = None;
    let mut follow_up: Option<(u16, i64)> = None;
    let mut last_pair: Option<(i64, i64)> = None;
    let mut request: Option<(u16, i64)> = None;
    let mut sequence: u16 = 0;
    let mut next_request = 0i64;
    while !stop.load(Ordering::Acquire) {
        let ready = net::poll(&[&event, &general], 100_000_000);
        let now = mono_now();
        let mut guard = lock(&shared);
        let state = &mut *guard;
        for (socket, is_ready) in [(&event, ready[0]), (&general, ready[1])] {
            if !is_ready {
                continue;
            }
            while let Some((n, received)) = net::recv_timestamped(socket, &mut buf) {
                let Some(message) = ptp::parse(&buf[..n]) else {
                    continue;
                };
                if message.domain != domain || message.source == identity {
                    continue;
                }
                let from_master = state
                    .following
                    .is_some_and(|(port, _)| port == message.source);
                let mut pair = None;
                match message.kind {
                    ptp::Kind::Announce => {
                        if let Some(announce) = message.announce {
                            state.masters.heard(message.source, announce, now);
                            if from_master {
                                state.ptp_timescale = Some(message.ptp_timescale);
                            }
                        }
                    }
                    ptp::Kind::Sync if from_master => {
                        let Some(origin) = message.timestamp_ns else {
                            continue;
                        };
                        if message.two_step {
                            match follow_up {
                                Some((seq, t1)) if seq == message.sequence => {
                                    pair = Some((t1 + message.correction_ns, received));
                                    follow_up = None;
                                }
                                _ => {
                                    sync = Some((message.sequence, received, message.correction_ns))
                                }
                            }
                        } else {
                            pair = Some((origin + message.correction_ns, received));
                        }
                    }
                    ptp::Kind::FollowUp if from_master => {
                        let Some(precise) = message.timestamp_ns else {
                            continue;
                        };
                        let t1 = precise + message.correction_ns;
                        match sync {
                            Some((seq, t2, correction)) if seq == message.sequence => {
                                pair = Some((t1 + correction, t2));
                                sync = None;
                            }
                            _ => follow_up = Some((message.sequence, t1)),
                        }
                    }
                    ptp::Kind::DelayResp if from_master && message.requesting == Some(identity) => {
                        if let (Some((seq, t3)), Some(received_at), Some((t1, t2))) =
                            (request, message.timestamp_ns, last_pair)
                        {
                            if seq == message.sequence {
                                let t4 = received_at - message.correction_ns;
                                state.servo.delay_sample(((t2 - t1) + (t4 - t3)) / 2);
                                request = None;
                            }
                        }
                    }
                    _ => {}
                }
                if let Some((t1, t2)) = pair {
                    last_pair = Some((t1, t2));
                    if let ptp::Event::Step(reason) = state.servo.sync_sample(t1, t2) {
                        tracing::warn!("PTP step: {reason}");
                        state.steps += 1;
                        state.last_step = Some(reason);
                    }
                }
            }
        }
        // The best master; a new one is a step.
        let best = state.masters.best(now);
        let changed = best.map(|(port, _)| port) != state.following.map(|(port, _)| port);
        if changed {
            if let Some((_, announce)) = best {
                let name = ptp::identity_text(&announce.grandmaster);
                tracing::info!("following PTP grandmaster {name} on domain {domain}");
                if state.following.is_some() {
                    state.steps += 1;
                    state.last_step = Some(format!("new grandmaster {name}"));
                }
            } else {
                tracing::warn!("no PTP grandmaster on domain {domain}");
            }
            state.servo.new_grandmaster();
            state.ptp_timescale = None;
            sync = None;
            follow_up = None;
            last_pair = None;
        }
        state.following = best;
        drop(guard);
        // A delay request a second while there is a master.
        if best.is_some() && now >= next_request {
            sequence = sequence.wrapping_add(1);
            let message = ptp::delay_request(&identity, domain, sequence);
            let t3 = mono_now();
            if event.send_to(&message, group).is_ok() {
                request = Some((sequence, t3));
            }
            next_request = now + 1_000_000_000;
        }
    }
}

fn sap_loop(
    socket: UdpSocket,
    address: Ipv4Addr,
    directory: Arc<Mutex<Directory>>,
    announcements: Arc<Mutex<HashMap<String, String>>>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = vec![0u8; 4096];
    let mut announced: HashMap<String, String> = HashMap::new();
    let mut next_round = Instant::now();
    let group = SocketAddrV4::new(sap::GROUP, sap::PORT);
    let send = |sdp: &str, deletion: bool| {
        let _ = socket.send_to(&sap::build(address, sdp, deletion), group);
    };
    while !stop.load(Ordering::Acquire) {
        if let Ok((n, _)) = socket.recv_from(&mut buf) {
            if let Some(packet) = sap::parse(&buf[..n]) {
                if let Ok(description) = sdp::parse(&packet.sdp) {
                    let mut directory = lock(&directory);
                    if packet.deletion {
                        directory.heard.remove(&description.origin);
                    } else {
                        directory.heard.insert(
                            description.origin.clone(),
                            (description, packet.source, Instant::now()),
                        );
                    }
                }
            }
        }
        lock(&directory)
            .heard
            .retain(|_, (_, _, seen)| seen.elapsed() < sap::TIMEOUT);
        let wanted = lock(&announcements).clone();
        let round = Instant::now() >= next_round;
        for (id, sdp) in &wanted {
            if round || announced.get(id) != Some(sdp) {
                send(sdp, false);
            }
        }
        for (id, sdp) in &announced {
            if !wanted.contains_key(id) {
                send(sdp, true);
            }
        }
        if round {
            next_round = Instant::now() + sap::INTERVAL;
        }
        announced = wanted;
    }
    for sdp in announced.values() {
        send(sdp, true);
    }
}

/// A description pasted by hand, read as an input reads it.
pub fn pasted(text: &str) -> Result<(String, Stream), String> {
    let d = sdp::parse(text).map_err(|e| format!("the pasted description is not SDP: {e}"))?;
    let s = d
        .stream
        .map_err(|e| format!("the pasted stream cannot be received: {e}"))?;
    Ok((d.name, s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_description_reads() {
        let text = "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=Desk\r\nc=IN IP4 239.69.1.2/32\r\nm=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L24/48000/8\r\n";
        let (name, s) = pasted(text).unwrap();
        assert_eq!((name.as_str(), s.channels), ("Desk", 8));
        assert!(pasted(&text.replace("239.69.1.2", "10.0.0.9"))
            .unwrap_err()
            .contains("cannot be received"));
        assert!(pasted("hello").is_err());
    }
}
