use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for path in [
        "Cargo.toml",
        "Cargo.lock",
        "crates/rhaf-progressive",
        "rust-toolchain.toml",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let target = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    // Use a separate target directory so this Cargo invocation does not wait on
    // the enclosing native build's target lock.
    let status = Command::new(env::var_os("CARGO").ok_or("missing CARGO")?)
        .args([
            "build",
            "--locked",
            "--release",
            "--target",
            "wasm32-wasip2",
            "-p",
            "rhaf-progressive",
            "--target-dir",
        ])
        .arg(&target)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()?;
    if !status.success() {
        return Err("cannot build the bundled progressive component".into());
    }
    Ok(())
}
