//! `svc-streaming`: Nest's Valkey Streams-backed event/strangler service.
//! Binary entrypoint is still a placeholder — the reconciler (Task 4) and
//! controller `main` (Task 5) wire up the Axum/Tokio runtime, Valkey Streams
//! consumer, and OTel instrumentation.

pub mod crd;
pub mod error;

fn main() {}
