//! The web API and status page:
//!
//! - `GET /` the status page; `GET /api/status` what it shows (JSON)
//! - `GET /api/sources` the streams announced on the network
//!   (`[{name, url, channels, format, info, problem}]`, `url` = the address
//!   an input takes)
//! - `GET|POST /api/v1/channels`, `GET|PUT|DELETE /api/v1/channels/{id}`:
//!   inputs and outputs as channels (`crate::channel`)
//! - `GET /livez`, `/readyz`, `/metrics`
//!
//! Unauthenticated, like the other mxl-stack functions: keep it on a
//! protected network.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::channels::{ChannelError, Channels};
use crate::config::Config;
use crate::engine::{Engine, PtpState};
use crate::state::{lock, Shared};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const UI: &str = include_str!("../web/index.html");

#[derive(Clone)]
pub struct App {
    pub config: Arc<Config>,
    pub shared: Arc<Shared>,
    pub engine: Arc<Engine>,
    pub node: mxl_nmos::Node,
    pub started: Instant,
    pub channels: Arc<Channels>,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/", get(|| async { Html(UI) }))
        .route("/api/status", get(status))
        .route("/api/sources", get(sources))
        .route("/api/v1/channels", get(channels_list).post(channel_create))
        .route(
            "/api/v1/channels/{id}",
            get(channel_get).put(channel_update).delete(channel_delete),
        )
        .route("/livez", get(|| async { "ok" }))
        .route("/readyz", get(|| async { "ok" }))
        .route("/metrics", get(metrics))
        .with_state(app)
}

async fn status(State(app): State<App>) -> Json<serde_json::Value> {
    let inputs: Vec<_> = app
        .shared
        .inputs()
        .iter()
        .map(|s| lock(&s.status).clone())
        .collect();
    let outputs: Vec<_> = app
        .shared
        .outputs()
        .iter()
        .map(|s| lock(&s.status).clone())
        .collect();
    let (cpu, threads) = lock(&app.shared.cpu).clone();
    let c = &app.config;
    Json(json!({
        "version": VERSION,
        "uptime_s": app.started.elapsed().as_secs(),
        "label": c.nmos_label,
        "host": app.engine.host,
        "interface": app.engine.iface,
        "interfaces": crate::net::interfaces(),
        "ptp": app.engine.ptp_status(),
        "nmos": {"node_id": app.node.node_id(), "registered": app.node.is_registered(), "port": c.nmos_port},
        "output_domain": {"id": c.output_domain_id, "path": c.output_domain_dir},
        "settings": {
            "in_latency_ms": c.in_latency_ms, "out_latency_ms": c.out_latency_ms,
            "out_idle_silence": c.out_idle_silence, "ptp_domain": c.ptp_domain,
        },
        "cpu_percent": cpu,
        "threads": threads,
        "sources": app.engine.sources(),
        "inputs": inputs,
        "outputs": outputs,
    }))
}

async fn sources(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::Value::Array(
        app.engine
            .sources()
            .into_iter()
            .map(|s| {
                json!({
                    "name": s.name, "url": s.address, "channels": s.channels,
                    "format": s.format, "info": s.info, "problem": s.problem, "from": s.from,
                })
            })
            .collect(),
    ))
}

fn channel_error(e: ChannelError) -> Response {
    let code = StatusCode::from_u16(e.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(json!({"error": e.1}))).into_response()
}

/// Runs a channel change off the async runtime (it may join a thread).
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ChannelError> + Send + 'static,
) -> Result<T, ChannelError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(ChannelError(500, e.to_string())))
}

async fn channels_list(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::Value::Array(app.channels.list()))
}

async fn channel_get(State(app): State<App>, Path(id): Path<String>) -> Response {
    match app.channels.get(&id) {
        Some(c) => Json(c).into_response(),
        None => channel_error(ChannelError(404, format!("no channel {id:?}"))),
    }
}

async fn channel_create(State(app): State<App>, Json(body): Json<serde_json::Value>) -> Response {
    let ch = app.channels.clone();
    match blocking(move || ch.create(&body)).await {
        Ok(c) => (StatusCode::CREATED, Json(c)).into_response(),
        Err(e) => channel_error(e),
    }
}

async fn channel_update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let ch = app.channels.clone();
    match blocking(move || ch.update(&id, &body)).await {
        Ok(c) => Json(c).into_response(),
        Err(e) => channel_error(e),
    }
}

async fn channel_delete(State(app): State<App>, Path(id): Path<String>) -> Response {
    let ch = app.channels.clone();
    match blocking(move || ch.delete(&id)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => channel_error(e),
    }
}

async fn metrics(State(app): State<App>) -> Response {
    use std::fmt::Write;
    let mut m = String::new();
    let (cpu, _) = lock(&app.shared.cpu).clone();
    let _ = writeln!(
        m,
        "# TYPE lm_mxl_aes67_cpu_percent gauge\nlm_mxl_aes67_cpu_percent {cpu:.1}"
    );
    let p = app.engine.ptp_status();
    for (k, v) in [
        (
            "ptp_following",
            f64::from(u8::from(p.state == PtpState::Following)),
        ),
        ("ptp_rate_ppm", p.rate_ppm.unwrap_or(f64::NAN)),
        ("ptp_jitter_us", p.jitter_us.map_or(f64::NAN, |v| v as f64)),
        (
            "ptp_jitter_ms",
            p.jitter_us.map_or(f64::NAN, |v| v as f64 / 1000.0),
        ),
        (
            "ptp_path_delay_us",
            p.path_delay_us.map_or(f64::NAN, |v| v as f64),
        ),
        ("ptp_steps_total", f64::from(p.steps)),
        ("sources", app.engine.sources().len() as f64),
    ] {
        let _ = writeln!(m, "lm_mxl_aes67_{k} {v}");
    }
    for s in app.shared.inputs() {
        let st = lock(&s.status).clone();
        let l = format!("input=\"{}\",id=\"{}\"", st.index, st.id);
        for (k, v) in [
            ("packets_total", st.packets as f64),
            ("lost_total", st.lost as f64),
            ("late_total", st.late as f64),
            ("underruns_total", st.underruns as f64),
            ("overflows_total", st.overflows as f64),
            ("samples_written_total", st.samples_written as f64),
            ("ratio_ppm", st.ratio_ppm),
            ("buffer_ms", st.buffer_ms),
            ("receiving", f64::from(u8::from(st.state == "ok"))),
        ] {
            let _ = writeln!(m, "lm_mxl_aes67_in_{k}{{{l}}} {v}");
        }
    }
    for s in app.shared.outputs() {
        let st = lock(&s.status).clone();
        let l = format!("output=\"{}\",id=\"{}\"", st.index, st.id);
        for (k, v) in [
            ("packets_total", st.packets as f64),
            ("underruns_total", st.underruns as f64),
            ("overflows_total", st.overflows as f64),
            ("gaps_total", st.gaps as f64),
            ("late_total", st.late as f64),
            ("skips_total", st.skips as f64),
            ("worst_us", st.worst_us as f64),
            ("ratio_ppm", st.ratio_ppm),
            ("buffer_ms", st.buffer_ms),
            (
                "sending",
                f64::from(u8::from(
                    matches!(st.state.as_str(), "ok" | "no_route" | "waiting") && st.packets > 0,
                )),
            ),
        ] {
            let _ = writeln!(m, "lm_mxl_aes67_out_{k}{{{l}}} {v}");
        }
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], m).into_response()
}

/// Sample CPU once a second: the process, and each thread by name, in % of
/// one core.
pub fn spawn_cpu_sampler(shared: Arc<Shared>) {
    std::thread::Builder::new()
        .name("cpu".into())
        .spawn(move || {
            let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
            let read = |p: &std::path::Path| -> Option<(String, u64)> {
                let s = std::fs::read_to_string(p.join("stat")).ok()?;
                let (l, r) = (s.find('(')?, s.rfind(')')?);
                let name = s[l + 1..r].to_string();
                let f: Vec<&str> = s[r + 2..].split(' ').collect();
                Some((
                    name,
                    f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?,
                ))
            };
            let mut prev: std::collections::HashMap<String, u64> = Default::default();
            let mut prev_total = None;
            let mut last = Instant::now();
            while !shared.stopping() {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let dt = last.elapsed().as_secs_f64();
                last = Instant::now();
                let total = read(std::path::Path::new("/proc/self")).map(|(_, t)| t);
                let mut now: std::collections::HashMap<String, u64> = Default::default();
                let mut by_name: std::collections::BTreeMap<String, f64> = Default::default();
                if let Ok(dir) = std::fs::read_dir("/proc/self/task") {
                    for e in dir.flatten() {
                        if let Some((name, t)) = read(&e.path()) {
                            let tid = e.file_name().to_string_lossy().into_owned();
                            if let Some(p) = prev.get(&tid) {
                                *by_name.entry(name).or_default() +=
                                    (t.saturating_sub(*p)) as f64 / tick / dt * 100.0;
                            }
                            now.insert(tid, t);
                        }
                    }
                }
                prev = now;
                let cpu = match (total, prev_total) {
                    (Some(t), Some(p)) => (t - p) as f64 / tick / dt * 100.0,
                    _ => 0.0,
                };
                prev_total = total;
                let mut threads: Vec<(String, f64)> =
                    by_name.into_iter().filter(|(_, v)| *v >= 0.5).collect();
                threads.sort_by(|a, b| b.1.total_cmp(&a.1));
                *lock(&shared.cpu) = (cpu, threads);
            }
        })
        .expect("cpu thread");
}
