<#
.SYNOPSIS
  Yggdryl Cross-Platform PowerShell Installer (Windows, macOS & Linux pwsh)

.DESCRIPTION
  Installs the Yggdryl Node.js CLI (`yggdryl`), optimized Rust WebAssembly core (`@yggdryl/wasm`),
  interactive Web Workbench (`@yggdryl/site`), and native `yggdryl-daemon` service binary.

  Quick one-liner (Windows PowerShell):
    irm https://platob.github.io/yggdryl/install.ps1 | iex
    irm https://raw.githubusercontent.com/Platob/yggdryl/main/install.ps1 | iex

  Local / parameterized usage:
    .\install.ps1 [-Version latest] [-InstallDir "$HOME\.yggdryl"] [-FromSource] [-WasmOnly] [-NoModifyPath] [-NoVerify] [-Uninstall]
#>
[CmdletBinding()]
param(
  [string]$Version = $(if ($env:YGGDRYL_VERSION) { $env:YGGDRYL_VERSION } else { "latest" }),
  [string]$InstallDir = $(if ($env:YGGDRYL_INSTALL_DIR) { $env:YGGDRYL_INSTALL_DIR } else { Join-Path $HOME ".yggdryl" }),
  [switch]$FromSource,
  [switch]$WasmOnly,
  [switch]$NoModifyPath,
  [switch]$NoVerify,
  [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$RepoSlug = if ($env:YGGDRYL_REPO) { $env:YGGDRYL_REPO } else { "Platob/yggdryl" }
$GithubUrl = "https://github.com/$RepoSlug"
$BinDir = Join-Path $InstallDir "bin"
$RuntimeDir = Join-Path $InstallDir "runtime"

function Write-Step([string]$Msg) { Write-Host "==> " -ForegroundColor Cyan -NoNewline; Write-Host $Msg }
function Write-Ok([string]$Msg)   { Write-Host " [OK] " -ForegroundColor Green -NoNewline; Write-Host $Msg }
function Write-Warn([string]$Msg) { Write-Host " [!]  " -ForegroundColor Yellow -NoNewline; Write-Host $Msg }

function Remove-UserPathEntry([string]$TargetBin) {
  if ($IsLinux -or $IsMacOS) { return }
  $currentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if (-not $currentUserPath) { return }
  $normalizedTarget = $TargetBin.TrimEnd('\', '/')
  $parts = $currentUserPath -split ';' | Where-Object {
    $_ -and ($_.Trim().TrimEnd('\', '/') -ne $normalizedTarget)
  }
  [Environment]::SetEnvironmentVariable("Path", ($parts -join ';'), "User")
}

if ($Uninstall) {
  Write-Step "Uninstalling Yggdryl from $InstallDir..."
  $existingCmd = Join-Path $BinDir "yggdryl.cmd"
  if (Test-Path $existingCmd) {
    try { & $existingCmd serve --stop *>$null } catch {}
  }
  foreach ($p in @($RuntimeDir, (Join-Path $BinDir "yggdryl.cmd"), (Join-Path $BinDir "yggdryl.ps1"), (Join-Path $BinDir "yggdryl"), (Join-Path $BinDir "yggdryl-daemon.exe"), (Join-Path $BinDir "duckdb.dll"))) {
    if (Test-Path $p) { Remove-Item -Recurse -Force $p -ErrorAction SilentlyContinue }
  }
  if (-not $NoModifyPath) {
    Remove-UserPathEntry $BinDir
  }
  Write-Ok "Yggdryl runtime and shims uninstalled cleanly."
  return
}

function Assert-NodeRuntime {
  $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
  if (-not $nodeCmd) {
    throw "Node.js (>= 20.0.0) is required. Install Node 20+ from https://nodejs.org/ and re-run."
  }
  $verRaw = (& node -p "process.versions.node.split('.')[0]").Trim()
  if ([int]$verRaw -lt 20) {
    $fullVer = (& node -v).Trim()
    throw "Found Node.js $fullVer, but Yggdryl requires Node.js >= 20.0.0."
  }
}

function Get-ArtifactDescriptor {
  $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
  $normArch = switch ($arch) {
    "x64"   { "x86_64" }
    "arm64" { "aarch64" }
    default { throw "Unsupported CPU architecture: $arch" }
  }

  $isWin = ($env:OS -eq "Windows_NT") -or ([System.Environment]::OSVersion.Platform -eq "Win32NT")
  if ($isWin) {
    return @{
      Os = "windows"
      Arch = $normArch
      Name = "yggdryl-windows-$normArch"
      Ext = "zip"
      DaemonBin = "yggdryl-daemon.exe"
    }
  } elseif ($IsMacOS) {
    return @{
      Os = "macos"
      Arch = $normArch
      Name = "yggdryl-macos-$normArch"
      Ext = "tar.gz"
      DaemonBin = "yggdryl-daemon"
    }
  } else {
    return @{
      Os = "linux"
      Arch = $normArch
      Name = "yggdryl-linux-$normArch"
      Ext = "tar.gz"
      DaemonBin = "yggdryl-daemon"
    }
  }
}

function Write-LauncherShims {
  New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

  # 1. Windows CMD shim (`yggdryl.cmd`)
  $cmdShim = @"
@echo off
setlocal
set "YGGDRYL_INSTALL_ROOT=%~dp0.."
if not defined YGGDRYL_WASM_PATH set "YGGDRYL_WASM_PATH=%YGGDRYL_INSTALL_ROOT%\runtime\node\wasm\wasm\yggdryl_wasm.wasm"
if not defined YGGDRYL_DAEMON_BIN if exist "%~dp0yggdryl-daemon.exe" set "YGGDRYL_DAEMON_BIN=%~dp0yggdryl-daemon.exe"
node "%YGGDRYL_INSTALL_ROOT%\runtime\node\cli\dist\index.js" %*
"@
  Set-Content -Path (Join-Path $BinDir "yggdryl.cmd") -Value $cmdShim -Encoding Ascii

  # 2. PowerShell shim (`yggdryl.ps1`)
  $ps1Shim = @'
$installRoot = Split-Path -Parent $PSScriptRoot
if (-not $env:YGGDRYL_WASM_PATH) {
  $env:YGGDRYL_WASM_PATH = Join-Path $installRoot "runtime\node\wasm\wasm\yggdryl_wasm.wasm"
}
$daemonExe = Join-Path $PSScriptRoot "yggdryl-daemon.exe"
if ((-not $env:YGGDRYL_DAEMON_BIN) -and (Test-Path $daemonExe)) {
  $env:YGGDRYL_DAEMON_BIN = $daemonExe
}
& node (Join-Path $installRoot "runtime\node\cli\dist\index.js") @args
exit $LASTEXITCODE
'@
  Set-Content -Path (Join-Path $BinDir "yggdryl.ps1") -Value $ps1Shim -Encoding UTF8

  # 3. POSIX shim (`yggdryl`) for Git Bash / WSL / macOS / Linux pwsh
  $shShim = @"
#!/usr/bin/env sh
INSTALL_ROOT="`$(CDPATH= cd -- "`$(dirname -- "`$0")/.." && pwd)"
export YGGDRYL_WASM_PATH="`${YGGDRYL_WASM_PATH:-`${INSTALL_ROOT}/runtime/node/wasm/wasm/yggdryl_wasm.wasm}"
if [ -f "`${INSTALL_ROOT}/bin/yggdryl-daemon.exe" ] && [ -z "`${YGGDRYL_DAEMON_BIN:-}" ]; then
  export YGGDRYL_DAEMON_BIN="`${INSTALL_ROOT}/bin/yggdryl-daemon.exe"
elif [ -x "`${INSTALL_ROOT}/bin/yggdryl-daemon" ] && [ -z "`${YGGDRYL_DAEMON_BIN:-}" ]; then
  export YGGDRYL_DAEMON_BIN="`${INSTALL_ROOT}/bin/yggdryl-daemon"
fi
exec node "`${INSTALL_ROOT}/runtime/node/cli/dist/index.js" "`$@"
"@
  [System.IO.File]::WriteAllText((Join-Path $BinDir "yggdryl"), ($shShim -replace "`r`n", "`n"))
}

function Stage-FromBuiltWorkspace([string]$SrcRoot) {
  Write-Step "Staging Yggdryl runtime into $InstallDir..."
  if (Test-Path $RuntimeDir) { Remove-Item -Recurse -Force $RuntimeDir }
  New-Item -ItemType Directory -Force -Path $BinDir, (Join-Path $RuntimeDir "node\wasm"), (Join-Path $RuntimeDir "node\site"), (Join-Path $RuntimeDir "node\cli") | Out-Null

  Copy-Item (Join-Path $SrcRoot "node\package.json") (Join-Path $RuntimeDir "node\package.json") -Force
  $lockFile = Join-Path $SrcRoot "node\package-lock.json"
  if (Test-Path $lockFile) {
    Copy-Item $lockFile (Join-Path $RuntimeDir "node\package-lock.json") -Force
  }

  Copy-Item (Join-Path $SrcRoot "node\wasm\package.json") (Join-Path $RuntimeDir "node\wasm\") -Force
  Copy-Item -Recurse (Join-Path $SrcRoot "node\wasm\dist") (Join-Path $RuntimeDir "node\wasm\dist") -Force
  Copy-Item -Recurse (Join-Path $SrcRoot "node\wasm\wasm") (Join-Path $RuntimeDir "node\wasm\wasm") -Force

  Copy-Item (Join-Path $SrcRoot "node\site\package.json") (Join-Path $RuntimeDir "node\site\") -Force
  Copy-Item -Recurse (Join-Path $SrcRoot "node\site\dist") (Join-Path $RuntimeDir "node\site\dist") -Force

  Copy-Item (Join-Path $SrcRoot "node\cli\package.json") (Join-Path $RuntimeDir "node\cli\") -Force
  Copy-Item -Recurse (Join-Path $SrcRoot "node\cli\dist") (Join-Path $RuntimeDir "node\cli\dist") -Force

  Push-Location (Join-Path $RuntimeDir "node")
  try {
    & npm install --omit=dev --no-audit --no-fund --silent | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "npm install --omit=dev failed" }
  } finally {
    Pop-Location
  }

  foreach ($profileDir in @("release", "debug")) {
    $daemonCandidate = Join-Path $SrcRoot "rust\target\$profileDir\yggdryl-daemon.exe"
    if (Test-Path $daemonCandidate) {
      Copy-Item $daemonCandidate (Join-Path $BinDir "yggdryl-daemon.exe") -Force
      $dllCandidate = Join-Path $SrcRoot "rust\target\$profileDir\duckdb.dll"
      if (Test-Path $dllCandidate) {
        Copy-Item $dllCandidate (Join-Path $BinDir "duckdb.dll") -Force
      }
      break
    }
  }

  Write-LauncherShims
}

function Try-InstallFromRelease([hashtable]$Artifact) {
  $archiveFile = "$($Artifact.Name).$($Artifact.Ext)"
  $baseDl = if ($Version -eq "latest") {
    "$GithubUrl/releases/latest/download"
  } else {
    $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
    "$GithubUrl/releases/download/$tag"
  }

  $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("yggdryl-dl-" + [guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
  try {
    $archivePath = Join-Path $tmpDir $archiveFile
    Write-Step "Checking prebuilt GitHub Release ($archiveFile)..."
    try {
      Invoke-WebRequest -Uri "$baseDl/$archiveFile" -OutFile $archivePath -UseBasicParsing
    } catch {
      return $false
    }

    $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
    try {
      Invoke-WebRequest -Uri "$baseDl/SHA256SUMS.txt" -OutFile $sumsPath -UseBasicParsing
      $line = Get-Content $sumsPath | Where-Object { $_ -match [regex]::Escape($archiveFile) } | Select-Object -First 1
      if ($line) {
        $expected = ($line -split '\s+')[0].Trim().ToLowerInvariant()
        $actual = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($expected -and ($expected -ne $actual)) {
          throw "SHA-256 checksum mismatch for $archiveFile (expected $expected, got $actual)"
        }
        Write-Ok "Verified SHA-256 checksum ($actual)"
      }
    } catch {
      if ($_.Exception.Message -like "*checksum mismatch*") { throw }
    }

    $extractDir = Join-Path $tmpDir "extracted"
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
    if ($Artifact.Ext -eq "zip") {
      Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force
    } else {
      & tar -xzf $archivePath -C $extractDir
    }

    if (Test-Path $RuntimeDir) { Remove-Item -Recurse -Force $RuntimeDir }
    New-Item -ItemType Directory -Force -Path $BinDir, $RuntimeDir | Out-Null

    $extractedBin = Join-Path $extractDir "bin"
    if (Test-Path $extractedBin) {
      Get-ChildItem -Path $extractedBin -File | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $BinDir $_.Name) -Force
      }
    }

    $extractedNode = Join-Path $extractDir "node"
    if (Test-Path $extractedNode) {
      Copy-Item -Recurse $extractedNode (Join-Path $RuntimeDir "node") -Force
      if (-not (Test-Path (Join-Path $RuntimeDir "node\node_modules"))) {
        Push-Location (Join-Path $RuntimeDir "node")
        try { & npm install --omit=dev --no-audit --no-fund --silent | Out-Null } finally { Pop-Location }
      }
    }

    Write-LauncherShims
    Write-Ok "Installed prebuilt Yggdryl release ($($Artifact.Name))"
    return $true
  } finally {
    Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
  }
}

function Expand-GzipFile([string]$GzPath, [string]$OutPath) {
  $outParent = Split-Path -Parent $OutPath
  New-Item -ItemType Directory -Force -Path $outParent | Out-Null
  $inStream = [System.IO.File]::OpenRead($GzPath)
  try {
    $gzStream = New-Object System.IO.Compression.GZipStream($inStream, [System.IO.Compression.CompressionMode]::Decompress)
    try {
      $outStream = [System.IO.File]::Create($OutPath)
      try {
        $gzStream.CopyTo($outStream)
      } finally {
        $outStream.Dispose()
      }
    } finally {
      $gzStream.Dispose()
    }
  } finally {
    $inStream.Dispose()
  }
}

function Install-FromSource {
  $localRepo = $null
  $cwdCargo = Join-Path (Get-Location).Path "rust\Cargo.toml"
  $cwdNode = Join-Path (Get-Location).Path "node\package.json"
  if ((Test-Path $cwdCargo) -and (Test-Path $cwdNode)) {
    $localRepo = (Get-Location).Path
  } elseif ($PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot "rust\Cargo.toml")) -and (Test-Path (Join-Path $PSScriptRoot "node\package.json"))) {
    $localRepo = $PSScriptRoot
  }

  $tmpClone = $null
  try {
    if ($localRepo) {
      Write-Step "Using local Yggdryl repository at $localRepo"
      $srcDir = $localRepo
    } else {
      if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        throw "git is required to clone Yggdryl source from $GithubUrl"
      }
      $tmpClone = Join-Path ([System.IO.Path]::GetTempPath()) ("yggdryl-src-" + [guid]::NewGuid().ToString("N"))
      Write-Step "Cloning $GithubUrl..."
      & git clone --depth 1 "$GithubUrl.git" $tmpClone
      if ($LASTEXITCODE -ne 0) { throw "git clone failed" }
      $srcDir = $tmpClone
    }

    $stagedWasm = Join-Path $srcDir "node\wasm\wasm\yggdryl_wasm.wasm"
    $releaseWasm = Join-Path $srcDir "rust\target\wasm32-wasip1\release\yggdryl_wasm.wasm"
    $docsGzWasm = Join-Path $srcDir "docs\assets\yggdryl_wasm.wasm.gz"
    $hasWasm = (Test-Path $stagedWasm) -or (Test-Path $releaseWasm)

    $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
    if (-not $hasWasm) {
      if ($cargoCmd) {
        if (Get-Command rustup -ErrorAction SilentlyContinue) {
          & rustup target add wasm32-wasip1 *>$null
        }
        Write-Step "Compiling yggdryl-wasm (wasm32-wasip1 --release)..."
        & cargo build --manifest-path (Join-Path $srcDir "rust\Cargo.toml") -p yggdryl-wasm --target wasm32-wasip1 --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build yggdryl-wasm failed" }
      } elseif (Test-Path $docsGzWasm) {
        Write-Step "Unpacking precompiled yggdryl_wasm.wasm from docs/assets/yggdryl_wasm.wasm.gz..."
        Expand-GzipFile -GzPath $docsGzWasm -OutPath $stagedWasm
      } else {
        throw "Rust toolchain (cargo) not found and precompiled WASM bundle missing. Install Rust from https://rustup.rs/"
      }
    }

    $hasDaemon = (Test-Path (Join-Path $srcDir "rust\target\release\yggdryl-daemon.exe")) -or (Test-Path (Join-Path $srcDir "rust\target\debug\yggdryl-daemon.exe"))
    if ((-not $WasmOnly) -and (-not $hasDaemon) -and $cargoCmd) {
      Write-Step "Compiling native yggdryl-daemon (--release)..."
      & cargo build --manifest-path (Join-Path $srcDir "rust\Cargo.toml") -p yggdryl-daemon --release
      if ($LASTEXITCODE -ne 0) {
        Write-Warn "Native daemon compilation skipped; zero-daemon @yggdryl/wasm runtime remains active."
      }
    }

    $cliBuilt = Test-Path (Join-Path $srcDir "node\cli\dist\index.js")
    $wasmBuilt = Test-Path (Join-Path $srcDir "node\wasm\dist\index.js")
    $siteBuilt = Test-Path (Join-Path $srcDir "node\site\dist\index.js")
    if ((-not $cliBuilt) -or (-not $wasmBuilt) -or (-not $siteBuilt)) {
      Write-Step "Building /node workspace (@yggdryl/wasm, @yggdryl/site, yggdryl CLI)..."
      Push-Location (Join-Path $srcDir "node")
      try {
        & npm install --no-audit --no-fund
        if ($LASTEXITCODE -ne 0) { throw "npm install failed" }
        & npm run build
        if ($LASTEXITCODE -ne 0) { throw "npm run build failed" }
      } finally {
        Pop-Location
      }
    }

    Stage-FromBuiltWorkspace -SrcRoot $srcDir
    Write-Ok "Installed Yggdryl into $InstallDir"
  } finally {
    if ($tmpClone -and (Test-Path $tmpClone)) {
      Remove-Item -Recurse -Force $tmpClone -ErrorAction SilentlyContinue
    }
  }
}

function Add-ToUserPath {
  if ($NoModifyPath) { return }
  if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -eq $BinDir.TrimEnd('\') })) {
    $env:Path = "$BinDir;$env:Path"
  }
  if (-not ($IsLinux -or $IsMacOS)) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $exists = ($userPath -split ';') | Where-Object { $_.Trim().TrimEnd('\') -eq $BinDir.TrimEnd('\') }
    if (-not $exists) {
      $newPath = if ($userPath) { "$BinDir;$userPath" } else { $BinDir }
      [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
      Write-Ok "Added $BinDir to User PATH"
    }
  }
}

Write-Host ""
Write-Host "  Yggdryl Installer " -ForegroundColor Cyan -NoNewline
Write-Host "(3-Tier Inference | UUIDv7 @A2A Agents | Arrow/DuckDB/Iceberg v3)" -ForegroundColor DarkGray
Write-Host ""

Assert-NodeRuntime
$artifact = Get-ArtifactDescriptor

if ($FromSource) {
  Install-FromSource
} else {
  if (-not (Try-InstallFromRelease -Artifact $artifact)) {
    Write-Step "Prebuilt release archive not yet published for $($artifact.Name); installing from repository..."
    Install-FromSource
  }
}

Add-ToUserPath

if (-not $NoVerify) {
  $shimToTest = if (Test-Path (Join-Path $BinDir "yggdryl.cmd")) { Join-Path $BinDir "yggdryl.cmd" } else { Join-Path $BinDir "yggdryl.ps1" }
  $verOut = (& $shimToTest --version).Trim()
  if ($LASTEXITCODE -ne 0) { throw "Post-install verification failed" }
  Write-Ok "Verified yggdryl CLI v$verOut"
}

Write-Host ""
Write-Host "Yggdryl is installed and ready!" -ForegroundColor Green
Write-Host "  Location: $BinDir"
Write-Host "  Web App:  https://platob.github.io/yggdryl/"
Write-Host ""
Write-Host "Try it right now:"
Write-Host "  yggdryl status" -ForegroundColor Cyan
Write-Host "  yggdryl models recommend" -ForegroundColor Cyan
Write-Host "  yggdryl site --open" -ForegroundColor Cyan
Write-Host "  yggdryl tui" -ForegroundColor Cyan
Write-Host ""
