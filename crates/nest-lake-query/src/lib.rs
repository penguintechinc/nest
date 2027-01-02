//! Nest Athena serverless data-lake query engine (`nest-lake-query`).
//! Provides a persistent SQL-backed Iceberg REST OpenAPI v1 catalog, a 6-point
//! locked stateless DuckDB worker with Arrow IPC streaming, a Trino client, a
//! `<100 GiB` vs `>=100 GiB` smart SQL router, Athena async jobs, and OTel scan metering.

#![forbid(unsafe_code)]

pub mod async_jobs;
pub mod duckdb_worker;
pub mod erasure;
pub mod error;
pub mod iceberg_catalog;
pub mod metering;
pub mod router;
pub mod trino_client;
