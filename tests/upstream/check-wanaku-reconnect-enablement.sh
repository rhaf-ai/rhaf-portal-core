#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../.."
repo=$PWD
package=$(cargo pkgid --locked wanaku-infra)
source=${package%%#*}
url=${source%%\?rev=*}
revision=${source##*\?rev=}
if [[ $url != git+https://* || ! $revision =~ ^[a-f0-9]{40}$ ]]; then
    echo "Expected Wanaku to use a full Git revision in Cargo.toml" >&2
    exit 1
fi

wanaku=$(mktemp -d)
trap 'rm -rf -- "$wanaku"' EXIT
git -C "$wanaku" init --quiet
git -C "$wanaku" fetch --quiet --depth=1 "${url#git+}" "$revision"
git -C "$wanaku" archive FETCH_HEAD | tar -x -C "$wanaku"
git -C "$wanaku" apply "$repo/tests/upstream/wanaku-reconnect-enablement.patch"

target="$repo/target/wanaku-publication"
# Fresh source paths can share Cargo fingerprints in the same target directory.
cargo clean --locked --manifest-path "$wanaku/Cargo.toml" --target-dir "$target" -p wanaku-infra -p wanaku-types
cargo test --locked --manifest-path "$wanaku/Cargo.toml" --target-dir "$target" \
    -p wanaku-infra --lib registry::tests::reconnect_publication_preserves_tool_enablement_under_contention -- --exact
