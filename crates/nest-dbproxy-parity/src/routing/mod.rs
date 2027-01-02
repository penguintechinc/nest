//! Read/write lag-gated replica selection and V3 Red/Green + `multi_write` routing.

pub mod lag_monitor;
pub mod red_green;

pub use lag_monitor::{
    CachedReadWriteRouter, LagGatedReplicaSelector, ReplicaHealth, ReplicaStatus,
    RoutedBackendTarget, TargetRole, DEFAULT_MAX_REPLICA_LAG_MS,
};
pub use red_green::{
    ActiveColor, ConsistencyPolicy, EndpointTarget, MultiWriteConfig, MultiWriteTarget,
    RedGreenConfig, RedGreenMultiWriteRouter, RedGreenTargetExecutor, RouteV3Config,
    WriteExecutionReport,
};
