param(
    [Parameter(Mandatory = $true)][string]$Kick,
    [Parameter(Mandatory = $true)][string]$OutDir,
    [ValidateSet("msi", "msix")][string]$Format = "msi"
)

$ErrorActionPreference = "Stop"

$kickPath = (Resolve-Path $Kick).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$outPath = (Resolve-Path $OutDir).Path

$sample = Join-Path ([System.IO.Path]::GetTempPath()) ("kick-sample-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path (Join-Path $sample "src") | Out-Null

try {
    @"
[package]
name = "sample-app"
version = "0.1.0"
edition = "2024"
description = "Sample app for msi packaging test"
license = "MIT OR Apache-2.0"
"@ | Set-Content -Path (Join-Path $sample "Cargo.toml") -Encoding UTF8

    @"
fn main() {
    println!("sample-app ok");
}
"@ | Set-Content -Path (Join-Path $sample "src\main.rs") -Encoding UTF8

    @"
kick = "1.0"

[package]
binaries = true

[[package.files]]
source = "sample.txt"
dest = "share/sample-app/"

[[package.files]]
source = "sample.conf"
dest = "etc/sample-app/"
"@ | Set-Content -Path (Join-Path $sample "Kick.toml") -Encoding UTF8

    "hello from sample-app" | Set-Content -Path (Join-Path $sample "sample.txt") -Encoding UTF8
    "enabled = true" | Set-Content -Path (Join-Path $sample "sample.conf") -Encoding UTF8

    Push-Location $sample
    try {
        git init -q
        cargo build --release
        & $kickPath $Format --version 0.1.0 --output dist
        Copy-Item -Path (Join-Path $sample "dist\*.$Format") -Destination $outPath
        Get-ChildItem $outPath
    } finally {
        Pop-Location
    }
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $sample
}
