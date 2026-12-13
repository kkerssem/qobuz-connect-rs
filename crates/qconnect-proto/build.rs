//! Compiles the Qobuz Connect `.proto` files with `protox` (pure Rust), so
//! building needs no `protoc` on the machine or in CI.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let files = [
        "protos/qconnect_common.proto",
        "protos/qconnect_envelope.proto",
        "protos/qconnect_payload.proto",
        "protos/qconnect_queue.proto",
    ];
    for f in &files {
        println!("cargo:rerun-if-changed={f}");
    }
    let fds = protox::compile(files, ["protos"])?;
    prost_build::Config::new().compile_fds(fds)?;
    Ok(())
}
