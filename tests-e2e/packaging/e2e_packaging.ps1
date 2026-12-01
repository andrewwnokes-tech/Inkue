param(
    [string]$ExePath = ""
)

$ErrorActionPreference = "Stop"

$TestsE2eRoot = Split-Path -Parent $PSScriptRoot
$InkueRoot = Split-Path -Parent $TestsE2eRoot
$RepoRoot = Split-Path -Parent $InkueRoot

$ReleaseExe = Join-Path $InkueRoot "src-tauri\target\release\inkue.exe"
$ReleaseBundleNsis = Join-Path $InkueRoot "src-tauri\target\release\bundle\nsis"
$ReleaseBundleMsi = Join-Path $InkueRoot "src-tauri\target\release\bundle\msi"
$DistInstallerDir = Join-Path $InkueRoot "dist-installer"
$StaleRootInstaller = Join-Path $RepoRoot "Inkue_1.4.0_x64-setup.exe"

$Passed = 0
$Failed = 0

function Pass-Check([string]$Name, [string]$Detail) {
    Write-Host "  [PASS] $Name - $Detail" -ForegroundColor Green
    $script:Passed++
}

function Fail-Check([string]$Name, [string]$Detail) {
    Write-Host "  [FAIL] $Name - $Detail" -ForegroundColor Red
    $script:Failed++
}

Write-Host "[Packaging E2E] Inspecting M4 Windows packaged artifacts under $InkueRoot..."

# 1. Locate M4 packaged executable / installer (never silently fall back if explicit -ExePath is missing)
$TargetExe = $null
if (-not [string]::IsNullOrWhiteSpace($ExePath)) {
    if (-not (Test-Path $ExePath)) {
        Fail-Check "t4_s6_m4_packaged_artifact_exists" "Specified -ExePath does not exist: $ExePath"
        Fail-Check "t2_f8_packaged_exe_has_libmpv_and_no_missing_dlls" "Skipped because specified -ExePath is missing."
        Fail-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Skipped because specified -ExePath is missing."
        Write-Host "[Packaging E2E] Summary: $Passed passed, $Failed failed"
        exit 1
    }
    $TargetExe = (Resolve-Path $ExePath).Path
} elseif (Test-Path $ReleaseExe) {
    $TargetExe = (Resolve-Path $ReleaseExe).Path
}

$InstallerCandidates = @()
foreach ($dir in @($ReleaseBundleNsis, $ReleaseBundleMsi, $DistInstallerDir)) {
    if (Test-Path $dir) {
        $InstallerCandidates += Get-ChildItem -Path $dir -File | Where-Object {
            $_.Extension -in @(".exe", ".msi") -and $_.Length -gt 0
        }
    }
}

if (-not $TargetExe -and $InstallerCandidates.Count -eq 0) {
    $staleMsg = ""
    if (Test-Path $StaleRootInstaller) {
        $info = Get-Item $StaleRootInstaller
        $staleMsg = " (Note: found stale pre-existing installer '$StaleRootInstaller' dated $($info.LastWriteTime), outside M4 target output.)"
    }
    Fail-Check "t4_s6_m4_packaged_artifact_exists" "No M4 release exe ($ReleaseExe) or M4 bundle/installer ($ReleaseBundleNsis / $DistInstallerDir) found.$staleMsg"
    Fail-Check "t2_f8_packaged_exe_has_libmpv_and_no_missing_dlls" "Skipped because M4 packaged executable is absent."
    Fail-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Skipped because M4 packaged executable is absent."
    Write-Host "[Packaging E2E] Summary: $Passed passed, $Failed failed"
    exit 1
}

if ($TargetExe) {
    Pass-Check "t4_s6_m4_packaged_artifact_exists" "Found executable: $TargetExe (installers: $($InstallerCandidates.Count))"
} else {
    Fail-Check "t4_s6_m4_packaged_artifact_exists" "Found installer(s) [$($InstallerCandidates.FullName -join ', ')] but release exe '$ReleaseExe' is missing."
    Fail-Check "t2_f8_packaged_exe_has_libmpv_and_no_missing_dlls" "Skipped because M4 release executable is absent."
    Fail-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Skipped because M4 release executable is absent."
    Write-Host "[Packaging E2E] Summary: $Passed passed, $Failed failed"
    exit 1
}

# 2. Check bundled libmpv-2.dll, WebView2Loader.dll, and transitive PE DLL imports (exe + libmpv + adjacent DLLs)
$ExeDir = Split-Path -Parent $TargetExe
$LibMpv = Join-Path $ExeDir "libmpv-2.dll"
$Wv2Loader = Join-Path $ExeDir "WebView2Loader.dll"

$MissingFiles = @()
if (-not (Test-Path $LibMpv)) { $MissingFiles += "libmpv-2.dll" }
if (-not (Test-Path $Wv2Loader)) { $MissingFiles += "WebView2Loader.dll" }

$PeCheckScript = @'
import lief, os, sys
from collections import deque
from pathlib import Path

exe_path = Path(sys.argv[1]).resolve()
exe_dir = exe_path.parent
sys32 = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32"

queue = deque([exe_path])
libmpv_path = exe_dir / "libmpv-2.dll"
if libmpv_path.exists():
    queue.append(libmpv_path)
for dll in sorted(exe_dir.glob("*.dll")):
    queue.append(dll)

visited = set()
missing = []
invalid_pe = []
exe_imports = 0

while queue:
    pe_path = queue.popleft()
    key = str(pe_path).lower()
    if key in visited:
        continue
    visited.add(key)

    binary = lief.parse(str(pe_path))
    if binary is None:
        invalid_pe.append(pe_path.name)
        continue
    if pe_path == exe_path:
        exe_imports = len(binary.imports)

    for imp in binary.imports:
        name = imp.name
        low = name.lower()
        if low.startswith("api-ms-win-") or low.startswith("ext-ms-win-"):
            continue
        adj = exe_dir / name
        if adj.exists():
            queue.append(adj)
            continue
        if (sys32 / name).exists():
            continue
        missing.append(f"{pe_path.name}->{name}")

if invalid_pe or missing:
    parts = []
    if invalid_pe:
        parts.append("INVALID_PE:" + ",".join(invalid_pe))
    if missing:
        parts.append("MISSING_DLLS:" + ",".join(missing))
    print("; ".join(parts))
    sys.exit(2)

print(f"OK_IMPORTS:exe_imports={exe_imports},checked_pes={len(visited)}")
'@

$TempPePy = Join-Path ([System.IO.Path]::GetTempPath()) ("inkue_pe_check_" + [Guid]::NewGuid().ToString("N") + ".py")
$PeOutput = ""
$PeExit = 1
$PrevEap = $ErrorActionPreference
try {
    Set-Content -Path $TempPePy -Value $PeCheckScript -Encoding UTF8
    $ErrorActionPreference = "Continue"
    $PeLines = & python $TempPePy $TargetExe 2>&1
    $PeExit = $LASTEXITCODE
    $PeOutput = ($PeLines | ForEach-Object { "$_" }) -join " | "
} finally {
    $ErrorActionPreference = $PrevEap
    Remove-Item -Path $TempPePy -Force -ErrorAction SilentlyContinue
}

if ($MissingFiles.Count -gt 0 -or $PeExit -ne 0) {
    Fail-Check "t2_f8_packaged_exe_has_libmpv_and_no_missing_dlls" "Missing adjacent files=[$($MissingFiles -join ', ')] PE check exit=${PeExit} ($PeOutput)"
} else {
    Pass-Check "t2_f8_packaged_exe_has_libmpv_and_no_missing_dlls" "libmpv-2.dll, WebView2Loader.dll, and all transitive PE DLL imports resolved locally/System32 ($PeOutput)"
}

# 3. Clean isolated launch smoke test (minimal PATH without Rust/MinGW/vendor-mpv) + inkue.log health check
$TempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("inkue_pkg_e2e_" + [Guid]::NewGuid().ToString("N"))
$TempAppData = Join-Path $TempRoot "appdata"
$TempWv2 = Join-Path $TempRoot "wv2"
New-Item -ItemType Directory -Path $TempAppData, $TempWv2 -Force | Out-Null

$CleanPath = "$env:SystemRoot\System32;$env:SystemRoot;$env:SystemRoot\System32\Wbem"
$OldAppData = $env:APPDATA
$OldWv2 = $env:WEBVIEW2_USER_DATA_FOLDER
$OldPath = $env:PATH
$OldDebug = $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS

$Proc = $null
try {
    $env:APPDATA = $TempAppData
    $env:WEBVIEW2_USER_DATA_FOLDER = $TempWv2
    $env:PATH = $CleanPath
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = ""

    $Proc = Start-Process -FilePath $TargetExe -WorkingDirectory $ExeDir -PassThru
    $LogFile = Join-Path $TempAppData "Inkue\logs\inkue.log"
    $Deadline = (Get-Date).AddSeconds(15)
    $WindowReady = $false
    while ((Get-Date) -lt $Deadline) {
        if ($Proc.HasExited) {
            break
        }
        $Proc.Refresh()
        if ($Proc.MainWindowHandle -ne [IntPtr]::Zero -and (Test-Path $LogFile)) {
            $WindowReady = $true
            break
        }
        Start-Sleep -Milliseconds 300
    }

    if ($Proc.HasExited) {
        $hex = "0x{0:X8}" -f $Proc.ExitCode
        Fail-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Packaged exe exited prematurely with code $($Proc.ExitCode) ($hex) under clean PATH."
    } elseif (-not $WindowReady) {
        Fail-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Timed out waiting for main window and log file ($LogFile)."
    } else {
        # Allow up to 3s for startup log entries (libmpv / audio init) to flush
        $LogSample = ""
        $LogDeadline = (Get-Date).AddSeconds(3)
        while ((Get-Date) -lt $LogDeadline) {
            $LogSample = Get-Content $LogFile -Raw -ErrorAction SilentlyContinue
            if ($LogSample -match "libmpv loaded from" -or $LogSample -match "Failed to load libmpv" -or $LogSample -match "video output unavailable") {
                break
            }
            Start-Sleep -Milliseconds 200
        }

        $LogErrors = @()
        if ($LogSample -notmatch "libmpv loaded from") {
            $LogErrors += "missing 'libmpv loaded from'"
        }
        if ($LogSample -match "Failed to load libmpv") {
            $LogErrors += "found 'Failed to load libmpv'"
        }
        if ($LogSample -match "video output unavailable") {
            $LogErrors += "found 'video output unavailable'"
        }
        if ($LogSample -match "no audio output device") {
            $LogErrors += "found 'no audio output device'"
        }

        if ($LogErrors.Count -gt 0) {
            Fail-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Startup log degraded under clean PATH ($($LogErrors -join '; ')). Log excerpt: $($LogSample.Substring(0, [Math]::Min(400, $LogSample.Length)))"
        } else {
            Pass-Check "t1_f8_packaged_or_built_exe_launches_cleanly" "Launched cleanly under isolated PATH/APPDATA; libmpv & audio initialized cleanly ($(($LogSample | Measure-Object -Line).Lines) log lines)."
        }
    }
} finally {
    if ($Proc -and -not $Proc.HasExited) {
        $prevKillEap = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        & taskkill /F /T /PID $Proc.Id 2>$null | Out-Null
        $ErrorActionPreference = $prevKillEap
        $Proc.WaitForExit(5000) | Out-Null
    }
    $env:APPDATA = $OldAppData
    $env:WEBVIEW2_USER_DATA_FOLDER = $OldWv2
    $env:PATH = $OldPath
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = $OldDebug
    Start-Sleep -Milliseconds 300
    Remove-Item -Path $TempRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "[Packaging E2E] Summary: $Passed passed, $Failed failed"
if ($Failed -gt 0) { exit 1 }
exit 0
