#!/usr/bin/env bash
set -euxo pipefail
cd -- "$(dirname -- "$0")/.."

treefmt --ci

if [ "$(uname -s)" = "Linux" ]; then
  export HARBOR_BEVY_REQUIRE_DETRITUS_SERVER=1
fi

# Activate every Stock feature. These two features require the Veritasium
# Bevy patch, which is selected only by the separate Veritasium workspace.
stock_features=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c '
import json
import sys

workspace = json.load(sys.stdin)
fork_only = {"harbor-bevy/veritasium-observers", "harbor-bevy-core/veritasium-observers"}
features = {
    package["name"] + "/" + feature
    for package in workspace["packages"]
    for feature in package["features"]
}
print(",".join(sorted(features - fork_only)))
')

cargo test --locked --workspace --features "$stock_features"
cargo clippy --locked --workspace --all-targets --features "$stock_features" -- --deny warnings
cargo test --locked --workspace --no-default-features
cargo clippy --locked --workspace --all-targets --no-default-features -- --deny warnings

cargo test --locked --workspace --manifest-path veritasium/Cargo.toml --features harbor-bevy-net/webrtc
cargo clippy --locked --workspace --all-targets --manifest-path veritasium/Cargo.toml --features harbor-bevy-net/webrtc -- --deny warnings
