//! Adding, changing and removing AES67 inputs and outputs while the others
//! keep running: each has its own thread, MXL flow and NMOS resources. Used
//! at start (the configured channels) and by the channel API.
//!
//! Every change takes effect live: the thread reads its channel again (an
//! input re-resolves its stream; an output re-announces). Removing a
//! channel stops its thread and removes its NMOS resources; MXL deletes an
//! input's flow once no reader holds it.
//!
//! The list is saved to `AES67_STATE_DIR/channels.json` after every change
//! (see [`crate::channel::Saved`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{json, Value};

use crate::channel::{self, ChannelSpec, Direction, Saved};
use crate::config::Config;
use crate::engine::Engine;
use crate::input::Input;
use crate::mxlio::{self, Api};
use crate::nmos;
use crate::output::Output;
use crate::state::{lock, InputSlot, OutputSlot, Shared};

/// An error of the channel API: HTTP status and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelError(pub u16, pub String);

impl ChannelError {
    fn bad(m: impl Into<String>) -> Self {
        ChannelError(400, m.into())
    }
    fn not_found(id: &str) -> Self {
        ChannelError(404, format!("no channel {id:?}"))
    }
    fn conflict(m: impl Into<String>) -> Self {
        ChannelError(409, m.into())
    }
    fn failed(m: impl Into<String>) -> Self {
        ChannelError(500, m.into())
    }
}

pub struct Channels {
    api: Api,
    engine: Arc<Engine>,
    config: Arc<Config>,
    shared: Arc<Shared>,
    node: mxl_nmos::Node,
    threads: Mutex<HashMap<String, JoinHandle<()>>>,
    /// One change at a time
    ops: Mutex<()>,
    saved_path: PathBuf,
}

impl Channels {
    pub fn new(
        api: Api,
        engine: Arc<Engine>,
        config: Arc<Config>,
        shared: Arc<Shared>,
        node: mxl_nmos::Node,
    ) -> Arc<Channels> {
        let saved_path = config.state_dir.join("channels.json");
        Arc::new(Channels {
            api,
            engine,
            config,
            shared,
            node,
            threads: Mutex::new(HashMap::new()),
            ops: Mutex::new(()),
            saved_path,
        })
    }

    /// The saved list of an earlier run, if any.
    pub fn load_saved(path: &std::path::Path) -> Option<Saved> {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    /// Every channel in order: inputs, then outputs.
    pub fn specs(&self) -> Vec<ChannelSpec> {
        let mut v: Vec<ChannelSpec> = self.shared.inputs().iter().map(|s| s.spec()).collect();
        v.extend(self.shared.outputs().iter().map(|s| s.spec()));
        v
    }

    fn find(&self, id: &str) -> Option<ChannelSpec> {
        self.specs().into_iter().find(|c| c.id == id)
    }

    /// Channel bodies with their state (`GET /api/v1/channels`).
    pub fn list(&self) -> Vec<Value> {
        let mut v: Vec<Value> = self
            .shared
            .inputs()
            .iter()
            .map(|s| {
                let st = lock(&s.status);
                with_status(s.spec(), &st.state, st.error.clone())
            })
            .collect();
        v.extend(self.shared.outputs().iter().map(|s| {
            let st = lock(&s.status);
            with_status(s.spec(), &st.state, st.error.clone())
        }));
        v
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.list()
            .into_iter()
            .find(|c| c.get("id").and_then(Value::as_str) == Some(id))
    }

    /// Starts one channel: NMOS resources, thread.
    pub fn start(&self, c: &ChannelSpec) -> Result<(), String> {
        let (key, thread) = match c.direction {
            Direction::Input => {
                let slot = InputSlot::new(c);
                let input = Input::new(
                    &self.api,
                    self.engine.clone(),
                    self.config.clone(),
                    self.shared.clone(),
                    slot.clone(),
                    self.node.clone(),
                )?;
                let mut list = self
                    .shared
                    .inputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                list.push(slot.clone());
                reindex_inputs(&list);
                drop(list);
                let t = std::thread::Builder::new()
                    .name(thread_name(&slot.key))
                    .spawn(move || input.run())
                    .map_err(|e| e.to_string())?;
                (slot.key.clone(), t)
            }
            Direction::Output => {
                let slot = OutputSlot::new(c);
                nmos::add_output(&self.node, &slot.key, &c.label)?;
                let output = Output::new(
                    &self.api,
                    self.engine.clone(),
                    self.config.clone(),
                    self.shared.clone(),
                    slot.clone(),
                );
                let mut list = self
                    .shared
                    .outputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                list.push(slot.clone());
                reindex_outputs(&list);
                drop(list);
                let t = std::thread::Builder::new()
                    .name(thread_name(&slot.key))
                    .spawn(move || output.run())
                    .map_err(|e| e.to_string())?;
                (slot.key.clone(), t)
            }
        };
        lock(&self.threads).insert(key, thread);
        Ok(())
    }

    /// Stops one channel and removes what it made.
    fn stop(&self, c: &ChannelSpec) {
        let key = c.key();
        match c.direction {
            Direction::Input => {
                let mut list = self
                    .shared
                    .inputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(s) = list.iter().find(|s| s.key == key) {
                    s.stop.store(true, Ordering::Relaxed);
                }
                list.retain(|s| s.key != key);
                reindex_inputs(&list);
            }
            Direction::Output => {
                let mut list = self
                    .shared
                    .outputs
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(s) = list.iter().find(|s| s.key == key) {
                    s.stop.store(true, Ordering::Relaxed);
                }
                list.retain(|s| s.key != key);
                reindex_outputs(&list);
            }
        }
        let t = lock(&self.threads).remove(&key);
        if let Some(t) = t {
            let _ = t.join();
        }
        match c.direction {
            Direction::Input => {
                nmos::remove_input(&self.node, &key);
                // The input's writer is gone with its thread: let MXL delete
                // its flow (unless a reader still holds it).
                if let Ok(i) = mxlio::Instance::new(&self.api, &self.config.output_domain_dir) {
                    if let Err(e) = i.garbage_collect() {
                        tracing::debug!("MXL garbage collection: {e}");
                    }
                }
            }
            Direction::Output => nmos::remove_output(&self.node, &key),
        }
        tracing::info!("{key}: removed");
    }

    /// Joins every thread (shutdown; `Shared::stop` is set).
    pub fn join_all(&self) {
        let threads: Vec<JoinHandle<()>> = lock(&self.threads).drain().map(|(_, t)| t).collect();
        for t in threads {
            let _ = t.join();
        }
    }

    /// `POST /api/v1/channels`.
    pub fn create(&self, body: &Value) -> Result<Value, ChannelError> {
        let _ops = lock(&self.ops);
        let c = ChannelSpec::from_json(body, None).map_err(ChannelError::bad)?;
        if self.find(&c.id).is_some() {
            return Err(ChannelError::conflict(format!("channel {:?} exists", c.id)));
        }
        let mut all = self.specs();
        all.push(c.clone());
        channel::check_list(&all).map_err(ChannelError::bad)?;
        self.start(&c).map_err(|e| {
            self.stop(&c);
            ChannelError::failed(e)
        })?;
        tracing::info!("{}: added ({:?})", c.key(), c.label);
        self.save();
        Ok(self.get(&c.id).unwrap_or_else(|| c.to_json()))
    }

    /// `PUT /api/v1/channels/{id}`: a direction change replaces the channel;
    /// anything else applies live.
    pub fn update(&self, id: &str, body: &Value) -> Result<Value, ChannelError> {
        let _ops = lock(&self.ops);
        let cur = self.find(id).ok_or_else(|| ChannelError::not_found(id))?;
        let c = ChannelSpec::from_json(body, Some(id)).map_err(ChannelError::bad)?;
        let all: Vec<ChannelSpec> = self
            .specs()
            .into_iter()
            .map(|x| if x.id == id { c.clone() } else { x })
            .collect();
        channel::check_list(&all).map_err(ChannelError::bad)?;
        if c.direction != cur.direction {
            self.stop(&cur);
            self.start(&c).map_err(ChannelError::failed)?;
        } else if c != cur {
            self.apply(&cur, &c).map_err(ChannelError::failed)?;
        }
        self.save();
        Ok(self.get(id).unwrap_or_else(|| c.to_json()))
    }

    fn apply(&self, cur: &ChannelSpec, c: &ChannelSpec) -> Result<(), String> {
        let key = c.key();
        match c.direction {
            Direction::Input => {
                let slot = self
                    .shared
                    .inputs()
                    .into_iter()
                    .find(|s| s.key == key)
                    .ok_or("input gone")?;
                *lock(&slot.spec) = c.clone();
                slot.revision.fetch_add(1, Ordering::AcqRel);
            }
            Direction::Output => {
                let slot = self
                    .shared
                    .outputs()
                    .into_iter()
                    .find(|s| s.key == key)
                    .ok_or("output gone")?;
                *lock(&slot.spec) = c.clone();
                if c.label != cur.label {
                    nmos::add_output(&self.node, &key, &c.label)?;
                }
                slot.revision.fetch_add(1, Ordering::AcqRel);
            }
        }
        tracing::info!("{key}: changed");
        Ok(())
    }

    /// `DELETE /api/v1/channels/{id}`.
    pub fn delete(&self, id: &str) -> Result<(), ChannelError> {
        let _ops = lock(&self.ops);
        let cur = self.find(id).ok_or_else(|| ChannelError::not_found(id))?;
        self.stop(&cur);
        self.save();
        Ok(())
    }

    fn save(&self) {
        let saved = Saved {
            seed: self.config.channels_seed.clone(),
            channels: self.specs().iter().map(ChannelSpec::to_json).collect(),
        };
        let tmp = self.saved_path.with_extension("json.tmp");
        let r = std::fs::write(&tmp, serde_json::to_vec_pretty(&saved).unwrap_or_default())
            .and_then(|_| std::fs::rename(&tmp, &self.saved_path));
        if let Err(e) = r {
            tracing::error!("saving {}: {e}", self.saved_path.display());
        }
    }
}

/// A channel body plus `state` and `error`.
fn with_status(c: ChannelSpec, state: &str, error: Option<String>) -> Value {
    let mut v = c.to_json();
    if let Some(o) = v.as_object_mut() {
        o.insert("state".into(), json!(state));
        o.insert("error".into(), json!(error));
    }
    v
}

fn reindex_inputs(list: &[Arc<InputSlot>]) {
    for (i, s) in list.iter().enumerate() {
        lock(&s.status).index = i + 1;
    }
}

fn reindex_outputs(list: &[Arc<OutputSlot>]) {
    for (i, s) in list.iter().enumerate() {
        lock(&s.status).index = i + 1;
    }
}

/// Thread names are at most 15 bytes on Linux.
fn thread_name(key: &str) -> String {
    key.chars().take(15).collect()
}
