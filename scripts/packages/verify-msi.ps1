param(
    [Parameter(Mandatory = $true)][string]$Msi
)

$ErrorActionPreference = "Stop"

$msiPath = (Resolve-Path $Msi).Path
$installLog = Join-Path ([System.IO.Path]::GetTempPath()) "msi-install.log"
$uninstallLog = Join-Path ([System.IO.Path]::GetTempPath()) "msi-uninstall.log"

$proc = Start-Process msiexec.exe -ArgumentList @("/i", "`"$msiPath`"", "/qn", "/l*v", "`"$installLog`"") -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Get-Content $installLog -Tail 100
    throw "msiexec install failed with exit code $($proc.ExitCode)"
}

$exe = "C:\Program Files\sample-app\bin\sample-app.exe"
if (-not (Test-Path $exe)) {
    throw "Expected installed binary at $exe"
}
$out = & $exe
Write-Host "output: $out"
if ($out -ne "sample-app ok") {
    throw "Unexpected output: $out"
}

$data = "C:\Program Files\sample-app\share\sample-app\sample.txt"
if (-not (Test-Path $data)) {
    throw "Expected installed file at $data"
}
if ((Get-Content $data -Raw).Trim() -ne "hello from sample-app") {
    throw "Unexpected contents in $data"
}

$conf = "C:\Program Files\sample-app\etc\sample-app\sample.conf"
if (-not (Test-Path $conf)) {
    throw "Expected installed file at $conf"
}
if ((Get-Content $conf -Raw).Trim() -ne "enabled = true") {
    throw "Unexpected contents in $conf"
}

$proc = Start-Process msiexec.exe -ArgumentList @("/x", "`"$msiPath`"", "/qn", "/l*v", "`"$uninstallLog`"") -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Get-Content $uninstallLog -Tail 100
    throw "msiexec uninstall failed with exit code $($proc.ExitCode)"
}
if ((Test-Path $exe) -or (Test-Path $data) -or (Test-Path $conf)) {
    throw "Installed files were not removed on uninstall"
}
