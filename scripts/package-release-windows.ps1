<#
.SYNOPSIS
    Package all three Windows release archives for emo:
      - emo-<ver>-windows-x64.zip
      - emo-app-<ver>-windows-x64.zip
      - emo-plugins-<ver>-windows-x64.zip   (all 8 standalone plugins, including harness)
      - INSTALL.md
      - SHA256SUMS

.DESCRIPTION
    Builds (when -Build is specified) or collects prebuilt Windows binaries
    (emo.exe, emo-desktop.exe, and all 8 standalone plugin .exes), packages
    them into clean human-friendly platform-slug ZIP archives, writes and
    verifies SHA256SUMS (LF line endings for cross-platform sha256sum checks),
    and smoke-tests the extracted artifacts.
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Target = "windows-x64",
    [string]$OutDir = "",
    [string]$EmoBin = "",
    [string]$DesktopBin = "",
    [string]$PluginsTargetDir = "",
    [switch]$SkipApp,
    [switch]$Build,
    [switch]$SkipBuild,
    [int]$CargoBuildJobs = 2
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Plugins = @("wechat", "whatsapp", "telegram", "feishu", "dingtalk", "slack", "email", "harness")
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot = (Resolve-Path (Join-Path $ScriptDir "..")).Path

if ($Build -and $SkipBuild) {
    throw "-Build and -SkipBuild are mutually exclusive"
}

function Read-WorkspaceVersion {
    param([string]$CargoTomlPath)
    $inWs = $false
    foreach ($line in Get-Content -LiteralPath $CargoTomlPath) {
        if ($line -match '^\[workspace\.package\]') {
            $inWs = $true
            continue
        }
        if ($line -match '^\[') {
            $inWs = $false
        }
        if ($inWs -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    throw "unable to read workspace version from $CargoTomlPath"
}

function Assert-SafeToken {
    param([string]$Label, [string]$Value)
    if ([string]::IsNullOrWhiteSpace($Value)) {
        throw "$Label must not be empty"
    }
    if ($Value -match '[/\\\s]' -or $Value.Contains("..")) {
        throw "$Label contains invalid characters: $Value"
    }
}

function Resolve-PlatformSlug {
    param([string]$Raw)
    switch ($Raw) {
        "x86_64-pc-windows-msvc"    { return "windows-x64" }
        "x86_64-pc-windows-gnu"     { return "windows-x64" }
        "windows-x64"               { return "windows-x64" }
        "aarch64-pc-windows-msvc"   { return "windows-arm64" }
        "aarch64-pc-windows-gnu"    { return "windows-arm64" }
        "windows-arm64"             { return "windows-arm64" }
        "aarch64-apple-darwin"      { return "macos-arm64" }
        "arm64-apple-darwin"        { return "macos-arm64" }
        "macos-arm64"               { return "macos-arm64" }
        "x86_64-apple-darwin"       { return "macos-x64" }
        "macos-x64"                 { return "macos-x64" }
        "x86_64-unknown-linux-gnu"  { return "linux-x64" }
        "x86_64-unknown-linux-musl" { return "linux-x64" }
        "linux-x64"                 { return "linux-x64" }
        "aarch64-unknown-linux-gnu" { return "linux-arm64" }
        "aarch64-unknown-linux-musl"{ return "linux-arm64" }
        "linux-arm64"               { return "linux-arm64" }
        default                     { return $Raw }
    }
}

function Write-Utf8LfFile {
    param([string]$Path, [string]$Content)
    $normalized = $Content -replace "`r`n", "`n"
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $normalized, $utf8NoBom)
}

function Get-InstallMdContent {
    param([string]$Ver)
    $template = @'
# Installing emo v__VERSION__

## Release Assets

| Platform | CLI + Daemon + MCP | Native Desktop App | 8 Standalone Plugins |
| :--- | :--- | :--- | :--- |
| **macOS (Apple Silicon)** | `emo-__VERSION__-macos-arm64.tar.gz` | `emo-app-__VERSION__-macos-arm64.tar.gz` | `emo-plugins-__VERSION__-macos-arm64.tar.gz` |
| **Windows (x64)** | `emo-__VERSION__-windows-x64.zip` | `emo-app-__VERSION__-windows-x64.zip` | `emo-plugins-__VERSION__-windows-x64.zip` |
| **Linux (x64)** | `emo-__VERSION__-linux-x64.tar.gz` | `emo-app-__VERSION__-linux-x64.tar.gz` | `emo-plugins-__VERSION__-linux-x64.tar.gz` |

## 1. Verify download checksums

```powershell
# Windows (PowerShell)
Get-FileHash emo-__VERSION__-windows-x64.zip -Algorithm SHA256
Get-FileHash emo-app-__VERSION__-windows-x64.zip -Algorithm SHA256
Get-FileHash emo-plugins-__VERSION__-windows-x64.zip -Algorithm SHA256
```

```sh
# macOS / Linux
shasum -a 256 -c SHA256SUMS --ignore-missing
# or: sha256sum -c SHA256SUMS --ignore-missing
```

## 2. Install the `emo` single binary (CLI + daemon + MCP + UI)

```powershell
Expand-Archive emo-__VERSION__-windows-x64.zip -DestinationPath .
New-Item -ItemType Directory -Force "$env:USERPROFILE\.emo\bin" | Out-Null
Copy-Item "emo-__VERSION__-windows-x64\emo.exe" "$env:USERPROFILE\.emo\bin\emo.exe" -Force

# Register MCP & SKILL.md for installed AI harnesses (preview first)
& "$env:USERPROFILE\.emo\bin\emo.exe" setup --dry-run
& "$env:USERPROFILE\.emo\bin\emo.exe" setup

# Start the single resident local daemon and verify health
& "$env:USERPROFILE\.emo\bin\emo.exe" daemon start
& "$env:USERPROFILE\.emo\bin\emo.exe" doctor
```

## 3. Install standalone channel & AI Harness plugins (optional, disabled by default)

```powershell
Expand-Archive emo-plugins-__VERSION__-windows-x64.zip -DestinationPath .

# Install any combination of: wechat whatsapp telegram feishu dingtalk slack email harness
foreach ($id in @("wechat","whatsapp","telegram","feishu","dingtalk","slack","email","harness")) {
  & "$env:USERPROFILE\.emo\bin\emo.exe" plugin install "emo-plugins-__VERSION__-windows-x64\$id"
}

# Enable the channels you want to use
& "$env:USERPROFILE\.emo\bin\emo.exe" plugin enable feishu
& "$env:USERPROFILE\.emo\bin\emo.exe" plugin list
```

## 4. Install Native Desktop App (`emo-app`)

```powershell
Expand-Archive emo-app-__VERSION__-windows-x64.zip -DestinationPath "$env:LOCALAPPDATA\Programs\emo"
Start-Process "$env:LOCALAPPDATA\Programs\emo\emo-app-__VERSION__-windows-x64\emo-desktop.exe"
```

## Privacy & Security Guarantees

- **Zero disk message bodies & avatars**: all message content and avatar images stay strictly in bounded RAM inside `emo-daemon` and are cleared on exit.
- **Local-only**: local-only named pipe on Windows, private Unix socket (`0600`) on macOS/Linux, and `127.0.0.1` random-token loopback only; no public port, no relay, no telemetry.
- **Explicit human approval**: outbound sends require single-use human approval unless explicitly authorized per target with anti-loop circuit breaking.
'@
    return $template.Replace("__VERSION__", $Ver)
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Read-WorkspaceVersion -CargoTomlPath (Join-Path $RepoRoot "Cargo.toml")
}
$Version = $Version.TrimStart("v")
$Target = Resolve-PlatformSlug -Raw $Target
Assert-SafeToken -Label "Version" -Value $Version
Assert-SafeToken -Label "Target" -Value $Target

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot "target\release-dist"
}
if ([string]::IsNullOrWhiteSpace($PluginsTargetDir)) {
    $PluginsTargetDir = Join-Path $RepoRoot "target\plugins"
}
if ([string]::IsNullOrWhiteSpace($EmoBin)) {
    if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
        $EmoBin = Join-Path $env:CARGO_TARGET_DIR "release\emo.exe"
    } else {
        $EmoBin = Join-Path $RepoRoot "target\release\emo.exe"
    }
}

if ($Build) {
    $env:CARGO_BUILD_JOBS = "$CargoBuildJobs"
    Write-Host "==> Building release emo.exe (CARGO_BUILD_JOBS=$CargoBuildJobs)"
    & cargo build --release --locked --manifest-path (Join-Path $RepoRoot "Cargo.toml") --bin emo
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release --bin emo failed with exit code $LASTEXITCODE"
    }

    Write-Host "==> Building $($Plugins.Count) standalone Windows plugins (CARGO_TARGET_DIR=$PluginsTargetDir)"
    $prevTargetDir = $env:CARGO_TARGET_DIR
    try {
        $env:CARGO_TARGET_DIR = $PluginsTargetDir
        foreach ($id in $Plugins) {
            Write-Host "    building emo-plugin-$id"
            $manifestPath = Join-Path $RepoRoot "plugins\emo-plugin-$id\Cargo.toml"
            & cargo build --release --locked --manifest-path $manifestPath
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build failed for emo-plugin-$id with exit code $LASTEXITCODE"
            }
        }
    } finally {
        if ($null -eq $prevTargetDir) {
            Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_TARGET_DIR = $prevTargetDir
        }
    }
}

if (-not (Test-Path -LiteralPath $EmoBin -PathType Leaf)) {
    throw "emo.exe binary not found: $EmoBin (run with -Build or build release first)"
}
$EmoBin = (Resolve-Path -LiteralPath $EmoBin).Path

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

$CorePrefix = "emo-$Version-$Target"
$PluginsPrefix = "emo-plugins-$Version-$Target"
$AppPrefix = "emo-app-$Version-$Target"

$CoreZip = "$CorePrefix.zip"
$PluginsZip = "$PluginsPrefix.zip"
$AppZip = "$AppPrefix.zip"

$CoreZipPath = Join-Path $OutDir $CoreZip
$PluginsZipPath = Join-Path $OutDir $PluginsZip
$AppZipPath = Join-Path $OutDir $AppZip

$InstallMdContent = Get-InstallMdContent -Ver $Version

$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("emo-win-release-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null

try {
    # 1. Stage & archive core emo.exe
    Write-Host "==> Staging $CorePrefix"
    $CoreStage = Join-Path $WorkDir "stage-core\$CorePrefix"
    New-Item -ItemType Directory -Path $CoreStage -Force | Out-Null
    Copy-Item -LiteralPath $EmoBin -Destination (Join-Path $CoreStage "emo.exe") -Force
    Write-Utf8LfFile -Path (Join-Path $CoreStage "INSTALL.md") -Content $InstallMdContent

    if (Test-Path -LiteralPath $CoreZipPath) {
        Remove-Item -LiteralPath $CoreZipPath -Force
    }
    Compress-Archive -Path $CoreStage -DestinationPath $CoreZipPath -CompressionLevel Optimal -Force

    # 2. Stage & archive all 8 standalone Windows plugins
    Write-Host "==> Staging $PluginsPrefix"
    $PluginsStage = Join-Path $WorkDir "stage-plugins\$PluginsPrefix"
    New-Item -ItemType Directory -Path $PluginsStage -Force | Out-Null
    Write-Utf8LfFile -Path (Join-Path $PluginsStage "INSTALL.md") -Content $InstallMdContent

    foreach ($id in $Plugins) {
        $srcManifest = Join-Path $RepoRoot "plugins\emo-plugin-$id\plugin.json"
        $srcBin = Join-Path $PluginsTargetDir "release\emo-plugin-$id.exe"
        if (-not (Test-Path -LiteralPath $srcManifest -PathType Leaf)) {
            throw "missing plugin manifest for ${id}: $srcManifest"
        }
        if (-not (Test-Path -LiteralPath $srcBin -PathType Leaf)) {
            throw "missing plugin binary for ${id}: $srcBin (run with -Build or build plugins first)"
        }
        $pkgDir = Join-Path $PluginsStage "$id\bin"
        New-Item -ItemType Directory -Path $pkgDir -Force | Out-Null
        Copy-Item -LiteralPath $srcManifest -Destination (Join-Path $PluginsStage "$id\plugin.json") -Force
        Copy-Item -LiteralPath $srcBin -Destination (Join-Path $pkgDir "emo-plugin-$id.exe") -Force
    }

    if (Test-Path -LiteralPath $PluginsZipPath) {
        Remove-Item -LiteralPath $PluginsZipPath -Force
    }
    Compress-Archive -Path $PluginsStage -DestinationPath $PluginsZipPath -CompressionLevel Optimal -Force

    # 3. Package Windows desktop app (emo-app-<ver>-windows-x64.zip)
    $PackageApp = -not $SkipApp
    if ($PackageApp) {
        Write-Host "==> Packaging $AppPrefix"
        $appArgs = @{
            Version        = $Version
            Target         = $Target
            OutDir         = $OutDir
            EmoBin         = $EmoBin
            CargoBuildJobs = $CargoBuildJobs
        }
        if (-not [string]::IsNullOrWhiteSpace($DesktopBin)) {
            $appArgs["DesktopBin"] = $DesktopBin
        }
        if ($SkipBuild) {
            $appArgs["SkipBuild"] = $true
        }
        & (Join-Path $ScriptDir "package-desktop-windows.ps1") @appArgs
        $standaloneSha = "$AppZipPath.sha256"
        if (Test-Path -LiteralPath $standaloneSha) {
            Remove-Item -LiteralPath $standaloneSha -Force
        }
        if (-not (Test-Path -LiteralPath $AppZipPath -PathType Leaf)) {
            throw "expected desktop archive not created: $AppZipPath"
        }
    }

    # 4. Write INSTALL.md and unified SHA256SUMS (LF endings, sorted by filename)
    $InstallMdOut = Join-Path $OutDir "INSTALL.md"
    Write-Utf8LfFile -Path $InstallMdOut -Content $InstallMdContent

    $Archives = @($CoreZip, $PluginsZip)
    if ($PackageApp) {
        $Archives += $AppZip
    }
    $Archives = $Archives | Sort-Object

    $SumLines = @()
    foreach ($name in $Archives) {
        $hash = (Get-FileHash -LiteralPath (Join-Path $OutDir $name) -Algorithm SHA256).Hash.ToLowerInvariant()
        $SumLines += "$hash  $name"
    }
    $SumsPath = Join-Path $OutDir "SHA256SUMS"
    Write-Utf8LfFile -Path $SumsPath -Content (($SumLines -join "`n") + "`n")

    # Verify SHA256SUMS
    Write-Host "==> Verifying SHA256SUMS"
    foreach ($line in (Get-Content -LiteralPath $SumsPath)) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $parts = $line -split '\s+', 2
        $expectedHash = $parts[0]
        $fileName = $parts[1]
        $actualHash = (Get-FileHash -LiteralPath (Join-Path $OutDir $fileName) -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) {
            throw "SHA256 mismatch for ${fileName}: expected $expectedHash, got $actualHash"
        }
        Write-Host "    $fileName : OK"
    }

    # 5. Smoke-test extracted core & plugins archives
    Write-Host "==> Smoke-testing extracted Windows release artifacts"
    $VerifyDir = Join-Path $WorkDir "verify"
    $VerifyCore = Join-Path $VerifyDir "core"
    $VerifyPlugins = Join-Path $VerifyDir "plugins"
    $VerifyHome = Join-Path $VerifyDir "emo-home"
    New-Item -ItemType Directory -Path $VerifyCore, $VerifyPlugins, $VerifyHome -Force | Out-Null

    Expand-Archive -LiteralPath $CoreZipPath -DestinationPath $VerifyCore -Force
    $ExtractedEmo = Join-Path $VerifyCore "$CorePrefix\emo.exe"
    if (-not (Test-Path -LiteralPath $ExtractedEmo -PathType Leaf)) {
        throw "extracted emo.exe missing: $ExtractedEmo"
    }
    if (-not (Test-Path -LiteralPath (Join-Path $VerifyCore "$CorePrefix\INSTALL.md") -PathType Leaf)) {
        throw "extracted core archive missing INSTALL.md"
    }

    $prevEmoHome = $env:EMO_HOME
    try {
        $env:EMO_HOME = $VerifyHome
        $verOut = (& $ExtractedEmo --version | Out-String).Trim()
        if ($verOut -ne "emo $Version") {
            throw "unexpected emo.exe --version output: got '$verOut', expected 'emo $Version'"
        }
        Write-Host "    emo.exe --version: $verOut"

        $skillOut = (& $ExtractedEmo skill | Out-String)
        if ($skillOut -notmatch 'name:\s*emo') {
            throw "emo.exe skill output missing expected SKILL.md header"
        }
        Write-Host "    emo.exe skill: ok ($($skillOut.Length) chars)"

        $schemaRaw = (& $ExtractedEmo schema | Out-String)
        $schemaObj = $schemaRaw | ConvertFrom-Json
        foreach ($key in @("emo_version", "schema_version", "ipc_commands")) {
            if (-not ($schemaObj.PSObject.Properties.Name -contains $key)) {
                throw "emo.exe schema output missing key: $key"
            }
        }
        Write-Host "    emo.exe schema: ok ($($schemaRaw.Length) chars, valid JSON)"
    } finally {
        if ($null -eq $prevEmoHome) {
            Remove-Item Env:EMO_HOME -ErrorAction SilentlyContinue
        } else {
            $env:EMO_HOME = $prevEmoHome
        }
    }

    Expand-Archive -LiteralPath $PluginsZipPath -DestinationPath $VerifyPlugins -Force
    if (-not (Test-Path -LiteralPath (Join-Path $VerifyPlugins "$PluginsPrefix\INSTALL.md") -PathType Leaf)) {
        throw "extracted plugins archive missing INSTALL.md"
    }
    $verifiedCount = 0
    foreach ($id in $Plugins) {
        $pDir = Join-Path $VerifyPlugins "$PluginsPrefix\$id"
        $pManifest = Join-Path $pDir "plugin.json"
        $pBin = Join-Path $pDir "bin\emo-plugin-$id.exe"
        if (-not (Test-Path -LiteralPath $pManifest -PathType Leaf)) {
            throw "extracted plugin manifest missing: $pManifest"
        }
        if (-not (Test-Path -LiteralPath $pBin -PathType Leaf)) {
            throw "extracted plugin binary missing: $pBin"
        }
        $doc = Get-Content -LiteralPath $pManifest -Raw | ConvertFrom-Json
        if ($doc.id -ne $id) {
            throw "plugin id mismatch: $($doc.id) != $id"
        }
        if ($doc.version -ne $Version) {
            throw "plugin $id version mismatch: $($doc.version) != $Version"
        }
        $verifiedCount += 1
    }
    Write-Host "    extracted Windows plugins verified: $verifiedCount/$($Plugins.Count) (all version=$Version)"

    Write-Host "==> Windows release packaging succeeded"
    foreach ($name in $Archives) {
        $sz = (Get-Item -LiteralPath (Join-Path $OutDir $name)).Length
        Write-Host ("  {0,-48} {1,12} bytes ({2:N2} MiB)" -f $name, $sz, ($sz / 1MB))
    }
    $installSz = (Get-Item -LiteralPath $InstallMdOut).Length
    $sumsSz = (Get-Item -LiteralPath $SumsPath).Length
    Write-Host ("  {0,-48} {1,12} bytes" -f "INSTALL.md", $installSz)
    Write-Host ("  {0,-48} {1,12} bytes" -f "SHA256SUMS", $sumsSz)
} finally {
    Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue
}
