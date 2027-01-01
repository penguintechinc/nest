#![forbid(unsafe_code)]
//! Outbound control-plane webhook dispatcher (`svc-webhooks`).

pub mod contract;
pub mod crd;
pub mod dispatcher;
pub mod otlp;
pub mod proto;
pub mod server;
pub mod signing;
pub mod ssrf;
pub mod subscriptions;
pub mod telemetry;
