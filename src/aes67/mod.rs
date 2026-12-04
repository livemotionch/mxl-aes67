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
