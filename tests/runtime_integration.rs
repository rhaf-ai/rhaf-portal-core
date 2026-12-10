//! Real MCP forwarding and process lifecycle evidence.

mod support;

use anyhow::Result;
use serde_json::json;
use support::Harness;

#[tokio::test]
async fn management_wrapper_without_external_services() -> Result<()> {
    let harness = Harness::management_only()?;
    let core = harness.start_core("management.log").await?;
    harness.verify_management_wrapper().await?;
    harness.verify_unavailable_registration().await?;
    core.stop().await
}

#[tokio::test]
async fn forward_url_credentials_stay_out_of_discovery_logs() -> Result<()> {
    Harness::management_only()?
        .verify_forward_url_redaction()
        .await
}

#[tokio::test]
async fn reconnect_downgrades_repeated_failures_and_pauses_on_auth() -> Result<()> {
    Harness::management_only()?.verify_forward_retries().await
}

#[tokio::test]
async fn reconnect_preserves_tool_enablement_across_restart() -> Result<()> {
    Harness::management_only()?
        .verify_reconnect_enablement()
        .await
}

#[tokio::test]
async fn reconnect_downgrades_repeated_credential_brokerage_failures() -> Result<()> {
    Harness::management_only()?
        .verify_brokerage_retry_logs()
        .await
}

#[tokio::test]
async fn product_catalog_without_external_services() -> Result<()> {
    Harness::management_only()?.verify_product_catalog().await
}

#[tokio::test]
async fn recovers_durable_forward_lifecycle_before_serving_requests() -> Result<()> {
    Harness::management_only()?
        .verify_lifecycle_recovery()
        .await
}

#[tokio::test]
async fn credential_bound_registration_replay_redacts_transport_logs() -> Result<()> {
    Harness::verify_bound_replay_logs().await
}

#[tokio::test]
#[ignore = "requires RHAF_MCP_FIXTURE_JAR and RHAF_MCP_FIXTURE_REVISION"]
async fn conventional_runtime_against_controlled_mcp_fixture() -> Result<()> {
    let harness = Harness::from_env()?;
    harness.verify_startup().await?;
    harness.verify_opa_redaction().await?;
    harness.verify_audit_shutdown_failure().await?;
    let fixture = harness.start_fixture().await?;
    harness.verify_rejected_bootstrap().await?;
    let first = harness.start_core("core-first.log").await?;
    harness.verify_exclusive_storage().await?;
    let expected = harness.exercise().await?;
    first.stop().await?;
    anyhow::ensure!(
        harness.data_dir().join("registry.json").is_file(),
        "registry shutdown flush missing"
    );
    let second = harness.start_core("core-restart.log").await?;
    harness.verify_restart(&expected).await?;
    harness.verify_lifecycle_replacement().await?;
    second.stop().await?;
    harness.verify_presentation_recovery(&expected).await?;
    harness
        .verify_observational_deny_and_storage_failure(&expected)
        .await?;
    fixture.stop().await?;
    harness.record_success()
}

#[test]
fn nested_json_boolean_is_distinct_from_number() {
    let expected = json!({"metadata": {"samples": [1, false]}});
    assert_eq!(expected, json!({"metadata": {"samples": [1, false]}}));
    assert_ne!(expected, json!({"metadata": {"samples": [1, 0]}}));
}

#[tokio::test]
async fn wasm_handler_attachment_replacement_removal_and_restart() -> Result<()> {
    Harness::management_only()?.verify_handler_lifecycle().await
}

#[tokio::test]
#[ignore = "requires RHAF_MCP_FIXTURE_JAR and RHAF_MCP_FIXTURE_REVISION"]
async fn wasm_handler_survives_forward_refresh_and_removal() -> Result<()> {
    let harness = Harness::from_env()?;
    std::fs::write(harness.config(), "tool_handlers: []\n")?;
    let fixture = harness.start_fixture().await?;
    let core = harness.start_core("handler-refresh.log").await?;
    harness.verify_handler_after_forward_refresh().await?;
    harness
        .verify_generated_bindings_after_replacement()
        .await?;
    core.stop().await?;
    let core = harness.start_core("managed-handler-restart.log").await?;
    harness.verify_generated_search().await?;
    core.stop().await?;
    fixture.stop().await
}

#[tokio::test]
#[ignore = "requires RHAF_MCP_FIXTURE_JAR and RHAF_MCP_FIXTURE_REVISION"]
async fn wasm_handler_dispatch_enforces_target_policy_and_brokers_credentials() -> Result<()> {
    Harness::from_env()?
        .verify_credential_bound_handler_dispatch()
        .await
}
