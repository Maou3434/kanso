<#
.SYNOPSIS
    Enforces Kanso's architectural boundaries and hard runtime invariants across Cargo.toml and Rust sources.
.DESCRIPTION
    Checks:
      1. Strict acyclic crate dependency DAG across crates/ and apps/ (including [target.*.dependencies]
         and [dependencies.<crate>] / [target.*.dependencies.<crate>] table syntax).
      2. Zero `unsafe` and zero Win32/GPU FFI inside pure-Rust crates (recursively scanning all *.rs
         under kanso-core, kanso-taskbar, and kanso-notch) and pure UI layout/view/interaction modules.
      3. Invariant #4: `stop_win_number_hook` is never called inside `crates/kanso-win32/src/shell.rs`.
      4. Invariant #6: `releasing_capture` guard is present in `crates/kanso-ui/src/window.rs`.
      5. Invariant #8: No file under `apps/kanso-daemon/src/` calls `enumerate_taskbar_windows(` directly.
#>
param(
    [string]$ScanRoot = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path -Path $ScanRoot).Path
$violations = [System.Collections.Generic.List[string]]::new()

function Test-IdentChar {
    param([char]$Ch)
    return ($Ch -ge 'a' -and $Ch -le 'z') -or
           ($Ch -ge 'A' -and $Ch -le 'Z') -or
           ($Ch -ge '0' -and $Ch -le '9') -or
           ($Ch -eq '_')
}

function Remove-RustCommentsPreservingLines {
    param([string]$Raw)
    $len = $Raw.Length
    $sb = [System.Text.StringBuilder]::new($len)
    $i = 0

    while ($i -lt $len) {
        $ch = $Raw[$i]

        # Line comment // ...
        if ($ch -eq '/' -and ($i + 1) -lt $len -and $Raw[$i + 1] -eq '/') {
            $i += 2
            while ($i -lt $len -and $Raw[$i] -ne "`n" -and $Raw[$i] -ne "`r") {
                $i++
            }
            continue
        }

        # Nested block comment /* ... */ (preserving newlines)
        if ($ch -eq '/' -and ($i + 1) -lt $len -and $Raw[$i + 1] -eq '*') {
            $depth = 1
            $i += 2
            $null = $sb.Append(' ')
            while ($i -lt $len -and $depth -gt 0) {
                $c = $Raw[$i]
                if ($c -eq '/' -and ($i + 1) -lt $len -and $Raw[$i + 1] -eq '*') {
                    $depth++
                    $i += 2
                } elseif ($c -eq '*' -and ($i + 1) -lt $len -and $Raw[$i + 1] -eq '/') {
                    $depth--
                    $i += 2
                } elseif ($c -eq "`r" -or $c -eq "`n") {
                    $null = $sb.Append($c)
                    $i++
                } else {
                    $i++
                }
            }
            $null = $sb.Append(' ')
            continue
        }

        # Raw string r#"..."# / br#"..."# (not preceded by identifier char)
        if ($ch -eq 'r' -or ($ch -eq 'b' -and ($i + 1) -lt $len -and $Raw[$i + 1] -eq 'r')) {
            $prevIsIdent = ($i -gt 0) -and (Test-IdentChar $Raw[$i - 1])
            if (-not $prevIsIdent) {
                $j = if ($ch -eq 'b') { $i + 2 } else { $i + 1 }
                $hashes = 0
                while ($j -lt $len -and $Raw[$j] -eq '#') {
                    $hashes++
                    $j++
                }
                if ($j -lt $len -and $Raw[$j] -eq '"') {
                    $null = $sb.Append($Raw, $i, ($j - $i + 1))
                    $i = $j + 1
                    while ($i -lt $len) {
                        $c = $Raw[$i]
                        $null = $sb.Append($c)
                        if ($c -eq '"') {
                            $matched = $true
                            for ($h = 1; $h -le $hashes; $h++) {
                                if (($i + $h) -ge $len -or $Raw[$i + $h] -ne '#') {
                                    $matched = $false
                                    break
                                }
                            }
                            if ($matched) {
                                if ($hashes -gt 0) {
                                    $null = $sb.Append($Raw, $i + 1, $hashes)
                                }
                                $i += 1 + $hashes
                                break
                            }
                        }
                        $i++
                    }
                    continue
                }
            }
        }

        # Normal string "..." or byte string b"..."
        if ($ch -eq '"' -or ($ch -eq 'b' -and ($i + 1) -lt $len -and $Raw[$i + 1] -eq '"' -and -not (($i -gt 0) -and (Test-IdentChar $Raw[$i - 1])))) {
            if ($ch -eq 'b') {
                $null = $sb.Append('b')
                $i++
            }
            $null = $sb.Append('"')
            $i++
            while ($i -lt $len) {
                $c = $Raw[$i]
                $null = $sb.Append($c)
                $i++
                if ($c -eq '\' -and $i -lt $len) {
                    $null = $sb.Append($Raw[$i])
                    $i++
                } elseif ($c -eq '"') {
                    break
                }
            }
            continue
        }

        # Char / byte literal (avoid confusing Rust lifetimes like 'a / 'static)
        if ($ch -eq "'" -and ($i + 2) -lt $len) {
            if ($Raw[$i + 1] -ne '\' -and $Raw[$i + 1] -ne "'" -and $Raw[$i + 2] -eq "'") {
                $null = $sb.Append($Raw, $i, 3)
                $i += 3
                continue
            }
            if ($Raw[$i + 1] -eq '\') {
                $k = $i + 2
                $limit = [Math]::Min($len, $i + 12)
                $foundEnd = -1
                while ($k -lt $limit -and $Raw[$k] -ne "`n" -and $Raw[$k] -ne "`r") {
                    if ($Raw[$k] -eq "'") {
                        $foundEnd = $k
                        break
                    }
                    $k++
                }
                if ($foundEnd -ge 0) {
                    $null = $sb.Append($Raw, $i, ($foundEnd - $i + 1))
                    $i = $foundEnd + 1
                    continue
                }
            }
        }

        $null = $sb.Append($ch)
        $i++
    }

    return ,($sb.ToString() -split "`r?`n")
}

function Remove-TomlComment {
    param([string]$Line)
    $inSingle = $false
    $inDouble = $false
    for ($i = 0; $i -lt $Line.Length; $i++) {
        $c = $Line[$i]
        if ($inDouble) {
            if ($c -eq '\') { $i++; continue }
            if ($c -eq '"') { $inDouble = $false }
        } elseif ($inSingle) {
            if ($c -eq "'") { $inSingle = $false }
        } else {
            if ($c -eq '"') { $inDouble = $true }
            elseif ($c -eq "'") { $inSingle = $true }
            elseif ($c -eq '#') { return $Line.Substring(0, $i) }
        }
    }
    return $Line
}

function Get-InternalCargoDeps {
    param([string]$CargoTomlPath)
    $deps = [System.Collections.Generic.HashSet[string]]::new()
    $inDeps = $false
    $depTableRegex = '^(?:target\..+\.)?(?:dev-|build-)?dependencies$'
    $depSubtableRegex = '^(?:target\..+\.)?(?:dev-|build-)?dependencies\.(kanso-[a-z0-9_-]+)(?:\..+)?$'

    foreach ($rawLine in (Get-Content -Path $CargoTomlPath)) {
        $trimmed = (Remove-TomlComment -Line $rawLine).Trim()
        if ($trimmed -match '^\[(.+)\]$') {
            $section = $Matches[1].Trim()
            if ($section -match $depSubtableRegex) {
                $null = $deps.Add($Matches[1])
                $inDeps = $false
            } else {
                $inDeps = ($section -match $depTableRegex)
            }
            continue
        }
        if ($inDeps -and $trimmed -match '^(kanso-[a-z0-9_-]+)\s*(?:=|\.)') {
            $null = $deps.Add($Matches[1])
        }
    }
    return @($deps)
}

# 1. Strict Acyclic Crate DAG check
$allowedDag = @{
    "crates\kanso-core\Cargo.toml"    = @()
    "crates\kanso-win32\Cargo.toml"   = @()
    "crates\kanso-notch\Cargo.toml"   = @()
    "crates\kanso-ui\Cargo.toml"      = @("kanso-core")
    "crates\kanso-taskbar\Cargo.toml" = @("kanso-core", "kanso-win32")
    "crates\kanso-indexer\Cargo.toml" = @("kanso-win32")
    "apps\kanso-daemon\Cargo.toml"    = @("kanso-core", "kanso-win32", "kanso-taskbar", "kanso-notch", "kanso-ui", "kanso-indexer")
    "apps\kanso-bench\Cargo.toml"     = @("kanso-core", "kanso-win32", "kanso-taskbar", "kanso-ui", "kanso-indexer")
}

$cargoFiles = @(
    foreach ($dir in @("crates", "apps")) {
        $full = Join-Path $repoRoot $dir
        if (Test-Path $full) {
            Get-ChildItem -Path $full -Recurse -Filter "Cargo.toml" -File
        }
    }
)

foreach ($cf in $cargoFiles) {
    $rel = $cf.FullName.Substring($repoRoot.Length + 1)
    if (-not $allowedDag.ContainsKey($rel)) {
        $violations.Add("[DAG] Unregistered workspace crate manifest '$rel' - add its allowed edges to scripts/check-architecture-guard.ps1")
        continue
    }
    $allowed = $allowedDag[$rel]
    $actual = Get-InternalCargoDeps -CargoTomlPath $cf.FullName
    foreach ($dep in $actual) {
        if ($allowed -notcontains $dep) {
            $violations.Add("[DAG] $rel declares forbidden internal dependency '$dep' (allowed: $($allowed -join ', '))")
        }
    }
}

# 2. Pure-Rust domain & layout isolation (zero unsafe, zero Win32 FFI)
$pureRustDirs = @(
    "crates\kanso-core\src",
    "crates\kanso-taskbar\src",
    "crates\kanso-notch\src"
)

$pureRustFiles = [System.Collections.Generic.List[string]]::new()
foreach ($relDir in $pureRustDirs) {
    $fullDir = Join-Path $repoRoot $relDir
    if (-not (Test-Path $fullDir)) {
        $violations.Add("[PURE-RUST] Missing expected pure-Rust directory '$relDir'")
        continue
    }
    $dirFiles = @(Get-ChildItem -Path $fullDir -Recurse -Filter "*.rs" -File)
    if ($dirFiles.Count -eq 0) {
        $violations.Add("[PURE-RUST] Pure-Rust directory '$relDir' contains no *.rs files")
        continue
    }
    foreach ($f in $dirFiles) {
        $pureRustFiles.Add($f.FullName.Substring($repoRoot.Length + 1))
    }
}

$explicitPureRustFiles = @(
    "crates\kanso-ui\src\anim.rs",
    "crates\kanso-ui\src\layout.rs",
    "apps\kanso-daemon\src\interaction.rs",
    "apps\kanso-daemon\src\bar_view.rs",
    "apps\kanso-daemon\src\notch_view.rs",
    "apps\kanso-daemon\src\search_view.rs",
    "apps\kanso-daemon\src\studio_view.rs"
)
foreach ($rel in $explicitPureRustFiles) {
    $pureRustFiles.Add($rel)
}

$pureForbiddenPattern = '\b(unsafe|windows_sys)\b|windows::Win32'
foreach ($rel in $pureRustFiles) {
    $full = Join-Path $repoRoot $rel
    if (-not (Test-Path $full)) {
        $violations.Add("[PURE-RUST] Missing expected pure-Rust file '$rel'")
        continue
    }
    $raw = Get-Content -Path $full -Raw
    if ($null -eq $raw) { continue }
    $lines = Remove-RustCommentsPreservingLines -Raw $raw
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match $pureForbiddenPattern) {
            $violations.Add("[PURE-RUST] $($rel):$($i + 1) contains forbidden '$($Matches[0])'")
        }
    }
}

# 3. Invariant #4: Keep stop_win_number_hook out of shell.rs
$shellPath = Join-Path $repoRoot "crates\kanso-win32\src\shell.rs"
if (Test-Path $shellPath) {
    $raw = Get-Content -Path $shellPath -Raw
    if ($null -ne $raw) {
        $shellLines = Remove-RustCommentsPreservingLines -Raw $raw
        for ($i = 0; $i -lt $shellLines.Count; $i++) {
            if ($shellLines[$i] -match '\bstop_win_number_hook\b') {
                $violations.Add("[INVARIANT #4] crates\kanso-win32\src\shell.rs:$($i + 1) must not call stop_win_number_hook")
            }
        }
    }
}

# 4. Invariant #6: Ensure releasing_capture guard exists in crates/kanso-ui/src/window.rs
$windowPath = Join-Path $repoRoot "crates\kanso-ui\src\window.rs"
if (Test-Path $windowPath) {
    $raw = Get-Content -Path $windowPath -Raw
    $winLines = if ($null -ne $raw) { (Remove-RustCommentsPreservingLines -Raw $raw) -join "`n" } else { "" }
    if ($winLines -notmatch '\breleasing_capture\b') {
        $violations.Add("[INVARIANT #6] crates\kanso-ui\src\window.rs is missing the 'releasing_capture' ReleaseCapture() guard")
    }
}

# 5. Invariant #8: Exclude overlay by HWND, never enumerate_taskbar_windows(self_pid) in any daemon source
$daemonSrcDir = Join-Path $repoRoot "apps\kanso-daemon\src"
if (Test-Path $daemonSrcDir) {
    $daemonFiles = @(Get-ChildItem -Path $daemonSrcDir -Recurse -Filter "*.rs" -File)
    foreach ($df in $daemonFiles) {
        $raw = Get-Content -Path $df.FullName -Raw
        if ($null -eq $raw) { continue }
        $rel = $df.FullName.Substring($repoRoot.Length + 1)
        $srcLines = Remove-RustCommentsPreservingLines -Raw $raw
        for ($i = 0; $i -lt $srcLines.Count; $i++) {
            if ($srcLines[$i] -match '\benumerate_taskbar_windows\s*\(') {
                $violations.Add("[INVARIANT #8] $($rel):$($i + 1) must use enumerate_taskbar_windows_excluding(&[hwnd_raw]), not enumerate_taskbar_windows(")
            }
        }
    }
}

if ($violations.Count -gt 0) {
    Write-Host "ARCHITECTURE GUARD FAILED ($($violations.Count) violation(s)):" -ForegroundColor Red
    foreach ($v in $violations) {
        Write-Host "  $v" -ForegroundColor Red
    }
    exit 1
}

Write-Host "Architecture Guard passed: verified $($cargoFiles.Count) manifests, $($pureRustFiles.Count) pure-Rust files, and runtime invariants #4/#6/#8." -ForegroundColor Green
exit 0
