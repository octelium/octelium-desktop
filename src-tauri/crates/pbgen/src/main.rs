use std::path::PathBuf;

const PROTOS: &[&str] = &[
    "apis/protobuf/client/configv1/configv1.proto",
    "apis/protobuf/client/daemonv1/daemonv1.proto",
    "apis/protobuf/main/authv1/authv1.proto",
    "apis/protobuf/main/userv1/userv1.proto",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1).map(PathBuf::from);
    let (Some(pb_dir), Some(out_dir)) = (args.next(), args.next()) else {
        return Err("Usage: octelium-pbgen PB_DIR OUT_DIR".into());
    };

    let protos: Vec<PathBuf> = PROTOS.iter().map(|itm| pb_dir.join(itm)).collect();

    tonic_prost_build::configure()
        .out_dir(&out_dir)
        .include_file("mod.rs")
        .build_transport(false)
        .generate_default_stubs(true)
        .emit_rerun_if_changed(false)
        .compile_protos(&protos, &[pb_dir])?;

    Ok(())
}
