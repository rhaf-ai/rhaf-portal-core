use std::num::NonZeroU64;

use anyhow::{Result, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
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
    let bindings = bindings(base, component, maximum);
    serde_json::to_writer_pretty(std::io::stdout().lock(), &bindings)?;
    println!();
    Ok(())
}

fn bindings(base: &str, component: &str, maximum: NonZeroU64) -> [Value; 3] {
    let progressive = format!("{base}-progressive");
    let conventional = format!("{base}-all");
    tool_schemas(maximum).map(|(name, description, schema)| {
        let mut allowed = vec![&conventional];
        if name == "search" {
            allowed.push(&progressive);
        }
        json!({
            "tool": {
                "name": name, "description": description, "uri": format!("wasm:{progressive}/{name}"),
                "type": "wasm", "inputSchema": schema, "namespace": progressive,
            },
            "path": component,
            "allowed_namespaces": allowed,
        })
    })
}

fn tool_schemas(maximum: NonZeroU64) -> [(&'static str, &'static str, Value); 3] {
    [
        (
            "search",
            "Search enabled tools",
            rhaf_progressive::search_schema(maximum),
        ),
        (
            "describe",
            "Describe a tool by its original name",
            rhaf_progressive::describe_schema(),
        ),
        (
            "invoke",
            "Invoke a tool by its original name",
            rhaf_progressive::invoke_schema(),
        ),
    ]
}
