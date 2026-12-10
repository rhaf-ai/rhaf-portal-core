use std::num::NonZeroU64;
use std::path::Path;

use anyhow::{Result, ensure};
use clap::Subcommand;
use rhaf_portal_core::progressive::{GENERATED_TEMPLATE, bindings};
use wanaku_types::registry::validate_namespace_name;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print three Wanaku handler definitions as JSON.
    ProgressiveBindings {
        /// Base of the paired conventional and progressive namespaces.
        #[arg(long)]
        base: String,
        /// Path to the portable WASM component on the Wanaku host.
        #[arg(long)]
        component: String,
    },
}

pub fn print_bindings(command: &Command, maximum: NonZeroU64) -> Result<()> {
    let Command::ProgressiveBindings { base, component } = command;
    ensure!(
        base.len() <= 51 && validate_namespace_name(base).is_ok(),
        "invalid progressive namespace base"
    );
    let bindings = bindings(base, Path::new(component), maximum, GENERATED_TEMPLATE);
    serde_json::to_writer_pretty(std::io::stdout().lock(), &bindings)?;
    println!();
    Ok(())
}
