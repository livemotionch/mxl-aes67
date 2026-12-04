//! Configuration from the environment (the mxl-stack conventions; see the
//! README's table). Invalid values are an error: the process exits with 78.

use std::path::PathBuf;
use std::time::Duration;

use uuid::Uuid;

use crate::channel::{self, ChannelSpec};

#[derive(Debug, Clone)]
pub struct Config {
    /// The inputs and outputs at start (`AES67_CHANNELS_JSON`)
    pub channels: Vec<ChannelSpec>,
    /// `AES67_CHANNELS_JSON` as given (`[]` when unset)
    pub channels_seed: String,
    pub nmos_label: String,
    pub nmos_port: u16,
    pub web_port: u16,
    pub output_domain_dir: PathBuf,
    pub scan_path: PathBuf,
    pub output_domain_id: Uuid,
    pub seed: String,
    pub cleanup_on_exit: bool,
    pub history_ns: u64,
    pub state_dir: PathBuf,
    pub shutdown_timeout: Duration,
    /// The interface the audio network is on (name or address; `None`: the
    /// default route's)
    pub interface: Option<String>,
    pub ptp_domain: u8,
    /// The least delay an input buffers, in ms (network jitter)
    pub in_latency_ms: u32,
    /// The least delay an output buffers before sending, in ms
    pub out_latency_ms: u32,
    /// Send silence while an output has no route (keeps receivers locked)
    pub out_idle_silence: bool,
    pub log_level: String,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match var(name) {
        None => Ok(default),
        Some(v) => v.parse().map_err(|_| format!("{name}={v:?} is not valid")),
    }
}

fn boolean(name: &str, default: bool) -> Result<bool, String> {
    match var(name).as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => Ok(default),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        Some("0" | "false" | "no" | "off") => Ok(false),
        Some(v) => Err(format!("{name}={v:?}: expected true or false")),
    }
}

fn ranged(name: &str, default: u32, lo: u32, hi: u32) -> Result<u32, String> {
    let v: u32 = parse(name, default)?;
    if v < lo || v > hi {
        return Err(format!("{name}={v}: must be {lo}–{hi}"));
    }
    Ok(v)
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let scan_path =
            PathBuf::from(var("MXL_DOMAIN_SCAN_PATH").unwrap_or_else(|| "/Volumes/mxl".into()));
        let output_domain_dir = PathBuf::from(
            var("MXL_OUTPUT_DOMAIN_DIR")
                .unwrap_or_else(|| scan_path.join("aes67").to_string_lossy().into()),
        );
        let seed = var("NMOS_SEED").unwrap_or_else(|| "lm-mxl-aes67".into());
        let output_domain_id = mxl_nmos::ids::derive_id(&seed, "mxl-output-domain");
        let channels_seed = var("AES67_CHANNELS_JSON").unwrap_or_else(|| "[]".into());
        let channels =
            channel::parse_list(&channels_seed).map_err(|e| format!("AES67_CHANNELS_JSON: {e}"))?;
        Ok(Config {
            channels,
            channels_seed,
            nmos_label: var("NMOS_LABEL").unwrap_or_else(|| "AES67 gateway".into()),
            nmos_port: parse("NMOS_PORT", 3337)?,
            web_port: parse("WEB_PORT", 8230)?,
            output_domain_dir,
            scan_path,
            output_domain_id,
            seed,
            cleanup_on_exit: boolean("MXL_CLEANUP_ON_EXIT", false)?,
            history_ns: parse::<u64>("MXL_HISTORY_MS", 200)?.clamp(40, 10_000) * 1_000_000,
            state_dir: PathBuf::from(var("AES67_STATE_DIR").unwrap_or_else(|| "/config".into())),
            shutdown_timeout: Duration::from_secs(parse("SHUTDOWN_TIMEOUT_S", 10)?),
            interface: var("AES67_INTERFACE"),
            ptp_domain: ranged("AES67_PTP_DOMAIN", 0, 0, 127)? as u8,
            in_latency_ms: ranged("AES67_IN_LATENCY_MS", 3, 1, 1000)?,
            out_latency_ms: ranged("AES67_OUT_LATENCY_MS", 3, 1, 1000)?,
            out_idle_silence: boolean("AES67_OUT_IDLE_SILENCE", true)?,
            log_level: var("LOG_LEVEL").unwrap_or_else(|| "info".into()),
        })
    }

    /// The NMOS node's settings (`NMOS_*`).
    pub fn nmos_settings(&self) -> Result<mxl_nmos::Settings, String> {
        let mut s = mxl_nmos::Settings::new(self.nmos_label.clone(), self.nmos_port);
        s.description = "AES67 ⇄ MXL gateway (lm-mxl-aes67)".into();
        s.service_name_prefix = "lm-mxl-aes67".into();
        s.apply_env().map_err(|e| e.to_string())?;
        if s.seed.is_none() {
            s.seed = Some(self.seed.clone());
        }
        Ok(s)
    }
}
