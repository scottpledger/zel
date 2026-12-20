# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Installs a released `zel.exe` after verifying its SHA-256 checksum.
#
#   irm https://raw.githubusercontent.com/scottpledger/zel/main/scripts/install/install.ps1 | iex
#
# Environment: ZEL_VERSION, ZEL_INSTALL_DIR (default %LOCALAPPDATA%\zel\bin), ZEL_INSTALL_BAZEL=1,
# ZEL_RELEASE_BASE_URL.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    $repo = 'scottpledger/zel'
    $base = if ($env:ZEL_RELEASE_BASE_URL) { $env:ZEL_RELEASE_BASE_URL } else { "https://github.com/$repo/releases" }
    $dest = if ($env:ZEL_INSTALL_DIR) { $env:ZEL_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'zel\bin' }

    # Detect the OS architecture, not the (possibly 32-bit or emulated) PowerShell process architecture.
    # An emulated process can report X64/AMD64 on ARM64 Windows, so any ARM64 signal wins.
    $signals = @($env:PROCESSOR_ARCHITEW6432, $env:PROCESSOR_ARCHITECTURE)
    try { $signals += [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() } catch { }
    $signals = @($signals | Where-Object { $_ } | ForEach-Object { $_.ToUpperInvariant() })
    $arch = if ($signals -contains 'ARM64') { 'arm64' }
            elseif (($signals -contains 'AMD64') -or ($signals -contains 'X64')) { 'x86_64' }
            else { throw "unsupported architecture $($signals -join ',')" }

    $tag = $env:ZEL_VERSION
    if (-not $tag) {
        $tag = (Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest").tag_name
        if (-not $tag) { throw 'could not determine the latest release; set ZEL_VERSION' }
    }
    $num = $tag -replace '^v', ''
    $asset = "zel-$num-windows-$arch.exe"

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("zel-install-" + [Guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        # Release tags may or may not carry a leading "v"; GitHub does not redirect between them.
        $url = $null
        foreach ($candidate in @($tag, $num, "v$num") | Select-Object -Unique) {
            try {
                Invoke-WebRequest -UseBasicParsing "$base/download/$candidate/$asset.sha256" -OutFile (Join-Path $tmp "$asset.sha256")
                $url = "$base/download/$candidate"
                $tag = $candidate
                break
            } catch { }
        }
        if (-not $url) { throw "no release asset $asset found for $tag" }
        Write-Host "Downloading $asset ($tag)..."
        Invoke-WebRequest -UseBasicParsing "$url/$asset" -OutFile (Join-Path $tmp $asset)

        $want = ((Get-Content (Join-Path $tmp "$asset.sha256") -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
        if ($want -notmatch '^[0-9a-f]{64}$') { throw "malformed checksum file for $asset" }
        $got = (Get-FileHash (Join-Path $tmp $asset) -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($want -ne $got) { throw "SHA-256 mismatch for ${asset}: expected $want, got $got" }

        New-Item -ItemType Directory -Force -Path $dest | Out-Null
        Copy-Item (Join-Path $tmp $asset) (Join-Path $dest 'zel.exe') -Force
        if ($env:ZEL_INSTALL_BAZEL -eq '1') {
            Copy-Item (Join-Path $tmp $asset) (Join-Path $dest 'bazel.exe') -Force
        }
        Write-Host "Installed zel $num to $dest\zel.exe (SHA-256 verified)."
        if (($env:PATH -split ';') -notcontains $dest) { Write-Host "Note: $dest is not on your PATH." }
    }
    finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
}
