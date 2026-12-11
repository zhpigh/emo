<#
.SYNOPSIS
    Build and package the standalone Windows desktop bundle for emo:
      emo-app-<version>-<platform>.zip (default: emo-app-<version>-windows-x64.zip)

.DESCRIPTION
    Assembles emo-desktop.exe, optional sibling emo.exe, official Plan-1 Flat 2D
    Swiss Interlock multi-resolution .ico / PNG / SVG assets, and README into a
    distributable ZIP archive with SHA-256 verification.
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Target = "windows-x64",
    [string]$OutDir = "",
    [string]$DesktopBin = "",
    [string]$EmoBin = "",
    [switch]$NoBundleEmo,
    [switch]$SkipBuild,
    [int]$CargoBuildJobs = 2
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot = (Resolve-Path (Join-Path $ScriptDir "..")).Path
$AppCrateDir = Join-Path $RepoRoot "apps\emo-desktop"

function Read-DesktopVersion {
    param([string]$CargoTomlPath)
    $inPkg = $false
    foreach ($line in Get-Content -LiteralPath $CargoTomlPath) {
        if ($line -match '^\[package\]') {
            $inPkg = $true
            continue
        }
        if ($line -match '^\[') {
            $inPkg = $false
        }
        if ($inPkg -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    throw "unable to read version from $CargoTomlPath"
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

function Resolve-PythonCommand {
    foreach ($candidate in @("python", "python3", "py")) {
        $cmd = Get-Command $candidate -ErrorAction SilentlyContinue
        if ($null -ne $cmd) {
            return $candidate
        }
    }
    throw "python or python3 is required to generate Plan-1 Windows .ico and PNG assets"
}

function Resolve-EmoBinary {
    if (-not [string]::IsNullOrWhiteSpace($EmoBin)) {
        if (-not (Test-Path -LiteralPath $EmoBin -PathType Leaf)) {
            throw "-EmoBin does not exist: $EmoBin"
        }
        return (Resolve-Path -LiteralPath $EmoBin).Path
    }
    $repoRelease = Join-Path $RepoRoot "target\release\emo.exe"
    if (Test-Path -LiteralPath $repoRelease -PathType Leaf) {
        return $repoRelease
    }
    if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        $installed = Join-Path $env:USERPROFILE ".emo\bin\emo.exe"
        if (Test-Path -LiteralPath $installed -PathType Leaf) {
            return $installed
        }
    }
    return $null
}

function Generate-WindowsIcons {
    param([string]$AssetsDir)
    New-Item -ItemType Directory -Path $AssetsDir -Force | Out-Null

    $pyCmd = Resolve-PythonCommand
    $pyScript = @'
import math
import os
import struct
import sys
import zlib

assets_dir = sys.argv[1]

# Canonical Plan-1 Flat 2D Swiss Interlock geometry (matches assets/emo-logo.svg 1:1)
SQ_FRAC = 824.0 / 1024.0
SQ_N = 5.4
STROKE_FRAC = 0.080
GAP_FRAC = 0.060
U_OUT_RATIO = 1.24
INV_SQRT2 = 1.0 / math.sqrt(2.0)

BG_R, BG_G, BG_B = 17.0, 20.0, 23.0     # #111417 obsidian charcoal
W_R, W_G, W_B = 255.0, 255.0, 255.0     # #FFFFFF crisp white
E_R, E_G, E_B = 16.0, 185.0, 129.0      # #10B981 flat emerald

def smoothstep(edge0, edge1, x):
    if x <= edge0:
        return 0.0
    if x >= edge1:
        return 1.0
    t = (x - edge0) / (edge1 - edge0)
    return t * t * (3.0 - 2.0 * t)

def sd_squircle(dx, dy, half_a):
    ax = abs(dx) / half_a
    ay = abs(dy) / half_a
    if ax == 0.0 and ay == 0.0:
        return -half_a
    ax_n1 = ax ** (SQ_N - 1.0)
    ay_n1 = ay ** (SQ_N - 1.0)
    f = ax_n1 * ax + ay_n1 * ay - 1.0
    g = (SQ_N / half_a) * math.hypot(ax_n1, ay_n1)
    return f / g if g > 1e-12 else -half_a

def sd_hook(u, v, h, hs, u_out):
    uc1 = -h if u < -h else (u_out if u > u_out else u)
    d1 = math.hypot(u - uc1, v + 3.0 * h)
    uc2 = -h if u < -h else (h if u > h else u)
    d2 = math.hypot(u - uc2, v - h)
    d = d1 if d1 < d2 else d2
    if u <= -h:
        d3 = abs(math.hypot(u + h, v + h) - 2.0 * h)
        if d3 < d:
            d = d3
    return d - hs

def sample_pixel(dx, dy, half_a, h, hs, u_out, aa):
    d_sq = sd_squircle(dx, dy, half_a)
    a_bg = 1.0 - smoothstep(-aa, aa, d_sq)
    if a_bg <= 0.0005:
        return (0.0, 0.0, 0.0, 0.0)
    u = (dx - dy) * INV_SQRT2
    v = (dx + dy) * INV_SQRT2
    dw = sd_hook(u, v, h, hs, u_out)
    dg = sd_hook(-u, -v, h, hs, u_out)
    cw = 1.0 - smoothstep(-aa, aa, dw)
    cg = 1.0 - smoothstep(-aa, aa, dg)
    r, g, b = BG_R, BG_G, BG_B
    if cw > 0.0:
        r = r * (1.0 - cw) + W_R * cw
        g = g * (1.0 - cw) + W_G * cw
        b = b * (1.0 - cw) + W_B * cw
    if cg > 0.0:
        r = r * (1.0 - cg) + E_R * cg
        g = g * (1.0 - cg) + E_G * cg
        b = b * (1.0 - cg) + E_B * cg
    return (r * a_bg, g * a_bg, b * a_bg, a_bg)

def encode_png(size, rows_bytes):
    def png_chunk(tag, payload):
        return (
            struct.pack(">I", len(payload))
            + tag
            + payload
            + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF)
        )
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(rows_bytes), level=6)
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", idat)
        + png_chunk(b"IEND", b"")
    )

def render_png_bytes(size):
    sq_w = size * SQ_FRAC
    half_a = sq_w * 0.5
    cx = cy = size * 0.5
    stroke = STROKE_FRAC * sq_w
    gap = GAP_FRAC * sq_w
    h = (stroke + gap) * 0.5
    hs = stroke * 0.5
    u_out = U_OUT_RATIO * h

    rows = bytearray()
    if size <= 128:
        sub_offsets = (-0.375, -0.125, 0.125, 0.375)
        aa = 0.25
        for y in range(size):
            rows.append(0)
            by = (y + 0.5) - cy
            for x in range(size):
                bx = (x + 0.5) - cx
                if abs(bx) > half_a + 1.5 or abs(by) > half_a + 1.5:
                    rows.extend((0, 0, 0, 0))
                    continue
                sr = sg = sb = sa = 0.0
                for oy in sub_offsets:
                    dy = by + oy
                    for ox in sub_offsets:
                        pr, pg, pb, pa = sample_pixel(bx + ox, dy, half_a, h, hs, u_out, aa)
                        sr += pr
                        sg += pg
                        sb += pb
                        sa += pa
                sa /= 16.0
                if sa <= 0.0005:
                    rows.extend((0, 0, 0, 0))
                else:
                    inv = 1.0 / (sa * 16.0)
                    rows.extend((
                        int(round(min(255.0, max(0.0, sr * inv)))),
                        int(round(min(255.0, max(0.0, sg * inv)))),
                        int(round(min(255.0, max(0.0, sb * inv)))),
                        int(round(min(255.0, max(0.0, sa * 255.0)))),
                    ))
    else:
        aa = 0.65
        outer_lim = half_a + aa + 1.0
        inner_safe = half_a * 0.80
        mark_rx = (math.sqrt(2.0) + 2.0) * h + hs + aa + 1.0
        mark_ry = (3.0 + U_OUT_RATIO) * h * INV_SQRT2 + hs + aa + 1.0
        bg_px = bytes((17, 20, 23, 255))
        zero_px = bytes((0, 0, 0, 0))
        for y in range(size):
            rows.append(0)
            dy = (y + 0.5) - cy
            ady = abs(dy)
            if ady > outer_lim:
                rows.extend(zero_px * size)
                continue
            in_mark_y = ady <= mark_ry
            in_safe_y = ady <= inner_safe
            for x in range(size):
                dx = (x + 0.5) - cx
                adx = abs(dx)
                if adx > outer_lim:
                    rows.extend(zero_px)
                    continue
                if in_safe_y and adx <= inner_safe:
                    a_bg = 1.0
                else:
                    d_sq = sd_squircle(dx, dy, half_a)
                    if d_sq >= aa:
                        rows.extend(zero_px)
                        continue
                    a_bg = 1.0 if d_sq <= -aa else (1.0 - smoothstep(-aa, aa, d_sq))
                if not (in_mark_y and adx <= mark_rx):
                    if a_bg >= 0.999:
                        rows.extend(bg_px)
                    else:
                        rows.extend((17, 20, 23, int(round(a_bg * 255.0))))
                    continue
                u = (dx - dy) * INV_SQRT2
                v = (dx + dy) * INV_SQRT2
                dw = sd_hook(u, v, h, hs, u_out)
                dg = sd_hook(-u, -v, h, hs, u_out)
                if dw >= aa and dg >= aa:
                    if a_bg >= 0.999:
                        rows.extend(bg_px)
                    else:
                        rows.extend((17, 20, 23, int(round(a_bg * 255.0))))
                    continue
                cw = 1.0 if dw <= -aa else (0.0 if dw >= aa else 1.0 - smoothstep(-aa, aa, dw))
                cg = 1.0 if dg <= -aa else (0.0 if dg >= aa else 1.0 - smoothstep(-aa, aa, dg))
                r, g, b = BG_R, BG_G, BG_B
                if cw > 0.0:
                    r = r * (1.0 - cw) + W_R * cw
                    g = g * (1.0 - cw) + W_G * cw
                    b = b * (1.0 - cw) + W_B * cw
                if cg > 0.0:
                    r = r * (1.0 - cg) + E_R * cg
                    g = g * (1.0 - cg) + E_G * cg
                    b = b * (1.0 - cg) + E_B * cg
                rows.extend((
                    int(round(r)),
                    int(round(g)),
                    int(round(b)),
                    int(round(a_bg * 255.0)),
                ))
    return encode_png(size, rows)

# Build multi-resolution Windows ICO (PNG-compressed frames: 16, 32, 48, 64, 256)
ico_sizes = (16, 32, 48, 64, 256)
frames = [(sz, render_png_bytes(sz)) for sz in ico_sizes]

# Save standalone 256x256 PNG alongside multi-size .ico
with open(os.path.join(assets_dir, "emo-256.png"), "wb") as f:
    f.write(frames[-1][1])

header = struct.pack("<HHH", 0, 1, len(frames))
offset = 6 + 16 * len(frames)
entries = bytearray()
payload = bytearray()
for sz, data in frames:
    dim_byte = 0 if sz >= 256 else sz
    entries.extend(struct.pack("<BBBBHHII", dim_byte, dim_byte, 0, 0, 1, 32, len(data), offset))
    payload.extend(data)
    offset += len(data)

with open(os.path.join(assets_dir, "emo.ico"), "wb") as f:
    f.write(header + entries + payload)
'@

    $tmpPy = Join-Path ([System.IO.Path]::GetTempPath()) ("emo-gen-ico-" + [Guid]::NewGuid().ToString("N") + ".py")
    try {
        Set-Content -LiteralPath $tmpPy -Value $pyScript -Encoding UTF8
        if ($pyCmd -eq "py") {
            & py -3 $tmpPy $AssetsDir
        } else {
            & $pyCmd $tmpPy $AssetsDir
        }
        if ($LASTEXITCODE -ne 0) {
            throw "icon generator exited with code $LASTEXITCODE"
        }
    } finally {
        Remove-Item -LiteralPath $tmpPy -Force -ErrorAction SilentlyContinue
    }
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Read-DesktopVersion -CargoTomlPath (Join-Path $AppCrateDir "Cargo.toml")
}
$Version = $Version.TrimStart("v")
$Target = Resolve-PlatformSlug -Raw $Target
Assert-SafeToken -Label "Version" -Value $Version
Assert-SafeToken -Label "Target" -Value $Target

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot "target\dist"
}
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

if (-not $SkipBuild) {
    Write-Host "==> Building apps/emo-desktop (release, CARGO_BUILD_JOBS=$CargoBuildJobs)"
    Push-Location $AppCrateDir
    try {
        $env:CARGO_BUILD_JOBS = "$CargoBuildJobs"
        & cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

if ([string]::IsNullOrWhiteSpace($DesktopBin)) {
    $DesktopBin = Join-Path $AppCrateDir "target\release\emo-desktop.exe"
}
if (-not (Test-Path -LiteralPath $DesktopBin -PathType Leaf)) {
    throw "emo-desktop.exe not found: $DesktopBin"
}

$PkgPrefix = "emo-app-$Version-$Target"
$ZipName = "$PkgPrefix.zip"
$ZipPath = Join-Path $OutDir $ZipName

$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("emo-desktop-win-pkg-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null

try {
    $StageDir = Join-Path $WorkDir $PkgPrefix
    $AssetsDir = Join-Path $StageDir "assets"
    New-Item -ItemType Directory -Path $AssetsDir -Force | Out-Null

    Copy-Item -LiteralPath $DesktopBin -Destination (Join-Path $StageDir "emo-desktop.exe") -Force

    $BundledEmoPath = $null
    if (-not $NoBundleEmo) {
        $BundledEmoPath = Resolve-EmoBinary
        if ($null -ne $BundledEmoPath) {
            Copy-Item -LiteralPath $BundledEmoPath -Destination (Join-Path $StageDir "emo.exe") -Force
        } else {
            Write-Host "note: no prebuilt emo.exe found (checked target\release\emo.exe and %USERPROFILE%\.emo\bin\emo.exe); bundling emo-desktop.exe only"
        }
    }

    $SvgSrc = Join-Path $RepoRoot "assets\emo-logo.svg"
    if (-not (Test-Path -LiteralPath $SvgSrc -PathType Leaf)) {
        throw "missing canonical Plan-1 logo SVG: $SvgSrc"
    }
    Copy-Item -LiteralPath $SvgSrc -Destination (Join-Path $AssetsDir "emo-logo.svg") -Force
    Generate-WindowsIcons -AssetsDir $AssetsDir

    $ReadmeText = @"
emo Desktop v$Version ($Target)
===================================

Contents:
  emo-desktop.exe       Standalone pure-Rust tao + wry WebView2 desktop window
  emo.exe               Bundled emo CLI + daemon + MCP + loopback UI server
  assets\emo.ico        Multi-resolution Plan-1 Flat 2D Swiss Interlock Windows icon
  assets\emo-256.png    256x256 Plan-1 PNG icon
  assets\emo-logo.svg   Canonical Plan-1 SVG logo

Requirements:
  - Windows 10 / 11 (x64) with Microsoft Edge WebView2 Runtime (preinstalled on Windows 11).

Quick start:
  1. Extract this archive (for example into %LOCALAPPDATA%\Programs\emo\).
  2. Double-click emo-desktop.exe (or run .\emo-desktop.exe from PowerShell).

Privacy guarantee:
  emo NEVER persists message bodies or avatars to disk.
"@
    Set-Content -LiteralPath (Join-Path $StageDir "README.txt") -Value $ReadmeText -Encoding UTF8

    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal -Force

    $ZipHash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$ZipPath.sha256" -Value "$ZipHash  $ZipName" -Encoding Ascii

    # Smoke-verify extracted bundle structure and --version output
    $VerifyDir = Join-Path $WorkDir "verify"
    Expand-Archive -LiteralPath $ZipPath -DestinationPath $VerifyDir -Force
    $Extracted = Join-Path $VerifyDir $PkgPrefix
    foreach ($reqFile in @("emo-desktop.exe", "assets\emo.ico", "assets\emo-256.png", "assets\emo-logo.svg", "README.txt")) {
        $full = Join-Path $Extracted $reqFile
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            throw "extracted archive missing required file: $reqFile"
        }
    }

    $gotDesktopVer = (& (Join-Path $Extracted "emo-desktop.exe") --version | Out-String).Trim()
    if ($gotDesktopVer -ne "emo-desktop $Version") {
        throw "unexpected emo-desktop.exe --version output: got '$gotDesktopVer', expected 'emo-desktop $Version'"
    }
    if (Test-Path -LiteralPath (Join-Path $Extracted "emo.exe") -PathType Leaf) {
        $gotEmoVer = (& (Join-Path $Extracted "emo.exe") --version | Out-String).Trim()
        if ($gotEmoVer -ne "emo $Version") {
            throw "unexpected emo.exe --version output: got '$gotEmoVer', expected 'emo $Version'"
        }
    }

    $ZipSize = (Get-Item -LiteralPath $ZipPath).Length
    $DesktopSize = (Get-Item -LiteralPath (Join-Path $StageDir "emo-desktop.exe")).Length
    Write-Host "==> Packaged $ZipPath (version $Version)"
    Write-Host ("    emo-desktop.exe: {0} bytes ({1:N2} MiB)" -f $DesktopSize, ($DesktopSize / 1MB))
    if ($null -ne $BundledEmoPath) {
        $EmoSize = (Get-Item -LiteralPath (Join-Path $StageDir "emo.exe")).Length
        Write-Host ("    bundled emo.exe: {0} bytes ({1:N2} MiB) [from {2}]" -f $EmoSize, ($EmoSize / 1MB), $BundledEmoPath)
    }
    Write-Host ("    archive:         {0} bytes ({1:N2} MiB)" -f $ZipSize, ($ZipSize / 1MB))
    Write-Host "    sha256:          $ZipHash"
} finally {
    Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue
}
