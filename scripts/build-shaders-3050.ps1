# Builds the RTX 3050 4 GB tuned shader profile (Rank 1 + Rank 2 only) into
# E:\Zorkany-Larp\target\shader-replace-3050 without touching stock
# shaders\replace\ or %LOCALAPPDATA%\CNF-Larp-Community\bin\shader-replace\.
param(
    [int]$ProbeCap = 6,
    [double]$ShadowTMax = 200.0,
    [double]$AlphaSkipT = 45.0,
    [int]$Jobs = 4
)
$ErrorActionPreference = 'Stop'

$repoRoot   = Split-Path -Parent $PSScriptRoot
$stockHlsl  = Join-Path $repoRoot 'shaders\replace'
$tunedHlsl  = Join-Path $repoRoot 'shaders\replace-3050'
$stockBin   = Join-Path $env:LOCALAPPDATA 'CNF-Larp-Community\bin\shader-replace'
$outDir     = Join-Path $repoRoot 'target\shader-replace-3050'
$dxc        = 'E:\msvc\msvc\Windows Kits\10\bin\10.0.26100.0\x64\dxc.exe'

if (-not (Test-Path -LiteralPath $dxc)) {
    $cmd = Get-Command dxc.exe -ErrorAction SilentlyContinue
    if (-not $cmd) { throw "dxc.exe not found at $dxc or on PATH" }
    $dxc = $cmd.Source
}
if (-not (Test-Path -LiteralPath $stockBin)) {
    throw "Stock runtime shader-replace folder not found at $stockBin"
}

New-Item -ItemType Directory -Force $tunedHlsl, $outDir | Out-Null

# 1. Seed output folder with all stock .dxil / .views / sidecars (untouched for non-Rank1/2)
Copy-Item -Path (Join-Path $stockBin '*') -Destination $outDir -Force

# 2. Generate Rank 1 (ScreenProbes_TraceRays* candidate cap -> min(..., $ProbeCap))
$rank1 = [ordered]@{
    'f22a76fcb967ee59.compute.hlsl' = '_cap'
    '306e8053bb5c7b83.compute.hlsl' = '_971'
    'd5f6125b52723fc9.compute.hlsl' = '_1170'
    'ca91c1392fd098a4.compute.hlsl' = '_1170'
}

$toCompile = New-Object System.Collections.Generic.List[string]

foreach ($name in $rank1.Keys) {
    $var = $rank1[$name]
    $src = Get-Content -LiteralPath (Join-Path $stockHlsl $name) -Raw
    $pattern = "(?m)^(\s*uint\s+$([regex]::Escape($var))\s*=\s*)(.+?);(\r?)$"
    $count = ([regex]::Matches($src, $pattern)).Count
    if ($count -ne 1) {
        throw "Rank 1 $name expected 1 declaration of $var, found $count"
    }
    $dst = [regex]::Replace($src, $pattern, "`$1min(`$2, ${ProbeCap}u); // zorkany-3050 Rank 1 cap`$3", 1)
    $dstPath = Join-Path $tunedHlsl $name
    [System.IO.File]::WriteAllText($dstPath, $dst, (New-Object System.Text.UTF8Encoding($false)))
    $toCompile.Add($name)
}
Write-Host "Generated $($rank1.Count) Rank 1 ScreenProbes_TraceRays* HLSL files (cap=${ProbeCap}u)"

# 3. Generate Rank 2 (RTShadowTrace32*: rq_tmax -> ${ShadowTMax}f, siteN_commits early-out > ${AlphaSkipT}f)
$tmaxLit = [string]::Format([System.Globalization.CultureInfo]::InvariantCulture, '{0:0.0}f', $ShadowTMax)
$alphaLit = [string]::Format([System.Globalization.CultureInfo]::InvariantCulture, '{0:0.0}f', $AlphaSkipT)

$r2Files = Get-ChildItem -LiteralPath $stockHlsl -Filter '*.compute.hlsl' | Where-Object {
    (Get-Content -LiteralPath $_.FullName -TotalCount 3) -match 'RTShadowTrace32'
} | Sort-Object Name

$r2TmaxTotal = 0
$r2CommitTotal = 0
foreach ($f in $r2Files) {
    $src = Get-Content -LiteralPath $f.FullName -Raw
    $tmaxPat = 'float rq_tmax = asfloat\(1166016512u\);'
    $c1 = ([regex]::Matches($src, $tmaxPat)).Count
    if ($c1 -eq 0) { throw "Rank 2 $($f.Name) had 0 rq_tmax = asfloat(1166016512u) matches" }
    $dst = [regex]::Replace($src, $tmaxPat, "float rq_tmax = $tmaxLit; // zorkany-3050 Rank 2")

    $commitPat = '(?m)^(bool site\d+_commits\(float cand_t,[^\r\n]+\)\r?\n\{)(\r?\n)'
    $c2 = ([regex]::Matches($dst, $commitPat)).Count
    if ($c2 -eq 0) { throw "Rank 2 $($f.Name) had 0 siteN_commits(float cand_t, ...) matches" }
    $dst = [regex]::Replace($dst, $commitPat, "`$1`$2    if (cand_t > $alphaLit) return true; // zorkany-3050 Rank 2`$2")

    $r2TmaxTotal += $c1
    $r2CommitTotal += $c2
    $dstPath = Join-Path $tunedHlsl $f.Name
    [System.IO.File]::WriteAllText($dstPath, $dst, (New-Object System.Text.UTF8Encoding($false)))
    $toCompile.Add($f.Name)
}
Write-Host "Generated $($r2Files.Count) Rank 2 RTShadowTrace32* HLSL files (rq_tmax=$tmaxLit x$r2TmaxTotal, alpha_skip>$alphaLit x$r2CommitTotal)"

# 4. Compile all 24 modified HLSL shaders in parallel with DXC (-O3, cs_6_6, -HV 2021)
Write-Host "Compiling $($toCompile.Count) shaders with $dxc (jobs=$Jobs)..."
$running = New-Object System.Collections.Generic.List[object]
$failed = New-Object System.Collections.Generic.List[string]
$compiled = 0

foreach ($name in $toCompile) {
    while ($running.Count -ge $Jobs) {
        Start-Sleep -Milliseconds 100
        for ($i = $running.Count - 1; $i -ge 0; $i--) {
            $item = $running[$i]
            if ($item.Proc.HasExited) {
                $stderr = $item.Proc.StandardError.ReadToEnd()
                if ($item.Proc.ExitCode -ne 0) {
                    $failed.Add("$($item.Name): $stderr")
                } else {
                    Move-Item -LiteralPath $item.Part -Destination $item.Out -Force
                    $compiled++
                }
                $item.Proc.Dispose()
                $running.RemoveAt($i)
            }
        }
    }
    $inFile  = Join-Path $tunedHlsl $name
    $outBase = $name -replace '\.hlsl$',''
    $outFile = Join-Path $outDir "$outBase.dxil"
    $part    = "$outFile.part"

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $dxc
    $psi.Arguments = "-nologo -T cs_6_6 -E main -HV 2021 -O3 -Qstrip_reflect -Qstrip_debug -I `"$stockHlsl`" `"$inFile`" -Fo `"$part`""
    $psi.UseShellExecute = $false
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardOutput = $true
    $psi.CreateNoWindow = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $running.Add([pscustomobject]@{ Name = $name; Proc = $proc; Part = $part; Out = $outFile })
}

while ($running.Count -gt 0) {
    Start-Sleep -Milliseconds 100
    for ($i = $running.Count - 1; $i -ge 0; $i--) {
        $item = $running[$i]
        if ($item.Proc.HasExited) {
            $stderr = $item.Proc.StandardError.ReadToEnd()
            if ($item.Proc.ExitCode -ne 0) {
                $failed.Add("$($item.Name): $stderr")
            } else {
                Move-Item -LiteralPath $item.Part -Destination $item.Out -Force
                $compiled++
            }
            $item.Proc.Dispose()
            $running.RemoveAt($i)
        }
    }
}

if ($failed.Count -gt 0) {
    $failed | ForEach-Object { Write-Error $_ }
    throw "$($failed.Count) shader(s) failed to compile"
}

$totalDxil = (Get-ChildItem -LiteralPath $outDir -Filter '*.dxil').Count
$totalViews = (Get-ChildItem -LiteralPath $outDir -Filter '*.views').Count
Write-Host "SUCCESS: compiled $compiled tuned shaders -> $outDir (total .dxil=$totalDxil, .views=$totalViews)"
