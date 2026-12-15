#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
export PATH="$PWD/.data/node22/bin:$HOME/.cargo/bin:$PATH"
case "${1:-dev}" in
  build)
    node rust/ui/build.mjs
    exec cargo build --release --locked
    ;;
  package)
    sh scripts/native.sh build
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    platform=$(uname -s | tr '[:upper:]' '[:lower:]')
    if [ "$platform" = darwin ]; then platform=macos; fi
    archive="$PWD/target/omniroute-$platform-$(uname -m).tar.gz"
    cp target/release/omniroute LICENSE rust/README.md rust/routes.csv rust/methods.csv rust/server-omissions.csv rust/example.json "$stage/"
    cp -R target/dashboard "$stage/"
    COPYFILE_DISABLE=1 tar -C "$stage" -czf "$archive" omniroute dashboard LICENSE README.md routes.csv methods.csv server-omissions.csv example.json
    node rust/tests/portable.mjs "$archive"
    node --input-type=module -e '
      import {createHash} from "node:crypto";
      import {readFileSync,writeFileSync} from "node:fs";
      import {basename} from "node:path";
      const path = process.argv[1];
      const sum = createHash("sha256").update(readFileSync(path)).digest("hex");
      writeFileSync(path + ".sha256", sum + "  " + basename(path) + "\n");
    ' "$archive"
    echo "$archive"
    ;;
  test)
    # Keep repeated matrix runs bounded on developer machines. Explicit Cargo settings win.
    export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
    cargo test --locked
    cargo build --locked
    node --import tsx scripts/build/rust-public-catalog.mjs --check
    node --import tsx rust/openapi.mjs --check
    node --import tsx rust/media-metadata.mjs --check
    node --import tsx rust/default-models.mjs --check
    node --import tsx/esm rust/model-lists.mjs --check
    node --import tsx/esm rust/mcp-catalog.mjs --check
    node --import tsx/esm rust/editor-catalog.mjs --check
    node --import tsx/esm rust/dashboard-schemas.mjs --check
    node --import tsx/esm rust/panel-catalog.mjs --check
    node --import tsx/esm rust/tests/quota-schema.mjs --check
    node --import tsx/esm rust/key-templates.mjs --check
    node --import tsx/esm rust/combo-contract.mjs --check
    node --import tsx/esm rust/combo-catalog.mjs --check
    node --import tsx/esm rust/reasoning.mjs --check
    node --import tsx/esm rust/badges.mjs --check
    node --import tsx/esm rust/log-export.mjs --check
    node --import tsx/esm rust/catalog.mjs --check
    cargo build --locked --example routes
    node rust/compression.mjs --check
    node rust/radar.mjs --check
    node rust/database.mjs --check
    node --import tsx/esm rust/flags.mjs --check
    node --import tsx/esm rust/free-models.mjs --check
    node --import tsx/esm rust/intelligence.mjs --check
    node --import tsx/esm rust/a2a.mjs --check
    node --import tsx/esm rust/skill-files.mjs --check
    node --import tsx/esm rust/settings-defaults.mjs --check
    node rust/inventory.mjs --check
    node rust/tests/methods.mjs --check --server-edition
    node --import tsx/esm rust/relay.mjs --check
    node tests/integration/rust-continuation.mjs remaining
    node tests/integration/rust-continuation.mjs stage
    node tests/integration/rust-continuation.mjs batch
    node tests/integration/rust-continuation.mjs
    node tests/integration/rust-expansion.mjs
    node tests/integration/rust-relay.mjs
    node tests/integration/rust-dashboard-auth.mjs
    node tests/integration/rust-cloud-agents.mjs
    node tests/integration/rust-sqlite-contention.mjs
    node rust/tests/console.mjs
    node tests/integration/rust-rtk.mjs
    node rust/tests/ccr-restart.mjs
    node rust/tests/policies.mjs
    node rust/tests/policies.mjs --combos
    node rust/tests/job-worker.mjs
    exec node rust/tests/dashboard.mjs --native
    ;;
  dev)
    node rust/ui/build.mjs
    cargo build --locked
    exec target/debug/omniroute --server
    ;;
  *) echo 'Usage: native.sh [build|package|test|dev]' >&2; exit 2 ;;
esac
