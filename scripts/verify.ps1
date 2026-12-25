<#
.SYNOPSIS
    Canonical one-command verification runner for Kanso (guards, format, lints, tests, build, and optional benchmarks).
.PARAMETER Bench
    Also runs the release benchmark suite with budget checks (`scripts/run-benchmarks.ps1 -Mode quick -CheckBudgets`).
.PARAMETER Coverage
    Generates `target/coverage/lcov.info` via `cargo-llvm-cov` and enforces the >= 80% line-coverage gate on pure-Rust crates.
.PARAMETER SkipBuild
    Skips the final `cargo build --workspace` step (tests and check still run).
#>
param(
    [switch]$Bench,
    [switch]$Coverage,
    [switch]$SkipBuild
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

    Write-Host "[1/7] Running Zero-Registry Safety Guard..." -ForegroundColor Cyan
    & (Join-Path $PSScriptRoot "check-registry-guard.ps1")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[2/7] Running Architecture & Invariant Guard..." -ForegroundColor Cyan
    & (Join-Path $PSScriptRoot "check-architecture-guard.ps1")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[3/7] Checking formatting (rustfmt)..." -ForegroundColor Cyan
    $fmtOk = $false
    try {
        $null = & cargo fmt --version 2>$null
        if ($LASTEXITCODE -eq 0) { $fmtOk = $true }
    } catch {
        $fmtOk = $false
    }
    if ($fmtOk) {
        cargo fmt --all -- --check
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } else {
        Write-Host "  Info: cargo-fmt is not installed locally; rustfmt runs in GitHub Actions CI." -ForegroundColor Yellow
    }

    Write-Host "[4/7] Running cargo check --workspace --all-targets..." -ForegroundColor Cyan
    cargo check --workspace --all-targets
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[5/7] Checking Clippy availability..." -ForegroundColor Cyan
    $clippyOk = $false
    try {
        $null = & cargo clippy --version 2>$null
        if ($LASTEXITCODE -eq 0) { $clippyOk = $true }
    } catch {
        $clippyOk = $false
    }
    if ($clippyOk) {
        cargo clippy --workspace --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } else {
        Write-Host "  Info: cargo-clippy is not installed locally; Clippy runs in GitHub Actions CI." -ForegroundColor Yellow
    }

    Write-Host "[6/7] Running cargo test --workspace..." -ForegroundColor Cyan
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    if (-not $SkipBuild) {
        Write-Host "[7/7] Running cargo build --workspace..." -ForegroundColor Cyan
        cargo build --workspace
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } else {
        Write-Host "[7/7] Skipped cargo build --workspace (-SkipBuild)." -ForegroundColor Yellow
    }

    if ($Coverage) {
        Write-Host "[Coverage] Running cargo-llvm-cov (lcov.info + >= 80% pure-crate gate)..." -ForegroundColor Cyan
        $covOk = $false
        try {
            $null = & cargo llvm-cov --version 2>$null
            if ($LASTEXITCODE -eq 0) { $covOk = $true }
        } catch {
            $covOk = $false
        }
        if (-not $covOk) {
            Write-Error "cargo-llvm-cov is not installed. Install with: cargo install cargo-llvm-cov; rustup component add llvm-tools-preview"
            exit 1
        }
        New-Item -ItemType Directory -Force -Path (Join-Path $repoRoot "target\coverage") | Out-Null
        cargo llvm-cov --workspace --lcov --output-path target/coverage/lcov.info
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        cargo llvm-cov report -p kanso-core -p kanso-taskbar -p kanso-notch -p kanso-indexer --fail-under-lines 80
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    if ($Bench) {
        Write-Host "[Bench] Running quick release resource & performance budget check..." -ForegroundColor Cyan
        & (Join-Path $PSScriptRoot "run-benchmarks.ps1") -Mode quick -CheckBudgets
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    Write-Host "ALL KANSO VERIFICATION CHECKS PASSED." -ForegroundColor Green
    exit 0
} finally {
    $env:PATH = $prevPath
    Pop-Location
}
