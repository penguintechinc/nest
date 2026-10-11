//! `svc-streaming`: Nest's Valkey Streams-backed event/strangler service.
//! Binary entrypoint is still a placeholder — the controller `main` (Task 5)
//! wires up the Tokio runtime, `kube::runtime::Controller`, and OTel
//! instrumentation around the [`reconcile`] module's reconciler.

pub mod crd;
pub mod error;
pub mod gate;
pub mod reconcile;

fn main() {}
