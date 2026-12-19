# Dry run by default. See docs/testing.md#stale-transmog-appcontainer-profiles.
[CmdletBinding()]
param(
    [switch] $Apply,
    [ValidateSet('Registered', 'Storage', 'Inventory')]
    [string] $Scope = 'Registered',
    [DateTimeOffset] $CreatedBefore = [DateTimeOffset]::UtcNow.AddDays(-1),
    [ValidateRange(1, 2147483647)]
    [int] $Limit = [int]::MaxValue
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'Run this check in PowerShell on Windows.' }
if ($CreatedBefore -gt [DateTimeOffset]::UtcNow) { throw 'CreatedBefore must be in the past.' }

Add-Type -Path (Join-Path $PSScriptRoot '../apps/desktop/windows/loopback.cs')
Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
namespace Transmog {
    public static class Profiles {
        [DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
        [DllImport("userenv.dll", ExactSpelling = true, CharSet = CharSet.Unicode)]
        public static extern int DeleteAppContainerProfile(string name);

        [DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
        [DllImport("userenv.dll", ExactSpelling = true, CharSet = CharSet.Unicode)]
        private static extern int DeriveAppContainerSidFromAppContainerName(string name, out System.IntPtr sid);
        [DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
        [DllImport("userenv.dll", ExactSpelling = true, CharSet = CharSet.Unicode)]
        private static extern int CreateAppContainerProfile(string name, string display, string description,
            System.IntPtr capabilities, uint count, out System.IntPtr sid);
        [DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
        [DllImport("advapi32.dll", ExactSpelling = true)]
        private static extern System.IntPtr FreeSid(System.IntPtr sid);

        public static bool MatchesSid(string name, string expected) {
            System.IntPtr sid;
            if (DeriveAppContainerSidFromAppContainerName(name, out sid) < 0) return false;
            try { return new System.Security.Principal.SecurityIdentifier(sid).Value == expected; }
            finally { FreeSid(sid); }
        }

        // Deleting an absent profile succeeds without removing the inventory row.
        // Restore just the empty profile, never launch a process or reuse storage.
        public static int RemoveOrphan(string name, string display, string description) {
            System.IntPtr sid;
            int result = CreateAppContainerProfile(name, display, description, System.IntPtr.Zero, 0, out sid);
            if (result < 0) return result;
            try { return DeleteAppContainerProfile(name); }
            finally { FreeSid(sid); }
        }
    }
}
'@

$names = @{
    Script = 'Transmog isolated traffic script'
    Extension = 'Transmog isolated visualizer'
    Preview = 'Transmog isolated image preview'
    InspectorProbe = 'Transmog Inspector proof'
}

function Test-TransmogStorage([string] $path, [string] $sid, [string] $user, [long] $created) {
    # Without a registration, also require the owner's directory and the
    # AppContainer SID on its AC subdirectory. Never follow a junction.
    $root = [IO.DirectoryInfo]::new($path)
    $ac = [IO.DirectoryInfo]::new((Join-Path $path 'AC'))
    if (!$root.Exists -or $root.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $false }
    $acl = [IO.FileSystemAclExtensions]::GetAccessControl($root)
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne $user) { return $false }
    if (!$ac.Exists) {
        # An interrupted setup can leave just the empty top-level directory.
        $when = ([DateTimeOffset]$root.CreationTimeUtc).ToUnixTimeMilliseconds() * 1000000L
        return [Math]::Abs($when - $created) -lt 1000000000L -and
            [IO.Directory]::GetFileSystemEntries($path).Length -eq 0
    }
    if ($ac.Attributes -band [IO.FileAttributes]::ReparsePoint) { return $false }
    $access = [IO.FileSystemAclExtensions]::GetAccessControl($ac)
    $rules = $access.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
    return $rules.IdentityReference.Value -contains $sid
}

$owner = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$cutoff = $CreatedBefore.ToUnixTimeMilliseconds() * 1000000L
$mappings = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey(
    'Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings')
if ($Scope -ne 'Registered') {
    $registered = [Collections.Generic.HashSet[string]]::new([string[]]$mappings.GetSubKeyNames())
    $packages = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Packages'
    if (!(Test-Path -LiteralPath $packages -PathType Container)) { throw 'Missing Packages directory.' }
    $removedSids = [Collections.Generic.HashSet[string]]::new()
}
$inventory = [Transmog.Loopback]::Read()
$rows = @($inventory)
if ($Scope -eq 'Registered') {
    # Windows may retain a current-user mapping after both its storage and
    # network inventory entry disappear. Include it only if the SID is wholly
    # absent from the inventory, which also includes saved exemptions.
    $known = [Collections.Generic.HashSet[string]]::new([string[]]$inventory.sid)
    $rows += foreach ($sid in $mappings.GetSubKeyNames()) {
        if ($known.Contains($sid)) { continue }
        $key = $mappings.OpenSubKey($sid)
        if (!$key) { continue }
        try {
            [pscustomobject]@{
                sid = $sid
                name = $key.GetValue('Moniker')
                displayName = $key.GetValue('DisplayName')
                users = @($owner)
                package = ''
                exempt = $false
            }
        } finally {
            $key.Dispose()
        }
    }
}
# Keep PIDs with missing start times protected. CIM can report creation times
# even when Get-Process cannot open a handle to a system process.
$starts = @{}
foreach ($process in Get-Process) { $starts[$process.Id] = $null }
foreach ($process in Get-CimInstance -ClassName Win32_Process -Property ProcessId, CreationDate) {
    $starts[[int]$process.ProcessId] = if ($process.CreationDate -is [datetime]) {
        ($process.CreationDate.ToUniversalTime().Ticks - [datetime]::UnixEpoch.Ticks) * 100L
    } else { $null }
}
$stats = [ordered]@{
    Inventory = $inventory.Count
    Unregistered = 0
    Recent = 0
    Running = 0
    UnknownStart = 0
    ReusedPid = 0
    Eligible = 0
    Removed = 0
    Failed = 0
}
try {
    foreach ($row in $rows) {
        if ($row.exempt -or $row.package -or $row.users.Count -ne 1 -or
            ($row.users[0] -ne $owner -and !$row.users[0].EndsWith(" ($owner)")) -or
            $row.name -notmatch '\ATransmog\.(Script|Extension|Preview|InspectorProbe)\.([1-9][0-9]{0,9})\.([1-9][0-9]{18})\z') {
            continue
        }
        $display = $names[$Matches[1]]
        $processId = 0
        $created = 0L
        if ($row.displayName -ne $display -or ![int]::TryParse($Matches[2], [ref]$processId) -or
            ![long]::TryParse($Matches[3], [ref]$created)) { continue }
        $key = $mappings.OpenSubKey($row.sid)
        if ($key) {
            try {
                if ($Scope -ne 'Registered' -or $key.GetValue('Moniker') -ne $row.name -or
                    $key.GetValue('DisplayName') -ne $display) { continue }
            } finally {
                $key.Dispose()
            }
        } else {
            $stats.Unregistered++
            if ($Scope -eq 'Registered' -or $registered.Contains($row.sid)) { continue }
            $path = Join-Path $packages $row.name
            if ($Scope -eq 'Inventory' -and (Test-Path -LiteralPath $path)) { continue }
            if ($Scope -eq 'Storage' -and !(Test-TransmogStorage $path $row.sid $owner $created)) { continue }
        }
        if ($created -ge $cutoff) { $stats.Recent++; continue }
        if (![Transmog.Profiles]::MatchesSid($row.name, $row.sid)) { continue }
        if ($starts.ContainsKey($processId)) {
            $start = $starts[$processId]
            if ($null -eq $start) { $stats.UnknownStart++; continue }
            if ($start -le $created) { $stats.Running++; continue }
            # The bootstrap must already have been running when it named the profile.
            $stats.ReusedPid++
        }
        $stats.Eligible++
        if (!$Apply -or $stats.Eligible -gt $Limit) { continue }
        $result = if ($Scope -eq 'Inventory') {
            [Transmog.Profiles]::RemoveOrphan($row.name, $display, $row.description)
        } else {
            [Transmog.Profiles]::DeleteAppContainerProfile($row.name)
        }
        $remaining = $mappings.OpenSubKey($row.sid)
        if ($result -lt 0 -or $remaining -or
            ($Scope -ne 'Registered' -and (Test-Path -LiteralPath $path))) {
            if ($remaining) { $remaining.Dispose() }
            $stats.Failed++
            Write-Warning ('Failed to remove {0} (0x{1:X8})' -f $row.name, $result)
        } else {
            if ($Scope -eq 'Inventory') { [void]$removedSids.Add($row.sid) }
            $stats.Removed++
            if ($stats.Removed % 1000 -eq 0) { Write-Host "Removed $($stats.Removed) profiles." }
        }
    }
} finally {
    $mappings.Dispose()
}
if ($Scope -eq 'Inventory' -and $removedSids.Count) {
    $removedSids.IntersectWith([string[]][Transmog.Loopback]::Read().sid)
    $stats.Failed += $removedSids.Count
    $stats.Removed -= $removedSids.Count
}
[pscustomobject]$stats
if ($stats.Failed) { throw 'Some AppContainer profiles could not be removed.' }
