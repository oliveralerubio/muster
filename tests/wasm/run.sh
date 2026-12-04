#!/usr/bin/env bash
# One command for the WebAssembly fidelity checks (tests/wasm/fidelity.mjs):
# builds the native CLI and the wasm package (the shipped variant: profile
# wasm-z, demo commands only), then compares them and runs TLC on the demo's
# revocation trace.
#
# Needs: cargo, the wasm32-unknown-unknown target, wasm-pack, node, git and
# Java 11+ (set JAVA if `java` is not on PATH). tla2tools.jar is downloaded
# once to ${XDG_CACHE_HOME:-~/.cache}/muster-tla/ unless TLA_JAR points at one.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
work=${MUSTER_WASM_WORK:-${XDG_CACHE_HOME:-$HOME/.cache}/muster-wasm-fidelity}
mkdir -p "$work"

java=${JAVA:-$(command -v java || true)}
[ -n "$java" ] || { echo "run.sh: Java not found; set JAVA=/path/to/java" >&2; exit 2; }
jar=${TLA_JAR:-${XDG_CACHE_HOME:-$HOME/.cache}/muster-tla/tla2tools.jar}
if [ ! -f "$jar" ]; then
  mkdir -p "$(dirname "$jar")"
  curl -fsSL -o "$jar.part" https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar
  mv "$jar.part" "$jar"
fi

cargo build --quiet --manifest-path "$root/Cargo.toml" --bin muster
native=${CARGO_TARGET_DIR:-$root/target}/debug/muster
(cd "$root/crates/muster-wasm" &&
  wasm-pack --quiet build --profile wasm-z --no-opt --target web --out-dir "$work/pkg" -- --no-default-features >/dev/null)

node "$root/tests/wasm/fidelity.mjs" --pkg "$work/pkg" --muster "$native" --tla-jar "$jar" --java "$java"
