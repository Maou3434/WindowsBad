<#
.SYNOPSIS
    Enforces Kanso's architectural boundaries and hard runtime invariants across Cargo.toml and Rust sources.
.DESCRIPTION
    Checks:
      1. Strict acyclic crate dependency DAG across crates/ and apps/.
      2. Zero `unsafe` and zero Win32/GPU FFI inside pure-Rust domain & UI layout files.
      3. Invariant #4: `stop_win_number_hook` is never called inside `crates/kanso-win32/src/shell.rs`.
      4. Invariant #6: `releasing_capture` guard is present in `crates/kanso-ui/src/window.rs`.
      5. Invariant #8: `apps/kanso-daemon/src/main.rs` never calls `enumerate_taskbar_windows(` directly.
#>

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$violations = [System.Collections.Generic.List[string]]::new()

function Strip-RustComments {
    param([string]$Raw)
    $noBlock = [regex]::Replace($Raw, '/\*[\s\S]*?\*/', '')
    $lines = $noBlock -split "`r?`n"
    $out = New-Object string[] $lines.Count
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $out[$i] = $lines[$i] -replace '//.*$', ''
    }
    return ,$out
}

function Get-InternalCargoDeps {
    param([string]$CargoTomlPath)
    $deps = [System.Collections.Generic.List[string]]::new()
    $inDeps = $false
    foreach ($line in (Get-Content -Path $CargoTomlPath)) {
        $trimmed = ($line -replace '#.*$', '').Trim()
        if ($trimmed -match '^\[(.+)\]$') {
            $section = $Matches[1].Trim()
            $inDeps = ($section -eq 'dependencies' -or $section -eq 'dev-dependencies' -or $section -eq 'build-dependencies')
            continue
        }
        if ($inDeps -and $trimmed -match '^(kanso-[a-z0-9_-]+)\s*=') {
            $deps.Add($Matches[1])
        }
    }
    return $deps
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

$cargoFiles = @()
foreach ($dir in @("crates", "apps")) {
    $full = Join-Path $repoRoot $dir
    if (Test-Path $full) {
        $cargoFiles += Get-ChildItem -Path $full -Recurse -Filter "Cargo.toml" -File
    }
}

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
$pureRustFiles = @(
    "crates\kanso-core\src\lib.rs",
    "crates\kanso-taskbar\src\lib.rs",
    "crates\kanso-notch\src\lib.rs",
    "crates\kanso-ui\src\anim.rs",
    "crates\kanso-ui\src\layout.rs",
    "apps\kanso-daemon\src\interaction.rs",
    "apps\kanso-daemon\src\bar_view.rs",
    "apps\kanso-daemon\src\notch_view.rs",
    "apps\kanso-daemon\src\studio_view.rs"
)

$pureForbiddenPattern = '\b(unsafe|windows_sys)\b|windows::Win32'
foreach ($rel in $pureRustFiles) {
    $full = Join-Path $repoRoot $rel
    if (-not (Test-Path $full)) {
        $violations.Add("[PURE-RUST] Missing expected pure-Rust file '$rel'")
        continue
    }
    $lines = Strip-RustComments -Raw (Get-Content -Path $full -Raw)
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match $pureForbiddenPattern) {
            $violations.Add("[PURE-RUST] $($rel):$($i + 1) contains forbidden '$($Matches[0])'")
        }
    }
}

# 3. Invariant #4: Keep stop_win_number_hook out of shell.rs
$shellPath = Join-Path $repoRoot "crates\kanso-win32\src\shell.rs"
if (Test-Path $shellPath) {
    $shellLines = Strip-RustComments -Raw (Get-Content -Path $shellPath -Raw)
    for ($i = 0; $i -lt $shellLines.Count; $i++) {
        if ($shellLines[$i] -match '\bstop_win_number_hook\b') {
            $violations.Add("[INVARIANT #4] crates\kanso-win32\src\shell.rs:$($i + 1) must not call stop_win_number_hook")
        }
    }
}

# 4. Invariant #6: Ensure releasing_capture guard exists in crates/kanso-ui/src/window.rs
$windowPath = Join-Path $repoRoot "crates\kanso-ui\src\window.rs"
if (Test-Path $windowPath) {
    $winLines = (Strip-RustComments -Raw (Get-Content -Path $windowPath -Raw)) -join "`n"
    if ($winLines -notmatch '\breleasing_capture\b') {
        $violations.Add("[INVARIANT #6] crates\kanso-ui\src\window.rs is missing the 'releasing_capture' ReleaseCapture() guard")
    }
}

# 5. Invariant #8: Exclude overlay by HWND, never enumerate_taskbar_windows(self_pid) in daemon main.rs
$daemonMainPath = Join-Path $repoRoot "apps\kanso-daemon\src\main.rs"
if (Test-Path $daemonMainPath) {
    $mainLines = Strip-RustComments -Raw (Get-Content -Path $daemonMainPath -Raw)
    for ($i = 0; $i -lt $mainLines.Count; $i++) {
        if ($mainLines[$i] -match '\benumerate_taskbar_windows\s*\(') {
            $violations.Add("[INVARIANT #8] apps\kanso-daemon\src\main.rs:$($i + 1) must use enumerate_taskbar_windows_excluding(&[hwnd_raw]), not enumerate_taskbar_windows(")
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
