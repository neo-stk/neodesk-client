<#
.SYNOPSIS
Installs NeoDesk Headless on Windows Server (Core or with a desktop) and
joins it to a NeoDesk server.

.DESCRIPTION
Copies neodesk.exe from this folder to Program Files\NeoDesk Headless and
sets it up as the NeoDesk Headless service, which starts at boot and runs as SYSTEM. Terminal
and file sessions run as the shell account, never as SYSTEM unless the
join allows it. Run it in an elevated PowerShell; running it again updates
the program and keeps the ID and the join. An update NeoDesk is just doing by
itself (allow-headless-auto-update) ends then, and what this installs stays.

  .\install.ps1                                      install or update
  .\install.ps1 -FirewallRules 1                     add Windows firewall rules
  .\install.ps1 -Join "<invite link or code>" [-Key <key> [-Api <url>]] [-ShellUser <account>] [-AllowRootShell]
  .\install.ps1 -Enroll -Server <host[:port]> -Key <key> -Token <token> [-Api <url>] [-Group <folder>] [-ShellUser <account>]
  .\install.ps1 -Uninstall [-KeepData]

Without -ShellUser the shell runs as the account that runs this script.
With an invite link and -Key a join counts only at the server with this key;
a script needs it for a server without HTTPS, and -Api when the server's API
address is on another host than the link.
Headless creates no firewall rules by default. On an update, leaving
-FirewallRules out keeps the previous choice. Use 0 to skip or remove the rules.
With 1, NeoDesk and the updater it runs from a folder of its own get through.
-Uninstall also removes ProgramData\NeoDesk Headless with the ID, the join
and the logs, so a reinstall starts as a new device. With -KeepData they
stay, and a reinstall comes back with the same ID.
#>
[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(ParameterSetName = 'Join', Mandatory = $true)][string]$Join,
    [Parameter(ParameterSetName = 'Enroll', Mandatory = $true)][switch]$Enroll,
    [Parameter(ParameterSetName = 'Enroll', Mandatory = $true)][string]$Server,
    [Parameter(ParameterSetName = 'Install')][Parameter(ParameterSetName = 'Join')][Parameter(ParameterSetName = 'Enroll', Mandatory = $true)][string]$Key,
    [Parameter(ParameterSetName = 'Enroll', Mandatory = $true)][string]$Token,
    [Parameter(ParameterSetName = 'Install')][Parameter(ParameterSetName = 'Join')][Parameter(ParameterSetName = 'Enroll')][string]$Api,
    [Parameter(ParameterSetName = 'Enroll')][string]$Group,
    [Parameter(ParameterSetName = 'Join')][Parameter(ParameterSetName = 'Enroll')][string]$ShellUser,
    [Parameter(ParameterSetName = 'Join')][Parameter(ParameterSetName = 'Enroll')][switch]$AllowRootShell,
    [Parameter(ParameterSetName = 'Install')][Parameter(ParameterSetName = 'Join')][Parameter(ParameterSetName = 'Enroll')]
    [ValidateSet('0', '1')][string]$FirewallRules,
    [Parameter(ParameterSetName = 'Uninstall', Mandatory = $true)][switch]$Uninstall,
    [Parameter(ParameterSetName = 'Uninstall')][switch]$KeepData
)

$ErrorActionPreference = 'Stop'
if (($Key -or $Api) -and $PSCmdlet.ParameterSetName -eq 'Install') {
    Write-Error '-Key and -Api go with -Join <invite link or code>, or with -Enroll, -Server and -Token.'
    exit 1
}
$service = 'NeoDesk Headless'
# The 64-bit Program Files, also from a 32-bit PowerShell, whose
# ProgramFiles is "Program Files (x86)"
$programFiles = if ($env:ProgramW6432) { $env:ProgramW6432 } else { $env:ProgramFiles }
$dir = Join-Path $programFiles 'NeoDesk Headless'
$exe = Join-Path $dir 'neodesk.exe'
# The service's config (ID, join), install-time file and logs
$data = Join-Path $env:ProgramData 'NeoDesk Headless'
$installKey = "SOFTWARE\NeoDesk\$service"
$ruleDisplayName = "$service Service"
# What an update NeoDesk does by itself has of its own (src/updater/headless):
# a service that watches the new version, and a folder with that service's
# program, the backup and the record of the update
$updater = "$service Update"
$updateDir = Join-Path $dir 'update'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error 'Run it in an elevated PowerShell: the service belongs to the administrators.'
    exit 1
}

function Stop-NeoDesk {
    if (Get-Service -Name $service -ErrorAction SilentlyContinue) {
        & sc.exe stop $service | Out-Null
        $until = (Get-Date).AddSeconds(20)
        while ((Get-Service -Name $service).Status -ne 'Stopped' -and (Get-Date) -lt $until) {
            Start-Sleep -Milliseconds 500
        }
    }
    # The service's server process and any helper still running
    Get-Process -Name neodesk -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $exe } |
        Stop-Process -Force -ErrorAction SilentlyContinue
}

# The processes of the updater. Get-Process shows a 32-bit PowerShell no path
# of a 64-bit program
function Get-UpdaterProcess {
    @(Get-CimInstance Win32_Process -Filter "Name='neodesk.exe'" |
        Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith("$updateDir\", 'OrdinalIgnoreCase') })
}

# Ends an update NeoDesk is doing by itself, wherever it stands: nothing of it
# may bring another version back over this one
function Remove-Updater {
    # Without the record NeoDesk's service doesn't set the updater up again
    Remove-Item -Force -LiteralPath (Join-Path $updateDir 'trial.json') -ErrorAction SilentlyContinue
    if (Get-Service -Name $updater -ErrorAction SilentlyContinue) {
        # Windows starts it again after a crash, not while it is disabled
        & sc.exe config $updater start= disabled | Out-Null
        & sc.exe stop $updater | Out-Null
        $until = (Get-Date).AddSeconds(30)
        while ((Get-Service -Name $updater -ErrorAction SilentlyContinue).Status -notin 'Stopped', $null -and (Get-Date) -lt $until) {
            Start-Sleep -Milliseconds 500
        }
    }
    $until = (Get-Date).AddSeconds(10)
    while (($left = Get-UpdaterProcess) -and (Get-Date) -lt $until) {
        $left | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        Start-Sleep -Milliseconds 500
    }
    if (Get-Service -Name $updater -ErrorAction SilentlyContinue) {
        & sc.exe delete $updater | Out-Null
    }
    # A virus scanner may hold a file for a moment. The word about a version
    # that failed here stays, so it isn't tried again
    for ($try = 0; $try -lt 20; $try++) {
        $left = @(Get-ChildItem -Force -LiteralPath $updateDir -ErrorAction SilentlyContinue | Where-Object { $_.Name -ne 'failed.json' })
        if (-not $left) { return }
        $left | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 500
    }
    Write-Warning "What is left of the update in $updateDir could not be removed."
}

# Windows makes some administrators' own account the owner of what they create,
# with every right to it, also once that person is no administrator any more.
# The service runs this program as SYSTEM, so it belongs to the group, and
# NeoDesk only updates itself in a folder nobody else can change
function Protect-Program {
    foreach ($path in $dir, $exe) {
        # Get-Acl doesn't load in a Windows PowerShell that PowerShell 7 started
        $kind = if ($path -eq $dir) { 'DirectorySecurity' } else { 'FileSecurity' }
        $rights = New-Object "Security.AccessControl.$kind" $path, 'Owner'
        $owner = $rights.GetOwner([Security.Principal.SecurityIdentifier]).Value
        if ($owner -in 'S-1-5-18', 'S-1-5-32-544') { continue }
        & icacls.exe $path /setowner '*S-1-5-32-544' /Q | Out-Null
        $given = $LASTEXITCODE
        # The rights of Program Files anew, now with the group as the owner
        & icacls.exe $path /reset /Q | Out-Null
        if ($given -ne 0 -or $LASTEXITCODE -ne 0) {
            Write-Warning "$path still belongs to $owner, so NeoDesk won't update itself."
        }
    }
}

function Open-InstallRegistry {
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
}

function Set-NeoDeskFirewallRules([bool]$Enable) {
    foreach ($direction in 'Inbound', 'Outbound') {
        $name = "$service $direction"
        $rule = Get-NetFirewallRule -Name $name -ErrorAction SilentlyContinue
        if ($Enable -and -not $rule) {
            New-NetFirewallRule -Name $name -DisplayName $ruleDisplayName -Direction $direction -Program $exe -Action Allow | Out-Null
        } elseif (-not $Enable -and $rule) {
            $rule | Remove-NetFirewallRule
        }
    }
    # The updater asks the server from its own path, which only administrators
    # can write to
    $name = "$updater Outbound"
    $rule = Get-NetFirewallRule -Name $name -ErrorAction SilentlyContinue
    if ($Enable -and -not $rule) {
        New-NetFirewallRule -Name $name -DisplayName $updater -Direction Outbound -Program (Join-Path $updateDir 'stage\old\neodesk.exe') -Action Allow | Out-Null
    } elseif (-not $Enable -and $rule) {
        $rule | Remove-NetFirewallRule
    }
}

if ($Uninstall) {
    # Before NeoDesk stops, or the updater starts it again, and once more after
    # it: until then NeoDesk could begin an update
    Remove-Updater
    # The printers, drives, DNS servers, VPN connections and proxy the console
    # set up. Only the service can take them away, so before it stops
    if (Test-Path $exe) { & $exe --remove-fleet-resources | Out-Null }
    Stop-NeoDesk
    Remove-Updater
    # What the server's resource rules changed (policies, quotas, job
    # limits) goes back as it was, as the MSI's uninstall does
    if (Test-Path $exe) { & $exe --lift-resource-rules | Out-Null }
    # The Data protection rules go with -KeepData too, a service that joins
    # again fetches them
    if (Test-Path $exe) { & $exe --purge-data-protection | Out-Null }
    if (Get-Service -Name $service -ErrorAction SilentlyContinue) {
        & sc.exe delete $service | Out-Null
    }
    # The installed version the service keeps for configuration checks, in
    # the 64-bit view the service writes, also from a 32-bit PowerShell
    Set-NeoDeskFirewallRules $false
    $hklm = Open-InstallRegistry
    try { $hklm.DeleteSubKeyTree($installKey, $false) } finally { $hklm.Dispose() }
    if (Test-Path $dir) { Remove-Item -Recurse -Force $dir }
    if ($KeepData) {
        Write-Output "NeoDesk Headless is removed. Its ID and join stay in $data for a reinstall."
        exit 0
    }
    if (Test-Path $data) {
        try {
            Remove-Item -Recurse -Force $data
        } catch {
            Write-Error "NeoDesk Headless is removed, but $data could not be: $_"
            exit 1
        }
    }
    Write-Output 'NeoDesk Headless is removed with its ID. Remove the device under Devices in the console too.'
    exit 0
}

# NeoDesk Desktop runs the same program on the same ports; the two don't
# go together
if ((Get-Service -Name 'NeoDesk Desktop' -ErrorAction SilentlyContinue) -or
    (Test-Path (Join-Path $programFiles 'NeoDesk Desktop\neodesk.exe'))) {
    Write-Error 'NeoDesk Desktop is installed on this computer. Uninstall it first, NeoDesk Headless takes its place.'
    exit 1
}

$source = Join-Path $PSScriptRoot 'neodesk.exe'
if (-not (Test-Path $source)) {
    Write-Error "neodesk.exe is missing next to install.ps1 ($PSScriptRoot)."
    exit 1
}

Remove-Updater
Stop-NeoDesk
Remove-Updater
New-Item -ItemType Directory -Force -Path $dir | Out-Null
Copy-Item -Force $source $exe
Protect-Program
# Says who updates this install: NeoDesk itself when its setting is on. A
# package that is updated in another way writes another word there. Before the
# service starts, which reads it
$hklm = Open-InstallRegistry
try {
    $kindKey = $hklm.CreateSubKey($installKey)
    try { $kindKey.SetValue('InstallKind', 'portable') } finally { $kindKey.Dispose() }
} finally { $hklm.Dispose() }

# Windows PowerShell passes quotes inside an argument to sc.exe unescaped,
# so the service's command line (the quoted path, then --service) is set
# with New-Service, or in the registry when the service exists
$binPath = "`"$exe`" --service"
try {
    if (Get-Service -Name $service -ErrorAction SilentlyContinue) {
        Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\$service" -Name ImagePath -Value $binPath
        Set-Service -Name $service -StartupType Automatic
    } else {
        New-Service -Name $service -BinaryPathName $binPath -DisplayName $service -StartupType Automatic | Out-Null
    }
} catch {
    Write-Error "The NeoDesk Headless service could not be set up: $_"
    exit 1
}
& sc.exe description $service 'Remote shell and files from the NeoDesk web console.' | Out-Null
& sc.exe failure $service reset= 86400 actions= restart/5000/restart/10000/restart/30000 | Out-Null
& sc.exe failureflag $service 1 | Out-Null
Start-Service -Name $service -ErrorAction SilentlyContinue
$until = (Get-Date).AddSeconds(20)
while ((Get-Service -Name $service).Status -ne 'Running' -and (Get-Date) -lt $until) {
    Start-Sleep -Milliseconds 500
}
if ((Get-Service -Name $service).Status -ne 'Running') {
    Write-Error "The NeoDesk Headless service did not start. Its log is in $env:ProgramData\NeoDesk Headless\log."
    exit 1
}
# The service starts its server process, which takes the join
Start-Sleep -Seconds 3
Write-Output "NeoDesk Headless runs as the service '$service' ($exe)."

$hklm = Open-InstallRegistry
try {
    $firewallKey = $hklm.CreateSubKey($installKey)
    try {
        $savedFirewallRules = $firewallKey.GetValue('FIREWALLRULES', '0')
        if (-not $PSBoundParameters.ContainsKey('FirewallRules')) {
            $FirewallRules = if ($savedFirewallRules -eq '1') { '1' } else { '0' }
        }
        if ($FirewallRules -eq '1' -or $savedFirewallRules -eq '1') {
            Set-NeoDeskFirewallRules ($FirewallRules -eq '1')
        }
        $firewallKey.SetValue('FIREWALLRULES', $FirewallRules)
    } finally { $firewallKey.Dispose() }
} finally { $hklm.Dispose() }

$shell = @()
if ($ShellUser) { $shell += @('--shell-user', $ShellUser) }
if ($AllowRootShell) { $shell += '--allow-root-shell' }

# What the program says as an error doesn't end this script before its exit code
$ErrorActionPreference = 'Continue'
if ($Join) {
    $joinArgs = @('--join', $Join)
    if ($Key) { $joinArgs += @('--key', $Key) }
    if ($Api) { $joinArgs += @('--api', $Api) }
    & $exe @joinArgs @shell
    exit $LASTEXITCODE
}
if ($Enroll) {
    $enrollArgs = @('--enroll', '--server', $Server, '--key', $Key, '--token', $Token)
    if ($Api) { $enrollArgs += @('--api', $Api) }
    if ($Group) { $enrollArgs += @('--group', $Group) }
    & $exe @enrollArgs @shell
    exit $LASTEXITCODE
}
Write-Output "Join it to your server: & '$exe' --join `"<invite link or code>`" --shell-user <account>"
exit 0
