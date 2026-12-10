# Progressive tools

## Build the progressive tool component

Native builds embed the portable component in the Core executable. To build
and verify a standalone copy for development, install the WASM requirements
in [Prerequisites](prerequisites.md). Run the build and precompile commands.

```bash
cargo build --locked --release --target wasm32-wasip2 -p rhaf-progressive
cargo precompile-progressive target/wasm32-wasip2/release/rhaf_progressive.wasm
```

The build writes `target/wasm32-wasip2/release/rhaf_progressive.wasm`.
The precompile command writes `rhaf_progressive.cwasm` next to the portable
component. It verifies that the pinned Wasmtime engine can deserialize the
compiled component. The PR build uploads both artifacts. The native artifact
depends on the build host's platform, CPU features, and engine configuration.
Use the portable `.wasm` with the pinned Wanaku handler loader. The guest uses Wanaku's
`wanaku:tool-handler@1.0.0` interface from the pinned Wanaku revision.

- `search` matches literal, case-insensitive substrings in original names and
  descriptions. It sorts by original name, then applies the offset and limit.
  Omit the query to match all enabled tools in the conventional namespace.
  The offset defaults to zero. The guest rejects limits outside the schema.
  Whole numbers can use integer, decimal, or exponent notation.
  The result includes `tools`, `total`, `limit`, `offset`, and `hasMore`.
- `describe` accepts an exact, case-sensitive original `name` and returns the
  complete definition supplied by the host.
- `invoke` accepts the exact original `name` and an `arguments` object. The
  guest sends one call through the host and returns its complete MCP result
  or host error.

The guest places search and describe results in MCP `structuredContent`.

## Attach the progressive tools

### Start Core

Start Core with a writable data directory. Set `search.max_results` in RHAF
configuration to change the maximum result count. See
[Configuration](configuration.md).

### Register the forward and handlers

Register a forward through the authenticated management interface. Replace the
address in this example with the address of the MCP server as seen by Core.

```bash
management=http://127.0.0.1:8080
curl --fail-with-body "$management/api/rhaf/v1/forwards" \
  -H 'Content-Type: application/json' \
  -d '{"name":"example-source","namespaceBase":"example","address":"https://mcp.example.com/mcp"}'
curl --fail-with-body "$management/api/v1/namespaces" \
  -H 'Content-Type: application/json' \
  -d '{"name":"example","members":["example-all","example-progressive"]}'
```

Core creates the concrete namespaces `example-all` and
`example-progressive`. It installs `search`, `describe`, and `invoke` from
the bundled component. The registration ID owns all three bindings through
refresh, replacement, and restart. Core repairs missing bindings during
publication and startup. Remove the virtual namespace that references the
pair before deleting the registration. Core removes the managed bindings
during deletion.

Use `GET /api/v1/tool-handlers` to inspect the active handler definitions.
If you use `PUT /api/v1/tool-handlers` to update independent handlers,
include all managed definitions unchanged. Core saves independent definitions
in `tool-handlers.json` in the data directory. Keep independent component
files at their registered paths across restarts.

Point MCP clients to `http://127.0.0.1:8081/virtual-ns/example/mcp`. The virtual
namespace exposes both members, subject to their configured policies. `search`
reads its own definition to get the same maximum as its input schema.

The host allows a handler to access a namespace only when both the handler's
grants and the MCP request scope include it. A request to the concrete
progressive endpoint has scope only for `example-progressive`. Use the virtual
endpoint with both namespaces as members so the handler can access tools in
`example-all`.

List the tools to check for `example-progressive/search`,
`example-progressive/describe`, and `example-progressive/invoke`. Call
`search` to check the structured response.

```bash
endpoint=http://127.0.0.1:8081/virtual-ns/example/mcp
curl --fail-with-body "$endpoint" -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
curl --fail-with-body "$endpoint" -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"example-progressive/search","arguments":{}}}'
```

Target calls use the same validation, governance, audit, and credential broker
as direct MCP calls. The guest receives typed arguments and MCP results.
Credentials stay in the host. Wanaku limits guest fuel, memory, execution time,
concurrent execution, and nested calls. See the [Wanaku handler contract](https://github.com/wanaku-ai/wanaku/blob/986a171823bf9106bb1273974d91f170fce6c622/docs/extend/wasm-tool-handlers.md).
