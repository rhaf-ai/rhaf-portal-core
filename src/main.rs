//! Embedded Wanaku runtime for RHAF Portal Core.

mod catalog;
mod config;
mod credentials;
mod feature_config;
mod listeners;
mod management;
mod persistence;
mod progressive_cli;
mod publication;
mod runtime;
mod startup;

use clap::Parser;

use std::sync::Arc;

const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (Wanaku 986a171823bf9106bb1273974d91f170fce6c622)"
);

fn main() -> anyhow::Result<()> {
    let args = startup::Args::parse();
    let rhaf = config::RhafConfig::load(args.rhaf_config.as_deref())?;
    if let Some(command) = args.command.as_ref() {
        return progressive_cli::print_bindings(command, rhaf.search.max_results);
    }
    let pipeline = args.pipeline()?;
    let _tracing = praxis_core::logging::init_tracing(&pipeline)?;
    tracing::debug!(
        search_max_results = rhaf.search.max_results.get(),
        "RHAF configuration loaded"
    );
    praxis_tls::provider::install();
    anyhow::ensure!(
        praxis_tls::provider::installed(),
        "TLS provider unavailable"
    );
    let catalog = catalog::load(rhaf.catalog.path.as_deref());
    run(&args, &pipeline, catalog, rhaf.search.max_results)
}

fn run(
    args: &startup::Args,
    pipeline: &praxis_core::config::Config,
    catalog: rhaf_api::models::Catalog,
    maximum: std::num::NonZeroU64,
) -> anyhow::Result<()> {
    let _data_lock = startup::lock_data_directory(&args.data_dir)?;
    let listener = startup::bind_management(args.management_listen)?;
    let (pipelines, services, persistence) =
        prepare_runtime(args, pipeline, catalog, maximum, listener)?;
    tracing::info!(mcp = %args.mcp_listen, management = %args.management_listen,
        version = VERSION, "starting RHAF Portal Core");
    let runtime_result = runtime::run(pipeline, pipelines, services);
    let audit_result = persistence.retry_failed_audit(std::time::Duration::from_secs(10));
    runtime_result.and(audit_result)?;
    tracing::info!("RHAF Portal Core stopped");
    Ok(())
}

fn prepare_runtime(
    args: &startup::Args,
    pipeline: &praxis_core::config::Config,
    catalog: rhaf_api::models::Catalog,
    maximum: std::num::NonZeroU64,
    listener: std::net::TcpListener,
) -> anyhow::Result<(
    praxis_protocol::ListenerPipelines,
    runtime::Services,
    Arc<persistence::BootstrapPersistence>,
)> {
    let (app, lifecycle, persistence) = startup::prepare(args, pipeline, maximum)?;
    let management = crate::management::ManagementService::with_shared_wanaku(
        app.management,
        lifecycle.clone(),
        Arc::clone(&app.broker),
        Some(Arc::clone(&app.audit_sink)),
        catalog,
    );
    let services = runtime::Services {
        management,
        listener,
        lifecycle,
        broker: app.broker,
        audit_sink: app.audit_sink,
    };
    Ok((app.pipelines, services, persistence))
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};

    const REQUIRED_DEPENDENCIES: [&str; 6] = [
        "wanaku-server",
        "wanaku-infra",
        "wanaku-types",
        "wanaku-feature-audit",
        "wanaku-feature-evaluator",
        "wanaku-feature-tool-handler",
    ];

    #[test]
    fn version_matches_every_wanaku_dependency_revision() -> Result<()> {
        verify_revisions(include_str!("../Cargo.toml"))
    }

    fn verify_revisions(manifest: &str) -> Result<()> {
        let manifest: toml::Value = toml::from_str(manifest)?;
        let dependencies = ["dependencies", "dev-dependencies"]
            .into_iter()
            .filter_map(|section| manifest.get(section)?.as_table())
            .flatten()
            .filter(|(name, _)| name.starts_with("wanaku-"))
            .collect::<Vec<_>>();
        for &(name, declaration) in &dependencies {
            let revision = declaration
                .get("rev")
                .and_then(toml::Value::as_str)
                .with_context(|| format!("{name} must pin a revision"))?;
            anyhow::ensure!(
                revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "{name} must pin a full commit SHA"
            );
            anyhow::ensure!(
                super::VERSION.contains(revision),
                "VERSION differs from {name}"
            );
        }
        assert!(REQUIRED_DEPENDENCIES.iter().all(|name| {
            dependencies
                .iter()
                .any(|(dependency, _)| dependency == name)
        }));
        Ok(())
    }

    #[test]
    fn revision_comment_does_not_replace_a_dependency_pin() -> Result<()> {
        let manifest = include_str!("../Cargo.toml");
        let (before, after) = manifest
            .split_once("wanaku-server = ")
            .context("server dependency missing")?;
        let (declaration, remainder) = after
            .split_once('\n')
            .context("server dependency line missing")?;
        let unpinned = format!(
            "{before}wanaku-server = {{ git = 'https://github.com/wanaku-ai/wanaku', branch = 'main' }} # {declaration}\n{remainder}"
        );
        assert!(verify_revisions(&unpinned).is_err());
        Ok(())
    }
}
