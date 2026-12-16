# API contracts

The `rhaf-api` crate defines the RHAF lifecycle and product catalog contracts.
It uses Wanaku's `utoipa` pattern: Rust types derive `ToSchema`, and
`utoipa::path` declarations define the operations. The management wrapper
serves the schema and routes management requests.

See the [glossary](glossary.md) for Core terminology.

The management listener serves the RHAF schema at
`/api/rhaf/v1/openapi.json`. The upstream schema stays at `/openapi.json`.
Management responses use `Cache-Control: no-store`.

## Generate the schema

Build the workspace:

```bash
cargo build --workspace --locked
```

The contract crate build script generates `openapi.json` in Cargo's `OUT_DIR`.
The library exposes those bytes as `rhaf_api::OPENAPI_JSON`. The build script and
the exporter use the same Rust types and path declarations. Generation does not
start Core or contact an upstream server.

Update the committed snapshot after a contract change:

```bash
cargo openapi crates/rhaf-api/openapi.json
```

Check the snapshot without changing it:

```bash
cargo openapi --check crates/rhaf-api/openapi.json
```

PR and branch CI run the drift check. A mismatch fails the check. Both workflows
upload the checked snapshot as an artifact with the source commit in its name.
Consumers without Rust can use
[`crates/rhaf-api/openapi.json`](../crates/rhaf-api/openapi.json) from a specific
Core commit or tag. The schema version follows the workspace package version.

Use the same Core revision for operator, UI, and mock-server development.

## Operation status codes

The [committed OpenAPI snapshot](../crates/rhaf-api/openapi.json) defines these
responses and includes response examples.

| Operation | Method | Path | Success codes and conditions | Error codes and conditions |
| --- | --- | --- | --- | --- |
| Create | `POST` | `/api/rhaf/v1/forwards` | `201` — Core persists the registration and both namespace reservations.<br>`202` — Cleanup of a failed registration is pending. The base stays reserved. | `400` — The body is unreadable, the configuration is invalid, or it contains reserved labels.<br>`409` — The name or namespace base conflicts with an existing record.<br>`413` — The body is larger than 1 MiB.<br>`500` — Persistence, a lifecycle metadata write, or a tool-handler update fails, or the operation is interrupted. Completion is unconfirmed.<br>`504` — Persistence times out. Completion is unconfirmed. |
| Replace | `PUT` | `/api/rhaf/v1/forwards/{name}` | `200` — Core persists the replacement. | `400` — The path name, the body, or the replacement request is invalid.<br>`404` — Core confirms the registration is absent.<br>`409` — The immutable base differs or the lifecycle state conflicts with replacement.<br>`413` — The body is larger than 1 MiB.<br>`500` — Persistence, a lifecycle metadata write, or a tool-handler update fails, or the operation is interrupted.<br>`502` — Discovery fails. Core retains the previous registration.<br>`504` — Persistence times out. |
| List | `GET` | `/api/rhaf/v1/forwards` | `200` — Core returns the registrations. | `409` — Reservation metadata is inconsistent. |
| Read | `GET` | `/api/rhaf/v1/forwards/{name}` | `200` — Core returns the registration or a readable deletion completion record. | `400` — The path name is not valid UTF-8.<br>`404` — Core confirms the registration is absent.<br>`409` — Reservation metadata is inconsistent. |
| Delete | `DELETE` | `/api/rhaf/v1/forwards/{name}` | `200` — Core completes deletion and persists the result.<br>`202` — Cleanup or persistence acknowledgment is pending. The registration remains readable as `deleting`. | `400` — The path name is not valid UTF-8.<br>`404` — Core confirms the registration is absent.<br>`409` — There is an ownership or lifecycle conflict.<br>`500` — Persistence, a lifecycle metadata write, or a tool-handler update fails, or the operation is interrupted. Absence is unconfirmed.<br>`504` — Persistence times out. Absence is unconfirmed. |
| Catalog read | `GET` | `/api/rhaf/v1/catalog` | `200` — Core returns the catalog in the `loaded`, `absent`, or `invalid` state. | None |

Reservation metadata is inconsistent in each of these conditions:

- More than one namespace has a reservation marker for the forward.
- A namespace has an owner label but no valid registration identity or base.
- The conventional namespace is missing, is virtual, or has a different owner.
- The conventional namespace has an unknown lifecycle state.
- The forward labels do not match the reservation labels.
- The forward namespace is not the conventional namespace.
- The forward has lifecycle labels but no namespace has its reservation marker.

Core also returns these responses for RHAF paths:

- `404` — The path is not a known RHAF path.
- `405` — The method is not supported on a reserved RHAF path. The `Allow` header lists the supported methods.

Core reads the body of each `POST`, `PUT`, or `PATCH` request under `/api/`
before it resolves the route. A body error returns `400` or `413` before
the `404` or `405` check.

## Lifecycle behavior

See [Operation status codes](#operation-status-codes) for lifecycle responses.

Requests contain desired configuration. The name and namespace base are
immutable. Core derives `<base>-all` and `<base>-progressive` from the base.
Runtime state, derived namespace names, and internal lifecycle labels are not
request fields. Credential bindings contain configured binding identifiers.
They do not contain secret values.

Encode the forward name as one URL path segment when you use an item route.
Use a namespace base of 1 to 51 lowercase ASCII letters, digits, or hyphens.
Start and end the base with a letter or digit.

Responses use a `data`/`error` envelope. Successful responses contain data and a
null error. Error responses contain null data and a safe error string.
Availability can be true, false, or null. Null means that availability has not
been determined. Lifecycle state and availability are separate fields.

If discovery fails for a valid new forward, Core keeps the registration active
with availability set to false.

Lifecycle reads return managed reservations. A namespace-only reservation has
an empty address and null availability. An existing namespace conflicts with a
new reservation even when the namespace is empty.

A registration stays in `deleting` state until cleanup persistence is
acknowledged. The `deleted` state means durable completion. Before that
acknowledgment, neither GET nor list reports `deleted` or absence.
Core retains the reserved base until cleanup persistence is acknowledged.

If unrelated records or references prevent namespace removal, deletion stays
pending. Configured credential binding definitions remain in place.

Repeat DELETE to resume cleanup or confirm completion after a storage error.

### Registration identity decision

The public API exposes a read-only opaque `registrationId`. It stays stable
through replacement and changes after deletion followed by recreation.
It is not a configuration revision, authorization token, or conditional-write
precondition.

Consumers must not parse `registrationId` or read internal labels to obtain
an identity.

See the [registration identity decision record](decisions/registration-identity.md).

## Forward request and response examples

Replace `http://core.example.test:8080` with the URL of your management
listener. Use a reachable MCP endpoint in place of
`https://mcp.example.test/mcp`. The examples show an opaque sample
registration ID.

### Create a forward

Send the desired configuration to register `jolokia`.

```bash
curl --include --request POST http://core.example.test:8080/api/rhaf/v1/forwards \
  --json '{
  "name": "jolokia",
  "namespaceBase": "jolokia",
  "address": "https://mcp.example.test/mcp",
  "labels": {},
  "credentialBindings": {}
}'
```

HTTP `201`

```json
{
  "data": {
    "address": "https://mcp.example.test/mcp",
    "available": true,
    "conventionalNamespace": "jolokia-all",
    "credentialBindings": {},
    "labels": {},
    "message": null,
    "name": "jolokia",
    "namespaceBase": "jolokia",
    "progressiveNamespace": "jolokia-progressive",
    "registrationId": "registration-123",
    "state": "active"
  },
  "error": null
}
```

### Replace a forward

Use the item URL and send the complete desired configuration to reapply it.
Keep the name and namespace base the same. The registration ID stays the same.

```bash
curl --include --request PUT http://core.example.test:8080/api/rhaf/v1/forwards/jolokia \
  --json '{
  "name": "jolokia",
  "namespaceBase": "jolokia",
  "address": "https://mcp.example.test/mcp",
  "labels": {},
  "credentialBindings": {}
}'
```

HTTP `200`

```json
{
  "data": {
    "address": "https://mcp.example.test/mcp",
    "available": true,
    "conventionalNamespace": "jolokia-all",
    "credentialBindings": {},
    "labels": {},
    "message": null,
    "name": "jolokia",
    "namespaceBase": "jolokia",
    "progressiveNamespace": "jolokia-progressive",
    "registrationId": "registration-123",
    "state": "active"
  },
  "error": null
}
```

### Prepare the deletion fixture

Run the create and replace examples on a disposable Core instance. After
replacement succeeds, stop Core and wait for shutdown to finish. Set
`data_dir` to the directory you passed to Core with `--data-dir`.

Use `jq` to add an ownerless, non-WASM tool named `cleanup-blocker` to the
persisted `jolokia-all` namespace. Keep the forward and its reservations in
the snapshot.

```bash
jq '.tools += [{
  "name": "cleanup-blocker",
  "description": "Deletion fixture",
  "type": "mcp-forward",
  "uri": "https://mcp.example.test/mcp",
  "inputSchema": {},
  "namespace": "jolokia-all"
}]' "$data_dir/registry.json" > "$data_dir/registry-fixture.json" &&
  mv "$data_dir/registry-fixture.json" "$data_dir/registry.json"
```

Restart Core with the same data directory. Keep the MCP endpoint reachable.

### Start forward deletion

Send DELETE to remove the registration. The fixture tool blocks namespace
cleanup, so Core returns 202. The request has no body.
The OpenAPI example shows unknown availability. Core can retain the last known value.

```bash
curl --include --request DELETE http://core.example.test:8080/api/rhaf/v1/forwards/jolokia
```

HTTP `202`

```json
{
  "data": {
    "address": "https://mcp.example.test/mcp",
    "available": null,
    "conventionalNamespace": "jolokia-all",
    "credentialBindings": {},
    "labels": {},
    "message": null,
    "name": "jolokia",
    "namespaceBase": "jolokia",
    "progressiveNamespace": "jolokia-progressive",
    "registrationId": "registration-123",
    "state": "deleting"
  },
  "error": null
}
```

### Remove the blocking tool

Remove the fixture tool with the raw Wanaku management API. The request has
no body. Wait for HTTP 200 before you retry forward deletion.

```bash
curl --include --request DELETE 'http://core.example.test:8080/api/v1/tools/cleanup-blocker?namespace=jolokia-all'
```

### Complete forward deletion

Repeat DELETE after the raw tool removal succeeds. The request has no body.

```bash
curl --include --request DELETE http://core.example.test:8080/api/rhaf/v1/forwards/jolokia
```

HTTP `200`

```json
{
  "data": {
    "address": "https://mcp.example.test/mcp",
    "available": null,
    "conventionalNamespace": "jolokia-all",
    "credentialBindings": {},
    "labels": {},
    "message": null,
    "name": "jolokia",
    "namespaceBase": "jolokia",
    "progressiveNamespace": "jolokia-progressive",
    "registrationId": "registration-123",
    "state": "deleted"
  },
  "error": null
}
```

### Read a missing forward

Read the forward after deletion completes to see the error envelope. The request
has no body.
The example uses the published OpenAPI message. Core can return `forward registration not found`.

```bash
curl --include --request GET http://core.example.test:8080/api/rhaf/v1/forwards/jolokia
```

HTTP `404`

```json
{
  "data": null,
  "error": "Registration not found"
}
```

## Product catalog

See [Operation status codes](#operation-status-codes) for the catalog read response.
The response contains `data` and a null `error`.
The `data` object contains `status`, `products`, and `message`.
Core loads the configured catalog at startup.

| Status | Products | Message |
| --- | --- | --- |
| `loaded` | The configured product list | `null` |
| `absent` | Empty | `null` |
| `invalid` | Empty | A diagnostic without file contents or credentials |

Core returns `absent` if the catalog path is unset or the file is missing.
A read error or an invalid entry makes the complete catalog `invalid`.
Catalog reads do not register products, probe links, or report product
availability.

### Read a loaded catalog

Read the catalog after Core starts with a valid catalog that contains the
example product. The request has no body.
The documentation link uses a placeholder host.

```bash
curl --include --request GET http://core.example.test:8080/api/rhaf/v1/catalog
```

HTTP `200`

```json
{
  "data": {
    "message": null,
    "products": [
      {
        "displayName": "Jolokia",
        "id": "jolokia",
        "links": [
          {
            "label": "Documentation",
            "url": "https://jolokia.example.test/"
          }
        ]
      }
    ],
    "status": "loaded"
  },
  "error": null
}
```

### Read an absent catalog

Read the catalog after Core starts without a catalog path or with a path to a
missing file. The request has no body.

```bash
curl --include --request GET http://core.example.test:8080/api/rhaf/v1/catalog
```

HTTP `200`

```json
{
  "data": {
    "message": null,
    "products": [],
    "status": "absent"
  },
  "error": null
}
```

### Read an invalid catalog

Read the catalog after Core starts with a catalog file that fails validation.
The request has no body.

```bash
curl --include --request GET http://core.example.test:8080/api/rhaf/v1/catalog
```

HTTP `200`

```json
{
  "data": {
    "message": "Catalog validation failed",
    "products": [],
    "status": "invalid"
  },
  "error": null
}
```

## Raw Wanaku management APIs

The UI uses the raw forward routes `/api/v1/forwards` and
`/api/v1/forwards/{name}`.

Keep the upstream schema separate from the RHAF schema when consuming the raw
APIs. Use the Wanaku revision pinned in [`Cargo.toml`](../Cargo.toml). At that
revision, see `server/src/openapi.rs` for the schema source and
`ui/admin/openapi.json` for the consumer snapshot.

The upstream specification also describes operations that Core can restrict or
disable. It does not establish permission to bypass the RHAF lifecycle for
managed records. Core protects reservation metadata on the raw forward and
namespace routes. Bootstrap also preserves reserved ownership metadata.
Core returns a Conflict response for raw writes that affect an RHAF-managed
namespace, including tool, resource, and prompt mutations. Reads and writes to unmanaged
namespaces continue to use Wanaku. The `/api/v1/tool-handlers` collection update
replaces the complete set of handler [bindings](glossary.md). It conflicts if the
update would change managed bindings.

During deletion, use raw DELETE to remove a blocking non-WASM tool, resource,
or prompt with no forward owner.

### Credential binding routes

Wanaku serves [credential binding](glossary.md) definitions on these raw routes.
Responses contain non-secret metadata only.

| Method | Path | Status codes |
| --- | --- | --- |
| `GET` | `/api/v1/bindings` | `200` |
| `GET` | `/api/v1/bindings/{id}` | `200`, `404` |
| `POST` | `/api/v1/bindings` | `201`, `400`, `409`, `413`, `503` |
| `PUT` | `/api/v1/bindings/{id}` | `200`, `400`, `404`, `409`, `413`, `503` |
| `DELETE` | `/api/v1/bindings/{id}` | `200`, `404`, `503` |

For each status condition, see the upstream schema source named above.
Core reads the request body before Wanaku. Core returns the `413` response and
the `400` response for an unreadable body. The conditions and the 1 MiB limit
are the same as upstream.

Core passes these routes to Wanaku without a lifecycle check. A raw client can
change or delete a credential binding that a managed forward references. Core
does not return a Conflict response in this case. After a deletion, the forward
reference stays in place. Discovery and invocation that use the reference fail.
They do not continue without credentials.

## Implementation requirements

Core must enforce schema constraints before it changes state. Core must
validate string patterns, URL rules, and catalog ID uniqueness in addition to
Serde deserialization.

Core must reserve the forward name and both derived namespaces before
discovery. To let Core detect the reservation before publication and retain it
during cleanup, Wanaku must persist ownership and lifecycle state as internal
namespace labels. Wanaku must record the same forward name, base, and
registration identity on both namespaces. Wanaku must include that base and
identity on the forward when it publishes the discovery result.

Core must check ownership again before reconnect publishes a discovery result.
Wanaku must confirm that the registration and its bindings remain current
through discovery before publishing the result.

Core must persist the deletion marker before it removes the forward and its
discovered capabilities. Core must remove the conventional namespace last.
