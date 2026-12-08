fn main() {
    println!("cargo:rerun-if-changed=proto");
    prost_build::Config::new()
        .include_file("flipper_rpc.rs")
        .compile_protos(&["proto/flipper.proto"], &["proto"])
        .expect("Run bash scripts/fetch_proto.sh and install protoc before building");
}
