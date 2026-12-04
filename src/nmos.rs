//! The NMOS node (IS-04, IS-05 with the MXL transport) on LeeO86's
//! `mxl-nmos`: one Device; each AES67 input is an audio Source, Flow and
//! Sender (its MXL flow); each AES67 output an audio Receiver (the MXL flow
//! it sends). Their BCP-002-01 group hint is `<label>:Audio`, so a
//! controller (livemixer) sees one group per input or output.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use mxl_nmos::{
    media_types, ActiveConnection, Flow, Format, MxlDomain, Node, NodeImplementation, Rational,
    Receiver, ReceiverCaps, ResourceType, Role, Sender, Source, StagedConnection,
};
use serde_json::json;
use uuid::Uuid;

use crate::config::Config;
use crate::mxlio::domain;
use crate::state::{lock, Route, Shared};
use crate::{input, output};

pub const DEVICE: &str = "aes67";

/// The receiver key of an output with key base `key` (`out-<id>`).
pub fn out_key(key: &str) -> String {
    format!("{key}-audio")
}

/// The node with its device; inputs and outputs are added with
/// [`add_input`] / [`add_output`].
pub fn build(config: &Config, shared: Arc<Shared>, connections: PathBuf) -> Result<Node, String> {
    let scan = config.scan_path.clone();
    let own = config.output_domain_dir.clone();
    let implementation = NodeImplementation::new(move |activation| {
        let shared = shared.clone();
        Box::pin(async move {
            if activation.role != Role::Receiver {
                return Ok(());
            }
            let Some(base) = activation.key.strip_suffix("-audio") else {
                return Ok(());
            };
            let Some(slot) = shared.output_by_key(base) else {
                return Ok(());
            };
            let route = match (
                activation.master_enable,
                activation.domain_path.clone(),
                activation.mxl_flow_id,
            ) {
                (true, Some(domain), Some(flow)) => Some(Route { domain, flow }),
                _ => None,
            };
            tracing::info!("IS-05: {} → {:?}", activation.key, route);
            *lock(&slot.route) = route;
            slot.revision.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    })
    .domains(move || {
        domain::scan(&scan, &own)
            .into_iter()
            .map(|d| MxlDomain {
                id: d.id,
                label: d.label,
                path: d.path,
            })
            .collect()
    })
    .on_connections_changed(move |all| {
        if let Err(e) = std::fs::write(
            &connections,
            serde_json::to_vec_pretty(&all).unwrap_or_default(),
        ) {
            tracing::error!("saving the IS-05 connections failed: {e}");
        }
    });
    let node = Node::new(config.nmos_settings()?, implementation).map_err(|e| e.to_string())?;
    node.insert_device(
        mxl_nmos::Device::new(DEVICE, "AES67 gateway").description("AES67 ⇄ MXL (lm-mxl-aes67)"),
    )
    .map_err(|e| e.to_string())?;
    Ok(node)
}

/// The IS-04 Source, Flow and Sender of an input, active on its MXL flow.
/// Called again with a new label or channel count, it replaces them.
pub fn add_input(
    node: &Node,
    config: &Config,
    key: &str,
    label: &str,
    channels: usize,
    flow_id: Uuid,
) -> Result<(), String> {
    let err = |e: mxl_nmos::Error| e.to_string();
    let l = input::label(label);
    let key = format!("{key}-audio");
    let chans: Vec<mxl_nmos::Channel> = (0..channels)
        .map(|c| mxl_nmos::Channel::new(format!("Ch {}", c + 1)))
        .collect();
    let mut source = Source::audio(&key, DEVICE, chans);
    source.label = l.clone();
    mxl_nmos::add_group_hint(&mut source.tags, label, "Audio");
    node.insert_source(source).map_err(err)?;
    let mut flow = Flow::audio(
        &key,
        &key,
        DEVICE,
        media_types::AUDIO_FLOAT32,
        Rational::new(48_000, 1),
        Some(32),
    );
    flow.label = l.clone();
    mxl_nmos::add_group_hint(&mut flow.tags, label, "Audio");
    node.insert_flow(flow).map_err(err)?;
    let mut sender = Sender::mxl(&key, &key, DEVICE);
    sender.label = l.clone();
    sender.description = format!("AES67 input {label}");
    sender.mxl_domain_id = Some(config.output_domain_id);
    sender.mxl_flow_id = Some(flow_id);
    mxl_nmos::add_group_hint(&mut sender.tags, label, "Audio");
    node.insert_sender(sender).map_err(err)?;
    node.set_staged(
        Role::Sender,
        &key,
        StagedConnection {
            master_enable: true,
            peer_id: None,
            mxl_domain_id: Some(config.output_domain_id).into(),
            mxl_flow_id: Some(flow_id).into(),
        },
    )
    .map_err(err)?;
    node.set_active(
        Role::Sender,
        &key,
        ActiveConnection {
            master_enable: true,
            peer_id: None,
            mxl_domain_id: Some(config.output_domain_id),
            mxl_flow_id: Some(flow_id),
        },
    )
    .map_err(err)
}

/// Removes an input's Sender, Flow and Source.
pub fn remove_input(node: &Node, key: &str) {
    let k = format!("{key}-audio");
    for t in [
        ResourceType::Sender,
        ResourceType::Flow,
        ResourceType::Source,
    ] {
        let _ = node.erase(t, &k);
    }
}

/// The IS-05 Receiver of an output. Called again with a new label, it
/// replaces it (same ID, connection kept).
pub fn add_output(node: &Node, key: &str, label: &str) -> Result<(), String> {
    let types = vec![media_types::AUDIO_FLOAT32.to_string()];
    let k = out_key(key);
    let mut r = Receiver::mxl(&k, DEVICE, Format::Audio, types.clone());
    r.label = output::label(label);
    r.description = format!("{label}: MXL audio (float32, 48 kHz) sent as an AES67 flow");
    r.caps = ReceiverCaps {
        media_types: types,
        constraint_sets: vec![json!({
            "urn:x-nmos:cap:format:channel_count": {"minimum": 1, "maximum": 64},
            "urn:x-nmos:cap:format:sample_rate": {"enum": [{"numerator": 48000, "denominator": 1}]},
            "urn:x-nmos:cap:format:sample_depth": {"enum": [32]}
        })],
        version: None,
    };
    mxl_nmos::add_group_hint(&mut r.tags, label, "Audio");
    node.insert_receiver(r).map_err(|e| e.to_string())
}

pub fn remove_output(node: &Node, key: &str) {
    let _ = node.erase(ResourceType::Receiver, &out_key(key));
}

/// The saved IS-05 connections of the last run.
pub fn load_connections(path: &std::path::Path) -> Vec<mxl_nmos::SavedConnection> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
