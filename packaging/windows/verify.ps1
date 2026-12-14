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

function Get-Registration {
    Get-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
        Where-Object -Property DisplayName -EQ 'Run Any Repo'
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
    if ($registration.Count -ne 1 -or $registration[0].DisplayVersion -ne $Version -or
        $registration[0].Publisher -ne 'Run Any Repo' -or -not $registration[0].UninstallString) {
        throw 'Incorrect Add/Remove Programs registration.'
    }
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
