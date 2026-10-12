//! Nest svc-storage: DataResource storage controller for object/volume
//! categories. Reconciles external cloud storage via `nest-storage-provider`.

pub mod categories;
pub mod config;
pub mod controller;
pub mod crd;
pub mod error;
pub mod status;

fn main() {}
