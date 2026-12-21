#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Compiler,
    [Parameter(Mandatory)][string]$Release,
    [Parameter(Mandatory)][string]$Destination
)
$ErrorActionPreference = 'Stop'
$compilerPath = (Resolve-Path -LiteralPath $Compiler).Path
$releasePath = (Resolve-Path -LiteralPath $Release).Path
$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
[IO.Directory]::CreateDirectory($outputPath) | Out-Null
$scriptPath = Join-Path $PSScriptRoot 'Installer.iss'
& $compilerPath ('/DReleaseDir=' + $releasePath) ('/O' + $outputPath) $scriptPath
if ($LASTEXITCODE -ne 0) {
    throw "Inno Setup compiler failed with exit code $LASTEXITCODE."
}
Get-FileHash -LiteralPath (Join-Path $outputPath 'SizeShelf-0.3.1-windows-x64-setup.exe') -Algorithm SHA256
