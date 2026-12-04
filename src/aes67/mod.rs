//! AES67 on the wire: PTP (the media clock), SAP and SDP (what streams there
//! are and how to read them), RTP packets, and the resampling ring between
//! the network's clock and MXL's.
//!
//! `ptp`, `sap` and `sdp` started as copies of the AES67 code of Livemotion's
//! livematrix bridge (2026-12), published here under the MIT licence; they
//! are maintained here on their own.

pub mod ptp;
pub mod ring;
pub mod rtp;
pub mod sap;
pub mod sdp;

/// Track the peak of each channel of interleaved `samples` in `peaks`.
pub fn track_peaks(peaks: &mut Vec<f32>, channels: usize, samples: &[f32]) {
    peaks.resize(channels.max(1), 0.0);
    for frame in samples.chunks(channels.max(1)) {
        for (p, s) in peaks.iter_mut().zip(frame) {
            *p = p.max(s.abs());
        }
    }
}

/// The peaks in dBFS (−120 for silence), and reset them.
pub fn take_peaks(peaks: &mut [f32]) -> Vec<f64> {
    peaks
        .iter_mut()
        .map(|p| {
            let db = if *p > 1e-6 {
                (20.0 * f64::from(*p).log10() * 10.0).round() / 10.0
            } else {
                -120.0
            };
            *p = 0.0;
            db
        })
        .collect()
}

/// The port flows are sent to, as Dante's are.
pub const FLOW_PORT: u16 = 5004;

/// The sample rate of every MXL audio flow, and of the streams the gateway
/// takes.
pub const RATE: u32 = 48_000;

/// Samples per channel in one 1 ms packet at 48 kHz.
pub const PACKET_FRAMES: usize = 48;

/// The most channels an output sends: AES67's limit for 1 ms packets (and
/// Dante's per flow).
pub const MAX_OUT_CHANNELS: u32 = 8;
