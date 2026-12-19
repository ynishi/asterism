//! Outbound-dispatch runtime — `ExporterRegistry` plus the apalis
//! `DispatchRun` handler.
//!
//! The registry is a simple `HashMap<slug, Arc<dyn Exporter>>` shared
//! through `JobDeps`. Server / Tauri boot picks the concrete exporters
//! and registers them here; the runner looks them up by slug on every
//! poll cycle.
//!
//! `DispatchRun` drives one dispatch through `dispatch → poll →
//! harvest → reify`. Re-enqueue between polls is done by pushing a new
//! `DispatchRun` job with the same payload (the queue's
//! adapter has no delayed retry) — combined with the
//! terminal-state guard on the domain side, the loop is safe against
//! duplicated worker picks.

pub mod runtime;

pub use runtime::{DispatchRunEnv, ExporterRegistry, QueueReEnqueue, ReEnqueue, run_dispatch_run};
