//! A PTPv2 (IEEE 1588-2008) follower for the media clock of the gateway's
//! AES67 flows.
//!
//! It listens to the grandmaster on the chosen interface, measures the path
//! to it with delay requests, and models PTP time as a function of the
//! machine's monotonic clock: `ptp = local + offset + rate × (local − tref)`.
//! It never writes a system clock. PTP time is treated as an arbitrary
//! timescale: the Sonifex panel counts from its own boot, and steering the
//! system clock from it would set the date back to 1970.
//!
//! Timestamps are the kernel's software receive timestamps, so the model
//! carries the host's receive latency as noise. The filters below take the
//! least-delayed samples, which is what that noise leaves closest to the
//! truth: each window's highest offset, and the lowest path delay.
//!
//! A step — a new grandmaster, or time more than [`STEP_NS`] off the model,
//! as when the panel reboots and its time starts again from zero — starts
//! the model over and counts in [`Clock::epoch`], so the senders restart
//! their timestamps instead of following a jump.

use std::collections::VecDeque;

/// The PTP event port (Sync, Delay_Req) and general port (Follow_Up,
/// Announce, Delay_Resp).
pub const EVENT_PORT: u16 = 319;
pub const GENERAL_PORT: u16 = 320;
/// The group PTP over IPv4 uses for everything but peer delay.
pub const GROUP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(224, 0, 1, 129);

/// A jump larger than this is a step, never followed.
pub const STEP_NS: i64 = 1_000_000_000;

/// Without a Sync from the grandmaster for this long, the clock is lost.
pub const LOST_AFTER_NS: i64 = 3_000_000_000;

/// Samples per filter window: the highest offset of each window is one point
/// of the model. At the panel's four Syncs a second, two seconds.
const WINDOW: usize = 8;
/// Points the model is fitted to: a minute.
const POINTS: usize = 30;
/// Points the model needs before the clock is followed.
const POINTS_TO_FOLLOW: usize = 3;
/// Path delay measurements the minimum is taken over.
const DELAYS: usize = 16;

// ---- Messages ----

/// A message's type, the low nibble of its first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Sync,
    DelayReq,
    FollowUp,
    DelayResp,
    Announce,
    Other,
}

/// The source port of a message: a clock identity and a port number.
pub type PortIdentity = [u8; 10];

/// What the follower reads from a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub kind: Kind,
    pub domain: u8,
    pub two_step: bool,
    /// `ptpTimescale` in the flags.
    pub ptp_timescale: bool,
    /// The correction field, in nanoseconds.
    pub correction_ns: i64,
    pub source: PortIdentity,
    pub sequence: u16,
    /// Sync and Delay_Req: the origin timestamp; Follow_Up: the precise
    /// origin timestamp; Delay_Resp: the receive timestamp. Nanoseconds.
    pub timestamp_ns: Option<i64>,
    /// Delay_Resp: whose request it answers.
    pub requesting: Option<PortIdentity>,
    /// Announce: the grandmaster's data set.
    pub announce: Option<Announce>,
}

/// What an Announce says about its grandmaster, in the order the best master
/// is chosen by: lower wins, field by field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Announce {
    pub priority1: u8,
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub variance: u16,
    pub priority2: u8,
    pub grandmaster: [u8; 8],
    pub steps_removed: u16,
}

fn timestamp(bytes: &[u8]) -> Option<i64> {
    let b = bytes.get(..10)?;
    let seconds = u64::from_be_bytes([0, 0, b[0], b[1], b[2], b[3], b[4], b[5]]);
    let nanos = u32::from_be_bytes([b[6], b[7], b[8], b[9]]);
    i64::try_from(seconds)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(i64::from(nanos))
}

/// Read a PTPv2 message. `None` for PTPv1 (the panel leads both), anything
/// truncated, or what is not PTP.
pub fn parse(bytes: &[u8]) -> Option<Message> {
    if bytes.len() < 34 || bytes[1] & 0x0f != 2 {
        return None;
    }
    let kind = match bytes[0] & 0x0f {
        0x0 => Kind::Sync,
        0x1 => Kind::DelayReq,
        0x8 => Kind::FollowUp,
        0x9 => Kind::DelayResp,
        0xb => Kind::Announce,
        _ => Kind::Other,
    };
    let correction = i64::from_be_bytes(bytes[8..16].try_into().ok()?) >> 16;
    let source: PortIdentity = bytes[20..30].try_into().ok()?;
    let body = &bytes[34..];
    let mut message = Message {
        kind,
        domain: bytes[4],
        two_step: bytes[6] & 0x02 != 0,
        ptp_timescale: bytes[7] & 0x08 != 0,
        correction_ns: correction,
        source,
        sequence: u16::from_be_bytes([bytes[30], bytes[31]]),
        timestamp_ns: None,
        requesting: None,
        announce: None,
    };
    match kind {
        Kind::Sync | Kind::DelayReq | Kind::FollowUp => {
            message.timestamp_ns = Some(timestamp(body)?);
        }
        Kind::DelayResp => {
            message.timestamp_ns = Some(timestamp(body)?);
            message.requesting = Some(body.get(10..20)?.try_into().ok()?);
        }
        Kind::Announce => {
            let b = body.get(..30)?;
            message.announce = Some(Announce {
                priority1: b[13],
                clock_class: b[14],
                clock_accuracy: b[15],
                variance: u16::from_be_bytes([b[16], b[17]]),
                priority2: b[18],
                grandmaster: b[19..27].try_into().ok()?,
                steps_removed: u16::from_be_bytes([b[27], b[28]]),
            });
        }
        Kind::Other => {}
    }
    Some(message)
}

/// A Delay_Req from `source`, numbered `sequence`, in `domain`.
pub fn delay_request(source: &PortIdentity, domain: u8, sequence: u16) -> [u8; 44] {
    let mut m = [0u8; 44];
    m[0] = 0x01;
    m[1] = 0x02;
    m[2..4].copy_from_slice(&44u16.to_be_bytes());
    m[4] = domain;
    m[20..30].copy_from_slice(source);
    m[30..32].copy_from_slice(&sequence.to_be_bytes());
    m[32] = 0x01; // controlField: Delay_Req
    m[33] = 0x7f;
    m
}

/// A clock identity as SDP and the UIs write it: `00-1D-C1-FF-FE-26-96-7C`.
pub fn identity_text(identity: &[u8]) -> String {
    identity
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

/// The clock identity of an interface with MAC `mac`, as IEEE 1588 derives
/// it (EUI-64).
pub fn identity_from_mac(mac: [u8; 6]) -> [u8; 8] {
    [mac[0], mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]]
}

// ---- The model ----

/// PTP time as a function of local time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Model {
    /// The local time the model is anchored at.
    pub tref: i64,
    /// `ptp − local` at `tref`.
    pub offset: i64,
    /// d(ptp − local)/d(local): the clocks' rate difference, about 1e-6.
    pub rate: f64,
}

impl Model {
    pub fn offset_at(&self, local: i64) -> i64 {
        self.offset + (self.rate * (local - self.tref) as f64).round() as i64
    }

    pub fn ptp(&self, local: i64) -> i64 {
        local + self.offset_at(local)
    }

    /// The local time at which PTP reads `ptp`.
    pub fn local(&self, ptp: i64) -> i64 {
        let first = ptp - self.offset;
        ptp - self.offset_at(first)
    }
}

/// The clock as the senders see it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clock {
    pub model: Model,
    /// Counts steps: a sender that sees it change restarts its timestamps.
    pub epoch: u64,
}

/// What a sample did to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    None,
    /// The model started over, and why.
    Step(String),
}

/// The follower's filters and model, fed with measurements. No sockets, so
/// it is tested on its own.
#[derive(Debug, Default)]
pub struct Servo {
    delays: VecDeque<i64>,
    window: Vec<(i64, i64)>,
    points: VecDeque<(i64, i64)>,
    model: Option<Model>,
    last_sync: Option<i64>,
    epoch: u64,
    /// How far the last window's points scattered around the model: what the
    /// host's timestamps cost, for the status.
    pub jitter_ns: Option<i64>,
}

impl Servo {
    /// The path delay in use: the lowest measured lately, 0 before any.
    pub fn path_delay(&self) -> Option<i64> {
        self.delays.iter().copied().min()
    }

    /// One path delay measurement, `((t2 − t1) + (t4 − t3)) / 2`.
    pub fn delay_sample(&mut self, delay: i64) {
        if !(0..STEP_NS).contains(&delay) {
            return;
        }
        if self.delays.len() == DELAYS {
            self.delays.pop_front();
        }
        self.delays.push_back(delay);
    }

    /// The grandmaster sent `t1` (its time, corrected) and the Sync arrived
    /// at local time `t2`.
    pub fn sync_sample(&mut self, t1: i64, t2: i64) -> Event {
        let sample = t1 + self.path_delay().unwrap_or(0) - t2;
        self.last_sync = Some(t2);
        if let Some(model) = self.model {
            let off = sample - model.offset_at(t2);
            if off.abs() > STEP_NS {
                self.restart();
                self.model = Some(Model {
                    tref: t2,
                    offset: sample,
                    rate: 0.0,
                });
                return Event::Step(format!("PTP time jumped by {:.3} s", off as f64 / 1e9));
            }
        } else {
            self.model = Some(Model {
                tref: t2,
                offset: sample,
                rate: 0.0,
            });
        }
        self.window.push((t2, sample));
        if self.window.len() >= WINDOW {
            let best = self
                .window
                .iter()
                .copied()
                .max_by_key(|(_, offset)| *offset)
                .unwrap_or((t2, sample));
            self.window.clear();
            if self.points.len() == POINTS {
                self.points.pop_front();
            }
            self.points.push_back(best);
            self.fit();
        }
        Event::None
    }

    /// Start over under a new grandmaster.
    pub fn new_grandmaster(&mut self) {
        self.restart();
        self.model = None;
        self.delays.clear();
    }

    fn restart(&mut self) {
        self.window.clear();
        self.points.clear();
        self.jitter_ns = None;
        self.epoch += 1;
    }

    /// Least squares over the points.
    fn fit(&mut self) {
        let n = self.points.len();
        let Some(&(tref, last)) = self.points.back() else {
            return;
        };
        if n < 2 {
            self.model = Some(Model {
                tref,
                offset: last,
                rate: 0.0,
            });
            return;
        }
        // Relative to the newest point, so the sums stay small.
        let xs: Vec<f64> = self.points.iter().map(|(t, _)| (t - tref) as f64).collect();
        let ys: Vec<f64> = self.points.iter().map(|(_, o)| (o - last) as f64).collect();
        let mean_x = xs.iter().sum::<f64>() / n as f64;
        let mean_y = ys.iter().sum::<f64>() / n as f64;
        let sxx: f64 = xs.iter().map(|x| (x - mean_x).powi(2)).sum();
        let sxy: f64 = xs
            .iter()
            .zip(&ys)
            .map(|(x, y)| (x - mean_x) * (y - mean_y))
            .sum();
        let rate = if sxx > 0.0 { sxy / sxx } else { 0.0 };
        // A real oscillator is within a few hundred ppm.
        let rate = rate.clamp(-1e-3, 1e-3);
        let offset = last + (mean_y - rate * mean_x).round() as i64;
        let model = Model { tref, offset, rate };
        let scatter = self
            .points
            .iter()
            .map(|(t, o)| (o - model.offset_at(*t)).abs())
            .max();
        self.jitter_ns = scatter;
        self.model = Some(model);
    }

    /// The clock, while it is followed: enough points, and a Sync lately.
    pub fn clock(&self, now: i64) -> Option<Clock> {
        let model = self.model?;
        let recent = self.last_sync.is_some_and(|t| now - t < LOST_AFTER_NS);
        (recent && self.points.len() >= POINTS_TO_FOLLOW).then_some(Clock {
            model,
            epoch: self.epoch,
        })
    }

    /// Measuring, but not enough points yet to follow.
    pub fn acquiring(&self, now: i64) -> bool {
        self.model.is_some() && self.last_sync.is_some_and(|t| now - t < LOST_AFTER_NS)
    }
}

// ---- The grandmaster ----

/// The masters heard lately, and the best of them.
#[derive(Debug, Default)]
pub struct Masters {
    heard: Vec<(PortIdentity, Announce, i64)>,
}

/// An Announce not repeated for this long is forgotten: four of the
/// panel's one-second intervals, and some.
const ANNOUNCE_TIMEOUT_NS: i64 = 6_000_000_000;

impl Masters {
    /// An Announce from `port`, heard at `now`.
    pub fn heard(&mut self, port: PortIdentity, announce: Announce, now: i64) {
        match self.heard.iter_mut().find(|(p, ..)| *p == port) {
            Some(entry) => *entry = (port, announce, now),
            None => self.heard.push((port, announce, now)),
        }
    }

    /// The port to follow: the best data set heard lately.
    pub fn best(&mut self, now: i64) -> Option<(PortIdentity, Announce)> {
        self.heard
            .retain(|(_, _, at)| now - at < ANNOUNCE_TIMEOUT_NS);
        self.heard
            .iter()
            .min_by_key(|(port, announce, _)| (*announce, *port))
            .map(|(port, announce, _)| (*port, *announce))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Sync, Follow_Up and Announce as the Sonifex panel sends them:
    /// domain 0, two-step, its clock identity, its boot-based time.
    fn panel(kind: u8, length: usize, body: &[u8]) -> Vec<u8> {
        let mut m = vec![0u8; length];
        m[0] = kind;
        m[1] = 0x02;
        m[2..4].copy_from_slice(&(length as u16).to_be_bytes());
        m[6] = if kind == 0 { 0x02 } else { 0 };
        m[7] = 0x08;
        m[20..28].copy_from_slice(&[0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x26, 0x96, 0x7c]);
        m[29] = 1;
        m[30..32].copy_from_slice(&517u16.to_be_bytes());
        m[34..34 + body.len()].copy_from_slice(body);
        m
    }

    #[test]
    fn reads_the_panels_messages() {
        let sync = parse(&panel(0x0, 44, &[])).unwrap();
        assert_eq!(sync.kind, Kind::Sync);
        assert!(sync.two_step && sync.ptp_timescale);
        assert_eq!(sync.sequence, 517);

        // 150 s and 42 ns after the panel booted.
        let mut ts = [0u8; 10];
        ts[5] = 150;
        ts[9] = 42;
        let follow_up = parse(&panel(0x8, 44, &ts)).unwrap();
        assert_eq!(follow_up.kind, Kind::FollowUp);
        assert_eq!(follow_up.timestamp_ns, Some(150_000_000_042));

        let mut body = [0u8; 30];
        body[13] = 119; // priority1
        body[14] = 248; // clock class
        body[15] = 0xfe;
        body[16..18].copy_from_slice(&0xffffu16.to_be_bytes());
        body[18] = 128;
        body[19..27].copy_from_slice(&[0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x26, 0x96, 0x7c]);
        let announce = parse(&panel(0xb, 64, &body)).unwrap().announce.unwrap();
        assert_eq!((announce.priority1, announce.clock_class), (119, 248));
        assert_eq!(
            identity_text(&announce.grandmaster),
            "00-1D-C1-FF-FE-26-96-7C"
        );

        let mut v1 = panel(0x0, 44, &[]);
        v1[1] = 0x01;
        assert_eq!(parse(&v1), None);
        assert_eq!(parse(&[0u8; 20]), None);
    }

    #[test]
    fn a_delay_request_reads_back() {
        let port: PortIdentity = [1, 2, 3, 0xff, 0xfe, 4, 5, 6, 0, 1];
        let request = parse(&delay_request(&port, 3, 9)).unwrap();
        assert_eq!(request.kind, Kind::DelayReq);
        assert_eq!((request.domain, request.sequence), (3, 9));
        assert_eq!(request.source, port);
    }

    /// The model follows a grandmaster that runs 2 ppm fast and sits 150 s
    /// from local time, through receive latency of up to 300 µs, to within
    /// the latency the least-delayed samples had.
    #[test]
    fn follows_a_drifting_grandmaster_through_jitter() {
        let mut servo = Servo::default();
        let truth = |local: i64| 150_000_000_000 + local + (local as f64 * 2e-6) as i64;
        let mut seed = 7u64;
        let mut jitter = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            // Mostly small, sometimes large: what a busy host does.
            let r = (seed >> 33) % 1000;
            if r < 600 {
                (r * 30) as i64
            } else {
                (r * 300) as i64
            }
        };
        servo.delay_sample(500_000);
        let start = 1_000_000_000_000i64;
        let mut local = start;
        for _ in 0..240 * 4 {
            // A Sync leaves the grandmaster at `local`; it arrives 500 µs
            // later on the wire, plus the host's latency.
            let t1 = truth(local);
            let t2 = local + 500_000 + jitter();
            assert_eq!(servo.sync_sample(t1, t2), Event::None);
            local += 250_000_000;
        }
        let clock = servo.clock(local).expect("following");
        let error = clock.model.ptp(local) - truth(local);
        assert!(error.abs() < 20_000, "off by {error} ns");
        assert!(
            (clock.model.rate - 2e-6).abs() < 1e-7,
            "rate {}",
            clock.model.rate
        );
        let at = clock.model.local(truth(local));
        assert!((at - local).abs() < 20_000);
        // Silence: lost.
        assert_eq!(servo.clock(local + LOST_AFTER_NS), None);
    }

    /// The panel reboots: its time starts again near zero. A step, never a
    /// jump the senders follow.
    #[test]
    fn a_reboot_is_a_step() {
        let mut servo = Servo::default();
        let mut local = 5_000_000_000i64;
        for _ in 0..40 {
            servo.sync_sample(local + 900_000_000_000, local);
            local += 250_000_000;
        }
        let before = servo.clock(local).unwrap().epoch;
        assert!(matches!(
            servo.sync_sample(local + 3_000_000_000, local),
            Event::Step(_)
        ));
        assert_eq!(
            servo.clock(local),
            None,
            "follows again only after new points"
        );
        for _ in 0..40 {
            local += 250_000_000;
            servo.sync_sample(local + 3_000_000_000, local);
        }
        let after = servo.clock(local).unwrap();
        assert_eq!(after.epoch, before + 1);
        assert_eq!(after.model.ptp(local), local + 3_000_000_000);
    }

    /// The best master wins by priority1, then class, and one that stops
    /// announcing is forgotten.
    #[test]
    fn chooses_the_best_master() {
        let mut masters = Masters::default();
        let data = |priority1, clock_class, id| Announce {
            priority1,
            clock_class,
            clock_accuracy: 0xfe,
            variance: 0xffff,
            priority2: 128,
            grandmaster: [id; 8],
            steps_removed: 0,
        };
        masters.heard([1; 10], data(128, 248, 1), 0);
        masters.heard([2; 10], data(119, 248, 2), 0);
        assert_eq!(masters.best(0).unwrap().0, [2; 10]);
        masters.heard([1; 10], data(128, 6, 1), 5_000_000_000);
        assert_eq!(masters.best(7_000_000_000).unwrap().0, [1; 10]);
    }
}
