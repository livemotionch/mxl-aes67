//! State shared between the I/O threads, the NMOS callbacks and the web API.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::Serialize;
use uuid::Uuid;

use crate::channel::ChannelSpec;

/// Where an output's MXL flow is (IS-05).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Route {
    pub domain: PathBuf,
    pub flow: Uuid,
}

/// Status of an AES67 input (AES67 → MXL), refreshed by its thread.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InputStatus {
    pub index: usize,
    pub id: String,
    pub label: String,
    pub enabled: bool,
    /// What the channel asks for: an address, a name, or `pasted SDP`
    pub source: String,
    /// no_source, waiting, unsupported, no_signal, ok, disabled
    pub state: String,
    pub error: Option<String>,
    /// The stream received: its name (SAP), address, format
    pub stream: Option<String>,
    pub address: Option<String>,
    pub format: Option<String>,
    pub stream_channels: u32,
    /// The MXL flow's channels
    pub channels: u32,
    pub flow: Option<Uuid>,
    pub packets: u64,
    /// Packets missing in the sequence (filled with silence)
    pub lost: u64,
    /// Packets out of order or repeated (dropped)
    pub late: u64,
    /// The ring ran dry: silence went to MXL
    pub underruns: u64,
    pub overflows: u64,
    /// Resampling ratio − 1, in ppm (the stream's clock against TAI)
    pub ratio_ppm: f64,
    /// What the ring holds: the delay the input adds, ms
    pub buffer_ms: f64,
    /// Peak per channel over the last 100 ms, dBFS (−120: silence)
    pub peak_dbfs: Vec<f64>,
    /// Samples written to MXL
    pub samples_written: u64,
    /// The send thread got real-time priority
    pub realtime: bool,
}

/// Status of an AES67 output (MXL → AES67).
#[derive(Debug, Clone, Default, Serialize)]
pub struct OutputStatus {
    pub index: usize,
    pub id: String,
    pub label: String,
    pub enabled: bool,
    /// The name SAP announces
    pub name: String,
    /// `239.69.x.y:5004`
    pub address: Option<String>,
    pub channels: u32,
    /// no_ptp, no_route, waiting, ok, disabled
    pub state: String,
    pub error: Option<String>,
    pub route: Option<Route>,
    /// The routed flow's channels
    pub flow_channels: u32,
    pub packets: u64,
    pub underruns: u64,
    pub overflows: u64,
    /// MXL samples not there when read (silence instead)
    pub gaps: u64,
    /// Packets sent more than 1 ms after their time
    pub late: u64,
    /// Times the thread fell so far behind it started again
    pub skips: u64,
    /// The latest send after its time, µs (last second)
    pub worst_us: u64,
    pub ratio_ppm: f64,
    pub buffer_ms: f64,
    /// Peak per channel over the last 100 ms, dBFS (−120: silence)
    pub peak_dbfs: Vec<f64>,
    pub realtime: bool,
}

/// One input: its thread reads `spec`; the API writes it and bumps
/// `revision`. `stop` ends the thread (the channel was removed).
pub struct InputSlot {
    pub id: String,
    /// NMOS / MXL flow key base (`in-<id>`)
    pub key: String,
    pub spec: Mutex<ChannelSpec>,
    pub revision: AtomicU64,
    pub stop: AtomicBool,
    pub status: Mutex<InputStatus>,
}

impl InputSlot {
    pub fn new(c: &ChannelSpec) -> Arc<InputSlot> {
        Arc::new(InputSlot {
            id: c.id.clone(),
            key: c.key(),
            spec: Mutex::new(c.clone()),
            revision: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            status: Mutex::new(InputStatus {
                id: c.id.clone(),
                label: c.label.clone(),
                enabled: c.enabled,
                state: "waiting".into(),
                ..Default::default()
            }),
        })
    }

    pub fn spec(&self) -> ChannelSpec {
        lock(&self.spec).clone()
    }
}

/// One output: the route from IS-05, the rest from the API.
pub struct OutputSlot {
    pub id: String,
    /// NMOS key base (`out-<id>`)
    pub key: String,
    pub spec: Mutex<ChannelSpec>,
    pub route: Mutex<Option<Route>>,
    pub revision: AtomicU64,
    pub stop: AtomicBool,
    pub status: Mutex<OutputStatus>,
}

impl OutputSlot {
    pub fn new(c: &ChannelSpec) -> Arc<OutputSlot> {
        Arc::new(OutputSlot {
            id: c.id.clone(),
            key: c.key(),
            spec: Mutex::new(c.clone()),
            route: Mutex::new(None),
            revision: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            status: Mutex::new(OutputStatus {
                id: c.id.clone(),
                label: c.label.clone(),
                enabled: c.enabled,
                name: c.name.clone(),
                state: "waiting".into(),
                ..Default::default()
            }),
        })
    }

    pub fn spec(&self) -> ChannelSpec {
        lock(&self.spec).clone()
    }
}

pub struct Shared {
    pub stop: AtomicBool,
    /// In channel order (status page)
    pub inputs: RwLock<Vec<Arc<InputSlot>>>,
    pub outputs: RwLock<Vec<Arc<OutputSlot>>>,
    /// Thread CPU (% of one core) by thread name, and the process total
    pub cpu: Mutex<(f64, Vec<(String, f64)>)>,
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            stop: AtomicBool::new(false),
            inputs: RwLock::new(Vec::new()),
            outputs: RwLock::new(Vec::new()),
            cpu: Mutex::new((0.0, Vec::new())),
        })
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn inputs(&self) -> Vec<Arc<InputSlot>> {
        self.inputs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn outputs(&self) -> Vec<Arc<OutputSlot>> {
        self.outputs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn output_by_key(&self, key: &str) -> Option<Arc<OutputSlot>> {
        self.outputs().into_iter().find(|o| o.key == key)
    }
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
