#[cfg(target_os = "macos")]
fn main() {
    octelium_macos::provider::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {}
