<#
.SYNOPSIS
    Enforces the Kanso zero Windows Registry write invariant across Rust sources and Cargo manifests.
.DESCRIPTION
    Scans all *.rs files under crates/ and apps/, strips comments with a string-aware lexer that
    preserves line numbers (including nested block comments and raw strings), and fails with exit
    code 1 if any forbidden Windows Registry write API or key token is present in code. Also scans
    workspace Cargo.toml manifests for registry-writing features or crates.
#>
param(
    [string]$ScanRoot = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path -Path $ScanRoot).Path
$scanDirs = @(
    (Join-Path $repoRoot "crates"),
    (Join-Path $repoRoot "apps")
)

$forbiddenPattern = '\b(RegSetValue(?:Ex)?[AW]?|RegSetKeyValue[AW]?|RegCreateKey(?:Ex|Transacted)?[AW]?|RegOpenKey(?:Ex|Transacted)?[AW]?|RegDeleteValue[AW]?|RegDeleteKey(?:Ex|Transacted|Value)?[AW]?|RegDeleteTree[AW]?|RegSaveKey(?:Ex)?[AW]?|RegRestoreKey[AW]?|RegReplaceKey[AW]?|RegLoadKey[AW]?|RegRenameKey|RegCopyTree[AW]?|RegSetKeySecurity|SHSetValue[AW]?|SHRegSet(?:USValue|Value|Path)[AW]?|SHDelete(?:Key|EmptyKey|Value)[AW]?|(?:Nt|Zw)(?:SetValueKey|CreateKey|DeleteKey|DeleteValueKey)|WritePrivateProfile(?:String|Section|Struct)[AW]?|WriteProfile(?:String|Section)[AW]?|SPIF_UPDATEINIFILE|StuckRects\d*)\b'
$forbiddenCargoPattern = '\b(Win32_System_Registry|winreg|windows-registry)\b'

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

$rustFiles = @(
    foreach ($dir in $scanDirs) {
        if (Test-Path $dir) {
            Get-ChildItem -Path $dir -Recurse -Filter "*.rs" -File
        }
    }
)

$cargoFiles = @()
$rootCargo = Join-Path $repoRoot "Cargo.toml"
if (Test-Path $rootCargo) {
    $cargoFiles += Get-Item -Path $rootCargo
}
foreach ($dir in $scanDirs) {
    if (Test-Path $dir) {
        $cargoFiles += Get-ChildItem -Path $dir -Recurse -Filter "Cargo.toml" -File
    }
}

$violations = @()

foreach ($file in $rustFiles) {
    $raw = Get-Content -Path $file.FullName -Raw
    if ($null -eq $raw) { continue }
    $lines = Remove-RustCommentsPreservingLines -Raw $raw

    for ($i = 0; $i -lt $lines.Count; $i++) {
        $codeOnly = $lines[$i]
        if ($codeOnly -match $forbiddenPattern) {
            $relPath = $file.FullName.Substring($repoRoot.Length + 1)
            $violations += [PSCustomObject]@{
                File    = $relPath
                Line    = $i + 1
                Match   = $Matches[1]
                Snippet = $codeOnly.Trim()
            }
        }
    }
}

foreach ($cf in $cargoFiles) {
    $lines = Get-Content -Path $cf.FullName
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $codeOnly = Remove-TomlComment -Line $lines[$i]
        if ($codeOnly -match $forbiddenCargoPattern) {
            $relPath = $cf.FullName.Substring($repoRoot.Length + 1)
            $violations += [PSCustomObject]@{
                File    = $relPath
                Line    = $i + 1
                Match   = $Matches[1]
                Snippet = $codeOnly.Trim()
            }
        }
    }
}

if ($violations.Count -gt 0) {
    Write-Host "ZERO-REGISTRY GUARD FAILED: Forbidden registry/OS-mutation token(s) detected:" -ForegroundColor Red
    foreach ($v in $violations) {
        Write-Host "  $($v.File):$($v.Line) [$($v.Match)] -> $($v.Snippet)" -ForegroundColor Red
    }
    exit 1
}

Write-Host "Zero-Registry Guard passed: checked $($rustFiles.Count) Rust source files and $($cargoFiles.Count) Cargo manifests, 0 forbidden APIs found." -ForegroundColor Green
exit 0
