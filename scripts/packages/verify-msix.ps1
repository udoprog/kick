param(
    [Parameter(Mandatory = $true)][string]$Msix
)

$ErrorActionPreference = "Stop"

$msixPath = (Resolve-Path $Msix).Path

Add-AppxPackage -Path $msixPath -AllowUnsigned

$pkg = Get-AppxPackage -Name "sample-app"
if (-not $pkg) {
    throw "Expected AppxPackage 'sample-app' to be registered"
}
$installDir = $pkg.InstallLocation
Write-Host "installed at: $installDir"

$exe = Join-Path $installDir "bin\sample-app.exe"
if (-not (Test-Path $exe)) {
    throw "Expected installed binary at $exe"
}
$out = & $exe
Write-Host "output: $out"
if ($out -ne "sample-app ok") {
    throw "Unexpected output: $out"
}

$data = Join-Path $installDir "share\sample-app\sample.txt"
if (-not (Test-Path $data)) {
    throw "Expected installed file at $data"
}
if ((Get-Content $data -Raw).Trim() -ne "hello from sample-app") {
    throw "Unexpected contents in $data"
}

$conf = Join-Path $installDir "etc\sample-app\sample.conf"
if (-not (Test-Path $conf)) {
    throw "Expected installed file at $conf"
}
if ((Get-Content $conf -Raw).Trim() -ne "enabled = true") {
    throw "Unexpected contents in $conf"
}

Remove-AppxPackage -Package $pkg.PackageFullName
if (Get-AppxPackage -Name "sample-app") {
    throw "Package 'sample-app' was not removed on uninstall"
}
