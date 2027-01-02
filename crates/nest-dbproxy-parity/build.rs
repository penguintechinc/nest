#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let proto_root = manifest_dir.join("../../services/db-proxy/proto");
    let config_proto = proto_root.join("config.proto");

    println!("cargo:rerun-if-changed={}", config_proto.display());
    println!("cargo:rerun-if-changed={}", proto_root.display());

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&[config_proto], &[proto_root])?;

    Ok(())
}
