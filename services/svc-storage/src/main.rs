//! Nest svc-storage: DataResource storage controller for object/volume
//! categories. Reconciles external cloud storage via `nest-storage-provider`.

#![forbid(unsafe_code)]

pub mod categories;
pub mod config;
pub mod controller;
pub mod crd;
pub mod darkdrive;
pub mod error;
pub mod finalizer;
pub mod gate;
pub mod lease;
pub mod lease_io;
pub mod namespace;
pub mod otlp;
pub mod server;
pub mod status;
pub mod store;
pub mod telemetry;

fn main() {}
