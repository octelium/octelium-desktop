const ENGINES: &[(&str, &str)] = &[
    ("CARGO_FEATURE_LIBOCTELIUM", "liboctelium"),
    ("CARGO_FEATURE_DAEMON", "daemon"),
];

fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let engine = get_engine(&os);

    println!("cargo:rustc-check-cfg=cfg(engine, values(\"liboctelium\", \"daemon\"))");
    println!("cargo:rustc-cfg=engine=\"{engine}\"");

    tauri_build::build()
}

fn get_engine(os: &str) -> &'static str {
    let engines: Vec<&str> = ENGINES
        .iter()
        .filter(|itm| std::env::var_os(itm.0).is_some())
        .map(|itm| itm.1)
        .collect();

    match engines[..] {
        [] if os == "macos" => "liboctelium",
        [] => "daemon",
        ["liboctelium"] if os == "windows" => {
            panic!("liboctelium does not support Windows yet. Use the \"daemon\" feature instead")
        }
        [engine] => engine,
        _ => panic!("The \"liboctelium\" and \"daemon\" features cannot be both enabled"),
    }
}
