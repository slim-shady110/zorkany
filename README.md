# Zorkany

A native Windows x86-64 compatibility layer that runs your own legally obtained Xbox Series X|S title dump directly on PC (no CPU emulation), engineered for **4 GB VRAM NVIDIA RTX GPUs** with strict **zero visual quality loss**.

> **Asset Policy:** This repository and its releases contain **no game files, code, binaries, or assets**. You must supply your own legally obtained copy of the title (`game_scarlett_master.exe`). See [docs/asset-policy.md](docs/asset-policy.md).

---

## Verified Performance (Run 58 — RTX 3050 Laptop 4 GB)

Measured on **Asus TUF Gaming A15 (FA506NC)**: Ryzen 5 7535HS (6C/12T), **NVIDIA GeForce RTX 3050 Laptop 4 GB GDDR6** (`3,367 MB` DXGI local budget), 24 GB DDR5 RAM, Windows 11 x64.  
**Profile:** Series S 540p (`960×540`) + DLSS Performance (`1920×1080` output), Frame Gen OFF, Ray Tracing OFF, zero CLI `--set` flags (all 4 GB / 12-thread defaults applied automatically).

| Metric | Measured Result (Run 58) |
| --- | --- |
| **Outdoors + Shop Steady FPS** | **7.42 mean / 7.40 median / 10.50 peak FPS** (`94.8 ms` min frame) |
| **Clean GPU `card_meter`** | **112.6 ms mean** (`109.1 ms` median, `57.6 ms` min) |
| **In-World DXGI VRAM** | **3,361 MB net** (`3,435 MB` median / `3,542 MB` peak on `3,367 MB` budget) |
| **GDDR6 World Buffers** | **64 / 68 landed** (`587 MB`, **0 refused**) |
| **`SetResidencyPriority`** | `406 max / 64 high / 1030 low` (**0 refused, 0 fallbacks**) |
| **Submit-Thread `refreshes`** | **38.4 ms** (`88.2 %` NO-OPs skipped lock-free) |
| **Stability & Visuals** | **0 TDRs**, clean outdoors, >20 s indoor shop visit + exit, clean map/pause transitions, **0 edits to `crates/victory-shader`** |

---

## Key Engineering Features in Zorkany

### 4 GB VRAM Residency & Memory Management
- **Scoped `ID3D12Device1::SetResidencyPriority`:** assigns `MAXIMUM` (with graceful `HIGH` fallback) strictly to aliased RT Tier-2 heaps, committed render targets, depth-stencil targets, and depth twins; `HIGH` exclusively to GDDR6 `VICTORY_CARD_BUFFERS`; and `LOW` to `2 MiB` streaming texture pool `ID3D12Heap`s so WDDM evicts cold streaming textures before active targets or world buffers.
- **Guaranteed GDDR6 World Buffers:** combines `CARD_BYTES + ARENA_CARD_BYTES + WINDOW_MAPPED_BYTES` under the `~606 MB` 4 GB ceiling, runs a strictly load-screen `5 s` eviction burst, and immediately reclaims `REST`-safe empty `2 MiB` pool blocks before refusing a core world buffer.
- **4 GB Texture Pool & Eviction Hysteresis:** defaults to `512px` max texture dim, `2 MiB` pool blocks, and a `650 MiB` filled texture cap enforced across both uploads and `grow_small()`, paired with `REST`-safe in-world empty-block reclamation, bounded `make_small()` fallbacks (`net VRAM < 98 %`, `<= 2,048` waiting), and an adaptive `45 s` under-budget / `15 s` over-budget eviction valve (`96 % / 90 %` hysteresis).
- **Map & Pause-Menu Eviction Guard (`MenuGuard` + `WorldClock`):** detects full-screen low-draw menus/maps, pauses `SAMPLED_EVICT`, freezes active-world frame and millisecond idle clocks, and holds a `4 s` resume grace window so opening the map never evicts the 3D world behind it.

### CPU Submission & D3D12 Pipeline Optimizations
- **Lock-Free Refresh Fast Paths:** `2 MiB` chunk-max and `64 MiB` leaf-max summary epochs in `PageEpochs::all_within`, `AHEAD_GEN`-versioned cached `ahead_snap` (zero `JOURNAL` lock/clone on repeated flushes), lock-free atomic `(pending_min, pending_max)` bounds reject in `Shadow::writes_pending_in`, and fused lock-free grain-8 `refresh_front`.
- **Auto-Promoted 4 GB / 12-Thread Defaults (`apps/victory/src/play.rs`):** automatically enables `VICTORY_NARROW_BARRIERS=all` (−98.5 % global UAV WFI barriers), `VICTORY_ASK_FIRST=1`, `VICTORY_WIDE_THREADS=6` (when host has `>= 12` logical threads), `VICTORY_SAMPLED_EVICT=1`, and TURBO copy-back switches on `<= 6 GiB` GPUs—all overridable via the F1 menu or `--set`.

---

## Quick Start

### Option 1: Prebuilt `victory.exe` (No Build Required)
1. Download `victory.exe` from the [latest release](https://github.com/slim-shady110/zorkany/releases/latest).
2. Run it against **your own dump** of `game_scarlett_master.exe` (Series S 540p + DLSS Performance, Frame Gen OFF — recommended for 4 GB cards):

```powershell
$env:VICTORY_ADAPTER = 'RTX 3050'
.\victory.exe play "E:\Path\To\YourDump\game_scarlett_master.exe" --series-s --dlss performance --no-framegen-ready
```

*(Or place `victory.exe` beside `game_scarlett_master.exe` and double-click it. On first launch it offers to fetch NVIDIA Streamline/DLSS DLLs from NVIDIA's official GitHub, and on Windows 10 offers to fetch the Microsoft D3D12 Agility SDK for Shader Model 6.6.)*

### Option 2: Build from Source
Requirements: Windows 10 or 11 (x64), AVX2 CPU, NVIDIA GeForce RTX GPU (Shader Model 6.6 + Mesh Shaders / `D3D12_OPTIONS7`), [Rust](https://rustup.rs) (toolchain pinned in `rust-toolchain.toml`), and Visual Studio Build Tools with *Desktop development with C++*.

```powershell
git clone https://github.com/slim-shady110/zorkany.git
cd zorkany
cargo build --release --locked -p victory
.\Get-NVIDIA-DLSS.cmd    # once: fetches NVIDIA Streamline/DLSS DLLs into nvidia-sdk\ (git-ignored)
.\Get-D3D12.cmd          # once, Windows 10 only: fetches D3D12 Agility SDK into target\release\D3D12\
```

Then launch the built binary:

```powershell
$env:VICTORY_ADAPTER = 'RTX 3050'
.\target\release\victory.exe play "E:\Path\To\YourDump\game_scarlett_master.exe" --series-s --dlss performance --no-framegen-ready
```

Settings, caches, saves, and logs live under `%LOCALAPPDATA%\victory` (override with `VICTORY_HOME`, `VICTORY_CACHE_DIR`, or `VICTORY_DATA_DIR` pointing outside the repository).

---

## Frame Generation Support

| GPU | Frame Generation | Notes |
| --- | --- | --- |
| GeForce RTX 40 / 50 | **DLSS Frame Generation** | 2x on RTX 40; up to 6x on RTX 50 |
| GeForce RTX 20 / 30 | **AMD FSR 3 (2x)** or third-party MFG mods | On 4 GB cards (e.g., RTX 3050 Laptop), **Frame Gen OFF** is recommended to preserve VRAM budget |
| Other D3D12 SM 6.6 GPUs | **None** | Runs with title upscaling |

Vendor SDKs are never committed to this repo: `victory.exe get-dlss` / `Get-NVIDIA-DLSS.cmd`, `victory.exe get-fsr` / `Get-AMD-FSR.cmd`, and `victory.exe get-d3d12` / `Get-D3D12.cmd` fetch them directly from vendor releases.

---

## In-Game Controls & Overlays

- **F1** — Settings menu (DLSS, console profile, resolution, frame rate cap, input mode, speed switches; saved to `%LOCALAPPDATA%\victory\victory-settings.txt`).
- **F3** — Live stats overlay (FPS, frame time, GPU busy/wait, draws, RAM, DXGI local/shared VRAM).
- **F8** — Toggle vehicle camera auto-center bypass live.
- **F9** / **`[`** **`]`** — Toggle mouse cursor capture / step sensitivity ±15 %.
- **Native 1:1 Mouse & Keyboard (`VICTORY_NATIVE_MOUSE=1` default):** `WASD` move/steer, `LMB`/`RMB` fire/aim, `Q` radial wheel (mouse wheel cycles sub-slots), automatic cursor release in Pause/Map/Shop/F1 menus.
- **Controllers:** Xbox (XInput), PlayStation DualShock 4 / DualSense (native HID), and generic HID pads supported (`victory.exe pads` prints button indices).

---

## Architecture & Documentation

```text
game executable ─► victory-loader ──► title runs natively (x86-64)
                   prepare/map/bind        │ imports
                                           ▼
                                      victory-hle ──► host Windows DLLs
                                           │ D3D12.X
                                           ▼
                                      victory-gpu ──► host D3D12 (+ Streamline/DLSS, FSR 3)
                                           │ shader bytes at pipeline creation
                                           ▼
                                      victory-shader ◄─► content-addressed cache
```

- [docs/architecture.md](docs/architecture.md) — cross-crate overview and data flow
- [docs/asset-policy.md](docs/asset-policy.md) — strict text-only / zero-game-asset repository policy
- [docs/dlss.md](docs/dlss.md) — DLSS, Streamline, and environment switch reference
- [docs/troubleshooting.md](docs/troubleshooting.md) — common errors and log collection
- [docs/windows-memory.md](docs/windows-memory.md) — Windows commit/pagefile and low-VRAM guidance

---

## Development & Checks

```powershell
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo xtask policy --staged
cargo build --release --locked -p victory
```

---

## License

Licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE) for full terms (and [docs/asset-policy.md](docs/asset-policy.md) for policy details).
