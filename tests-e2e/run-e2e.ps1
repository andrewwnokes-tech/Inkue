param(
    [ValidateSet("all", "rust", "tier1", "tier2", "tier3", "tier4", "ui", "packaging")]
    [string]$Tier = "all",
    [string]$ExePath = "",
    [switch]$RequirePackaged
)

$ErrorActionPreference = "Continue"

$TestsE2eRoot = $PSScriptRoot
$InkueRoot = Split-Path -Parent $TestsE2eRoot
$ManifestPath = Join-Path $TestsE2eRoot "Cargo.toml"
$TargetDir = Join-Path $TestsE2eRoot "target"
$MpvVendor = Join-Path $InkueRoot "src-tauri\vendor\mpv"

$env:CARGO_TARGET_DIR = $TargetDir
if (Test-Path $MpvVendor) {
    $env:PATH = "$MpvVendor;$env:PATH"
}

$Results = @()

function Run-Step([string]$Label, [scriptblock]$Block) {
    Write-Host ""
    Write-Host "=== Running: $Label ===" -ForegroundColor Cyan
    $global:LASTEXITCODE = 0
    $code = 1
    try {
        & $Block
        $ok = $?
        if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {
            $code = $LASTEXITCODE
        } elseif (-not $ok) {
            $code = 1
        } else {
            $code = 0
        }
    } catch {
        Write-Host "  [ERROR] $Label threw: $_" -ForegroundColor Red
        $code = 1
    }
    $status = if ($code -eq 0) { "PASS" } else { "FAIL" }
    $script:Results += [PSCustomObject]@{
        Suite = $Label
        Status = $status
        ExitCode = $code
    }
}

$RunTier1 = $Tier -in @("all", "rust", "tier1")
$RunTier2 = $Tier -in @("all", "rust", "tier2")
$RunTier3 = $Tier -in @("all", "rust", "tier3")
$RunTier4 = $Tier -in @("all", "rust", "tier4")
$RunUi = $Tier -in @("all", "ui")
$RunPkg = $Tier -in @("all", "packaging")

if ($RunTier1) {
    Run-Step "Rust Tier 1 (Features)" {
        cargo test --manifest-path $ManifestPath --test tier1_features -- --test-threads=2
    }
}
if ($RunTier2) {
    Run-Step "Rust Tier 2 (Boundaries)" {
        cargo test --manifest-path $ManifestPath --test tier2_boundaries -- --test-threads=2
    }
}
if ($RunTier3) {
    Run-Step "Rust Tier 3 (Pairwise)" {
        cargo test --manifest-path $ManifestPath --test tier3_pairwise -- --test-threads=2
    }
}
if ($RunTier4) {
    Run-Step "Rust Tier 4 (Workloads S1-S4)" {
        cargo test --manifest-path $ManifestPath --test tier4_workloads -- --test-threads=1
    }
}
if ($RunUi) {
    Run-Step "Windows UI E2E & Judge Rubric (S5)" {
        $uiScript = Join-Path $TestsE2eRoot "ui\e2e_ui.py"
        $uiArgs = @($uiScript)
        if ($ExePath) { $uiArgs += @("--exe", $ExePath) }
        if ($RequirePackaged) { $uiArgs += "--require-packaged" }
        python @uiArgs
    }
}
if ($RunPkg) {
    Run-Step "Windows Packaging Check (S6)" {
        $pkgScript = Join-Path $TestsE2eRoot "packaging\e2e_packaging.ps1"
        $pkgArgs = @("-ExecutionPolicy", "Bypass", "-File", $pkgScript)
        if ($ExePath) { $pkgArgs += @("-ExePath", $ExePath) }
        powershell @pkgArgs
    }
}

Write-Host ""
Write-Host "================ E2E SUMMARY ================" -ForegroundColor Yellow
$Results | Format-Table -AutoSize
$FailedSuites = @($Results | Where-Object { $_.ExitCode -ne 0 }).Count
if ($FailedSuites -gt 0) {
    Write-Host "E2E RUN FAILED ($FailedSuites suite(s) returned non-zero)." -ForegroundColor Red
    exit 1
}
Write-Host "ALL SELECTED E2E SUITES PASSED." -ForegroundColor Green
exit 0
