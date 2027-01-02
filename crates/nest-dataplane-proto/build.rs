#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let proto_root = manifest_dir.join("../../proto");
    let v1_dir = proto_root.join("nest/dataplane/v1");

    let protos = [
        v1_dir.join("common.proto"),
        v1_dir.join("query.proto"),
        v1_dir.join("object.proto"),
        v1_dir.join("widecolumn.proto"),
        v1_dir.join("document.proto"),
        v1_dir.join("queue.proto"),
        v1_dir.join("sts.proto"),
        v1_dir.join("erasure.proto"),
    ];

    for proto in &protos {
        println!("cargo:rerun-if-changed={}", proto.display());
    }
    println!("cargo:rerun-if-changed={}", proto_root.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let descriptor_path = out_dir.join("nest_dataplane_v1_descriptor.bin");

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .file_descriptor_set_path(descriptor_path)
        .compile_protos(&protos, &[proto_root])?;

    Ok(())
}
