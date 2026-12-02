[CmdletBinding()]
param(
    [string]$Version
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Resolve-PathFromRoot([string]$Path, [string]$Root) {
    if ([IO.Path]::IsPathRooted($Path)) {
        return [IO.Path]::GetFullPath($Path)
    }
    return [IO.Path]::GetFullPath((Join-Path $Root $Path))
}

function Restore-ProcessEnvironment([string]$Name, [AllowNull()][string]$Value) {
    if ($null -eq $Value) {
        Remove-Item "Env:$Name" -ErrorAction SilentlyContinue
    } else {
        Set-Item "Env:$Name" $Value
    }
}

$Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))
if (-not $Version) {
    $Version = "v0.0.1-dev.$([DateTime]::UtcNow.ToString('yyyyMMddHHmmss'))"
} elseif (-not $Version.StartsWith("v")) {
    $Version = "v$Version"
}

$TargetRoot = if ($env:CARGO_TARGET_DIR) {
    Resolve-PathFromRoot $env:CARGO_TARGET_DIR $Root
} else {
    Resolve-PathFromRoot "target" $Root
}
$BinDirectory = Join-Path $TargetRoot "user-install"
$ArchiveDirectory = Join-Path $Root "build/user-install"
$ArchiveName = "agent-$Version.tar.gz"
$Archive = Join-Path $ArchiveDirectory $ArchiveName
$Installer = Join-Path $Root "agentctl/install.ps1"
$PreviousVersion = [Environment]::GetEnvironmentVariable("AGENT_VERSION", "Process")
$PreviousArchive = [Environment]::GetEnvironmentVariable("AGENT_LOCAL_ARCHIVE", "Process")
$PreviousChecksum = [Environment]::GetEnvironmentVariable("AGENT_LOCAL_ARCHIVE_SHA256", "Process")

Push-Location $Root
try {
    Write-Host "Building agentctl $Version..."
    # A release build of agent-gui carries its page, so the page is built first.
    Push-Location (Join-Path $Root "gui/web")
    try {
        & npm ci --no-audit --no-fund --silent
        if ($LASTEXITCODE -ne 0) { throw "npm ci exited with code $LASTEXITCODE" }
        & npm run --silent build
        if ($LASTEXITCODE -ne 0) { throw "Building the GUI's page exited with code $LASTEXITCODE" }
    } finally {
        Pop-Location
    }
    $env:AGENT_VERSION = $Version
    & cargo build --profile user-install --locked -p agent -p agent-gui --bins
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo build exited with code $LASTEXITCODE"
    }

    foreach ($Binary in @("agentctl.exe", "agentd.exe", "agent-gui.exe")) {
        $BinaryPath = Join-Path $BinDirectory $Binary
        if (-not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
            throw "Missing agentctl binary: $BinaryPath"
        }
    }

    New-Item -ItemType Directory -Force -Path $ArchiveDirectory | Out-Null
    # As package.sh packs them: agentctl and agentd, and the GUI in an archive of its own beside them. The fastest gzip
    # level, for the reason package.sh gives for `make user-install`.
    $Packages = @(
        @{ Name = $ArchiveName; Binaries = @("agentctl.exe", "agentd.exe") },
        @{ Name = "agent-gui-$Version.tar.gz"; Binaries = @("agent-gui.exe") }
    )
    foreach ($Package in $Packages) {
        $Path = Join-Path $ArchiveDirectory $Package.Name
        if (Test-Path -LiteralPath $Path) {
            Remove-Item -LiteralPath $Path -Force
        }
        & tar.exe -czf $Path --options gzip:compression-level=1 -C $BinDirectory @($Package.Binaries)
        if ($LASTEXITCODE -ne 0) {
            throw "Agent packaging exited with code $LASTEXITCODE"
        }
        $Digest = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
        $Checksum = "$Digest  $($Package.Name)`n"
        [IO.File]::WriteAllText("$Path.sha256", $Checksum, [Text.UTF8Encoding]::new($false))
    }

    $env:AGENT_LOCAL_ARCHIVE = $Archive
    $env:AGENT_LOCAL_ARCHIVE_SHA256 = "$Archive.sha256"
    & $Installer
    if ($LASTEXITCODE -ne 0) {
        throw "Agent installer exited with code $LASTEXITCODE"
    }
} finally {
    Pop-Location
    Restore-ProcessEnvironment "AGENT_VERSION" $PreviousVersion
    Restore-ProcessEnvironment "AGENT_LOCAL_ARCHIVE" $PreviousArchive
    Restore-ProcessEnvironment "AGENT_LOCAL_ARCHIVE_SHA256" $PreviousChecksum
}
