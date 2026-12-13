#!/usr/bin/env bash
# The planner validates names and target triples before composing these lists.
set -euo pipefail
version=${GITHUB_REF_NAME#v}
builder=cargo
if [[ "$TARGET" == aarch64-unknown-linux-gnu ]]; then
  builder=cross
fi
mkdir -p dist
for name in $RUST_PACKAGES; do
  # Separate feature resolution for each binary, shared target directory.
  "$builder" build --locked --release --target "$TARGET" -p "$name"
  tar -czf "dist/$name-$version-$TARGET.tar.gz" -C "target/$TARGET/release" "$name"
done
for name in $DENO_PACKAGES; do
  (
    \cd "primitives/$name"
    extra=()
    if [[ "$name" == topology-viewer ]]; then
      extra=(--include static)
    fi
    deno compile --allow-env --allow-read --allow-write --allow-net \
      ${extra[@]+"${extra[@]}"} --target "$TARGET" --output "$name" main.ts
    tar -czf "../../dist/$name-$version-$TARGET.tar.gz" "$name"
  )
done
