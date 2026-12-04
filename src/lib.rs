//! lm-mxl-aes67: a gateway between AES67 (Dante in AES67 mode, RAVENNA,
//! Livewire+, the Sonifex and Lawo gear) and MXL (Media eXchange Layer),
//! with an NMOS IS-04/IS-05 node for MXL routing.
//!
//! It follows the network's PTP grandmaster and resamples between PTP and
//! this host's TAI clock (MXL's), so neither side has to lead the other.

pub mod aes67;
pub mod api;
pub mod channel;
pub mod channels;
pub mod config;
pub mod engine;
pub mod input;
pub mod mxlio;
pub mod net;
pub mod nmos;
pub mod output;
pub mod state;
