//! Nest `svc-query` analytics controller library.
//! Reconciles `warehouse/trino`, `warehouse/duckdb`, `lakehouse/iceberg`,
//! `clickhouse`, and `search` `DataResource` objects via Kubernetes Server-Side
//! Apply (`fieldManager = "nest-svc-query"`).

#![forbid(unsafe_code)]

pub mod config;
pub mod crd;
pub mod error;
pub mod gate;
pub mod otlp;
pub mod server;
pub mod status;
pub mod telemetry;
pub mod trino_reconciler;
