#Requires -Version 7.2
# On a fresh, disposable GitHub-hosted Windows runner only.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $OutputDirectory,
    [ValidatePattern('^\d+\.\d+\.\d+$')][string] $Version = '1.1.0'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess -or
    $env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This test performs a real installation. Use a clean, GitHub-hosted Windows x64 job.'
}

function Invoke-Checked {
    param([string] $File, [string[]] $Arguments, [int] $Seconds = 30)
    $proc = [Diagnostics.Process]::new()
    try {
        $proc.StartInfo.FileName = $File
        $proc.StartInfo.UseShellExecute = $false
        $proc.StartInfo.RedirectStandardOutput = $true
        $proc.StartInfo.RedirectStandardError = $true
        foreach ($argument in $Arguments) { $proc.StartInfo.ArgumentList.Add($argument) }
        if (-not $proc.Start()) { throw "Could not start $File." }
        $stdout = $proc.StandardOutput.ReadToEndAsync()
        $stderr = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit($Seconds * 1000)) {
            $proc.Kill($true)
            throw "$File timed out after $Seconds seconds."
        }
        $text = $stdout.GetAwaiter().GetResult()
        $errorText = $stderr.GetAwaiter().GetResult()
        if ($proc.ExitCode -ne 0) {
            throw "$File exited with $($proc.ExitCode). $errorText $text"
        }
        return $text
    } finally { $proc.Dispose() }
}

# Query the Windows Installer registration for this product family, not a
# particular registry view. Do not use Win32_Product, which can trigger repairs.
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class RunAnyRepoMsiReadOnly {
    [DllImport("msi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    public static extern uint MsiEnumRelatedProductsW(
        string upgradeCode, uint reserved, uint index, StringBuilder productCode);

    [DllImport("msi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern uint MsiGetProductInfoW(
        string productCode, string attribute, StringBuilder result, ref uint length);

    public static string Read(string productCode, string attribute) {
        uint length = 512;
        var result = new StringBuilder((int)length);
        var rc = MsiGetProductInfoW(productCode, attribute, result, ref length);
        if (rc != 0) throw new InvalidOperationException("MSI " + attribute + " error: " + rc);
        return result.ToString();
    }
}
'@

function Get-Registration {
    $upgrade = '{CBF4E4CD-C2AC-450D-B0E9-5B807AD91321}'
    for ([uint32] $i = 0; ; $i++) {
        $buffer = [Text.StringBuilder]::new(39)
        $rc = [RunAnyRepoMsiReadOnly]::MsiEnumRelatedProductsW($upgrade, 0, $i, $buffer)
        if ($rc -eq 259) { break } # ERROR_NO_MORE_ITEMS
        if ($rc -ne 0) { throw "Could not enumerate the MSI product family: $rc" }
        $code = $buffer.ToString()
        [pscustomobject]@{
            ProductCode = $code
            DisplayName = [RunAnyRepoMsiReadOnly]::Read($code, 'InstalledProductName')
            DisplayVersion = [RunAnyRepoMsiReadOnly]::Read($code, 'VersionString')
            Publisher = [RunAnyRepoMsiReadOnly]::Read($code, 'Publisher')
            Assignment = [RunAnyRepoMsiReadOnly]::Read($code, 'AssignmentType')
        }
    }
}

$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
$msi = (Resolve-Path -LiteralPath (Join-Path $out "Run-Any-Repo-$Version-windows-x64.msi")).Path
$msiexec = Join-Path $env:SystemRoot 'System32\msiexec.exe'
$directory = Join-Path $env:LOCALAPPDATA 'Run Any Repo'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Run Any Repo.lnk'
$fixture = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\examples\python')).Path
$markers = 'HKCU:\Software\RunAnyRepo'
if ((Test-Path -LiteralPath $directory) -or (Test-Path -LiteralPath $shortcut) -or
    (Test-Path -LiteralPath $markers) -or @(Get-Registration).Count -ne 0) {
    throw 'Refusing to replace an existing installation.'
}

function Invoke-Msi([string] $Mode, [string] $LogName) {
    $log = Join-Path $out $LogName
    try {
        $null = Invoke-Checked -File $msiexec -Arguments @($Mode, $msi, '/qn', '/norestart', '/l*v', $log) -Seconds 120
    } catch {
        if (Test-Path -LiteralPath $log) {
            Select-String -LiteralPath $log -Pattern 'Error [0-9]{4}|Return value 3' |
                ForEach-Object { Write-Host $_.Line }
        }
        throw
    }
}

$installed = $false
try {
    Invoke-Msi '/i' 'install.log'
    $installed = $true
    $registration = @(Get-Registration)
    if ($registration.Count -ne 1 -or $registration[0].DisplayName -ne 'Run Any Repo' -or
        $registration[0].DisplayVersion -notin @($Version, "$Version.0") -or
        $registration[0].Publisher -ne 'Run Any Repo' -or $registration[0].Assignment -ne '0') {
        throw "Unexpected per-user MSI registration count=$($registration.Count) data=$($registration | ConvertTo-Json -Compress)"
    }
    if (Select-String -LiteralPath (Join-Path $out 'install.log') -Quiet -Pattern '^Property\([SC]\): (ARPSYSTEMCOMPONENT|ARPNOREMOVE) = 1$') {
        throw 'The installed MSI disabled its Add/Remove Programs entry.'
    }
    Write-Host "Per-user MSI registered: $($registration[0].DisplayName) $($registration[0].DisplayVersion)"
    foreach ($name in @('run-any-repo-desktop.exe', 'run-any-repo-cli.exe', 'run-any-repo-linux')) {
        $original = Get-FileHash -LiteralPath (Join-Path $out "payload\$name") -Algorithm SHA256
        $copy = Get-FileHash -LiteralPath (Join-Path $directory $name) -Algorithm SHA256
        if ($copy.Hash -ne $original.Hash) { throw "$name differed after installation." }
    }
    if (-not (Test-Path -LiteralPath $shortcut -PathType Leaf)) { throw 'Start shortcut is missing.' }
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($shortcut)
    $desktop = Join-Path $directory 'run-any-repo-desktop.exe'
    if ($link.TargetPath -ne $desktop -or $link.Arguments) { throw 'Unexpected Start shortcut target.' }
    $cli = Join-Path $directory 'run-any-repo-cli.exe'
    $reported = Invoke-Checked -File $cli -Arguments @('--version')
    if ($reported.Trim() -ne "run-any-repo $Version") { throw "Unexpected CLI version: $reported" }
    $json = Invoke-Checked -File $cli -Arguments @($fixture, '--plan')
    $plan = ConvertFrom-Json -InputObject $json
    if ($plan.execution -ne $false -or $plan.network -ne 'off' -or
        $plan.runtime -ne 'python' -or ($plan.argv -join ' ') -ne 'python main.py') {
        throw "Unexpected native preview: $json"
    }
    # Fixed public source and tag. A preview downloads/stages files but never runs the project.
    $remoteArgs = @('https://github.com/expressjs/express', '--ref', '4.18.2', '--plan')
    $remoteJson = Invoke-Checked -File $cli -Arguments $remoteArgs -Seconds 155
    $remote = ConvertFrom-Json -InputObject $remoteJson
    if ($remote.execution -ne $false -or $remote.network -ne 'off' -or
        $remote.runtime -ne 'node' -or ($remote.argv -join ' ') -ne 'node index.js') {
        throw "Unexpected Express 4.18.2 preview: $remoteJson"
    }
    Write-Host 'Installed CLI verified public Express 4.18.2 source preview; no project execution.'
    $null = Invoke-Checked -File $desktop -Arguments @('--ui-smoke') -Seconds 30
    Write-Host 'MSI installation, ARP record, payload hashes, shortcut, native preview and UI passed.'
} finally {
    if ($installed) { Invoke-Msi '/x' 'uninstall.log' }
}

if ((Test-Path -LiteralPath $directory) -or (Test-Path -LiteralPath $shortcut) -or
    @(Get-Registration).Count -ne 0) {
    throw 'Uninstall left an application folder, shortcut or registration.'
}
if (Test-Path -LiteralPath $markers) {
    $names = (Get-Item -LiteralPath $markers).GetValueNames()
    if (@($names | Where-Object { $_ -in @('Desktop', 'NativeCli', 'LinuxRunner', 'Menu') }).Count) {
        throw 'Uninstall left MSI markers.'
    }
}
Write-Host 'MSI uninstall passed.'
