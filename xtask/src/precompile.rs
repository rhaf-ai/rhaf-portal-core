use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow, ensure};
use wasmtime::{Config, Engine, component::Component};

#[expect(
    unsafe_code,
    reason = "Wasmtime deserializes only bytes produced by the compiler in this process"
)]
pub fn progressive(input: &Path) -> Result<()> {
    ensure!(
        input
            .extension()
            .is_some_and(|extension| extension == "wasm"),
        "input must have a .wasm extension"
    );
    let wasm = fs::read(input).with_context(|| format!("cannot read {}", input.display()))?;
    // Keep these settings aligned with Wanaku's tool-handler engine.
    let mut config = Config::new();
    config.consume_fuel(true).epoch_interruption(true);
    let engine = Engine::new(&config).map_err(|error| anyhow!("{error:#}"))?;
    let compiled = engine
        .precompile_component(&wasm)
        .map_err(|error| anyhow!("cannot precompile component: {error:#}"))?;

    // SAFETY: The bytes came directly from this Wasmtime engine and were not
    // read from disk. The verifying engine uses the same compiler settings.
    let verifier = Engine::new(&config).map_err(|error| anyhow!("{error:#}"))?;
    unsafe { Component::deserialize(&verifier, &compiled) }
        .map_err(|error| anyhow!("cannot load precompiled component: {error:#}"))?;

    let output = input.with_extension("cwasm");
    fs::write(&output, compiled).with_context(|| format!("cannot write {}", output.display()))?;
    println!("Precompiled and verified {}", output.display());
    Ok(())
}
