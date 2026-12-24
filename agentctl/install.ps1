$ErrorActionPreference = "Stop"

$Repository = if ($env:AGENT_GITHUB_REPOSITORY) { $env:AGENT_GITHUB_REPOSITORY } else { "digdir/digdir-agents" }
$Version = $env:AGENT_VERSION
$InstallMode = if ($env:AGENT_INSTALL_MODE) { $env:AGENT_INSTALL_MODE } else { "managed" }
$InstallRoot = if ($env:AGENT_INSTALL_ROOT) { $env:AGENT_INSTALL_ROOT } else { Join-Path $env:LOCALAPPDATA "Agent" }
$BinDirectory = if ($env:AGENT_INSTALL_DIR) { $env:AGENT_INSTALL_DIR } else { Join-Path $InstallRoot "bin" }
$AgentHome = if ($env:AGENT_HOME) { $env:AGENT_HOME } else { Join-Path $env:USERPROFILE ".agent" }
$LocalArchive = $env:AGENT_LOCAL_ARCHIVE
if ($InstallMode -notin @("managed", "standalone")) {
    throw 'AGENT_INSTALL_MODE must be "managed" or "standalone"'
}
$InstallRoot = [IO.Path]::GetFullPath($InstallRoot)
$BinDirectory = [IO.Path]::GetFullPath($BinDirectory)
$AgentHome = [IO.Path]::GetFullPath($AgentHome)
if ($LocalArchive) { $LocalArchive = [IO.Path]::GetFullPath($LocalArchive) }
$JournalPath = Join-Path $InstallRoot "update.json"

function Invoke-Completion($Journal) {
    $Target = $Journal.targetRelease
    $TargetVersion = $Journal.targetVersion
    if (-not $Target -or -not $TargetVersion) {
        throw "The agentctl update journal does not name a usable staged release: $JournalPath"
    }
    $Agentctl = Join-Path $Target "agentctl.exe"
    if (-not (Test-Path $Agentctl -PathType Leaf)) {
        throw "The agentctl update journal does not name a usable staged release: $JournalPath"
    }
    $Arguments = @(
        "--home", $AgentHome, "self", "__complete-update",
        "--install-root", $InstallRoot, "--bin-directory", $BinDirectory,
        "--target-release", $Target,
        "--target-version", $TargetVersion, "--repository", $Repository
    )
    if ($Journal.previousRelease) { $Arguments += @("--previous-release", $Journal.previousRelease) }
    & $Agentctl @Arguments
    if ($LASTEXITCODE -ne 0) { throw "Target agentctl updater exited with code $LASTEXITCODE" }
}

if ($InstallMode -eq "managed" -and (Test-Path $JournalPath -PathType Leaf)) {
    $Journal = Get-Content $JournalPath -Raw | ConvertFrom-Json
    if ($Journal.phase -ne "complete") {
        Invoke-Completion $Journal
        Write-Host "Installed agentctl to $BinDirectory"
        exit 0
    }
}

if ($LocalArchive -and -not $Version) { throw "AGENT_VERSION is required when AGENT_LOCAL_ARCHIVE is set" }
if (-not $Version) {
    $Page = 1
    do {
        $Releases = Invoke-RestMethod "https://api.github.com/repos/$Repository/releases?per_page=100&page=$Page"
        $Release = $Releases | Where-Object { $_.tag_name -like "agentctl/v*" } | Select-Object -First 1
        $Page++
    } while (-not $Release -and $Releases.Count -eq 100)
    if (-not $Release) { throw "Could not resolve the latest agentctl release" }
    $Version = $Release.tag_name.Substring("agentctl/".Length)
}
if (-not $Version.StartsWith("v")) { $Version = "v$Version" }

$Architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
$Platform = switch ($Architecture) {
    "X64" { "windows-x86_64" }
    "Arm64" { "windows-aarch64" }
    default { throw "Unsupported Windows architecture: $Architecture" }
}
$Temporary = Join-Path ([System.IO.Path]::GetTempPath()) ("agentctl-install-" + [guid]::NewGuid())
$SourceRelease = Join-Path $Temporary "release"
New-Item -ItemType Directory -Path $Temporary | Out-Null
$InstallLock = $null
$HeldPrograms = @()
try {
    $ReleasesDirectory = Join-Path $InstallRoot "releases"
    $Target = Join-Path $ReleasesDirectory "$Version-$Platform"
    if ($InstallMode -eq "standalone" -or -not (Test-Path $Target -PathType Container)) {
        if ($LocalArchive) {
            $Archive = Split-Path $LocalArchive -Leaf
            Copy-Item $LocalArchive (Join-Path $Temporary $Archive)
            $Checksum = if ($env:AGENT_LOCAL_ARCHIVE_SHA256) { $env:AGENT_LOCAL_ARCHIVE_SHA256 } else { "$LocalArchive.sha256" }
        } else {
            $Archive = "agent-$Platform.tar.gz"
            $Base = "https://github.com/$Repository/releases/download/agentctl/$Version"
            Invoke-WebRequest "$Base/$Archive" -OutFile (Join-Path $Temporary $Archive)
            $Checksum = Join-Path $Temporary "$Archive.sha256"
            Invoke-WebRequest "$Base/$Archive.sha256" -OutFile $Checksum
        }
        $Expected = (Get-Content $Checksum -Raw).Split(' ')[0].Trim().ToLowerInvariant()
        $Actual = (Get-FileHash (Join-Path $Temporary $Archive) -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($Actual -ne $Expected) { throw "Agent archive checksum mismatch" }
        New-Item -ItemType Directory -Path $SourceRelease | Out-Null
        Push-Location $SourceRelease
        try {
            tar -xzf "../$Archive"
            if ($LASTEXITCODE -ne 0) { throw "Failed to extract agentctl archive" }
        } finally {
            Pop-Location
        }
        if ($InstallMode -eq "standalone") {
            New-Item -ItemType Directory -Force -Path $BinDirectory | Out-Null
            # Another install to the same folder would use the same staged and set-aside copies, so one waits for none.
            try {
                $InstallLock = [IO.File]::Open((Join-Path $BinDirectory ".agent-install.lock"), "OpenOrCreate", "ReadWrite", "None")
            } catch [System.IO.IOException] {
                # Only a sharing violation, error 32, is the lock being held. Any other failure says why itself.
                if (($_.Exception.GetBaseException().HResult -band 0xFFFF) -ne 32) { throw }
                throw "Another install to $BinDirectory is running. Install again once it has finished"
            }
            foreach ($Required in @("agentctl.exe", "agentd.exe")) {
                if (-not (Test-Path (Join-Path $SourceRelease $Required) -PathType Leaf)) {
                    throw "The agentctl archive has no $Required"
                }
            }
            $Binaries = @("agentctl.exe", "agentd.exe")
            # The GUI's archive is beside the release's, named agent-gui- in place of agent-, and a release from before
            # the GUI has none. A managed install gets the GUI from the release's own updater instead.
            $GuiArchive = if ($Archive.StartsWith("agent-")) { "agent-gui-" + $Archive.Substring("agent-".Length) } else { "agent-gui-$Archive" }
            $GuiPath = Join-Path $Temporary $GuiArchive
            if ($LocalArchive) {
                $GuiSource = Join-Path (Split-Path $LocalArchive -Parent) $GuiArchive
                if (Test-Path $GuiSource -PathType Leaf) {
                    Copy-Item $GuiSource $GuiPath
                    Copy-Item "$GuiSource.sha256" "$GuiPath.sha256"
                }
            } else {
                # Only a release without the GUI answers 404. Any other failure stops the install before it changes anything.
                try {
                    Invoke-WebRequest "$Base/$GuiArchive" -OutFile $GuiPath
                } catch {
                    $Response = $_.Exception.Response
                    if ($null -eq $Response -or [int]$Response.StatusCode -ne 404) { throw }
                    if (Test-Path $GuiPath) { Remove-Item -Force $GuiPath }
                }
                if (Test-Path $GuiPath -PathType Leaf) {
                    Invoke-WebRequest "$Base/$GuiArchive.sha256" -OutFile "$GuiPath.sha256"
                }
            }
            if (Test-Path $GuiPath -PathType Leaf) {
                $Expected = (Get-Content "$GuiPath.sha256" -Raw).Split(' ')[0].Trim().ToLowerInvariant()
                $Actual = (Get-FileHash $GuiPath -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($Actual -ne $Expected) { throw "Agent GUI archive checksum mismatch" }
                Push-Location $SourceRelease
                try {
                    tar -xzf "../$GuiArchive" agent-gui.exe
                    if ($LASTEXITCODE -ne 0) { throw "Failed to extract the agent-gui archive" }
                } finally {
                    Pop-Location
                }
                $Binaries += "agent-gui.exe"
                $Stale = @()
            } else {
                # A GUI that a newer release left would run against this release's agentd.
                $Stale = @("agent-gui.exe")
            }
            # Windows lets a running program be renamed but not deleted, so one set aside would go on running beside
            # the new programs, which refuse to work with a program of another release. So nothing changes while one of
            # them runs. No one may write to a running program, which tells it apart however the path it was started by
            # is spelled. Nor does Windows start a program that is open for writing, so each stays open until it is
            # replaced, and none starts meanwhile. Sharing it for deletion lets it be renamed all the same.
            $Running = @()
            foreach ($Program in @("agentctl.exe", "agentd.exe", "agent-gui.exe")) {
                $Destination = Join-Path $BinDirectory $Program
                if (-not (Test-Path $Destination -PathType Leaf)) { continue }
                try {
                    $HeldPrograms += [IO.File]::Open($Destination, "Open", "Write", "ReadWrite, Delete")
                } catch [System.IO.IOException] {
                    # Only a sharing violation, error 32, is the program being in use. Any other failure says why itself.
                    if (($_.Exception.GetBaseException().HResult -band 0xFFFF) -ne 32) { throw }
                    $Running += $Program
                }
            }
            if ($Running) {
                throw "$($Running -join ', ') in $BinDirectory is in use. Quit agent-gui from its tray icon and stop agentd, then install again"
            }
            # Each program is copied beside its destination first, and an old one is set aside rather than overwritten,
            # so a failure partway puts back the programs there were. The new ones are held open like the old ones, so
            # none starts until all are in place.
            $SetAside = @()
            try {
                foreach ($Binary in $Binaries) {
                    $Staged = Join-Path $BinDirectory "$Binary.new"
                    Copy-Item -Force (Join-Path $SourceRelease $Binary) $Staged
                    $HeldPrograms += [IO.File]::Open($Staged, "Open", "Write", "ReadWrite, Delete")
                }
                foreach ($Binary in $Binaries + $Stale) {
                    $Destination = Join-Path $BinDirectory $Binary
                    if (Test-Path $Destination -PathType Leaf) { Move-Item -Force $Destination "$Destination.old" }
                    $SetAside += $Binary
                    if ($Binaries -contains $Binary) { Move-Item -Force "$Destination.new" $Destination }
                }
            } catch {
                $Failure = $_
                # Each program is put back on its own, so one that cannot be leaves the others restored, and its set-aside
                # copy stays for the person to put back.
                $Kept = @()
                foreach ($Binary in $SetAside) {
                    $Destination = Join-Path $BinDirectory $Binary
                    try {
                        # The new one is held open, so it can be renamed but not replaced.
                        if (Test-Path $Destination -PathType Leaf) { Move-Item -Force $Destination "$Destination.new" }
                        if (Test-Path "$Destination.old" -PathType Leaf) { Move-Item -Force "$Destination.old" $Destination }
                    } catch {
                        $Kept += $Binary
                    }
                }
                if ($Kept) {
                    throw "$Failure. $($Kept -join ', ') could not be put back. Where there was one before, it is beside it with .old added"
                }
                throw $Failure
            } finally {
                # Windows deletes a file only once no one has it open.
                foreach ($Held in $HeldPrograms) { $Held.Dispose() }
                foreach ($Binary in $Binaries) {
                    Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $BinDirectory "$Binary.new")
                }
            }
            # Only once every program is in place, so that a failure keeps the copies it set aside.
            foreach ($Binary in $Binaries + $Stale) {
                Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $BinDirectory "$Binary.old")
            }
            Write-Host "Installed standalone $($Binaries -join ', ') to $BinDirectory"
            exit 0
        }
        & (Join-Path $SourceRelease "agentctl.exe") --home $AgentHome self __publish-release `
            --install-root $InstallRoot --bin-directory $BinDirectory `
            --source-release $SourceRelease --target-version $Version
        if ($LASTEXITCODE -ne 0) { throw "Target agentctl publisher exited with code $LASTEXITCODE" }
    }

    $Previous = $null
    $Current = Join-Path $InstallRoot "current"
    if (Test-Path $Current -PathType Leaf) {
        $Candidate = (Get-Content $Current -Raw).Trim()
        if ($Candidate -and (Test-Path -LiteralPath $Candidate -PathType Container)) { $Previous = $Candidate }
    }
    $Journal = [pscustomobject]@{
        targetRelease = $Target
        targetVersion = $Version
        previousRelease = $Previous
    }
    Invoke-Completion $Journal
} finally {
    # Also when the install fails, as in a PowerShell session that runs it again once the person has seen why.
    foreach ($Held in $HeldPrograms) { $Held.Dispose() }
    if ($InstallLock) { $InstallLock.Dispose() }
    if (Test-Path $Temporary) { Remove-Item -Recurse -Force $Temporary }
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (($UserPath -split ';') -notcontains $BinDirectory) {
    [Environment]::SetEnvironmentVariable("Path", (($UserPath.TrimEnd(';') + ';' + $BinDirectory).TrimStart(';')), "User")
}
Write-Host "Installed agentctl to $BinDirectory"
