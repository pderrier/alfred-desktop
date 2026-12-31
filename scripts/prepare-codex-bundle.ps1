<#
.SYNOPSIS
    Downloads portable Node.js, installs @openai/codex, then extracts only the
    native binary + rg into src-tauri/codex-runtime/.  The JS wrapper / Node
    runtime are NOT shipped: Alfred invokes the native codex.exe directly.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts/prepare-codex-bundle.ps1
#>
param(
    [string]$NodeVersion = "v22.15.0",
    [string]$Arch = "x64"
)

$ErrorActionPreference = "Stop"

# The codex Alfred ships. Keep it equal to prepare-codex-bundle.sh, and run
# scripts/codex-tools-check.mjs on the new version before changing it.
$CodexVersion = "0.180.0"

# PS 5.1 compat: Join-Path only accepts 2 args, so chain calls for deeper paths.
function JP { param([string]$a, [string]$b) Join-Path $a $b }

$ScriptDir   = Split-Path -Parent $MyInvocation.MyCommand.Path
$TauriDir    = JP (JP $ScriptDir "..") "src-tauri"
$OutDir      = JP $TauriDir "codex-runtime"
$StageDir    = JP $env:TEMP "codex-stage"
$NodeDirName = "node-$NodeVersion-win-$Arch"
$NodeUrl     = "https://nodejs.org/dist/$NodeVersion/$NodeDirName.zip"
$ZipPath     = JP $env:TEMP "$NodeDirName.zip"

Write-Host "=== Prepare Codex Bundle ===" -ForegroundColor Cyan
Write-Host "Node version : $NodeVersion ($Arch)"
Write-Host "Output dir   : $OutDir"

# Clean previous bundle and staging area
foreach ($d in @($OutDir, $StageDir)) {
    if (Test-Path $d) { Remove-Item -Recurse -Force $d }
}
New-Item -ItemType Directory -Force $StageDir | Out-Null
New-Item -ItemType Directory -Force $OutDir | Out-Null

# 1. Download Node.js portable (needed to run npm).
if (-not (Test-Path $ZipPath)) {
    Write-Host "Downloading Node.js from $NodeUrl ..."
    Invoke-WebRequest -Uri $NodeUrl -OutFile $ZipPath -UseBasicParsing
} else {
    Write-Host "Using cached Node.js zip at $ZipPath"
}

# 2. Extract Node.js to staging dir.
Write-Host "Extracting Node.js to staging dir..."
Expand-Archive -Path $ZipPath -DestinationPath $StageDir -Force

$Nested = JP $StageDir $NodeDirName
if (Test-Path $Nested) {
    Get-ChildItem -Path $Nested | Move-Item -Destination $StageDir -Force
    Remove-Item -Recurse -Force $Nested
}

$NodeExe = JP $StageDir "node.exe"
if (-not (Test-Path $NodeExe)) {
    throw "node.exe not found at $NodeExe after extraction"
}

# 3. Install @openai/codex via npm (in staging dir).
$NpmCmd = JP $StageDir "npm.cmd"
Write-Host "Installing @openai/codex@$CodexVersion via portable npm..."
# PS 5.1 turns any native stderr line (an "npm notice") into a terminating
# error under "Stop": judge npm on its exit code instead.
$ErrorActionPreference = "Continue"
& $NpmCmd install -g "@openai/codex@$CodexVersion" --prefix="$StageDir" 2>&1 | ForEach-Object { Write-Host "$_" }
$NpmExit = $LASTEXITCODE
$ErrorActionPreference = "Stop"
if ($NpmExit -ne 0) { throw "npm install of @openai/codex@$CodexVersion failed with exit code $NpmExit" }

# 4. Locate native binary and copy to output.
# 2026-05-24: @openai/codex 0.133+ ships native binaries via npm-alias
# optional dependencies at the FLAT path
#   node_modules/@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe
# Pre-0.133 used a nested layout:
#   node_modules/@openai/codex/node_modules/@openai/codex-win32-x64/vendor/.../codex/codex.exe
# Try the new flat+bin layout first, fall back to the legacy nested+codex layout.
# Final safety net: recursive search for codex.exe under the staging dir.

$TripleNew    = JP (JP (JP (JP (JP $StageDir "node_modules") "@openai") "codex-win32-x64") "vendor") "x86_64-pc-windows-msvc"
$TripleLegacy = JP (JP (JP (JP (JP (JP (JP (JP $StageDir "node_modules") "@openai") "codex") "node_modules") "@openai") "codex-win32-x64") "vendor") "x86_64-pc-windows-msvc"

$TripleDir = $null
if (Test-Path $TripleNew) {
    $TripleDir = $TripleNew
} elseif (Test-Path $TripleLegacy) {
    $TripleDir = $TripleLegacy
}

$NativeBin = $null
if ($TripleDir) {
    $CandidateNew    = JP (JP $TripleDir "bin")   "codex.exe"
    $CandidateLegacy = JP (JP $TripleDir "codex") "codex.exe"
    if (Test-Path $CandidateNew) {
        $NativeBin = $CandidateNew
    } elseif (Test-Path $CandidateLegacy) {
        $NativeBin = $CandidateLegacy
    }
}

if (-not $NativeBin) {
    Write-Host "Expected layout not found, scanning staging tree..." -ForegroundColor Yellow
    $found = Get-ChildItem -Path $StageDir -Recurse -Filter "codex.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $found) {
        throw "codex.exe not found anywhere under $StageDir after npm install"
    }
    $NativeBin = $found.FullName
}

# Copy native binary
Copy-Item $NativeBin -Destination $OutDir
Write-Host "codex.exe OK ($NativeBin)" -ForegroundColor Green

# codex >= 0.17x runs every tool call (incl. MCP) through a sibling
# `codex-code-mode-host.exe`, resolved next to codex.exe. Without it every
# alfred-mcp tool call fails ("host executable was not found") and analyses
# produce nothing (v0.4.16 regression). Fail the build rather than ship it.
$HostBin = JP (Split-Path $NativeBin -Parent) "codex-code-mode-host.exe"
if (Test-Path $HostBin) {
    Copy-Item $HostBin -Destination $OutDir
    Write-Host "codex-code-mode-host.exe OK ($HostBin)" -ForegroundColor Green
} elseif ((Split-Path (Split-Path $NativeBin -Parent) -Leaf) -eq "bin") {
    throw "codex-code-mode-host.exe missing next to $NativeBin (required by codex >= 0.17x)"
}

# Copy rg.exe. New layout: codex-path/rg.exe. Legacy: path/rg.exe.
$RgBin = $null
if ($TripleDir) {
    $RgNew    = JP (JP $TripleDir "codex-path") "rg.exe"
    $RgLegacy = JP (JP $TripleDir "path")       "rg.exe"
    if (Test-Path $RgNew) {
        $RgBin = $RgNew
    } elseif (Test-Path $RgLegacy) {
        $RgBin = $RgLegacy
    }
}

if ($RgBin) {
    $PathDir = JP $OutDir "path"
    New-Item -ItemType Directory -Force $PathDir | Out-Null
    Copy-Item $RgBin -Destination $PathDir
    Write-Host "rg.exe OK ($RgBin)" -ForegroundColor Green
} else {
    Write-Host "WARNING: rg.exe not found in expected vendor locations" -ForegroundColor Yellow
}

# Verify version
# Same trap: a warning on stderr is neither an error nor part of the version.
$ErrorActionPreference = "Continue"
$ver = & (JP $OutDir "codex.exe") --version 2>$null
$ErrorActionPreference = "Stop"
if ("$ver".Trim() -ne "codex-cli $CodexVersion") {
    throw "bundled codex is '$ver', expected 'codex-cli $CodexVersion'"
}
Write-Host "codex version: $ver" -ForegroundColor Green

# 5. Clean up staging dir.
Remove-Item -Recurse -Force $StageDir

$Size = (Get-ChildItem -Recurse $OutDir | Measure-Object -Property Length -Sum).Sum / 1MB
Write-Host ("Bundle size: {0:N1} MB" -f $Size) -ForegroundColor Cyan
Write-Host "=== Done. Run 'cargo tauri build' to create the installer. ===" -ForegroundColor Green
