# Reproducible PGO + `-C target-cpu=native` release builder for Zorkany-Larp (RTX 3050 / Ryzen 5 7535HS).
# Keeps crates/larp-shader untouched and shader cache warm.
#
# Two-phase workflow:
#   1. .\scripts\build-pgo-3050.ps1 instrument
#        Builds target\release\larp.exe instrumented with `-Cprofile-generate` + `-Ctarget-cpu=native`
#        (and `--cfg larp_pgo_gen` so closing the game window flushes .profraw before TerminateProcess).
#        Then launch PLAY_ZORKANY_LARP.cmd, drive in the city for 3-5 minutes, and close the window cleanly.
#   2. .\scripts\build-pgo-3050.ps1 use
#        Merges all .profraw files in target\pgo-data via llvm-profdata.exe and builds the final
#        PGO-optimized target\release\larp.exe (`-Cprofile-use` + `-Ctarget-cpu=native`).
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateSet('instrument', 'use')]
    [string]$Step,
    [string]$Data = '',
    [string]$TargetDir = ''
)
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
if (-not $Data) { $Data = Join-Path $root 'target\pgo-data' }
if ($Data -match '\s') { throw "Profile folder path contains whitespace ($Data): pass -Data <path>" }
if (Get-Process larp -ErrorAction SilentlyContinue) { throw 'larp.exe is running: close the game first' }
New-Item -ItemType Directory -Force $Data | Out-Null

# Ensure MSVC linker and Windows SDK precede Git's /usr/bin/link.exe when E:\msvc\msvc is present.
$msvcBin = 'E:\msvc\msvc\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64'
$sdkBin  = 'E:\msvc\msvc\Windows Kits\10\bin\10.0.26100.0\x64'
if ((Test-Path -LiteralPath $msvcBin) -and -not $env:PATH.StartsWith($msvcBin, [System.StringComparison]::OrdinalIgnoreCase)) {
    $env:PATH    = "$msvcBin;$sdkBin;$env:PATH"
    $env:INCLUDE = 'E:\msvc\msvc\VC\Tools\MSVC\14.44.35207\include;E:\msvc\msvc\Windows Kits\10\Include\10.0.26100.0\ucrt;E:\msvc\msvc\Windows Kits\10\Include\10.0.26100.0\um;E:\msvc\msvc\Windows Kits\10\Include\10.0.26100.0\shared'
    $env:LIB     = 'E:\msvc\msvc\VC\Tools\MSVC\14.44.35207\lib\x64;E:\msvc\msvc\Windows Kits\10\Lib\10.0.26100.0\ucrt\x64;E:\msvc\msvc\Windows Kits\10\Lib\10.0.26100.0\um\x64'
}

$build = @('build', '--release', '--locked', '-p', 'larp')
if ($TargetDir) { $build += @('--target-dir', $TargetDir) }
$exe = Join-Path $(if ($TargetDir) { $TargetDir } else { Join-Path $root 'target' }) 'release\larp.exe'

$flagsBefore = $env:RUSTFLAGS
Push-Location $root
try {
    if ($Step -eq 'instrument') {
        Get-ChildItem $Data -Filter '*.profraw' -ErrorAction SilentlyContinue | Remove-Item -Force
        Remove-Item (Join-Path $Data 'merged.profdata') -Force -ErrorAction SilentlyContinue
        $env:RUSTFLAGS = "-Cprofile-generate=$Data -Ctarget-cpu=native --cfg larp_pgo_gen"
        Write-Host "PGO Phase 1 (instrument): RUSTFLAGS=$($env:RUSTFLAGS)"
        & cargo @build
        if ($LASTEXITCODE -ne 0) { throw "PGO Phase 1 build failed ($LASTEXITCODE)" }
        # Clean any .profraw written by build scripts during compilation.
        Get-ChildItem $Data -Filter '*.profraw' -ErrorAction SilentlyContinue | Remove-Item -Force
        $sha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLower()
        Write-Host "Phase 1 instrumented binary ready: $exe"
        Write-Host "SHA-256: $sha"
        Write-Host "Next: run PLAY_ZORKANY_LARP.cmd, drive in the city for 3-5 minutes, close the window cleanly, then run:"
        Write-Host "  .\scripts\build-pgo-3050.ps1 use"
    }
    else {
        $raw = @(Get-ChildItem $Data -Filter '*.profraw' -ErrorAction SilentlyContinue)
        if (-not $raw) { throw "No .profraw files in $Data yet: run the Phase 1 instrumented larp.exe first and close the window cleanly." }
        $profdata = $null
        $sysroot = (& rustc --print sysroot).Trim()
        $own = Get-ChildItem (Join-Path $sysroot 'lib\rustlib\*\bin\llvm-profdata.exe') -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($own) { $profdata = $own.FullName }
        if (-not $profdata) {
            $onPath = Get-Command llvm-profdata -ErrorAction SilentlyContinue
            if ($onPath) { $profdata = $onPath.Source }
        }
        if (-not $profdata) {
            $installed = Join-Path $env:ProgramFiles 'LLVM\bin\llvm-profdata.exe'
            if (Test-Path -LiteralPath $installed) { $profdata = $installed }
        }
        if (-not $profdata) { throw 'llvm-profdata.exe not found: install with `rustup component add llvm-tools`' }
        $merged = Join-Path $Data 'merged.profdata'
        & $profdata merge -o $merged @($raw.FullName)
        if ($LASTEXITCODE -ne 0) { throw "llvm-profdata merge failed ($LASTEXITCODE)" }
        Write-Host "Merged $($raw.Count) .profraw file(s) -> $merged"
        $env:RUSTFLAGS = "-Cprofile-use=$merged -Ctarget-cpu=native -Cllvm-args=-pgo-warn-missing-function"
        Write-Host "PGO Phase 2 (use): RUSTFLAGS=$($env:RUSTFLAGS)"
        & cargo @build
        if ($LASTEXITCODE -ne 0) { throw "PGO Phase 2 build failed ($LASTEXITCODE)" }
        $sha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLower()
        Write-Host "Phase 2 PGO-optimized binary ready: $exe"
        Write-Host "SHA-256: $sha"
    }
}
finally {
    $env:RUSTFLAGS = $flagsBefore
    Pop-Location
}
