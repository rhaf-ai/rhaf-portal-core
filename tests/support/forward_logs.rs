use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::{ExitPolicy, Harness, Running};

const FORWARD: &str = "/api/v1/forwards/log-probe";
const LOG: &str = "forward-discovery.log";
pub(super) const MARKER: &str = "synthetic-forward-credential";
pub(super) const INVALID_MCP_RESPONSE: u16 = 203;
const BROKERAGE_CONFIG: &str = r"
forwards:
  - name: log-probe
    address: https://example.test/mcp
    credentialBindings: {discovery: discovery}
bindings:
  - id: discovery
    forwardId: log-probe
    origin: https://example.test
    mechanism: {type: bearer}
    secretRefs: ['env:RHAF_RECONNECT_TEST_MISSING_SECRET']
    allowedPurposes: [discovery]
";

impl Harness {
    pub async fn verify_forward_url_redaction(&self) -> Result<()> {
        let target = format!("/mcp/probe?token={MARKER}&tag=a%2Fb");
        run_fixture(200, &target, async |address, status, targets| {
            self.exercise_forward_url_redaction(address, &target, status, targets)
                .await
        })
        .await
    }

    pub async fn verify_forward_retries(&self) -> Result<()> {
        run_fixture(502, "/mcp", async |address, status, targets| {
            self.exercise_forward_retries(address, status, targets)
                .await
        })
        .await
    }

    pub async fn verify_reconnect_enablement(&self) -> Result<()> {
        run_fixture(200, "/mcp", async |address, status, _| {
            let core = Box::pin(self.start_log_probe(address, "1")).await?;
            self.verify_forward_available(true).await?;
            self.set_tool_enabled("second", false).await?;
            self.verify_probe_tools("first", "second").await?;

            self.mutate_after_reconnect(status).await?;
            self.mutate_before_reconnect(status).await?;
            core.stop().await?;

            let restarted = Box::pin(self.start_core("reconnect-restart.log")).await?;
            self.verify_forward_available(true).await?;
            self.verify_probe_tools("first", "second").await?;
            restarted.stop().await
        })
        .await
    }

    async fn mutate_after_reconnect(&self, status: &AtomicU16) -> Result<()> {
        // Wait for publication so management updates the replacement entries.
        self.fail_probe_refresh(status).await?;
        self.recover_probe(status).await?;
        self.verify_probe_tools("first", "second").await?;
        self.set_tool_enabled("first", false).await?;
        self.set_tool_enabled("second", true).await?;
        self.verify_probe_tools("second", "first").await
    }

    async fn mutate_before_reconnect(&self, status: &AtomicU16) -> Result<()> {
        // Keep discovery failing until both management writes complete.
        self.fail_probe_refresh(status).await?;
        self.set_tool_enabled("second", false).await?;
        self.set_tool_enabled("first", true).await?;
        self.recover_probe(status).await?;
        self.verify_probe_tools("first", "second").await
    }

    async fn fail_probe_refresh(&self, status: &AtomicU16) -> Result<()> {
        status.store(502, Ordering::Relaxed);
        let reply = self
            .http
            .request(
                Method::POST,
                &self.management_url(&format!("{FORWARD}/refreshes")),
                None,
            )
            .await?;
        ensure!(reply.status == 200, "failed discovery did not publish");
        self.verify_forward_available(false).await
    }

    async fn recover_probe(&self, status: &AtomicU16) -> Result<()> {
        status.store(200, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if self.probe_available().await? {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("background reconnect did not recover the forward")?
    }

    async fn verify_probe_tools(&self, enabled: &str, disabled: &str) -> Result<()> {
        let tool = self
            .http
            .request(
                Method::GET,
                &self.management_url(&format!("/api/v1/tools/{disabled}")),
                None,
            )
            .await?;
        assert_eq!(tool.status, 200);
        assert_eq!(tool.body["data"]["enabled"], false);

        let url = self.mcp_url();
        assert_eq!(
            self.http.tools(&url).await?,
            BTreeSet::from([enabled.to_owned()])
        );
        self.verify_probe_call_rejected(&url, disabled).await
    }

    async fn verify_probe_call_rejected(&self, url: &str, disabled: &str) -> Result<()> {
        let call = self
            .http
            .request(
                Method::POST,
                url,
                Some(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": disabled, "arguments": {}},
                })),
            )
            .await?;
        assert_eq!(call.status, 200);
        assert_eq!(
            call.body["error"]["message"],
            format!("tool not found: {disabled}")
        );
        Ok(())
    }

    pub async fn verify_brokerage_retry_logs(&self) -> Result<()> {
        std::fs::write(self.config(), BROKERAGE_CONFIG)?;
        let mut command = self.core_command(&self.config(), &self.data_dir());
        command
            .env_remove("RHAF_RECONNECT_TEST_MISSING_SECRET")
            .env("WANAKU_FORWARD_HEALTHCHECK_INTERVAL", "1")
            .env("RUST_LOG", "info,wanaku_server=debug");
        let core = self
            .start(
                command,
                LOG,
                &self.management_url("/api/v1/tools"),
                ExitPolicy::Core,
            )
            .await?;
        let log = self.evidence.join(LOG);
        tokio::time::timeout(Duration::from_secs(6), wait_for_brokerage_retry(&log)).await??;
        core.stop().await?;
        let output = std::fs::read_to_string(log)?;
        let warnings = output
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("secret_not_found"));
        assert_eq!(warnings.count(), 1);
        assert!(!output.contains("skipping discovery"));
        let audit = std::fs::read_to_string(self.data_dir().join("audit-events.json"))?;
        assert!(audit.matches("secret_not_found").count() >= 2);
        Ok(())
    }

    async fn exercise_forward_retries(
        &self,
        address: &str,
        status: &AtomicU16,
        targets: &mut mpsc::UnboundedReceiver<String>,
    ) -> Result<()> {
        let core = self.start_log_probe(address, "1").await?;
        for next_status in [502, 401, 401] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), targets.recv())
                    .await?
                    .as_deref(),
                Some("/mcp")
            );
            status.store(next_status, Ordering::Relaxed);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(5500), targets.recv())
                .await
                .is_err(),
            "authentication failure triggered another request"
        );
        core.stop().await?;
        let output = std::fs::read_to_string(self.evidence.join(LOG))?;
        verify_retry_log_levels(&output);
        verify_transport_log_levels(&output);
        Ok(())
    }

    async fn exercise_forward_url_redaction(
        &self,
        address: &str,
        target: &str,
        status: &AtomicU16,
        targets: &mut mpsc::UnboundedReceiver<String>,
    ) -> Result<()> {
        let core = self.start_log_probe(address, "0").await?;
        self.verify_forward_available(true).await?;
        verify_targets(targets, target, "startup discovery")?;

        let refresh = self.management_url(&format!("{FORWARD}/refreshes"));
        for (available, phase) in [(true, "successful refresh"), (false, "failed refresh")] {
            status.store(if available { 200 } else { 502 }, Ordering::Relaxed);
            let reply = self.http.request(Method::POST, &refresh, None).await?;
            ensure!(reply.status == 200, "forward refresh failed to publish");
            self.verify_forward_available(available).await?;
            verify_targets(targets, target, phase)?;
        }

        core.stop().await?;
        self.verify_forward_logs()
    }

    fn verify_forward_logs(&self) -> Result<()> {
        let output = std::fs::read_to_string(self.evidence.join(LOG))?;
        ensure!(
            output.contains("discovering from forward")
                && output.contains("connected to MCP server for forward discovery")
                && output.contains("published forward with status message"),
            "expected startup, debug, and failure diagnostics in {LOG}"
        );
        ensure!(!output.contains(MARKER), "query credential leaked in {LOG}");
        Ok(())
    }

    async fn start_log_probe(&self, address: &str, interval: &str) -> Result<Running> {
        std::fs::write(
            self.config(),
            format!("forwards:\n  - name: log-probe\n    address: {address}\n"),
        )?;
        let mut command = self.core_command(&self.config(), &self.data_dir());
        command.env("WANAKU_FORWARD_HEALTHCHECK_INTERVAL", interval);
        command.env(
            "RUST_LOG",
            "info,rmcp::transport::worker=debug,wanaku_infra::mcp_client=debug,wanaku_server=debug",
        );
        self.start(
            command,
            LOG,
            &self.management_url("/api/v1/tools"),
            ExitPolicy::Core,
        )
        .await
    }

    async fn verify_forward_available(&self, available: bool) -> Result<()> {
        assert_eq!(self.probe_available().await?, available);
        Ok(())
    }

    async fn probe_available(&self) -> Result<bool> {
        let reply = self
            .http
            .request(Method::GET, &self.management_url(FORWARD), None)
            .await?;
        match (reply.status, reply.body["data"]["available"].as_bool()) {
            (200, Some(available)) => Ok(available),
            _ => anyhow::bail!(
                "forward availability lookup failed: {} {}",
                reply.status,
                reply.body
            ),
        }
    }
}

async fn wait_for_brokerage_retry(log: &Path) -> std::io::Result<()> {
    loop {
        let output = std::fs::read_to_string(log)?;
        if output
            .lines()
            .any(|line| line.contains("DEBUG") && line.contains("secret_not_found"))
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(super) async fn run_fixture(
    initial_status: u16,
    target: &str,
    test: impl AsyncFnOnce(&str, &AtomicU16, &mut mpsc::UnboundedReceiver<String>) -> Result<()>,
) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("http://{}{target}", listener.local_addr()?);
    let (requests, mut targets) = mpsc::unbounded_channel();
    let status = Arc::new(AtomicU16::new(initial_status));
    let mode = Arc::clone(&status);
    let fixture = tokio::spawn(async move { serve(listener, requests, &mode).await });
    let result = test(&address, &status, &mut targets).await;
    fixture.abort();
    if let Ok(result) = fixture.await {
        result?;
    }
    result
}

fn verify_retry_log_levels(output: &str) {
    for (level, message) in [
        ("WARN", "MCP handshake failed"),
        ("DEBUG", "MCP handshake failed"),
        ("WARN", "requires authentication (HTTP 401)"),
    ] {
        assert_eq!(
            output
                .lines()
                .filter(|line| line.contains(level)
                    && line.contains("published forward with status message")
                    && line.contains(message))
                .count(),
            1,
            "expected one {level} status for {message}"
        );
    }
}

fn verify_transport_log_levels(output: &str) {
    let worker_logs = output
        .lines()
        .filter(|line| line.contains("rmcp::transport::worker"));
    let mut errors = worker_logs.clone().filter(|line| line.contains("ERROR"));
    assert!(
        errors
            .next()
            .is_some_and(|line| line.contains("status: 502")),
        "expected the startup 502 transport error"
    );
    assert!(
        errors.next().is_none(),
        "a reconnect logged a transport error"
    );
    assert_eq!(
        worker_logs
            .filter(|line| line.contains("DEBUG")
                && line.contains("forward discovery transport failed")
                && line.contains("MCP handshake failed"))
            .count(),
        1,
        "expected the repeated 502 transport failure at DEBUG"
    );
}

pub(super) fn verify_targets(
    targets: &mut mpsc::UnboundedReceiver<String>,
    expected: &str,
    phase: &str,
) -> Result<()> {
    let mut received = false;
    while let Ok(target) = targets.try_recv() {
        assert_eq!(target, expected, "request URL changed during {phase}");
        received = true;
    }
    ensure!(received, "no upstream request during {phase}");
    Ok(())
}

async fn serve(
    listener: TcpListener,
    requests: mpsc::UnboundedSender<String>,
    status: &AtomicU16,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::time::timeout(
            Duration::from_secs(5),
            respond(stream, &requests, status.load(Ordering::Relaxed)),
        )
        .await??;
    }
}

// Core uses HTTP/1.1 with a content length for JSON-RPC requests. Close each
// response so the fixture only needs to handle one request per connection.
async fn respond(
    stream: TcpStream,
    requests: &mpsc::UnboundedSender<String>,
    status: u16,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let target = line
        .split_whitespace()
        .nth(1)
        .context("request target missing")?;
    requests.send(target.to_owned())?;
    let length = content_length(&mut reader, &mut line).await?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    let rpc = serde_json::from_slice::<Value>(&body)?;
    let (status, headers, body) = fixture_reply(&rpc, status)?;
    let response = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    reader.get_mut().write_all(response.as_bytes()).await?;
    Ok(())
}

async fn content_length(reader: &mut BufReader<TcpStream>, line: &mut String) -> Result<usize> {
    let mut length = None;
    loop {
        line.clear();
        ensure!(
            reader.read_line(line).await? > 0,
            "incomplete request headers"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse()?);
        }
    }

    length.context("request content length missing")
}

fn fixture_reply(rpc: &Value, status: u16) -> Result<(&'static str, &'static str, String)> {
    if let Some(failure) = fixture_failure(status) {
        return Ok(failure);
    }
    let result = match rpc["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": rpc["params"]["protocolVersion"],
            "serverInfo": {"name": "forward-log-probe", "version": "1"},
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
        }),
        Some("tools/list") => json!({"tools": [
            {"name": "first", "inputSchema": {"type": "object"}},
            {"name": "second", "inputSchema": {"type": "object"}},
        ]}),
        Some("resources/list") => json!({"resources": []}),
        Some("resources/templates/list") => json!({"resourceTemplates": []}),
        Some("prompts/list") => json!({"prompts": []}),
        Some("notifications/initialized") => return Ok(("202 Accepted", "", String::new())),
        method => anyhow::bail!("unexpected fixture request: {method:?}"),
    };
    Ok((
        "200 OK",
        "",
        json!({"jsonrpc": "2.0", "id": rpc["id"], "result": result}).to_string(),
    ))
}

fn fixture_failure(status: u16) -> Option<(&'static str, &'static str, String)> {
    match status {
        INVALID_MCP_RESPONSE => {
            // A successful HTTP status makes the transport parse a body that
            // can appear in its raw JSON-RPC error diagnostic.
            Some((
                "203 Non-Authoritative Information",
                "",
                json!({"error": MARKER}).to_string(),
            ))
        }
        401 => Some((
            "401 Unauthorized",
            "WWW-Authenticate: Bearer realm=\"fixture\"\r\n",
            String::new(),
        )),
        502 => Some(("502 Bad Gateway", "", json!({"error": MARKER}).to_string())),
        _ => None,
    }
}
