# Prerequisites

Install the requirements for the task you want to run. Run the Rust setup
commands from the repository root. The package names below are for
Debian/Ubuntu and Fedora/RHEL unless the table specifies another platform.

| Requirement | Version | Task | Installation |
| --- | --- | --- | --- |
| Rust and Cargo | 1.96.0 | Build, run from source, workspace tests, container build tasks, WASM, integration tests | Install [rustup](https://rustup.rs/). Run `rustup toolchain install 1.96.0 --profile minimal`. The repository selects this toolchain in [rust-toolchain.toml](../rust-toolchain.toml). |
| rustfmt and Clippy | From the Rust 1.96.0 toolchain | Build checks | Run `rustup component add rustfmt clippy`. The toolchain file selects both components. |
| Host linker for Rust | System version | Native Rust builds, including the Cargo container task launcher and WASM precompiler | Install `gcc` and `libc6-dev` on Debian/Ubuntu or `gcc` and `glibc-devel` on Fedora/RHEL for the default `cc` linker driver and system libraries. On macOS, run `xcode-select --install`. |
| C/C++ compiler | System version | Native Core build | Install `build-essential` on Debian/Ubuntu or `gcc` and `gcc-c++` on Fedora/RHEL. On macOS, use the Xcode Command Line Tools. |
| CMake | System version | Native Core build | Install `cmake` with your package manager. |
| Make | System version | Native Core build | Install `make` with your package manager. On macOS, use the Xcode Command Line Tools. |
| pkg-config | System version | Native Core build | Install `pkg-config` on Debian/Ubuntu or `pkgconf-pkg-config` on Fedora/RHEL. On macOS, install `pkgconf` with Homebrew. |
| Git | System version | Build, integration tests | Install `git` with your package manager. On macOS, use the Xcode Command Line Tools. |
| OpenSSL development libraries | System version | Native Core build | Install `libssl-dev` on Debian/Ubuntu or `openssl-devel` on Fedora/RHEL. On macOS, install `openssl@3` with Homebrew. |
| OpenSSL runtime libraries | Version linked by the binary | Run a native binary that links to shared OpenSSL libraries | Install the runtime package for that version, such as `libssl3` or `libssl3t64` on Debian/Ubuntu or `openssl-libs` on Fedora/RHEL. On macOS, install the matching OpenSSL formula with Homebrew. |
| CA certificates | System trust store | Run with HTTPS upstreams | Install `ca-certificates` on Linux or use the macOS system trust store. |
| Docker Engine | With BuildKit support for cache mounts | Container build and run | Install [Docker Engine and the Buildx plugin](https://docs.docker.com/engine/install/). Start the Docker daemon. |
| Podman | With support for cache mounts and the manifest subcommands | Container build and run as an alternative to Docker, manifest publication | Follow the [Podman installation instructions](https://podman.io/docs/installation). |
| `wasm32-wasip2` Rust target | For Rust 1.96.0 | Native Core and standalone WASM builds | Run `rustup target add wasm32-wasip2`. |
| JDK (`java`) | 21 or later (CI uses Temurin 21) | Integration tests with the external fixture | Install a [Temurin JDK](https://adoptium.net/installation/) or an equivalent JDK. Add its `bin` directory to `PATH`. |
| Maven | 3.9 or later | Integration tests with the external fixture | Follow the [Apache Maven installation instructions](https://maven.apache.org/install.html). |
| `keytool` | From the fixture JDK | HTTPS integration test with the external fixture | Install the JDK above. Use the `keytool` from its `bin` directory. |
| POSIX shell (`sh`) and standard utilities (`cat`, `mkdir`, `install`, `chmod`, `chown`) | System versions | Workspace tests (`sh`), progressive tools example | Use the shell and utilities included with Linux or macOS. On minimal Linux systems, install `coreutils` for the utilities. |
| `sudo` | System version | Progressive tools example with rootful Docker | Install `sudo` with your Linux package manager if necessary. |
| curl | 7.76.0 or later for `--fail-with-body` | Run the progressive tools example | Install `curl` with your package manager. |
| JReleaser | 1.26.0 | Publish releases in CI | The release and early-access workflows install it through the JReleaser action. |
| jq | CI runner version | Validate release versions in CI | Use the copy included on the CI runner. |
| Bash | CI runner version | Run release and early-access scripts in CI | Use the copy included on the CI runner. |
| `tar` and `gzip` | CI runner versions | Package release archives in CI | Use the copies included on the CI runner. |
| `cp` and `rm` | CI runner versions | Stage release files and remove the staging directory in CI | Use the copies included on the CI runner. |
| Lychee | 0.24.2 | Check links in CI | The link workflow installs it through `lychee-action` v2.9.0. |
| `markdownlint-cli2` | 0.24.2 | Lint Markdown in CI | The link workflow runs the copy bundled with `markdownlint-cli2-action` v25.1.0. |

The native Core build requirements also apply when `cargo run` or
`cargo test` builds Core, and when you precompile the WASM component.
Cargo links the container task launcher on the host. The
[Containerfile](../Containerfile) installs the C/C++ compilers and other native
Core build requirements in its UBI 10.1 builder. It installs the OpenSSL
runtime libraries in UBI 10.1 Minimal.
