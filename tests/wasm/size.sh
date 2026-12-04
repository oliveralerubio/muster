#!/usr/bin/env bash
# Builds crates/muster-wasm once per size variant and prints the .wasm size
# raw, after `wasm-opt -Oz` and after `brotli -q 11`.
# Usage: tests/wasm/size.sh [out-dir]   (needs wasm-pack, wasm-opt, brotli)
# Each variant's package lands in <out-dir>/<variant>/ (wasm-opt'd in place).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
out=${1:-${TMPDIR:-/tmp}/muster-wasm-size}
mkdir -p "$out"

size() { stat -c %s "$1"; }
printf '%-12s %12s %12s %12s\n' variant raw wasm-opt-Oz brotli-q11
# variant = profile[+demo]; "+demo" builds without the `all-commands` feature.
for variant in release wasm-s wasm-z wasm-z+demo; do
  pkg="$out/$variant"
  rm -rf "$pkg"
  profile=${variant%+demo}
  if [ "$profile" = release ]; then flag=(--release); else flag=(--profile "$profile"); fi
  features=()
  [ "$variant" != "$profile" ] && features=(--no-default-features)
  (cd "$root/crates/muster-wasm" && wasm-pack --quiet build "${flag[@]}" --no-opt --target web --out-dir "$pkg" -- "${features[@]}" >/dev/null)
  wasm="$pkg/muster_wasm_bg.wasm"
  raw=$(size "$wasm")
  wasm-opt -Oz --strip-debug --strip-producers --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-mutable-globals --enable-reference-types --enable-multivalue \
    "$wasm" -o "$wasm.opt"
  mv "$wasm.opt" "$wasm"
  opt=$(size "$wasm")
  brotli -q 11 -f -o "$wasm.br" "$wasm"
  br=$(size "$wasm.br")
  rm "$wasm.br"
  printf '%-12s %12s %12s %12s\n' "$variant" "$raw" "$opt" "$br"
done
