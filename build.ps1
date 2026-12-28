# Build YaJarvis Bluetooth Speakers plugin for Yandex Station Mini 1 (YNDX-0004)
# Uses local Docker image `yajarvis-mini1-builder` (Rust + Zig cross-compiler)
# or native `cargo` + `zig` if installed on PATH.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $root

$dist = Join-Path $root 'dist'
$stage = Join-Path $dist 'stage'
New-Item -ItemType Directory -Force -Path $dist | Out-Null
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }

$useNative = (Get-Command cargo -ErrorAction SilentlyContinue) -and (Get-Command zig -ErrorAction SilentlyContinue)
if ($useNative) {
    Write-Host "Building natively with zig + cargo..."
    $bridgeOut = Join-Path $targetDir 'mini1-bsa-bridge'
    New-Item -ItemType Directory -Force -Path (Split-Path $bridgeOut) | Out-Null
    & zig cc -target arm-linux-gnueabihf.2.17 -Os -s -Wall -Wextra bridge/mini1_bsa_bridge.c -ldl -lpthread -o $bridgeOut
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $env:MINI1_BSA_BRIDGE_PATH = $bridgeOut
    & cargo build --release --target aarch64-unknown-linux-musl
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} else {
    Write-Host "Building via Docker image yajarvis-mini1-builder..."
    $targetDir = Join-Path $root 'target'
    & docker run --rm `
        -v "${root}:/work" `
        -v "yajarvis-mini1-cargo-cache:/usr/local/cargo/registry" `
        -v "yajarvis-mini1-cargo-git:/usr/local/cargo/git" `
        yajarvis-mini1-builder `
        sh -ec 'mkdir -p target && zig cc -target arm-linux-gnueabihf.2.17 -Os -s -Wall -Wextra bridge/mini1_bsa_bridge.c -ldl -lpthread -o /work/target/mini1-bsa-bridge && MINI1_BSA_BRIDGE_PATH=/work/target/mini1-bsa-bridge cargo build --release --target aarch64-unknown-linux-musl'
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$binPath = Join-Path $targetDir 'aarch64-unknown-linux-musl\release\bt-speakers-mini1'
Copy-Item $binPath (Join-Path $stage 'bt-speakers-mini1')
Copy-Item 'plugin.json' (Join-Path $stage 'plugin.json')
Copy-Item 'icon.svg' (Join-Path $stage 'icon.svg')

$zipPath = Join-Path $dist 'jarvis-plugin-arm64.zip'
if (Test-Path $zipPath) { Remove-Item -Force $zipPath }

# Create ZIP with Unix file permissions (0755 for binary, 0644 for data files)
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$fs = [System.IO.File]::Create($zipPath)
try {
    $zip = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($item in @(
            @{ Name = 'bt-speakers-mini1'; Mode = 0x81ED },
            @{ Name = 'plugin.json';       Mode = 0x81A4 },
            @{ Name = 'icon.svg';          Mode = 0x81A4 }
        )) {
            $entry = $zip.CreateEntry($item.Name, [System.IO.Compression.CompressionLevel]::Optimal)
            $entry.ExternalAttributes = ($item.Mode -shl 16)
            $src = [System.IO.File]::OpenRead((Join-Path $stage $item.Name))
            try {
                $dst = $entry.Open()
                try { $src.CopyTo($dst) } finally { $dst.Dispose() }
            } finally { $src.Dispose() }
        }
    } finally { $zip.Dispose() }
} finally { $fs.Dispose() }
Remove-Item -Recurse -Force $stage

$sizeKb = [math]::Round((Get-Item $zipPath).Length / 1KB, 1)
Write-Host "Built $zipPath ($sizeKb KB)"
