# CI and releases

See [Prerequisites](prerequisites.md) for the CI tools.

- `pr-build`: build, unit tests, formatting, Clippy, and container builds.
- `integration-tests`: run the Java Portal suite and Rust MCP check after the PR build, lint, and container jobs succeed.
- `main-build`: Linux x86_64 and ARM64 builds and container publication.
- `lychee-links`: Markdown links and formatting.
- `early-access`: manually publish four-platform archives and rolling prereleases.
- `release`: publish versioned archives and images from a version tag or manual run.

Container publication uses organization variables `CONTAINER_REGISTRY` and
`CONTAINER_GROUP`, plus `publish` environment secrets `QUAY_USERNAME` and `QUAY_PASSWORD`.
JReleaser signs release archives with `release` environment secrets `GPG_PUBLIC_KEY`, `GPG_PRIVATE_KEY`,
and `MAVEN_GPG_PASSPHRASE`, following Wanaku's release setup. GitHub releases use
the workflow's `GITHUB_TOKEN`.

For early access, supply the Cargo package version (`0.1.0-dev` initially).
For a stable release, first update the workspace version and `Cargo.lock` to the
release version. Push a matching version tag, such as `v0.1.0`, or supply the
version to the manual release workflow. Version validation runs before publication.

Dependabot checks Cargo dependencies and GitHub Actions weekly.

## Integration test workflow

The reusable `Integration Tests` workflow runs after the PR build, lint, and
container jobs succeed. It checks out `main` from `rhaf-portal-tests` and runs the
Java integration suite against the Core binary built from the PR's merge
revision. The job summary records the tests commit. The Java build also packages
the fixture for the Rust integration check. The workflow uploads
`portal-integration-evidence` and `runtime-integration-evidence`.
