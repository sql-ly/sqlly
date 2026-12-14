//! Compile the `sqlly.diagram.v1` protobuf definitions with prost-build.
//!
//! The `.proto` sources are parsed by `protox` (pure Rust) instead of a system
//! `protoc` binary, so the build is self-contained on every platform in the CI
//! matrix. The resulting `FileDescriptorSet` is passed to prost-build's
//! `compile_fds` (no protoc involved) and also written to `OUT_DIR`, where the
//! committed-descriptor compatibility test reads it.

use prost::Message as _;
use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let proto_root = manifest_dir.join("proto");
    let protos = [
        proto_root.join("diagram/v1/diagram.proto"),
        proto_root.join("diagram/v1/document.proto"),
    ];
    for proto in &protos {
        println!("cargo:rerun-if-changed={}", proto.display());
    }

    let file_descriptors =
        protox::compile(&protos, [proto_root]).expect("sqlly.diagram.v1 protos must compile");

    let descriptor_bytes = file_descriptors.encode_to_vec();
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        out_dir.join("sqlly_diagram_v1_descriptor.binpb"),
        descriptor_bytes,
    )
    .expect("write descriptor set to OUT_DIR");

    prost_build::Config::new()
        // `vendor_properties` and any future string-keyed map must decode into
        // BTreeMap so wire serialization order matches the model's canonical
        // BTreeMap ordering.
        .btree_map(["."])
        .compile_fds(file_descriptors)
        .expect("prost code generation for sqlly.diagram.v1");
}
