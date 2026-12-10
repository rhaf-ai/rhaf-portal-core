# Glossary

| Term | Definition | Details |
| --- | --- | --- |
| Forward | A named upstream MCP endpoint configuration that Core uses for capability discovery and request routing. | [Lifecycle behavior](api-contracts.md#lifecycle-behavior) |
| Handler | WebAssembly component code that implements a tool through Wanaku's tool-handler interface. | [Build the progressive tool component](progressive-tools.md#build-the-progressive-tool-component) |
| Binding | A configuration that exposes a handler as a named tool in a concrete namespace. It specifies the component and access grants. | [Register the forward and handlers](progressive-tools.md#register-the-forward-and-handlers) |
| Conventional namespace | The concrete namespace named `<base>-all` that holds capabilities discovered through a managed forward. | [Register the forward and handlers](progressive-tools.md#register-the-forward-and-handlers) |
| Progressive namespace | The concrete namespace named `<base>-progressive` that holds the managed progressive tools `search`, `describe`, and `invoke`. | [Attach the progressive tools](progressive-tools.md#attach-the-progressive-tools) |
| Virtual namespace | A namespace that combines the inventories of its concrete members. Tool names include the source namespace. | [Combine namespaces](configuration.md#combine-namespaces) |
| Concrete namespace | A namespace that holds capabilities directly and can be a member of a virtual namespace. | [Combine namespaces](configuration.md#combine-namespaces) |
| Managed registration | A reservation that Core tracks through the RHAF lifecycle and that owns a forward name and both derived namespaces. | [Lifecycle behavior](api-contracts.md#lifecycle-behavior) |
| `registrationId` | The opaque, read-only identity of a managed registration. It stays stable through replacement and changes after deletion and recreation. | [Registration identity decision](api-contracts.md#registration-identity-decision) |

A [credential binding](api-contracts.md#lifecycle-behavior) is a separate
configuration that a forward references by identifier for discovery or invocation.
