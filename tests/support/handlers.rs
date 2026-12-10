use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Certificate, Client, Method};
use serde_json::{Value, json};

use super::{ExitPolicy, Harness, Running};

mod progressive;

const HANDLERS: &str = "/api/v1/tool-handlers";
const BINDING: &str = "/api/v1/tool-handlers/default/facade";
const FIXTURE_TOKEN: &str = "synthetic-wasm-target-credential";
const TOKEN_ENV: &str = "RHAF_WASM_FIXTURE_TOKEN";
const KEYSTORE_PASSWORD: &str = "fixture-password";

impl Harness {
    pub async fn verify_handler_lifecycle(&self) -> Result<()> {
        Box::pin(self.exercise_handler_replacements()).await?;

        let second = self.start_core("handler-restart.log").await?;
        self.verify_handler_result("replacement").await?;
        self.successful_request(Method::DELETE, BINDING, None)
            .await?;
        ensure!(!self.http.tools(&self.mcp_url()).await?.contains("facade"));
        second.stop().await?;

        let third = self.start_core("handler-removed.log").await?;
        ensure!(!self.http.tools(&self.mcp_url()).await?.contains("facade"));
        third.stop().await
    }

    async fn exercise_handler_replacements(&self) -> Result<()> {
        let first = self.start_core("handler-first.log").await?;
        self.install_result_handler("initial").await?;
        self.verify_handler_result("initial").await?;
        self.verify_failed_handler_replacement().await?;
        self.verify_handler_result("initial").await?;
        self.verify_handler_fuel_limit().await?;
        self.install_result_handler("replacement").await?;
        self.verify_handler_result("replacement").await?;
        first.stop().await
    }

    async fn verify_failed_handler_replacement(&self) -> Result<()> {
        let missing = self.evidence.join("missing.wat");
        let reply = self
            .http
            .request(
                Method::PUT,
                &self.management_url(HANDLERS),
                Some(&json!([handler_definition(&missing)])),
            )
            .await?;
        ensure!(
            reply.status == 400,
            "invalid replacement accepted: {}",
            reply.body
        );
        Ok(())
    }

    async fn verify_handler_fuel_limit(&self) -> Result<()> {
        let mut definition = handler_definition(&self.result_handler("limited")?);
        definition["limits"] = json!({"fuel":1});
        self.install_handler(&definition).await?;
        let reply = self
            .http
            .request(
                Method::POST,
                &self.mcp_url(),
                Some(&json!({
                    "jsonrpc":"2.0","id":20,"method":"tools/call","params":{
                        "name":"facade","arguments":{}
                    }
                })),
            )
            .await?;
        ensure!(
            reply.body["error"]["data"]["kind"] == "limit",
            "{}",
            reply.body
        );
        Ok(())
    }

    pub async fn verify_handler_after_forward_refresh(&self) -> Result<()> {
        self.register_forward().await?;
        self.install_dispatch_handler().await?;
        self.refresh_handler_fixture().await?;
        self.configure_handler_target_policy().await?;
        self.verify_handler_dispatch().await?;
        self.verify_handler_target_failure().await?;
        self.verify_handler_tool_error().await?;

        self.successful_request(Method::DELETE, "/api/v1/forwards/controlled-fixture", None)
            .await?;
        let tools = self.http.tools(&self.mcp_url()).await?;
        ensure!(tools.contains("facade") && !tools.contains("set_state"));
        Ok(())
    }

    async fn install_dispatch_handler(&self) -> Result<()> {
        let component = include_str!("../fixtures/handler_dispatch.wat")
            .replace("TARGET_NAMESPACE", "default")
            .replace("TARGET_NAME", "set_state")
            .replace("NAMESPACE_LENGTH", "7")
            .replace("NAME_LENGTH", "9");
        let path = self.write_handler("dispatch", component)?;
        self.install_handler(&handler_definition(&path)).await
    }

    pub async fn verify_credential_bound_progressive_dispatch(&self) -> Result<()> {
        let origin = format!("https://{}", self.fixture);
        let (fixture, client) = Box::pin(self.start_authenticated_fixture(&origin)).await?;
        let core = self.start_enforcing_core(&origin).await?;
        self.register_secure_progressive_forward(&origin).await?;
        Box::pin(self.exercise_authenticated_target(&client, &format!("{origin}/control/state")))
            .await?;
        core.stop().await?;
        fixture.stop().await
    }

    async fn exercise_authenticated_target(&self, client: &Client, control: &str) -> Result<()> {
        ensure!(
            Box::pin(client.get(control).send())
                .await?
                .status()
                .as_u16()
                == 401
        );
        let before = fixture_call_count(client, control).await?;
        Box::pin(self.verify_brokered_target_calls()).await?;
        let after = fixture_call_count(client, control).await?;
        ensure!(
            after == before + 2,
            "expected one backend call through each entry point"
        );
        self.verify_shared_call_errors(json!({"value":"invalid"}), -32602)
            .await?;

        self.configure_handler_target_policy().await?;
        self.verify_shared_call_errors(credential_test_arguments(), -32003)
            .await?;
        self.verify_progressive_target_denial().await?;
        ensure!(
            fixture_call_count(client, control).await? == after,
            "a rejected call reached the backend"
        );
        Ok(())
    }

    async fn start_authenticated_fixture(&self, origin: &str) -> Result<(Running, Client)> {
        let store = self.evidence.join("fixture.p12");
        let certificate = self.evidence.join("fixture.pem");
        generate_fixture_certificate(&store, &certificate)?;
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .tls_certs_merge([Certificate::from_pem(&std::fs::read(certificate)?)?])
            .build()?;
        let health = format!("{origin}/health");
        let mut process = Running::spawn(
            self.authenticated_fixture_command(&store),
            &self.evidence.join("tls-fixture.log"),
            ExitPolicy::Fixture,
        )?;
        process
            .wait_ready(async || {
                client
                    .get(&health)
                    .send()
                    .await
                    .is_ok_and(|response| response.status().is_success())
            })
            .await?;
        Ok((process, client))
    }

    fn authenticated_fixture_command(&self, store: &Path) -> Command {
        let mut command = Command::new("java");
        command
            .arg(format!("-Dquarkus.http.ssl-port={}", self.fixture.port()))
            .arg(format!(
                "-Dquarkus.http.ssl.certificate.key-store-file={}",
                store.display()
            ))
            .arg(format!(
                "-Dquarkus.http.ssl.certificate.key-store-password={KEYSTORE_PASSWORD}"
            ))
            .arg(format!("-Dfixture.auth-token={FIXTURE_TOKEN}"))
            .args([
                "-Dquarkus.http.host=127.0.0.1",
                "-Dquarkus.http.insecure-requests=disabled",
                "-jar",
            ])
            .arg(&self.fixture_jar);
        command
    }

    async fn start_enforcing_core(&self, origin: &str) -> Result<Running> {
        let bindings = ["discovery", "invocation"].map(|purpose| {
            json!({
                "id":purpose, "forwardId":"secure-target", "origin":origin,
                "mechanism":{"type":"bearer"}, "secretRefs":[format!("env:{TOKEN_ENV}")],
                "allowedPurposes":[purpose]
            })
        });
        let config = json!({
            "governance":{"default":{"mode":"enforce"}},
            "bindings":bindings
        });
        std::fs::write(self.config(), serde_json::to_vec(&config)?)?;
        let mut command = self.core_command(&self.config(), &self.data_dir());
        command
            .env(TOKEN_ENV, FIXTURE_TOKEN)
            .env("SSL_CERT_FILE", self.evidence.join("fixture.pem"))
            .env("NO_PROXY", "127.0.0.1");
        self.start_mcp_core(command, "handler-enforce.log").await
    }

    async fn verify_brokered_target_calls(&self) -> Result<()> {
        let direct = self
            .http
            .call(
                &self.virtual_mcp_url(),
                "fixture-all/set_state",
                credential_test_arguments(),
            )
            .await?;
        let result = self
            .http
            .call(
                &self.virtual_mcp_url(),
                "fixture-progressive/invoke",
                progressive_invocation(&credential_test_arguments()),
            )
            .await?;
        ensure!(
            result == direct && result["state"]["value"] == 17,
            "direct and progressive calls returned different target results"
        );
        ensure!(
            !result.to_string().contains(FIXTURE_TOKEN),
            "credential reached the handler result"
        );
        self.verify_invocation_audits().await
    }

    async fn verify_invocation_audits(&self) -> Result<()> {
        let events = self.audit_events().await?;
        ensure!(
            events
                .iter()
                .filter(|event| event["operation"] == "credential/invocation"
                    && event["target"] == "secure-target"
                    && event["decision"] == "allow"
                    && event["attributes"]["binding_id"] == "invocation")
                .count()
                == 2,
            "direct and progressive calls did not record the same invocation binding"
        );
        Ok(())
    }

    async fn verify_shared_call_errors(&self, arguments: Value, code: i32) -> Result<()> {
        let calls = [
            ("fixture-all/set_state", arguments.clone()),
            (
                "fixture-progressive/invoke",
                progressive_invocation(&arguments),
            ),
        ];
        for (name, arguments) in calls {
            let error = self
                .tool_call_error(&self.virtual_mcp_url(), name, arguments)
                .await?;
            ensure!(error["code"] == code, "{name}: {error}");
        }
        Ok(())
    }

    async fn tool_call_error(&self, url: &str, name: &str, arguments: Value) -> Result<Value> {
        let reply = self
            .http
            .request(
                Method::POST,
                url,
                Some(&json!({
                    "jsonrpc":"2.0","id":23,"method":"tools/call",
                    "params":{"name":name,"arguments":arguments}
                })),
            )
            .await?;
        Ok(reply.body["error"].clone())
    }

    async fn verify_progressive_target_denial(&self) -> Result<()> {
        let events = self.audit_events().await?;
        ensure!(
            events
                .iter()
                .filter(|event| event["operation"] == "tools/call"
                    && event["target"] == "set_state"
                    && event["filter"] == "wanaku_action_policy"
                    && event["decision"] == "block"
                    && event["attributes"]["deny_rule_ids"] == json!(["nested-target-deny"]))
                .count()
                == 2,
            "direct and progressive calls did not audit the same target denial"
        );
        Ok(())
    }

    async fn refresh_handler_fixture(&self) -> Result<()> {
        self.configure_handler_fixture(&["set_state"], "none")
            .await?;
        let refresh = self
            .successful_request(
                Method::POST,
                "/api/v1/forwards/controlled-fixture/refreshes",
                None,
            )
            .await?;
        ensure!(refresh["data"]["tools_discovered"] == 1, "{refresh}");
        let tools = self.http.tools(&self.mcp_url()).await?;
        ensure!(tools == ["facade", "set_state"].map(str::to_owned).into());
        Ok(())
    }

    async fn configure_handler_fixture(&self, tools: &[&str], failure_mode: &str) -> Result<()> {
        let endpoint = self.fixture_url("/control/config");
        let reply = self
            .http
            .request(
                Method::POST,
                &endpoint,
                Some(&json!({
                    "enabledTools":tools, "failureMode":failure_mode, "latencyMillis":0
                })),
            )
            .await?;
        ensure!(
            reply.status == 200,
            "fixture configuration failed: {}",
            reply.body
        );
        Ok(())
    }

    async fn configure_handler_target_policy(&self) -> Result<()> {
        self.successful_request(Method::PUT, "/api/v1/action-policies", Some(&json!({
            "policy":{"rules":[{
                "id":"nested-target-deny","effect":"deny","selectors":{
                    "operation":"tools/call","target_name":{"matcher":"exact","value":"set_state"}
                }
            }]}
        }))).await?;
        Ok(())
    }

    async fn verify_handler_dispatch(&self) -> Result<()> {
        let arguments = json!({"target":"wasm-handler", "value":17, "enabled":true,
            "metadata":{"samples":[1, false]}});
        let result = self
            .http
            .call(&self.mcp_url(), "facade", arguments.clone())
            .await?;
        ensure!(
            result
                == json!({"target":arguments["target"],"state":{
                    "value":arguments["value"],"enabled":arguments["enabled"],
                    "metadata":arguments["metadata"]
                }}),
            "WASM target changed typed arguments or result: {result}"
        );
        let events = self.audit_events().await?;
        ensure!(events.iter().any(|event| event["operation"] == "tools/call"
            && event["target"] == "set_state"
            && event["filter"] == "wanaku_action_policy"
            && event["attributes"]["deny_rule_ids"] == json!(["nested-target-deny"])));
        Ok(())
    }

    async fn verify_handler_target_failure(&self) -> Result<()> {
        let endpoint = self.fixture_url("/control/state");
        let before = self.http.request(Method::GET, &endpoint, None).await?;
        let failure = self
            .http
            .request(
                Method::POST,
                &self.mcp_url(),
                Some(&json!({
                    "jsonrpc":"2.0","id":21,"method":"tools/call","params":{
                        "name":"facade","arguments":{"target":"wasm-handler","value":"invalid"}
                    }
                })),
            )
            .await?;
        ensure!(
            failure.body["error"]["code"] == -32602,
            "invalid target arguments accepted: {}",
            failure.body
        );
        let after = self.http.request(Method::GET, &endpoint, None).await?;
        ensure!(before.body["callCount"] == after.body["callCount"]);
        Ok(())
    }

    async fn verify_handler_tool_error(&self) -> Result<()> {
        let tools = ["read_state", "set_state"];
        self.configure_handler_fixture(&tools, "before").await?;
        let reply = self
            .http
            .rpc(
                &self.mcp_url(),
                "tools/call",
                Some(json!({"name":"facade","arguments":{
                    "target":"failed-handler","value":17,"enabled":true
                }})),
                Some(22),
            )
            .await?;
        ensure!(reply.body["isError"] == true, "{}", reply.body);
        ensure!(reply.body["content"][0]["text"] == "Controlled failure before effect");
        self.configure_handler_fixture(&tools, "none").await
    }

    async fn install_result_handler(&self, version: &str) -> Result<()> {
        self.install_handler(&handler_definition(&self.result_handler(version)?))
            .await
    }

    fn result_handler(&self, version: &str) -> Result<PathBuf> {
        let result = json!({"content":[], "structuredContent":{"version":version}});
        let result = result.to_string();
        let component = include_str!("../fixtures/handler_result.wat")
            .replace("RESULT_JSON", &result.replace('"', "\\22"))
            .replace("RESULT_LENGTH", &result.len().to_string());
        self.write_handler(version, component)
    }

    fn write_handler(&self, version: &str, content: String) -> Result<PathBuf> {
        let path = self.evidence.join(format!("{version}.wat"));
        std::fs::write(&path, content)?;
        Ok(path)
    }

    async fn install_handler(&self, definition: &Value) -> Result<()> {
        let result = self
            .successful_request(Method::PUT, HANDLERS, Some(&json!([definition])))
            .await?;
        ensure!(result["data"]["activated"] == true, "{result}");
        let binding = self.successful_request(Method::GET, BINDING, None).await?;
        let tool = &binding["data"]["tool"];
        ensure!(
            tool["id"]
                .as_str()
                .context("handler binding ID missing")?
                .starts_with("wasm-")
        );
        ensure!(tool["forwardId"].is_null());
        Ok(())
    }

    async fn verify_handler_result(&self, version: &str) -> Result<()> {
        ensure!(self.http.tools(&self.mcp_url()).await?.contains("facade"));
        let reply = self
            .http
            .rpc(
                &self.mcp_url(),
                "tools/call",
                Some(json!({"name":"facade","arguments":{}})),
                Some(2),
            )
            .await?;
        ensure!(
            reply.body["structuredContent"] == json!({"version":version}),
            "{}",
            reply.body
        );
        Ok(())
    }

    async fn successful_request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let reply = self
            .http
            .request(method, &self.management_url(path), body)
            .await?;
        ensure!(
            (200..300).contains(&reply.status),
            "{path}: {} {}",
            reply.status,
            reply.body
        );
        Ok(reply.body)
    }
}

fn handler_definition(path: &Path) -> Value {
    json!({
        "tool":{
            "name":"facade","type":"wasm","namespace":"default","uri":"wasm:default/facade",
            "inputSchema":{"type":"object"},"description":"Test the attached handler"
        },
        "path":path,"allowed_namespaces":["default"]
    })
}

fn generate_fixture_certificate(store: &Path, certificate: &Path) -> Result<()> {
    let generated = fixture_keytool("-genkeypair", store)
        .args(["-keyalg", "RSA", "-dname", "CN=localhost"])
        .args(["-ext", "SAN=IP:127.0.0.1", "-validity", "2"])
        .args(["-storetype", "PKCS12"])
        .output()?;
    ensure!(
        generated.status.success(),
        "keytool could not create the fixture key"
    );
    let exported = fixture_keytool("-exportcert", store).arg("-rfc").output()?;
    ensure!(
        exported.status.success(),
        "keytool could not export the fixture certificate"
    );
    std::fs::write(certificate, exported.stdout)?;
    Ok(())
}

fn fixture_keytool(operation: &str, store: &Path) -> Command {
    let mut command = Command::new("keytool");
    command
        .args([operation, "-alias", "fixture"])
        .args(["-storepass", KEYSTORE_PASSWORD, "-keystore"])
        .arg(store);
    command
}

async fn fixture_call_count(client: &Client, control: &str) -> Result<u64> {
    client
        .get(control)
        .bearer_auth(FIXTURE_TOKEN)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?["callCount"]
        .as_u64()
        .context("fixture call count missing")
}

fn credential_test_arguments() -> Value {
    json!({"target":"credential-bound","value":17,"enabled":true})
}

fn progressive_invocation(arguments: &Value) -> Value {
    json!({"name":"set_state","arguments":arguments})
}
