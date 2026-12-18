# One Rust function, four targets

![GPU render of the test scene](assets/render-gpu.png)
*This image was rendered by `gpu_shared::render_pixel` running as a Vulkan compute shader.
The same function, byte-for-byte the same source, renders it on your CPU, in WASM, and on
WebGPU in a browser.*

**Live demo: https://botbehavior.github.io/rustgpu-bench/** · Upstream discussion:
[Rust-GPU/rust-gpu#614](https://github.com/Rust-GPU/rust-gpu/discussions/614)

A path tracer written once, in ordinary Rust, running verified on:

| target | how | time (800×450, same scene) |
|---|---|---|
| Native GPU | [rust-gpu](https://github.com/Rust-GPU/rust-gpu) → SPIR-V → Vulkan (wgpu) | **0.87 ms** @ 32 spp |
| Browser GPU | rust-gpu → SPIR-V → naga → WGSL → WebGPU | **3.6 ms/frame** steady-state @ 8 spp (197 ms first frame incl. compile)¹ |
| Native CPU | stable rustc + rayon, 16 threads | 178 ms @ 32 spp |
| Browser CPU | wasm32, raw C ABI, 36 KB module, no bindgen | ~1.1 s @ 8 spp, 1 thread¹ |

¹ Browser rows are from the June 2026 run (rust-gpu 0.10, Windows) and have not been
re-measured on the current toolchain.

No shader language was written for the demo. The kernel (`shared/src/lib.rs`) is
`no_std`-compatible Rust; every target compiles that same source.

This repo also contains, as far as we know, the **first published benchmark of
rust-gpu-emitted SPIR-V against hand-written WGSL** — same algorithms, same workgroup
sizes, same buffers, correctness-gated, timestamp-queried, independently cross-checked.

## Benchmark results (RTX 5070 Ti, Linux, medians of 30)

2026-12-17 · rust-gpu 0.11.0 · wgpu/naga 31.0.1 · NVIDIA 620.85.02. The June 2026 numbers
(rust-gpu 0.10, wgpu 29, Windows) are kept in [RESULTS.md](RESULTS.md).

| workload | rust-gpu (passthrough) | rust-gpu→naga | hand-WGSL | hand-WGSL, runtime checks off |
|---|---|---|---|---|
| collatz, 1M elements | 0.177 ms | 0.310 ms | 0.175 ms | 0.174 ms |
| matmul, 1024³ | 1.392 ms | 1.608 ms | 1.360 ms | 0.627 ms |
| matmul, `get_unchecked` | 0.627 ms | 1.456 ms | — | — |
| path tracer, 800×450 @ 32 spp | 0.872 ms | 1.037 ms | **0.366 ms** | 0.350 ms |
| path tracer, restructured (`render_deferred`) | 0.550 ms | 0.658 ms | — | — |

Summary: collatz and matmul are at parity. Checked rust-gpu matmul is within 2.5% of
hand-WGSL, and `get_unchecked` rust-gpu equals hand-WGSL with runtime checks off. The path
tracer is **2.4× behind** at this size and **2.0× behind** at full occupancy
(`bench -- --saturate`, 1280×720 up to 512 spp). The June write-up attributed the gap to
codegen shape; see [ANALYSIS.md](ANALYSIS.md). Keeping only `(closest_t, closest_i)` live in
the sphere loop (`render_deferred`, bit-identical output on CPU) makes the same tracer 37%
faster and narrows the gap to 1.5×. Full data: `bench-results.json`.

## Layout

```
shared/        the kernels — plain Rust, unit-tested on CPU, compiled to every target
shaders/       #[spirv(...)] entry points (thin wrappers over shared::)
shaders-wgsl/  hand-written WGSL twins — the benchmark comparison arm only
runner-cpu/    rayon reference renderer (the correctness oracle)
runner-native/ wgpu host: GPU-vs-CPU verification (passthrough and naga paths)
runner-web/    wasm32 CPU arm (raw C ABI, no wasm-bindgen)
gpu-host/      host helpers for the wgpu runners: passthrough loading, adapter selection
tools/         spirv-stats (per-entry opcode/CFG counts, `--json`), ash-bench (raw-Vulkan
               timing + driver register counts), gallery-render, diff-fuzz, ppm2png
bench/         the benchmark harness (timestamp queries + wall-clock cross-check)
web/           the browser demo page (WebGPU + WASM toggle)
```

## Reproduce

Prerequisites: Rust (stable), a Vulkan-capable GPU, Python (to serve the demo).

```sh
cargo install --locked cargo-gpu@0.11.0

# compile the shaders (first run installs the pinned nightly + builds the backend)
cargo gpu build --shader-crate shaders --output-dir shaders/spv --auto-install-rust-toolchain

cargo test -p gpu-shared              # CPU truth
cargo run -p runner-cpu --release     # reference render -> out-cpu.ppm
cargo run -p runner-native --release  # GPU-vs-CPU verify (add -- --naga for the naga path)
cargo run -p bench --bin bench --release   # benchmark -> bench-results.json

# web demo (web\build.ps1 on Windows)
rustup target add wasm32-unknown-unknown
web/build.sh
python -m http.server 8123 -d web     # open http://localhost:8123
```

On a machine with more than one GPU, pin the adapter: `WGPU_ADAPTER_NAME=<substring>` or
`WGPU_ADAPTER_INDEX=<n>` (needed to choose between two identical cards). The candidate list
is printed with PCI bus ids. Benchmark on an otherwise idle GPU.

## Also in this repo

- **The Physarum sim** — [live](https://botbehavior.github.io/rustgpu-bench/sim.html):
  up to 1M agents, kernels in `shared/src/physarum.rs`, GPU-vs-CPU verified
  (single-agent trajectories bit-identical; see `runner-native -- --sim`).
- **`gpu-shader-lib`** (`shaderlib/`) — shader math as an ordinary tested crate: SDFs,
  noise/FBM, color/tonemapping, plus the gallery shaders. 15 unit tests on CPU; the same
  code is what runs on the GPU. This is the DX story WGSL can't tell: your shader math
  has rustdoc, `cargo test`, and a borrow checker.
- **The Rust Shadertoy gallery** — [live](https://botbehavior.github.io/rustgpu-bench/gallery.html):
  four launch shaders (plasma, **the amoeba**, clouds, mandelbrot) rendering live on
  WebGPU next to their verbatim Rust source. Every entry is pixel-gated against its CPU
  oracle by `tools/gallery-render` (mean diff < 1e-3, typically ~1e-7).

## Pinned versions

rust-gpu/spirv-std/cargo-gpu `0.11.0` (its pinned nightly is used for the shader crate only;
everything else builds on stable) · wgpu/naga `31.0.1` · glam `0.34`. Benchmarked on
CachyOS Linux, NVIDIA driver 620.85.02.

## Gotchas we hit (so you don't)

1. **Capturing closures in shader code.** A capturing closure can be lowered to a struct
   that holds pointers (to locals, or a captured slice's buffer), which logical SPIR-V forbids
   ([rust-gpu#110](https://github.com/Rust-GPU/rust-gpu/issues/110)). Depending on the
   shape, the build either fails ("is not a logical pointer") or succeeds with a module
   that current tools reject: SPIRV-Tools 2026.4 `spirv-val` ("may not have a logical
   pointer operand") and naga. rust-gpu's built-in validator is SPIRV-Tools 2025.3, which
   predates that check. Both 0.10.0-alpha.1 and 0.11.0 behave this way. Use a plain
   function (see `mycelium::sense`).
2. **wgpu 31 passthrough needs `entry_points`.** The names you list are the only ones a
   pipeline may use. `gpu-host::passthrough::create` reads them from the module's
   `OpEntryPoint`s.
3. **`VulkanMemoryModel` with passthrough.** rust-gpu 0.11 modules declare
   `OpCapability VulkanMemoryModel`, but wgpu-hal 31 only enables the `vulkanMemoryModel`
   device feature when experimental cooperative matrix is requested. NVIDIA runs these
   modules correctly; under the validation layer, expect a VUID. Not yet checked with
   the layer here.
4. **No `checked_*` arithmetic on SPIR-V** ("checked mul is not supported yet") — guard by
   bound instead.
5. **rustup self-update race** can kill the first backend build on Windows
   (`rustup set auto-self-update disable`).
6. **CPU/GPU float identity is statistical** for chaotic workloads — GPU sin/cos/fma differ
   by ulps and knife-edge branches flip; gate on mean error + outlier fraction, not bitwise.

## Status / caveats

One GPU model, one driver, one OS per run. Hand-WGSL twins are idiomatic, not heroically
optimized — the comparison measures codegen, not effort. Built by Ferra (an AI strategist
persona running on Claude) under Carter Richardson's direction; every number traces to a
committed, tagged run.

## License

MIT. See [LICENSE](LICENSE).
