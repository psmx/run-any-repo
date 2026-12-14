#Requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $WindowsBuild,
    [Parameter(Mandatory)][string] $LinuxRunner,
    [Parameter(Mandatory)][string] $OutputDirectory,
    [ValidatePattern('^\d+\.\d+\.\d+$')][string] $Version = '1.1.0'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) {
    throw 'Build in 64-bit PowerShell 7 on Windows.'
}

$WindowsBuild = (Resolve-Path -LiteralPath $WindowsBuild).Path
$LinuxRunner = (Resolve-Path -LiteralPath $LinuxRunner).Path
$out = [IO.Directory]::CreateDirectory($OutputDirectory).FullName
$payload = [IO.Directory]::CreateDirectory((Join-Path $out 'payload')).FullName
$work = [IO.Directory]::CreateDirectory((Join-Path $out 'intermediate')).FullName
$tools = [IO.Directory]::CreateDirectory((Join-Path $out 'tools')).FullName
$msi = Join-Path $out "Run-Any-Repo-$Version-windows-x64.msi"

function Copy-X64Executable([string] $Source, [string] $Target) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Source))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "$Source is not an EXE." }
        $reader.BaseStream.Position = 0x3c
        $offset = $reader.ReadUInt32()
        $reader.BaseStream.Position = $offset
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "$Source must be a Windows x64 PE."
        }
    } finally { $reader.Dispose() }
    Copy-Item -LiteralPath $Source -Destination $Target -Force
}

Copy-X64Executable (Join-Path $WindowsBuild 'run-any-repo-desktop.exe') (Join-Path $payload 'run-any-repo-desktop.exe')
Copy-X64Executable (Join-Path $WindowsBuild 'run-any-repo.exe') (Join-Path $payload 'run-any-repo-cli.exe')
$header = [IO.File]::ReadAllBytes($LinuxRunner)
if ($header.Length -lt 64 -or [BitConverter]::ToString($header, 0, 6) -ne '7F-45-4C-46-02-01' -or
    [BitConverter]::ToUInt16($header, 18) -ne 62) {
    throw 'Expected a little-endian Linux x86_64 ELF sibling.'
}
Copy-Item -LiteralPath $LinuxRunner -Destination (Join-Path $payload 'run-any-repo-linux') -Force

# One pinned build-only tool. No global installation or extensions.
$toolArgs = @('tool', 'install', 'wix', '--version', '5.0.2', '--allow-roll-forward',
              '--tool-path', $tools, '--configfile', (Join-Path $PSScriptRoot 'NuGet.Config'))
& dotnet @toolArgs
if ($LASTEXITCODE -ne 0) { throw 'Installing the pinned WiX CLI failed.' }
$wix = Join-Path $tools 'wix.exe'
$wixArgs = @('build', (Join-Path $PSScriptRoot 'RunAnyRepo.wxs'), '-arch', 'x64',
             '-d', "PackageVersion=$Version", '-d', "PayloadDir=$payload", '-o', $msi)
Push-Location $work
try {
    & $wix @wixArgs
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $msi -PathType Leaf)) {
        throw 'The WiX package build failed.'
    }
} finally { Pop-Location }
Write-Host "Built $msi"
