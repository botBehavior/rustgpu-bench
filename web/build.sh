#!/usr/bin/env bash
# Build the web demo: wasm CPU arm + WGSL GPU arm into web/.
# Linux/macOS twin of build.ps1. Serve with:  python -m http.server -d web 8123
set -euo pipefail
web_dir="$(cd "$(dirname "$0")" && pwd)"
root="$(dirname "$web_dir")"

# 1. CPU arm: shared kernel -> wasm32 (raw C ABI, no bindgen)
cargo build -p runner-web --target wasm32-unknown-unknown --release --manifest-path "$root/Cargo.toml"
cp "$root/target/wasm32-unknown-unknown/release/runner_web.wasm" "$web_dir/runner_web.wasm"

# 2. GPU arm: shared kernel -> WGSL. With the spirv-unknown-naga-wgsl target,
#    cargo-gpu 0.11 runs the naga conversion itself and writes gpu_shaders.wgsl.
cargo gpu build --shader-crate "$root/shaders" --output-dir "$root/shaders/wgsl" \
    --target spirv-unknown-naga-wgsl --auto-install-rust-toolchain
cp "$root/shaders/wgsl/gpu_shaders.wgsl" "$web_dir/kernels.wgsl"

echo "web build done -> $web_dir"
