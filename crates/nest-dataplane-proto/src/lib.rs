//! Compiled Tonic/Prost bindings for `nest.dataplane.v1` and shared contract
//! validation helpers used by `nest-db-proxy` and downstream data-plane crates.

#![forbid(unsafe_code)]

use thiserror::Error;

/// Expected `api_version` string carried by every `nest.dataplane.v1` request.
pub const API_VERSION_V1: &str = "v1";

/// Maximum payload chunk size (1 MiB) permitted per `PutObjectChunk` or `UploadPartChunk`.
pub const MAX_OBJECT_CHUNK_BYTES: usize = 1_048_576;

/// Maximum credential lifetime in seconds (1 hour) enforced by `StsService`.
pub const MAX_STS_TTL_SECS: u32 = 3_600;

/// Maximum number of operations allowed in a single `TransactWriteItems` batch.
pub const MAX_TRANSACT_WRITE_ITEMS: usize = 100;

/// Serialized Protobuf `FileDescriptorSet` covering all `nest.dataplane.v1` schemas.
pub const FILE_DESCRIPTOR_SET: &[u8] =
    tonic::include_file_descriptor_set!("nest_dataplane_v1_descriptor");

/// Generated Protobuf and Tonic gRPC types for `nest.dataplane.v1`.
pub mod nest {
    /// Data-plane Protobuf namespaces.
    pub mod dataplane {
        /// Version 1 of the unified Nest data-plane gRPC contract.
        pub mod v1 {
            tonic::include_proto!("nest.dataplane.v1");
        }
    }
}

/// Errors returned when validating `nest.dataplane.v1` request envelopes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtoContractError {
    /// Request omitted `api_version` or passed a version other than `"v1"`.
    #[error("unsupported api_version {provided:?}; expected {expected:?}")]
    UnsupportedApiVersion {
        /// Caller-supplied `api_version` value.
        provided: String,
        /// Required contract version (`"v1"`).
        expected: &'static str,
    },
}

impl From<ProtoContractError> for tonic::Status {
    fn from(err: ProtoContractError) -> Self {
        match err {
            ProtoContractError::UnsupportedApiVersion { .. } => {
                tonic::Status::unimplemented(err.to_string())
            }
        }
    }
}

/// Validates that a request carries `api_version == "v1"`.
/// Returns `tonic::Status::unimplemented` for empty or unsupported versions
/// so incompatible clients fail fast before touching storage or query engines.
pub fn require_api_version_v1(ver: &str) -> Result<(), tonic::Status> {
    if ver == API_VERSION_V1 {
        Ok(())
    } else {
        Err(ProtoContractError::UnsupportedApiVersion {
            provided: ver.to_string(),
            expected: API_VERSION_V1,
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;
    use tonic::Code;

    use super::*;

    #[test]
    fn require_api_version_v1_accepts_v1_and_rejects_others() {
        assert!(require_api_version_v1("v1").is_ok());

        for bad in ["", "v0", "v2", "V1", "1"] {
            let status = require_api_version_v1(bad).expect_err("non-v1 must fail");
            assert_eq!(status.code(), Code::Unimplemented);
        }
    }

    #[test]
    fn descriptor_set_decodes_and_includes_all_seven_services() {
        let fds = prost_types::FileDescriptorSet::decode(FILE_DESCRIPTOR_SET)
            .expect("descriptor set must decode");
        let service_names: Vec<String> = fds
            .file
            .iter()
            .flat_map(|file| file.service.iter().filter_map(|svc| svc.name.clone()))
            .collect();
        for expected in [
            "QueryService",
            "ObjectService",
            "WideColumnService",
            "DocumentService",
            "QueueService",
            "StsService",
            "ErasureTargetService",
        ] {
            assert!(
                service_names.iter().any(|name| name == expected),
                "missing service {expected} in descriptor set: {service_names:?}"
            );
        }
    }
}
