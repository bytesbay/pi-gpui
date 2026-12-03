//! Builds the native bridge (bridge/) and stages its binary in OUT_DIR so
//! the app can embed it with include_bytes!.

use std::process::Command;

fn main() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=bridge/Cargo.toml");
    println!("cargo:rerun-if-changed=bridge/src/main.rs");

    let cargo = std::env::var("CARGO").expect("CARGO is set by cargo");
    let mut command = Command::new(cargo);
    command.args(["build", "--release", "--manifest-path", "bridge/Cargo.toml"]);
    // Its own target dir: no lock contention with this build, and immune to
    // a user-wide CARGO_TARGET_DIR.
    command.env("CARGO_TARGET_DIR", "bridge/target");
    // Build the bridge for the app's target when cross-compiling.
    let target = std::env::var("TARGET").unwrap();
    let host = Command::new("rustc")
        .args(["-vV"])
        .output()
        .expect("failed to run rustc")
        .stdout;
    let host = String::from_utf8_lossy(&host);
    let host = host
        .lines()
        .find(|line| line.starts_with("host:"))
        .and_then(|line| line.split_once(' '))
        .map(|(_, triple)| triple.trim().to_string());
    if host.as_deref() != Some(target.as_str()) {
        command.args(["--target", &target]);
    }
    let status = command.status().expect("failed to run cargo for pi-gpui-bridge");
    assert!(status.success(), "failed to build pi-gpui-bridge");

    let from = format!("bridge/target/release/pi-gpui-bridge");
    let from = if host.as_deref() != Some(target.as_str()) {
        format!("bridge/target/{target}/release/pi-gpui-bridge")
    } else {
        from
    };
    std::fs::copy(&from, format!("{out_dir}/pi-gpui-bridge"))
        .unwrap_or_else(|error| panic!("failed to copy {from} into OUT_DIR: {error}"));
}
