<#
.SYNOPSIS
    Builds release binaries and runs Kanso's CPU, RAM, Storage & Latency benchmark suite.
.PARAMETER Mode
    Benchmark scale: quick (CI), standard (default), or full (1M-entry indexer + 120-frame GPU).
.PARAMETER CheckBudgets
    Fails with exit code 1 if any resource or latency budget is exceeded.
.PARAMETER JsonOut
    Output path for structured JSON benchmark metrics.
.PARAMETER SkipGpu
    Skips D3D11/Direct2D/HLSL GPU benchmarks.
#>
param(
    [ValidateSet("quick", "standard", "full")]
    [string]$Mode = "standard",
    [switch]$CheckBudgets,
    [string]$JsonOut = "target/benchmarks/latest.json",
    [switch]$SkipGpu
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$prevPath = $env:PATH
Push-Location $repoRoot
try {
    $pathEntries = @($env:PATH -split ';' | Where-Object { $_ -ne '' })
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if ((Test-Path $cargoBin) -and ($pathEntries -notcontains $cargoBin)) {
        $env:PATH = "$cargoBin;$env:PATH"
        $pathEntries = @($cargoBin) + $pathEntries
    }
    if (Get-Command rustc -ErrorAction SilentlyContinue) {
        $hostLine = (& rustc -vV 2>$null | Select-String '^host:\s*(\S+)' | Select-Object -First 1)
        $isGnuHost = $hostLine -and ($hostLine.Matches[0].Groups[1].Value -like '*-gnu')
        if ($isGnuHost -and -not (Get-Command gcc.exe -ErrorAction SilentlyContinue)) {
            $msysBin = "C:\msys64\ucrt64\bin"
            if ((Test-Path $msysBin) -and ($pathEntries -notcontains $msysBin)) {
                $env:PATH = "$env:PATH;$msysBin"
            }
        }
    }

    Write-Host "Building release binaries (kanso-daemon, kanso-index-bench, kanso-bench)..." -ForegroundColor Cyan
    cargo build --release --bin kanso-daemon --bin kanso-index-bench --bin kanso-bench
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repoRoot "target" }
    $releaseDir = Join-Path $targetDir "release"
    $benchExe = Join-Path $releaseDir "kanso-bench.exe"
    $benchArgs = @("--$Mode", "--release-dir", $releaseDir, "--json", $JsonOut)
    if ($CheckBudgets) { $benchArgs += "--check-budgets" }
    if ($SkipGpu) { $benchArgs += "--skip-gpu" }

    Write-Host "Running $benchExe $($benchArgs -join ' ')..." -ForegroundColor Cyan
    & $benchExe @benchArgs
    exit $LASTEXITCODE
} finally {
    $env:PATH = $prevPath
    Pop-Location
}
