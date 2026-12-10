# Builds the expanded RTX 3050 4 GB shader profile (42 tuned + 44 stock = 86 DXIL)
# into E:\Zorkany-Larp\target\shader-replace-3050 by overlaying 18 new near-invisible-loss
# compute shaders on top of the existing 24 Rank 1 + Rank 2 shaders.
# Stock shaders\replace\ and %LOCALAPPDATA%\CNF-Larp-Community\bin\shader-replace\ are read-only.
#
# Groups added (18 shaders):
#   1. RT Reflections (RaytraceVBuffer*, 6 shaders): near BVH (scene0) <= $NearTMax, far BVH (scene1) <= $FarTMax (NaN-safe).
#   2. Primary & Irradiance Gather (*GatherVBuffer*, 4 shaders): candidate cap -> $CandCap (6u), far-BVH (_49) TMax <= $GatherFarTMax.
#   3. RT Distant Shadows (CS_RTDistantShadowTrace*, 4 shaders): rq_tmax <= $DistShadowTMax (350.0f, NaN-safe; 20.0f leak-plug untouched).
#   4. Remaining ScreenProbes GI (non-WithFar, 4 shaders): candidate loop cap -> min(..., $CandCap).
param(
    [double]$NearTMax = 100.0,
    [double]$FarTMax = 250.0,
    [int]$CandCap = 6,
    [double]$GatherFarTMax = 150.0,
    [double]$DistShadowTMax = 350.0
)
$ErrorActionPreference = 'Stop'

$repoRoot  = Split-Path -Parent $PSScriptRoot
$stockHlsl = Join-Path $repoRoot 'shaders\replace'
$tunedHlsl = Join-Path $repoRoot 'shaders\replace-3050-r34'
$outDir    = Join-Path $repoRoot 'target\shader-replace-3050'
$dxc       = 'E:\msvc\msvc\Windows Kits\10\bin\10.0.26100.0\x64\dxc.exe'

if (-not (Test-Path -LiteralPath $dxc)) {
    $cmd = Get-Command dxc.exe -ErrorAction SilentlyContinue
    if (-not $cmd) { throw "dxc.exe not found at $dxc or on PATH" }
    $dxc = $cmd.Source
}
if (-not (Test-Path -LiteralPath $outDir)) { throw "Rank 1+2 profile not found at $outDir" }

$inv = [System.Globalization.CultureInfo]::InvariantCulture
function Lit([double]$v) { [string]::Format($inv, '{0:0.0}f', $v) }
function Clamp([string]$expr, [string]$lit) { "(($expr) > $lit) ? $lit : ($expr)" }
function Write-Utf8([string]$path, [string]$text) {
    [System.IO.File]::WriteAllText($path, $text, (New-Object System.Text.UTF8Encoding($false)))
}
function Expect([string]$what, [int]$got, [int]$want) {
    if ($got -ne $want) { throw "$what`: expected $want, found $got" }
}

New-Item -ItemType Directory -Force $tunedHlsl | Out-Null
$toCompile = New-Object System.Collections.Generic.List[string]

# --- Group 1: RT Reflections (RaytraceVBuffer*, 6 shaders) ---------------------------------------
$nearLit = Lit $NearTMax
$farLit  = Lit $FarTMax
$reflectSpecs = @(
    @{ Name = '6d7fe7745ab9c6d8.compute.hlsl'; S0 = 4; S1 = 2; S2 = 1 },
    @{ Name = '8e5d070d8d4793ea.compute.hlsl'; S0 = 4; S1 = 2; S2 = 1 },
    @{ Name = '381ef16494cc782d.compute.hlsl'; S0 = 4; S1 = 2; S2 = 1 },
    @{ Name = '41d9434155880e8a.compute.hlsl'; S0 = 2; S1 = 1; S2 = 0 },
    @{ Name = '08e50a381bf0a55d.compute.hlsl'; S0 = 2; S1 = 1; S2 = 0 },
    @{ Name = '0fa0a1fcb90a8d21.compute.hlsl'; S0 = 2; S1 = 1; S2 = 0 }
)
foreach ($spec in $reflectSpecs) {
    $name = $spec.Name
    $lines = [System.IO.File]::ReadAllLines((Join-Path $stockHlsl $name))
    $n = @{ scene0 = 0; scene1 = 0; scene2 = 0 }
    for ($i = 0; $i -lt $lines.Length; $i++) {
        $m = [regex]::Match($lines[$i], '^(\s*)float rq_tmax = (.+);$')
        if (-not $m.Success) { continue }
        $scene = $null
        for ($j = $i + 1; $j -le [Math]::Min($i + 6, $lines.Length - 1); $j++) {
            $t = [regex]::Match($lines[$j], 'rq\.TraceRayInline\((scene[0-9])\b')
            if ($t.Success) { $scene = $t.Groups[1].Value; break }
        }
        if (-not $scene) { throw "Reflect $name line $($i + 1): rq_tmax with no TraceRayInline within 6 lines" }
        $n[$scene]++
        $lit = switch ($scene) { 'scene0' { $nearLit } 'scene1' { $farLit } default { $null } }
        if ($lit) {
            $ind = $m.Groups[1].Value
            $lines[$i] = "${ind}float rq_tmax = $($m.Groups[2].Value); rq_tmax = (rq_tmax > $lit) ? $lit : rq_tmax; // zorkany-3050 Reflect ($scene)"
        }
    }
    Expect "Reflect $name scene0 sites" $n.scene0 $spec.S0
    Expect "Reflect $name scene1 sites" $n.scene1 $spec.S1
    Expect "Reflect $name scene2 sites" $n.scene2 $spec.S2
    Write-Utf8 (Join-Path $tunedHlsl $name) (($lines -join "`r`n") + "`r`n")
    $toCompile.Add($name)
    Write-Host "Reflect $name`: scene0 x$($n.scene0) -> $nearLit, scene1 x$($n.scene1) -> $farLit, scene2 x$($n.scene2) left"
}

# --- Group 2: Primary & Irradiance Gather (*GatherVBuffer*, 4 shaders) ---------------------------
$capCount = $CandCap + 1
$gLit = Lit $GatherFarTMax
foreach ($name in '3592426e3e9142d8.compute.hlsl', 'b58eb3ca6ee46427.compute.hlsl') {
    $src = [System.IO.File]::ReadAllText((Join-Path $stockHlsl $name))

    $p1 = '(if \(site[123]_count) > 65534u\)'
    Expect "Gather $name sites 1-3 stops" ([regex]::Matches($src, $p1)).Count 3
    $src = [regex]::Replace($src, $p1, "`$1 > ${CandCap}u) /* zorkany-3050 Gather cap */")

    $p2 = '(if \(!\(site(?:46|58)_count) < 65535u\)\)'
    Expect "Gather $name sites 4/6 5/8 stops" ([regex]::Matches($src, $p2)).Count 4
    $src = [regex]::Replace($src, $p2, "`$1 < ${capCount}u)) /* zorkany-3050 Gather cap */")

    $p3 = '\(65534u < (site(?:46|58)_count)\)'
    Expect "Gather $name shared-count capped reads" ([regex]::Matches($src, $p3)).Count 4
    $src = [regex]::Replace($src, $p3, "(${CandCap}u < `$1 /* zorkany-3050 Gather cap */)")

    $lines = $src -split "`r?`n"
    $far = 0
    for ($i = 0; $i -lt $lines.Length; $i++) {
        $m = [regex]::Match($lines[$i], '^(\s*RayDesc _\d+ident = \{.+, 0\.0f, .+, )([^,{}]+)(\};)$')
        if (-not $m.Success) { continue }
        $bvh = $null
        for ($j = $i + 1; $j -le [Math]::Min($i + 3, $lines.Length - 1); $j++) {
            $t = [regex]::Match($lines[$j], '\.TraceRayInline\((_\d+),')
            if ($t.Success) { $bvh = $t.Groups[1].Value; break }
        }
        if ($bvh -eq '_49') {
            $lines[$i] = $m.Groups[1].Value + (Clamp $m.Groups[2].Value $gLit) + $m.Groups[3].Value + ' // zorkany-3050 Gather far TMax'
            $far++
        }
    }
    Expect "Gather $name far-BVH (_49) rays" $far 4
    Write-Utf8 (Join-Path $tunedHlsl $name) ($lines -join "`r`n")
    $toCompile.Add($name)
    Write-Host "Gather  $name`: cap -> ${CandCap}u (11 sites), far-BVH TMax x$far -> $gLit"
}
foreach ($name in 'aeb93e0888250bd3.compute.hlsl', 'a74a0746279f960d.compute.hlsl') {
    $src = [System.IO.File]::ReadAllText((Join-Path $stockHlsl $name))
    $p1 = '(if \(site[12]_count) > 65534u\)'
    Expect "Gather $name sites 1-2 stops" ([regex]::Matches($src, $p1)).Count 2
    $src = [regex]::Replace($src, $p1, "`$1 > ${CandCap}u) /* zorkany-3050 Gather cap */")
    Write-Utf8 (Join-Path $tunedHlsl $name) $src
    $toCompile.Add($name)
    Write-Host "Gather  $name`: cap -> ${CandCap}u (2 sites)"
}

# --- Group 3: RT Distant Shadows (CS_RTDistantShadowTrace*, 4 shaders) ---------------------------
$distLit = Lit $DistShadowTMax
foreach ($spec in @(
    @{ Name = 'a1b20bc47e3c9597.compute.hlsl'; Mode = 'var'; Expect = 4 },
    @{ Name = 'e8c962358d862e3f.compute.hlsl'; Mode = 'var'; Expect = 4 },
    @{ Name = '17829ac71aab4e8d.compute.hlsl'; Mode = 'ray'; Expect = 2 },
    @{ Name = 'afeea48bbb9913ad.compute.hlsl'; Mode = 'ray'; Expect = 2 }
)) {
    $name = $spec.Name
    $lines = [System.IO.File]::ReadAllLines((Join-Path $stockHlsl $name))
    $hits = 0
    for ($i = 0; $i -lt $lines.Length; $i++) {
        if ($spec.Mode -eq 'var') {
            $m = [regex]::Match($lines[$i], '^(\s*)(precise\s+)?float\s+(rq[0-9]*_tmax)\s*=\s*(.+);$')
            if ($m.Success) {
                $v = $m.Groups[3].Value
                $lines[$i] = "$($lines[$i]) $v = ($v > $distLit) ? $distLit : $v; // zorkany-3050 DistShadow"
                $hits++
            }
        } else {
            $m = [regex]::Match($lines[$i], '^(\s*RayDesc\s+rq[0-9]+_ray\s*=\s*\{\s*rq[0-9]+_origin,\s*[^,]+,\s*rq[0-9]+_direction,\s*)([^,{}]+?)(\s*\};)$')
            if ($m.Success -and $m.Groups[2].Value.Trim() -ne '20.0f') {
                $expr = $m.Groups[2].Value.Trim()
                $lines[$i] = $m.Groups[1].Value + (Clamp $expr $distLit) + $m.Groups[3].Value + ' // zorkany-3050 DistShadow'
                $hits++
            }
        }
    }
    Expect "DistSh $name tmax sites" $hits $spec.Expect
    Write-Utf8 (Join-Path $tunedHlsl $name) (($lines -join "`r`n") + "`r`n")
    $toCompile.Add($name)
    Write-Host "DistSh  $name`: tmax x$hits -> $distLit"
}

# --- Group 4: Remaining ScreenProbes GI (non-WithFar, 4 shaders) ---------------------------------
foreach ($name in '0f9382de73901605.compute.hlsl', 'f76abe011ea678b3.compute.hlsl') {
    $src = [System.IO.File]::ReadAllText((Join-Path $stockHlsl $name))
    $pat = '(uint _1165 = [^;]+;)'
    Expect "Probes $name _1165 decl" ([regex]::Matches($src, $pat)).Count 1
    $src = [regex]::Replace($src, $pat, "`$1 _1165 = min(_1165, ${CandCap}u); // zorkany-3050 Probes cap")
    Write-Utf8 (Join-Path $tunedHlsl $name) $src
    $toCompile.Add($name)
    Write-Host "Probes  $name`: _1165 -> min(_1165, ${CandCap}u)"
}
foreach ($name in @('9ac4b1d124bf5473.compute.hlsl')) {
    $src = [System.IO.File]::ReadAllText((Join-Path $stockHlsl $name))
    $pat = '(uint _cap = [^;]+;)'
    Expect "Probes $name _cap decl" ([regex]::Matches($src, $pat)).Count 1
    $src = [regex]::Replace($src, $pat, "`$1 _cap = min(_cap, ${CandCap}u); // zorkany-3050 Probes cap")
    Write-Utf8 (Join-Path $tunedHlsl $name) $src
    $toCompile.Add($name)
    Write-Host "Probes  $name`: _cap -> min(_cap, ${CandCap}u)"
}
foreach ($name in @('3adb6fc86da11a5b.compute.hlsl')) {
    $src = [System.IO.File]::ReadAllText((Join-Path $stockHlsl $name))
    $pat = 'if \(_954 <= (_q[123]_count)\)'
    Expect "Probes $name _954 stops" ([regex]::Matches($src, $pat)).Count 3
    $src = [regex]::Replace($src, $pat, "if (min(_954, ${CandCap}u) <= `$1) /* zorkany-3050 Probes cap */")
    Write-Utf8 (Join-Path $tunedHlsl $name) $src
    $toCompile.Add($name)
    Write-Host "Probes  $name`: _954 <= _q[1-3]_count -> min(_954, ${CandCap}u) (3 sites)"
}

# --- Compile all 18 new shaders into target\shader-replace-3050 ----------------------------------
$failed = New-Object System.Collections.Generic.List[string]
$warned = New-Object System.Collections.Generic.List[string]
foreach ($name in $toCompile) {
    $inFile = Join-Path $tunedHlsl $name
    $outFile = Join-Path $outDir (($name -replace '\.hlsl$', '') + '.dxil')
    $part = "$outFile.part"
    $out = & $dxc -nologo -T cs_6_6 -E main -HV 2021 -O3 -Qstrip_reflect -Qstrip_debug -I $stockHlsl $inFile -Fo $part 2>&1
    if ($LASTEXITCODE -ne 0) { $failed.Add("$name`: $($out -join ' | ')"); continue }
    if ($out) { $warned.Add("$name`: $($out -join ' | ')") }
    Move-Item -LiteralPath $part -Destination $outFile -Force
    Write-Host "compiled $name -> $(Split-Path -Leaf $outFile) ($((Get-Item $outFile).Length) bytes)"
}
if ($warned.Count) { $warned | ForEach-Object { Write-Warning $_ } }
if ($failed.Count) { $failed | ForEach-Object { Write-Error $_ -ErrorAction Continue }; throw "$($failed.Count) shader(s) failed to compile" }

$dxil = (Get-ChildItem -LiteralPath $outDir -Filter '*.dxil').Count
$views = (Get-ChildItem -LiteralPath $outDir -Filter '*.views').Count
Write-Host "SUCCESS: $($toCompile.Count) new shaders compiled, $($warned.Count) with DXC output -> $outDir (.dxil=$dxil, .views=$views)"
