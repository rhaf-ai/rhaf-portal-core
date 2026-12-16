# Configuration

The [Wanaku bootstrap example](examples/wanaku.yaml) documents the fields,
defaults, and requirements for each supported section. The
[RHAF settings example](examples/rhaf.yaml) loads a sample
[product catalog](examples/catalog.yaml). The examples start with the
embedded audit baseline and require no upstream services.

## Override Wanaku settings

Pass `--wanaku-config PATH` to override the embedded Wanaku settings. Core
merges mapping fields and replaces scalar and list values. Omitted fields
keep their baseline values. The file must contain supported Wanaku keys.
Upstream `WANAKU_AUDIT_*` environment controls also apply.

See [Governance and audit](operations.md#governance-and-audit) for the embedded baseline.

## Set RHAF options

Pass `--rhaf-config PATH` to load RHAF settings from a separate YAML file:

```yaml
search:
  max_results: 50
```

`search.max_results` must be a positive 64-bit unsigned integer. The default
is `50`. The progressive search schema uses this value as its maximum.
The default page size is the smaller of `10` and this value.
Core rejects unsupported RHAF keys. Do not put RHAF keys in the Wanaku file.

## Serve a product catalog

Set `catalog.path` in the RHAF settings file to serve a product catalog.
Use an absolute path or a path relative to the RHAF settings file.

```yaml
catalog:
  path: products.yaml
```

Create `products.yaml` with a `products` list.

```yaml
products:
  - id: documentation
    displayName: Documentation
    links:
      - label: User guide
        url: https://example.org/guide
```

Give each product a unique ID and a display name. Links are optional.
Give each link a label and an absolute HTTP or HTTPS URL without credentials.
Restart Core to load changes. Read the catalog at `GET /api/rhaf/v1/catalog`.
Core continues to serve MCP and registration requests if the catalog is absent
or invalid.

## Start Core with both configuration files

Run these commands from the Core repository root. Start a single instance of
Core for each data directory. Both listeners bind to loopback by default.

```bash
cargo run --locked -- \
  --wanaku-config docs/examples/wanaku.yaml \
  --rhaf-config docs/examples/rhaf.yaml \
  --data-dir ./data/examples
```

To start an installed binary, use the same flags:

```bash
rhaf-portal-core \
  --wanaku-config docs/examples/wanaku.yaml \
  --rhaf-config docs/examples/rhaf.yaml \
  --data-dir ./data/examples \
  --management-listen 127.0.0.1:8080 \
  --mcp-listen 127.0.0.1:8081
```

To start a container, set `CORE_IMAGE` to an image built from this checkout.
This Podman example serves the two ports on host loopback and keeps state in a
named volume.

```bash
podman run --rm \
  -p 127.0.0.1:8080:8080 -p 127.0.0.1:8081:8081 \
  -v "$PWD/docs/examples:/config:ro,Z" \
  -v rhaf-core-example-data:/var/lib/rhaf-portal:U \
  "$CORE_IMAGE" \
  --wanaku-config /config/wanaku.yaml \
  --rhaf-config /config/rhaf.yaml \
  --data-dir /var/lib/rhaf-portal \
  --management-listen 0.0.0.0:8080 \
  --mcp-listen 0.0.0.0:8081
```

Check that Core loaded the sample catalog:

```bash
curl -fsS http://127.0.0.1:8080/api/rhaf/v1/catalog
```

To enable the authenticated forward example, enable the `namespaces`,
`forwards`, and `bindings` entries. Set the forward address and binding origin
to your HTTPS upstream. Export `EXAMPLE_MCP_TOKEN` from your secret source
before starting Core. For Podman, also add `--env EXAMPLE_MCP_TOKEN` before the
image argument. See [Security](operations.md#security) for credential behavior.

## Combine namespaces

To combine concrete namespaces, add a virtual namespace to the bootstrap file:

```yaml
namespaces:
  - name: backend
  - name: portal
    members: [backend]
```

Register forwards in `backend`. Use
`http://127.0.0.1:8081/virtual-ns/portal/mcp` to access the combined inventory.
Tool names include the concrete namespace, for example `backend/read_state`.
Virtual namespace members must be concrete namespaces. Registry persistence
retains namespace definitions and memberships after a restart.
