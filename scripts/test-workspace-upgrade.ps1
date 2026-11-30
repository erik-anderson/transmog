param(
    [Parameter(Mandatory)][string]$OlderCanary,
    [Parameter(Mandatory)][string]$Candidate,
    [int]$DevToolsPort = 9377,
    [switch]$CheckMcp
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'desktop-probe-startup.ps1')
. (Join-Path $PSScriptRoot 'python-tools.ps1')
$OlderCanary = (Resolve-Path -LiteralPath $OlderCanary).Path
$Candidate = (Resolve-Path -LiteralPath $Candidate).Path
if ($OlderCanary -eq $Candidate) { throw 'Provide separate Canary and candidate executables.' }
if (Get-Process -Name transmog -ErrorAction SilentlyContinue) {
    throw 'Close the existing Transmog instance before starting the isolated upgrade check.'
}
$root = Join-Path (Split-Path $PSScriptRoot) ('artifacts/workspace-upgrade-' + [Guid]::NewGuid().ToString('N'))
$profile = Join-Path $root 'profile'
New-Item -ItemType Directory -Path $profile -Force | Out-Null
$priorData = $env:LOCALAPPDATA
$priorArgs = $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS
$ui = Join-Path (Split-Path $PSScriptRoot) 'apps/desktop/ui'
$script = Join-Path $ui 'scripts/smoke-workspace-upgrade.mjs'
$env:LOCALAPPDATA = $profile
$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = "--remote-debugging-port=$DevToolsPort --remote-debugging-address=127.0.0.1"

function Invoke-CaptureCloseChoice([Diagnostics.Process]$Process, [int]$ButtonId, [string]$RetryCloseTitle) {
    $deadline = (Get-Date).AddSeconds(12)
    do {
        if ($Process.HasExited) { throw 'The workbench exited before it could ask about live traffic.' }
        $owned = [TransmogProbeWindow]::OwnedWindows($Process.Id)
        $dialog = $owned.GetEnumerator() | Where-Object Value -eq 'Save live traffic before closing?' | Select-Object -First 1
        if ($dialog) {
            if ([TransmogProbeWindow]::ClickDialogButton($dialog.Key, $ButtonId, $Process.Id)) {
                return $dialog.Key
            }
        } elseif ($RetryCloseTitle) {
            $workbench = $owned.GetEnumerator() | Where-Object Value -eq $RetryCloseTitle | Select-Object -First 1
            [uint32]$owner = 0
            if ($workbench -and [TransmogProbeWindow]::IsWindowEnabled($workbench.Key) -and
                [TransmogProbeWindow]::GetWindowThreadProcessId($workbench.Key, [ref]$owner) -and $owner -eq $Process.Id) {
                # Cancel dismisses the native dialog before the app releases its close claim.
                # Retry until a new prompt appears instead of assuming one immediate message wins.
                $null = [TransmogProbeWindow]::SendBounded($workbench.Key, 0x0010, 500)
            }
        }
        Start-Sleep -Milliseconds 100
    } while ((Get-Date) -lt $deadline)
    throw "The isolated close prompt did not handle button $ButtonId. Owned windows: $($owned.Values -join ', ')."
}

function Invoke-UpgradeStage([string]$Executable, [string]$Stage, [string]$Capture) {
    $launch = @{
        FilePath = $Executable
        PassThru = $true
        WindowStyle = 'Hidden'
        RedirectStandardOutput = Join-Path $root "$Stage-out.txt"
        RedirectStandardError = Join-Path $root "$Stage-error.txt"
    }
    $process = Start-Process @launch
    try {
        $startup = Wait-DesktopProbePage -Process $process -ProfileRoot $root -Port $DevToolsPort
        if (-not $startup.Ready) { throw "The $Stage desktop did not start. See $root." }
        $caption = 'Transmog'
        if ($Stage -ne 'canary') {
            $probeArguments = @($DevToolsPort, $Stage, $Capture)
            if ($CheckMcp) { $probeArguments += '--mcp' }
            & node $script @probeArguments
            if ($LASTEXITCODE) { throw "The $Stage workspace check failed. See $root." }
            $caption = 'Canary upgrade — Transmog'
            if ($Stage -eq 'reopen') {
                & (Join-Path $PSScriptRoot 'close-desktop-probe-window.ps1') -ProbeProcessId $process.Id -WindowTitle 'Comparison — Transmog'
                if ($process.HasExited) { throw 'Closing the second workbench stopped the original.' }
            }
        }
        if (-not $process.HasExited) {
            & (Join-Path $PSScriptRoot 'close-desktop-probe-window.ps1') -ProbeProcessId $process.Id -WindowTitle $caption
            if ($Stage -eq 'reopen' -and $CheckMcp) {
                $canceled = Invoke-CaptureCloseChoice $process 2 # IDCANCEL
                $cancelDeadline = (Get-Date).AddSeconds(12)
                while ([TransmogProbeWindow]::OwnedWindows($process.Id).ContainsKey($canceled)) {
                    if ((Get-Date) -ge $cancelDeadline) { throw 'The Cancel choice did not dismiss the close prompt.' }
                    Start-Sleep -Milliseconds 100
                }
                if ($process.HasExited -or (Test-Path -LiteralPath (Join-Path $profile 'Transmog/Workspaces/Unnamed/Saved on close.tmcap'))) {
                    throw 'Cancel must keep the workbench open without saving a snapshot.'
                }
                $null = Invoke-CaptureCloseChoice $process 6 $caption # IDYES
            }
        }
        if (-not $process.WaitForExit(20000)) { throw "The $Stage desktop did not close." }
    } finally {
        if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force }
    }
}

try {
    Invoke-UpgradeStage $OlderCanary 'canary' ''
    $appData = Join-Path $profile 'Transmog'
    if (-not (Test-Path -LiteralPath $appData -PathType Container)) {
        throw 'The older Canary did not populate its Transmog AppData folder.'
    }
    $oldCapture = Join-Path $appData 'prior-traffic.saz'
    Invoke-TransmogPython 'generate-binary-native-fixture.py' @($oldCapture)
    $oldPreferences = Join-Path $appData 'preferences.00000000000000000042.json'
    [IO.File]::WriteAllText($oldPreferences, 'Unreadable older preference generation')
    $originalHash = (Get-FileHash -LiteralPath $oldCapture).Hash
    Invoke-UpgradeStage $Candidate 'upgrade' $oldCapture
    $unnamed = Join-Path $appData 'Workspaces/Unnamed'
    $latest = Get-ChildItem -LiteralPath $unnamed -Filter 'preferences.*.json' |
        Sort-Object Name -Descending | Select-Object -First 1
    if (-not $latest) { throw 'The upgrade did not persist the workbench geometry.' }
    $geometry = Get-Content -LiteralPath $latest.FullName -Raw | ConvertFrom-Json
    $geometry.window.width += 157
    $geometry.window.height += 107
    $geometry.window.maximized = $false
    $geometryWorkspace = Join-Path $appData 'Workspaces/Geometry fixture'
    New-Item -ItemType Directory -Path $geometryWorkspace | Out-Null
    $geometry | ConvertTo-Json -Depth 100 | Set-Content -LiteralPath (Join-Path $geometryWorkspace 'preferences.00000000000000000001.json') -Encoding utf8NoBOM
    @{
        version = 1
        id = '1234567890abcdef1234567890abcdef'
        name = 'Geometry fixture'
        pinned = $false
    } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $geometryWorkspace 'workspace.json') -Encoding utf8NoBOM
    $kept = Join-Path $unnamed 'Captured traffic.tmcap'
    Invoke-UpgradeStage $Candidate 'reopen' $kept
    if ($CheckMcp -and -not (Test-Path -LiteralPath (Join-Path $unnamed 'Saved on close.tmcap') -PathType Leaf)) {
        throw 'Save and close did not keep a capture in the workspace.'
    }
    Invoke-UpgradeStage $Candidate 'retention-restore' $kept
    if (Test-Path -LiteralPath (Join-Path $geometryWorkspace 'retained-traffic.tmstate')) {
        throw 'Disabling retention left the automatic traffic copy on disk.'
    }
    if ((Get-FileHash -LiteralPath $oldCapture).Hash -ne $originalHash -or
        [IO.File]::ReadAllText($oldPreferences) -ne 'Unreadable older preference generation') {
        throw 'The workspace upgrade altered legacy files.'
    }
    [pscustomobject]@{ WorkspaceUpgradeVerified = $true; EvidenceRoot = $root }
} finally {
    $env:LOCALAPPDATA = $priorData
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = $priorArgs
}
