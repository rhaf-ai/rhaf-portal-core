use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::Method;
use serde_json::{Value, json};

use super::{Harness, progressive_invocation};
use crate::support::Running;
use crate::support::http::names;

const COLLECTION: &str = "/api/rhaf/v1/forwards";
const ITEM: &str = "/api/rhaf/v1/forwards/progressive-fixture";
const SEARCH: &str = "/api/v1/tool-handlers/fixture-progressive/search";
const VIRTUAL_NAMESPACE: &str = "/api/v1/namespaces/integration";
const OWNER_LABEL: &str = "rhaf.lifecycle/generated-binding";

impl Harness {
    pub async fn verify_progressive_lifecycle(&self) -> Result<()> {
        let (owner, fixture) = Box::pin(self.verify_facade_reconnect()).await?;
        self.remove_persisted_facade(&owner)?;
        Box::pin(self.verify_facade_recovery_and_delete(&owner)).await?;
        fixture.stop().await
    }

    async fn verify_facade_reconnect(&self) -> Result<(String, Running)> {
        let mut command = self.core_command(&self.config(), &self.data_dir());
        command.env("WANAKU_FORWARD_HEALTHCHECK_INTERVAL", "1");
        let core = self
            .start_mcp_core(command, "progressive-reconnect.log")
            .await?;
        let forward = self.progressive_fixture_forward();
        let created = self
            .successful_request(Method::POST, COLLECTION, Some(&forward))
            .await?;
        ensure!(created["data"]["available"] == false);
        let owner = created["data"]["registrationId"]
            .as_str()
            .context("missing registration ID")?;
        Box::pin(self.verify_facade_owner(owner)).await?;

        let fixture = self.start_fixture().await?;
        self.create_paired_namespace().await?;
        tokio::time::timeout(Duration::from_secs(15), self.wait_for_managed_refresh()).await??;
        Box::pin(self.verify_progressive_catalog()).await?;
        Box::pin(self.verify_facade_owner(owner)).await?;
        self.verify_facade_replacement(owner, forward).await?;
        core.stop().await?;
        Ok((owner.to_owned(), fixture))
    }

    async fn wait_for_managed_refresh(&self) -> Result<()> {
        loop {
            let item = self.successful_request(Method::GET, ITEM, None).await?;
            if item["data"]["available"] == true {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn verify_facade_replacement(&self, owner: &str, mut forward: Value) -> Result<()> {
        forward["labels"] = json!({"version":"replacement"});
        let replaced = self
            .successful_request(Method::PUT, ITEM, Some(&forward))
            .await?;
        ensure!(replaced["data"]["registrationId"] == owner);
        ensure!(replaced["data"]["labels"] == forward["labels"]);
        Box::pin(self.verify_facade_owner(owner)).await?;
        self.verify_progressive_catalog().await
    }

    async fn verify_facade_recovery_and_delete(&self, owner: &str) -> Result<()> {
        let restarted = self.start_core("progressive-recovery.log").await?;
        Box::pin(self.verify_facade_owner(owner)).await?;
        Box::pin(self.verify_progressive_catalog()).await?;
        self.verify_progressive_scope().await?;
        Box::pin(self.verify_progressive_call()).await?;
        self.successful_request(Method::DELETE, VIRTUAL_NAMESPACE, None)
            .await?;

        let deleted = self.successful_request(Method::DELETE, ITEM, None).await?;
        ensure!(deleted["data"]["state"] == "deleted", "{deleted}");
        self.verify_facade_removed().await?;
        restarted.stop().await?;
        let cleaned = self.start_core("progressive-deleted.log").await?;
        self.verify_facade_removed().await?;
        self.verify_facade_recreation(owner).await?;
        cleaned.stop().await
    }

    async fn verify_facade_recreation(&self, previous_owner: &str) -> Result<()> {
        let recreated = self
            .successful_request(
                Method::POST,
                COLLECTION,
                Some(&self.progressive_fixture_forward()),
            )
            .await?;
        let owner = recreated["data"]["registrationId"]
            .as_str()
            .context("missing new registration ID")?;
        ensure!(owner != previous_owner, "the old owner was reused");
        self.verify_facade_owner(owner).await
    }

    fn progressive_fixture_forward(&self) -> Value {
        json!({
            "name":"progressive-fixture","namespaceBase":"fixture","address":self.fixture_url("/mcp")
        })
    }

    fn remove_persisted_facade(&self, owner: &str) -> Result<()> {
        let path = self.data_dir().join("registry.json");
        let mut snapshot: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let tools = snapshot["tools"]
            .as_array_mut()
            .context("missing registry tools")?;
        tools.retain(|tool| tool["labels"][OWNER_LABEL] != owner);
        self.save_json("data/registry.json", &snapshot)?;
        let path = self.data_dir().join("tool-handlers.json");
        let mut handlers: Vec<Value> = serde_json::from_slice(&std::fs::read(path)?)?;
        handlers.retain(|handler| handler["tool"]["name"] != "search");
        for handler in &mut handlers {
            handler["path"] = json!("missing-legacy-component.wasm");
        }
        self.save_json("data/tool-handlers.json", &handlers)
    }

    async fn verify_facade_owner(&self, owner: &str) -> Result<()> {
        let binding = self.successful_request(Method::GET, SEARCH, None).await?;
        let tool = &binding["data"]["tool"];
        ensure!(tool["labels"][OWNER_LABEL] == owner, "{binding}");
        ensure!(tool["forwardId"].is_null(), "{binding}");
        let endpoint = format!("http://{}/fixture-progressive/mcp", self.mcp);
        ensure!(
            self.http.tools(&endpoint).await?
                == ["describe", "invoke", "search"].map(str::to_owned).into()
        );
        Ok(())
    }

    async fn verify_facade_removed(&self) -> Result<()> {
        for path in [ITEM, SEARCH] {
            let reply = self
                .http
                .request(Method::GET, &self.management_url(path), None)
                .await?;
            ensure!(
                reply.status == 404,
                "{path}: {} {}",
                reply.status,
                reply.body
            );
        }
        Ok(())
    }

    async fn verify_progressive_catalog(&self) -> Result<()> {
        let search = self
            .progressive_read("fixture-progressive/search", json!({}))
            .await?;
        ensure!(search["total"] == 2, "{search}");
        ensure!(names(&search["tools"])? == ["read_state", "set_state"].map(str::to_owned).into());
        let describe = self
            .progressive_read("fixture-progressive/describe", json!({"name":"set_state"}))
            .await?;
        ensure!(
            describe["name"] == "set_state" && describe["inputSchema"]["type"] == "object",
            "{describe}"
        );
        Ok(())
    }

    async fn progressive_read(&self, name: &str, arguments: Value) -> Result<Value> {
        let reply = self
            .http
            .rpc(
                &self.virtual_mcp_url(),
                "tools/call",
                Some(json!({"name":name,"arguments":arguments})),
                Some(2),
            )
            .await?;
        reply
            .body
            .get("structuredContent")
            .cloned()
            .context("missing progressive tool result")
    }

    async fn verify_progressive_call(&self) -> Result<()> {
        let call = self
            .http
            .call(
                &self.virtual_mcp_url(),
                "fixture-progressive/invoke",
                progressive_invocation(
                    &json!({"target":"progressive", "value":17, "enabled":true}),
                ),
            )
            .await?;
        ensure!(
            call["state"]["value"] == 17 && call["state"]["enabled"] == true,
            "{call}"
        );
        Ok(())
    }

    async fn verify_progressive_scope(&self) -> Result<()> {
        let endpoint = format!("http://{}/fixture-progressive/mcp", self.mcp);
        let denied = self
            .tool_call_error(&endpoint, "describe", json!({"name":"set_state"}))
            .await?;
        ensure!(denied["data"]["kind"] == "denied", "{denied}");
        let invalid = self
            .tool_call_error(
                &self.virtual_mcp_url(),
                "fixture-progressive/invoke",
                json!({"name":"set_state", "arguments":{}, "address":self.fixture_url("/mcp")}),
            )
            .await?;
        ensure!(invalid["code"] == -32602, "{invalid}");
        Ok(())
    }

    pub(super) async fn register_secure_progressive_forward(&self, origin: &str) -> Result<()> {
        let created = self.successful_request(Method::POST, COLLECTION, Some(&json!({
            "name":"secure-target", "namespaceBase":"fixture", "address":format!("{origin}/mcp"),
            "credentialBindings":{"discovery":"discovery","invocation":"invocation"}
        }))).await?;
        ensure!(created["data"]["available"] == true, "{created}");
        self.create_paired_namespace().await
    }

    async fn create_paired_namespace(&self) -> Result<()> {
        self.successful_request(
            Method::POST,
            "/api/v1/namespaces",
            Some(&json!({"name":"integration","members":["fixture-all","fixture-progressive"]})),
        )
        .await?;
        Ok(())
    }
}
