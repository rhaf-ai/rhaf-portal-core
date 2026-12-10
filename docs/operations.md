# Operations

## Runtime and listeners

Core uses Wanaku's public `App::build` API and its Praxis/Pingora pipeline.
Core pins the Wanaku revision in [`Cargo.toml`](../Cargo.toml).
The dependency disables the upstream admin UI. The MCP and management handlers
share one registry, credential broker, and audit store. The public Wanaku
management and reconnect services check that forward discovery results are
still current before they update the registry.

The MCP listener uses `127.0.0.1:8081`. The default namespace endpoint is
`http://127.0.0.1:8081/default/mcp`. The runtime starts no inference or A2A
listener. Use `--mcp-listen` to change the MCP address. See [Security](#security)
for the management listener.

The client-facing MCP endpoint is stateless. Initialization returns no
`Mcp-Session-Id`. Each client can initialize, send `notifications/initialized`,
list tools, and call tools independently. Initialize clients again after a
restart. The [integration check](testing.md#verify-real-mcp-forwarding-with-the-external-fixture)
verifies this behavior against the pinned runtime.

## Security

Management access is for trusted administrators. The management API has no
built-in caller authentication. MCP governance and upstream credential
bindings do not authorize management callers.

Keep the default loopback binding at `127.0.0.1:8080` for local access. Use
`--management-listen` to change the address. For remote access, put the
management listener behind a proxy that authenticates callers and permits
only trusted administrators. Restrict direct access to the listener to
that proxy.

When you publish the management port from a container, set
`--management-listen 0.0.0.0:8080` inside the container. Bind the published
port to host loopback for local access. For remote access, make the published
port reachable only by the authenticated proxy.

Credential bindings use Wanaku's environment resolver and the shared broker.
Use `env:VARIABLE_NAME` in the binding's `secretRefs` list. Set the variable
in the Core process environment. Keep secret values out of configuration
files. Core resolves brokered credentials only for HTTPS destinations.
Credential-free HTTP forwards remain available.

Keep credentials out of forward URLs, including query parameters. The pinned
Wanaku version can write these URLs to logs.

## Retain data and recover registrations

To set the data directory explicitly, start Core with `--data-dir`.

```bash
cargo run --locked -- --data-dir ./data
```

Core creates `registry.json` and `audit-events.json` in the data directory.
Use a separate directory for each running instance. Core holds an exclusive
advisory lock on `.lock` until shutdown completes. Startup fails when another
Core instance holds the lock. To restore registrations, tool enablement, and
audit events after a restart, keep the data directory.

Core stops startup in these cases.

- Core cannot read the saved state.
- The saved state is corrupt.
- The bootstrap configuration is invalid.
- A listener address is unavailable.

Core validates bootstrap configuration before it publishes registry and audit
changes. Initial WASM handler activation runs after that publication so the
handler snapshot can depend on durable namespaces.

Before Core accepts lifecycle requests, it checks the registry for unfinished work.

- Core resumes incomplete registrations.
- Core resumes cleanup of failed registrations.
- Core resumes incomplete deletions.

If Core encounters an ownership conflict during cleanup, it keeps the
reservation for a later retry.

Core checks active registrations for missing progressive namespace
reservations. It restores reservations and bindings before opening the
listeners. Core retries a failed repair once. If the retry fails, startup
stops.

If another entry occupies a progressive namespace, Core keeps that entry.
The conventional endpoint remains available in this case.

## Governance and audit

Core embeds this governance baseline:

```yaml
governance:
  default:
    mode: audit
    no_match: allow
    on_failure: allow
    audit_level: basic
audit:
  capture_payloads: false
  include_default_redaction_rules: true
  ingestion_enabled: false
```

The action-policy and evaluator filters stay in the pipeline. Valid unmatched
read and write calls pass both filters. Configured denials produce audit
observations and do not block admission in audit mode. The baseline has no
namespace overrides. Basic audit does not require an external LLM evaluator.
Protocol validation, credential checks, target availability, and backend
permissions still apply.

Native audit remains active and uses the persistent audit store. Payload
capture and external audit ingestion are disabled. Built-in redaction is
enabled. Storage failures produce diagnostics and do not block tool admission.
Audit does not establish private agent reasoning, verified user identity, or
lossless retention.

## Discover forwards and check availability

At startup, Core discovers forwards from `wanaku.yaml` and from the registry.
The registry saves forwards created through management. Core reads static
forwards from `wanaku.yaml` on each start. Discovery preserves disabled entries
when their forward and namespace still match.

Core checks unavailable forwards every 30 seconds by default. Set
`WANAKU_FORWARD_HEALTHCHECK_INTERVAL` to change the interval in seconds.
Set it to `0` to disable background checks.

- Core pauses retries after an HTTP 401 authentication failure.
- Core pauses retries after an HTTP 403 access denial.
- For other failures, Core doubles the delay after each failed retry, up to
  32 times the check interval. The delay grows even if the failure message changes.

Core keeps the pause after restart for forwards it restores from the registry
with unchanged bindings.

Core resumes retries in these cases.

- The forward definition changes.
- A referenced credential binding changes.
- A manual refresh replaces the denial with a retryable failure.

Core logs consecutive identical retry failures at DEBUG. The logs include
their transport diagnostics.

## Stop Core

Send `SIGTERM` to stop Core. Pingora drains requests, then Core flushes registry
and audit persistence before exit. The default drain timeout is 10 seconds.
Use `--shutdown-timeout-secs` to change it. `SIGINT` requests Pingora's fast
shutdown path.
