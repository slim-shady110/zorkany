# Zorkany-Larp 4 GB VRAM Launcher (RTX 3050 Laptop GPU target)
# Runs E:\Zorkany-Larp\target\release\larp.exe using the existing Larp runtime
# assets (cache\, data\, bin\dlss, bin\fsr, bin\shader-replace, bin\D3D12)
# without touching saves in data\7952987A or modifying the game directory.
param(
    [switch]$Intro,
    [switch]$SeriesX,
    [int]$StreamBudget = 3977,
    [int]$CardBudget = 2800,
    [int]$FrameRate = 30
)
$ErrorActionPreference = 'Stop'

$repoRoot   = $PSScriptRoot
$larpExe    = Join-Path $repoRoot 'target\release\larp.exe'
$runtimeDir = Join-Path $env:LOCALAPPDATA 'CNF-Larp-Community'
$runtimeBin = Join-Path $runtimeDir 'bin'
$gameDir    = 'E:\GTA VI\GTA6.Xbox.v1.0.2.1-CYBERLEEK'
$title      = Join-Path $gameDir 'game_scarlett_master.exe'

if (-not (Test-Path -LiteralPath $larpExe)) {
    throw "Release binary not found at $larpExe. Build with: cargo build --release --locked -p larp"
}
if (-not (Test-Path -LiteralPath $title)) {
    throw "Game executable not found at $title"
}

# Ensure Agility SDK (D3D12\) sits beside target\release\larp.exe (D3D12SDKPath = .\D3D12\)
$srcD3D12 = Join-Path $runtimeBin 'D3D12'
$dstD3D12 = Join-Path (Split-Path -Parent $larpExe) 'D3D12'
if ((Test-Path -LiteralPath $srcD3D12) -and -not (Test-Path -LiteralPath $dstD3D12)) {
    Copy-Item -LiteralPath $srcD3D12 -Destination $dstD3D12 -Recurse -Force
}

# Clean inherited LARP_* variables, then apply the Zorkany-Larp 4 GB profile cleanly
Get-ChildItem env:LARP_* -ErrorAction SilentlyContinue | ForEach-Object { Remove-Item "env:$($_.Name)" }

# Verified Run 49/50 A/B winner (exp/async-compute): true D3D12_COMMAND_LIST_TYPE_COMPUTE queue
$env:LARP_ASYNC_COMPUTE      = '1'
# Rank 1 recording-thread CPU speedup (per-list weak shadow-copy memo cache; registered in RUNTIME_ONLY):
$env:LARP_COPY_MEMO          = '1'
# Hidden-gem CPU tuning pass (all 5 registered in RUNTIME_ONLY; zero visual/VRAM loss):
$env:LARP_DESCRIPTOR_STRIPES = '2'
$env:LARP_SUBRENDER_WORKERS  = '6'
$env:LARP_WAIT_SPIN_US       = '50'
$env:LARP_GUARD_HOT          = '10'
$env:LARP_XMA_PRIORITY       = '0'

$env:LARP_CACHE_DIR = Join-Path $runtimeDir 'cache'
$env:LARP_DATA_DIR  = Join-Path $runtimeDir 'data'
$env:LARP_DLSS_PATH = Join-Path $runtimeBin 'dlss'
$env:LARP_FSR_PATH  = Join-Path $runtimeBin 'fsr'
# Isolated RTX 3050 tuned shader profile (Rank 1 + Rank 2 over the stock set; stock bin\shader-replace untouched):
$env:LARP_SHADER_REPLACE = Join-Path $repoRoot 'target\shader-replace-3050'
$env:LARP_FRAME_RATE = "$FrameRate"
$env:LARP_DS_TRIGGERS = '1'
$env:LARP_PROMPTS = 'auto'
$env:LARP_TRAINER = '1'

# --- Zorkany-Larp verified 4 GB profile on v1.3.1-rc.2 (RTX 3050 Laptop 4 GB; Runs 34-36 collapse-free) ---
# 4 GB allocators + residency hierarchy (07610a8) + async pipelines (colour) + AVX2 BCPack + Rank 1/2 shaders.
# --stream-budget 3200: every +0x2279daa trap in crashes.log had the title's TileHeap full at the budget we set
# (1,122 auto or 2,000 MB); 3200 leaves it room below the title's own 3,977 MB Series S pool, and lower budgets
# (2600, 2900) starved streamed textures. Graphics come from data\7952987A\settings.ini (the 4 GB low profile with
# DLSS quality, frame generation off and texture distances at half the title's; copy: settings.ini.bak-4gb-final).
# LARP_RESIDENCY_ALIAS_POOL is deliberately not set: v1.3.1-rc.2 turns it on by default on cards under 10 GiB
# (the shared alias-pool heap kept at render-target priority, #4650). The clean-up above removes any inherited value.
# LARP_SESSION_WATCH is left at its default (on): a once-a-minute fps / GPU wait / pool MB line in the log.
$env:LARP_AUTO_4GB               = '1'    # 4 GB profile: small heaps, 128 MiB reserve, streamed textures at LOW residency
$env:LARP_TEXHEAP_BLOCK_MB       = '8'    # 8 MiB placed-texture blocks (the minimum): ~80 MB less trapped free space than 16 (Run 36)
$env:LARP_BUFFER_HEAP_MB         = '16'   # 16 MiB buffer pool heaps (the minimum), as above
$env:LARP_CARD_COPIES_MB         = '512'  # Inert in this build (caps only mirrored title-buffer copies; Run 25 made none)
$env:LARP_RT_POSITIONS_MB        = '192'  # Cap RT position scratch buffer at 192 MB (down from 512 MB default)
$env:LARP_KEPT_MIPS_MB           = '128'  # Cap retained mip cache at 128 MB

# Zero-stall async pipeline compilation + worker mesh pre-warming ('colour' only skips 3D colour draws, never UI/pause menu):
$env:LARP_KEEP_DRAWN_PIPELINES   = '0'
$env:LARP_MAX_RESIDENT_PIPELINES = '2000' # Verified Run 42: caps resident graphics PSOs at 2000 (-105 MB in no pool, zero thrash)
$env:LARP_COMPILE_ASYNC          = '1'
$env:LARP_PIPE_SKIP              = 'colour'
$env:LARP_MESH_WARM              = '1'

# Faster DirectStorage BCPack texture decompression (AVX2, zero VRAM cost):
$env:LARP_BCPACK_AVX2            = '1'

# Flicker/eviction toggles kept OFF (Experiment #2: LARP_FAST_GUARD left unset so it defaults ON;
# Experiment #4: LARP_TEXTURE_AT_CACHE=1 + LARP_PACK_SMALL=1):
$env:LARP_TEXTURE_SUPERSEDED     = '0'
$env:LARP_TEXTURE_AT_CACHE       = '1'
$env:LARP_TAKE_BLOCKS            = '0'
$env:LARP_PACK_SMALL             = '1'
$env:LARP_SEND_MOST_MB           = '0'

# --- Opt-in flags (unset) ---
# $env:LARP_WINDOWS_MAPPED_MB    = '1024'
# $env:LARP_RT_SKIP_DEAD         = '1'

$logs = Join-Path $runtimeDir 'logs'
New-Item -ItemType Directory -Force $env:LARP_CACHE_DIR, $env:LARP_DATA_DIR, $logs | Out-Null
$log = Join-Path $logs 'play-zorkany.log'

$console = if ($SeriesX) { 'series-x' } else { 'series-s' }
$args_ = @(
    'run', "`"$title`"", '--execute',
    '--console', $console,
    '--stream-budget', "$StreamBudget",
    '--card-budget', "$CardBudget",
    '--'
)
if (-not $Intro) { $args_ += '-skipToIIS' }

Write-Host "Zorkany-Larp (zorkany-4gb) -> $console | frame_rate=$FrameRate | stream_budget=$StreamBudget | card_budget=$CardBudget"
Write-Host "binary: $larpExe"
Write-Host "log:    $log"

Set-Location $runtimeDir
$p = Start-Process -FilePath $larpExe -ArgumentList $args_ -NoNewWindow -PassThru `
    -RedirectStandardOutput $log -RedirectStandardError "$log.err"
$null = $p.Handle
$p.WaitForExit()
if (Test-Path -LiteralPath "$log.err") {
    Get-Content -LiteralPath "$log.err" | Add-Content -LiteralPath $log
    Remove-Item -LiteralPath "$log.err"
}
Write-Host "exit $($p.ExitCode)"
exit $p.ExitCode
