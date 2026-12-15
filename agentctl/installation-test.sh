#!/usr/bin/env bash
# Exercises standalone installation and the managed installation and upgrade lifecycle.
set -euo pipefail

old_version="v0.0.1-dev.upgrade-smoke"
# Newer than the last release before the GUI, which the test updates from too.
target_version="v0.1.0-smoke.1"
# The last published release before the GUI. Its updater accepts only an archive of agentctl and agentd.
pre_gui_version="v0.1.0-preview.15"
# Agent homes stay under a short temporary path, which keeps the socket paths
# in them short.
smoke_root="$(mktemp -d "${TMPDIR:-/tmp}/au.XXXXXXXX")"
export AGENT_SMOKE_ID="${smoke_root##*/}"
# Passed to Cargo explicitly, so that the binaries are where this script looks.
target_directory="${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-$(git rev-parse --show-toplevel)/target}}"
# Git for Windows reports paths as D:/..., which tar reads as a remote host.
if command -v cygpath > /dev/null; then
  target_directory="$(cygpath -u "${target_directory}")"
fi
# The fixtures are built in the workspace's own target directory, so that only
# agent recompiles for each version. That leaves its agentctl and agentd built
# as the target version, until the next build without AGENT_VERSION.
binary_directory="${target_directory}/debug"
# Binaries, archives and installations are kept beside the target directory:
# CI runners and sandboxes may keep /tmp on a small tmpfs, and the copies of the
# dev-profile binaries do not fit there.
files_root="${target_directory}/installation-test-${AGENT_SMOKE_ID}"
old_binaries="${files_root}/old-binaries"
target_binaries="${files_root}/target-binaries"
# Named agent-*, so that the GUI's archive package.sh makes beside the target's is found as a release's is.
old_archive="${files_root}/agent-old.tar.gz"
target_archive="${files_root}/agent-target.tar.gz"
export AGENT_HOME="${smoke_root}/home"

cleanup() {
  status=$?
  log="${AGENT_HOME}/agentd.log"
  if [ "${RUNNER_OS:-}" = "Windows" ]; then
    log="$(cygpath -u "${AGENT_HOME}")/agentd.log"
  fi
  if [ "${status}" -ne 0 ] && [ -f "${log}" ]; then
    printf '%s\n' 'agentd.log:' >&2
    cat "${log}" >&2
  fi
  if [ "${RUNNER_OS:-}" = "Windows" ]; then
    # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
    pwsh -NoProfile -Command '
      Get-CimInstance Win32_Process |
        Where-Object {
          $_.Name -in "agentd.exe", "agent-gui.exe" -and
          ($_.CommandLine -like "*$env:AGENT_SMOKE_ID*" -or $_.ExecutablePath -like "*$env:AGENT_SMOKE_ID*")
        } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
    ' 2>/dev/null || true
  else
    pkill -f "agentd.*${AGENT_SMOKE_ID}" 2>/dev/null || true
  fi
  rm -rf -- "${smoke_root}" "${files_root}"
}
trap cleanup EXIT HUP INT TERM

mkdir -p "${smoke_root}" "${files_root}"

# Build release fixtures

# --tests resolves the dependencies' features as the workspace's other builds
# do, which --bins alone does not, so no dependency is rebuilt. The old release
# is one from before the GUI, and the target has it, so that the update and the
# way back both cross that change.
AGENT_VERSION="${old_version}" cargo build --locked --target-dir "${target_directory}" -p agent --bins --tests
suffix=""
if [ -f "${binary_directory}/agentctl.exe" ]; then
  suffix=".exe"
fi
mkdir "${old_binaries}"
cp "${binary_directory}/agentctl${suffix}" "${binary_directory}/agentd${suffix}" "${old_binaries}/"
./agentctl/package.sh "${old_archive}" "${old_binaries}"
AGENT_VERSION="${target_version}" cargo build --locked --target-dir "${target_directory}" -p agent -p agent-gui \
  --bins --tests
mkdir "${target_binaries}"
cp "${binary_directory}/agentctl${suffix}" "${binary_directory}/agentd${suffix}" \
  "${binary_directory}/agent-gui${suffix}" "${target_binaries}/"
# Binaries built on a developer's Mac carry extended attributes, which those built on a CI runner do not. tar on
# macOS stores them as extra archive entries unless package.sh prevents it, and the updater refuses such an archive.
if [ "$(uname -s)" = "Darwin" ]; then
  xattr -w no.digdir.agentctl.installation-test 1 "${target_binaries}/agentctl" "${target_binaries}/agentd"
fi
./agentctl/package.sh "${target_archive}" "${target_binaries}"
# Packaging a release without the GUI where one with it was takes the GUI's archive away, which an installer would
# otherwise take for this release's.
repackaged="${files_root}/agent-repackaged.tar.gz"
./agentctl/package.sh "${repackaged}" "${target_binaries}"
test -f "${files_root}/agent-gui-repackaged.tar.gz"
./agentctl/package.sh "${repackaged}" "${old_binaries}"
test ! -e "${files_root}/agent-gui-repackaged.tar.gz"
test ! -e "${files_root}/agent-gui-repackaged.tar.gz.sha256"

if [ "${RUNNER_OS:-}" = "Windows" ]; then
  # Standalone installation

  standalone_root="${files_root}/standalone"
  mkdir -p "${standalone_root}/managed"
  printf '{ "phase": "prepared" }\n' > "${standalone_root}/managed/update.json"
  export AGENT_INSTALL_MODE=standalone
  export AGENT_INSTALL_ROOT="$(cygpath -w "${standalone_root}/managed")"
  export AGENT_INSTALL_DIR="$(cygpath -w "${standalone_root}/bin")"
  export AGENT_HOME="$(cygpath -w "${standalone_root}/home")"
  export AGENT_VERSION="${target_version}"
  export AGENT_LOCAL_ARCHIVE="$(cygpath -w "${target_archive}")"
  pwsh -NoProfile -File "$(cygpath -w agentctl/install.ps1)"
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  pwsh -NoProfile -Command '
    $agentctl = Join-Path $env:AGENT_INSTALL_DIR "agentctl.exe"
    $agentd = Join-Path $env:AGENT_INSTALL_DIR "agentd.exe"
    $gui = Join-Path $env:AGENT_INSTALL_DIR "agent-gui.exe"
    if (-not (Test-Path $agentctl -PathType Leaf) -or -not (Test-Path $agentd -PathType Leaf) -or
        -not (Test-Path $gui -PathType Leaf)) {
      throw "standalone installation did not copy all three binaries"
    }
    $actual = (& $agentctl --version | Out-String).Trim()
    if ($actual -ne "agentctl $env:AGENT_VERSION") {
      throw "standalone agentctl reports $actual"
    }
    if (Test-Path (Join-Path $env:AGENT_INSTALL_ROOT "releases")) {
      throw "standalone installation created a managed release tree"
    }
  '
  test "$(cat "${standalone_root}/managed/update.json")" = '{ "phase": "prepared" }'
  test ! -e "${standalone_root}/home"
  # A release from before the GUI, installed over it, takes the GUI away.
  AGENT_VERSION="${old_version}"
  AGENT_LOCAL_ARCHIVE="$(cygpath -w "${old_archive}")"
  # While the GUI runs, here a stand-in at its path, the install changes nothing. The stand-in is started through a
  # junction, as a program can be started by any of the paths that lead to it.
  cp /c/Windows/System32/PING.EXE "${standalone_root}/bin/agent-gui.exe"
  cmd //c mklink //J "$(cygpath -w "${standalone_root}/elsewhere")" "$(cygpath -w "${standalone_root}/bin")" >/dev/null
  # PowerShell starts it, since Git Bash may follow the junction itself.
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  STAND_IN="$(cygpath -w "${standalone_root}/elsewhere/agent-gui.exe")" pwsh -NoProfile -Command '
    (Start-Process -FilePath $env:STAND_IN -ArgumentList "-n", "120", "127.0.0.1" -WindowStyle Hidden -PassThru).Id
  ' >"${files_root}/gui-stand-in.pid"
  sleep 2
  if pwsh -NoProfile -File "$(cygpath -w agentctl/install.ps1)" 2>"${files_root}/running.log"; then
    echo "the standalone install replaced programs while the GUI ran" >&2
    exit 1
  fi
  grep -q "agent-gui.exe in" "${files_root}/running.log"
  test ! -e "${standalone_root}/bin/agent-gui.exe.old"
  test "$("${standalone_root}/bin/agentctl.exe" --version | tr -d '\r')" = "agentctl ${target_version}"
  test -e "${standalone_root}/bin/agent-gui.exe"
  # By its number, since the person running this may have a GUI of their own open.
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  GUI_STAND_IN="$(tr -d '\r\n' <"${files_root}/gui-stand-in.pid")" pwsh -NoProfile -Command '
    Stop-Process -Id $env:GUI_STAND_IN -Force -PassThru | Wait-Process
  '
  # Nor while another install to the same folder runs, here a stand-in that holds its lock for a while.
  # shellcheck disable=SC2016 # PowerShell expands its own variables.
  pwsh -NoProfile -Command '
    $lock = Join-Path $env:AGENT_INSTALL_DIR ".agent-install.lock"
    $held = [IO.File]::Open($lock, "OpenOrCreate", "ReadWrite", "None")
    Start-Sleep 20
    $held.Dispose()
  ' &
  install_stand_in=$!
  sleep 5
  if pwsh -NoProfile -File "$(cygpath -w agentctl/install.ps1)" 2>"${files_root}/beside.log"; then
    echo "the standalone install ran beside another one" >&2
    exit 1
  fi
  grep -q "Another install" "${files_root}/beside.log"
  test "$("${standalone_root}/bin/agentctl.exe" --version | tr -d '\r')" = "agentctl ${target_version}"
  wait "${install_stand_in}"
  # No program starts from when the install has looked for running ones until all are replaced. This tries to start the
  # GUI stand-in once the install has copied its first program, and the new agentd once that is in place, while the GUI
  # is yet to be taken away.
  # shellcheck disable=SC2016 # PowerShell expands its own variables.
  INSTALLER="$(cygpath -w agentctl/install.ps1)" pwsh -NoProfile -Command '
    $ErrorActionPreference = "Stop"
    $global:Tried = @()
    $global:Started = @()
    function global:Start-During([string]$Program, [string[]]$Arguments) {
      if ($global:Tried -contains $Program) { return }
      $global:Tried += $Program
      $path = Join-Path $env:AGENT_INSTALL_DIR $Program
      try {
        $process = Start-Process -FilePath $path -ArgumentList $Arguments -WindowStyle Hidden -PassThru
      } catch {
        return
      }
      $global:Started += $Program
      $process | Stop-Process -Force -ErrorAction SilentlyContinue
    }
    function global:Copy-Item {
      Microsoft.PowerShell.Management\Copy-Item @args
      if ("$args" -like "*.exe.new*") { Start-During "agent-gui.exe" "-n", "120", "127.0.0.1" }
    }
    function global:Move-Item {
      Microsoft.PowerShell.Management\Move-Item @args
      if ("$args" -like "*agentd.exe.new*") { Start-During "agentd.exe" "--version" }
    }
    & $env:INSTALLER
    if ($global:Tried.Count -ne 2) { throw "this tried to start only: $($global:Tried -join ", ")" }
    if ($global:Started) { throw "$($global:Started -join ", ") started while the standalone install replaced it" }
  '
  test ! -e "${standalone_root}/bin/agent-gui.exe"
  test ! -e "${standalone_root}/bin/agent-gui.exe.old"
  test "$("${standalone_root}/bin/agentctl.exe" --version | tr -d '\r')" = "agentctl ${old_version}"
  unset AGENT_INSTALL_MODE

  # Managed installation and self-update

  AGENT_INSTALL_ROOT="$(cygpath -w "${files_root}/install")"
  AGENT_INSTALL_DIR="$(cygpath -w "${files_root}/bin")"
  AGENT_HOME="$(cygpath -w "${smoke_root}/home")"
  export AGENT_VERSION="${old_version}"
  AGENT_LOCAL_ARCHIVE="$(cygpath -w "${old_archive}")"
  export AGENT_INSTALL_ROOT AGENT_INSTALL_DIR AGENT_HOME AGENT_LOCAL_ARCHIVE
  pwsh -NoProfile -File "$(cygpath -w agentctl/install.ps1)"
  export AGENT_SMOKE_BIN="${AGENT_INSTALL_DIR}"
  AGENT_LOCAL_ARCHIVE="$(cygpath -w "${target_archive}")"
  export AGENT_LOCAL_ARCHIVE
  export AGENT_TARGET_VERSION="${target_version}"
  unset AGENT_INSTALL_ROOT AGENT_INSTALL_DIR
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  pwsh -NoProfile -Command '
    $agentctl = Join-Path $env:AGENT_SMOKE_BIN "agentctl.cmd"
    & $agentctl --home $env:AGENT_HOME self update --version $env:AGENT_TARGET_VERSION
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $actual = (& $agentctl --version | Out-String).Trim()
    if ($actual -ne "agentctl $env:AGENT_TARGET_VERSION") {
      throw "updated agentctl reports $actual"
    }
    & $agentctl --home $env:AGENT_HOME self update --version $env:AGENT_TARGET_VERSION
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  '
  AGENT_INSTALL_ROOT="$(cygpath -w "${files_root}/install")"
  export AGENT_INSTALL_DIR="${AGENT_SMOKE_BIN}"
  AGENT_LOCAL_ARCHIVE="$(cygpath -w "${old_archive}")"
  export AGENT_VERSION="${old_version}"
  export AGENT_INSTALL_ROOT AGENT_LOCAL_ARCHIVE
  pwsh -NoProfile -File "$(cygpath -w agentctl/install.ps1)"
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  pwsh -NoProfile -Command '
    $agentctl = Join-Path $env:AGENT_SMOKE_BIN "agentctl.cmd"
    $actual = (& $agentctl --version | Out-String).Trim()
    if ($actual -ne "agentctl $env:AGENT_VERSION") {
      throw "installer did not replace a newer release with development build $actual"
    }
  '

  # Completed journals are history, even when their releases have been pruned.
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  pwsh -NoProfile -Command '
    $journalPath = Join-Path $env:AGENT_INSTALL_ROOT "update.json"
    $journal = Get-Content $journalPath -Raw | ConvertFrom-Json
    $journal.previousRelease = Join-Path $env:AGENT_INSTALL_ROOT "releases/missing-previous"
    $journal.targetRelease = Join-Path $env:AGENT_INSTALL_ROOT "releases/missing-target"
    $journal | ConvertTo-Json | Set-Content $journalPath
    $agentctl = Join-Path $env:AGENT_SMOKE_BIN "agentctl.cmd"
    & $agentctl --home $env:AGENT_HOME self update --check --version $env:AGENT_VERSION
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    & $agentctl --home $env:AGENT_HOME get agents
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Join-Path $env:AGENT_INSTALL_ROOT "releases/missing-current" |
      Set-Content (Join-Path $env:AGENT_INSTALL_ROOT "current")
  '
  # The installer repairs a dangling current pointer without retaining it as
  # the previous release in the next update journal.
  pwsh -NoProfile -File "$(cygpath -w agentctl/install.ps1)"
  # shellcheck disable=SC2016 # PowerShell expands its own environment variables.
  pwsh -NoProfile -Command '
    $journal = Get-Content (Join-Path $env:AGENT_INSTALL_ROOT "update.json") -Raw | ConvertFrom-Json
    if ($journal.phase -ne "complete" -or $journal.previousRelease) {
      throw "installer did not finish recovery from missing releases"
    }
    $agentctl = Join-Path $env:AGENT_SMOKE_BIN "agentctl.cmd"
    $actual = (& $agentctl --version | Out-String).Trim()
    if ($actual -ne "agentctl $env:AGENT_VERSION") { throw "recovered launcher reports $actual" }
    & $agentctl --home $env:AGENT_HOME get agents
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
  '
else
  # Standalone installation

  standalone_root="${files_root}/standalone"
  mkdir -p "${standalone_root}/managed"
  printf '{ "phase": "prepared" }\n' > "${standalone_root}/managed/update.json"
  AGENT_INSTALL_MODE=standalone \
    AGENT_INSTALL_ROOT="${standalone_root}/managed" \
    AGENT_INSTALL_DIR="${standalone_root}/bin" \
    AGENT_HOME="${standalone_root}/home" \
    AGENT_VERSION="${target_version}" \
    AGENT_LOCAL_ARCHIVE="${target_archive}" \
    ./agentctl/install.sh
  test -x "${standalone_root}/bin/agentctl"
  test -x "${standalone_root}/bin/agentd"
  test "$("${standalone_root}/bin/agentctl" --version)" = "agentctl ${target_version}"
  test "$("${standalone_root}/bin/agent-gui" --version)" = "agent-gui ${target_version}"
  test "$(find "${standalone_root}/bin" -type f | wc -l | tr -d ' ')" = 3
  test ! -e "${standalone_root}/managed/releases"
  test ! -e "${standalone_root}/home"
  test "$(cat "${standalone_root}/managed/update.json")" = '{ "phase": "prepared" }'
  # While a GUI holds the home, here a stand-in that holds its lock, the install changes nothing.
  mkdir -p "${standalone_root}/home"
  # shellcheck disable=SC2016 # Perl expands its own variables.
  perl -MFcntl=:flock -e 'open(my $f, ">>", $ARGV[0]) or die; flock($f, LOCK_EX) or die; sleep 60' \
    "${standalone_root}/home/gui.lock" &
  gui_stand_in=$!
  sleep 1
  if AGENT_INSTALL_MODE=standalone \
    AGENT_INSTALL_ROOT="${standalone_root}/managed" \
    AGENT_INSTALL_DIR="${standalone_root}/bin" \
    AGENT_HOME="${standalone_root}/home" \
    AGENT_VERSION="${old_version}" \
    AGENT_LOCAL_ARCHIVE="${old_archive}" \
    ./agentctl/install.sh; then
    echo "the standalone install replaced programs while a GUI held the home" >&2
    exit 1
  fi
  test "$("${standalone_root}/bin/agentctl" --version)" = "agentctl ${target_version}"
  kill "${gui_stand_in}"
  wait "${gui_stand_in}" || true
  # A release from before the GUI, installed over it, takes the GUI away. The install holds the GUI's lock while it
  # replaces the programs, which this stand-in for `install` checks, also when the GUI has not run and made the home.
  rm -rf "${standalone_root:?}/home"
  mkdir "${standalone_root}/tools"
  cat > "${standalone_root}/tools/install" <<'EOF_INSTALL'
#!/bin/sh
if [ ! -e "${AGENT_HOME}/gui.lock" ] ||
  perl -MFcntl=:flock -e 'open(my $f, ">>", $ARGV[0]) or exit 0; exit(flock($f, LOCK_EX | LOCK_NB) ? 0 : 1)' \
    "${AGENT_HOME}/gui.lock"; then
  echo "a GUI could start while the install replaces its programs" >&2
  exit 1
fi
PATH="${PATH#*:}" exec install "$@"
EOF_INSTALL
  chmod 0755 "${standalone_root}/tools/install"
  PATH="${standalone_root}/tools:${PATH}" \
    AGENT_INSTALL_MODE=standalone \
    AGENT_INSTALL_ROOT="${standalone_root}/managed" \
    AGENT_INSTALL_DIR="${standalone_root}/bin" \
    AGENT_HOME="${standalone_root}/home" \
    AGENT_VERSION="${old_version}" \
    AGENT_LOCAL_ARCHIVE="${old_archive}" \
    ./agentctl/install.sh
  test "$("${standalone_root}/bin/agentctl" --version)" = "agentctl ${old_version}"
  test ! -e "${standalone_root}/bin/agent-gui"

  # Managed installation and self-update

  export AGENT_INSTALL_ROOT="${files_root}/install"
  export AGENT_INSTALL_DIR="${files_root}/bin"
  export AGENT_HOME="${smoke_root}/home"
  export AGENT_VERSION="${old_version}"
  export AGENT_LOCAL_ARCHIVE="${old_archive}"
  ./agentctl/install.sh
  agentctl="${AGENT_INSTALL_DIR}/agentctl"
  gui="${AGENT_INSTALL_DIR}/agent-gui"
  test ! -e "${gui}"
  export AGENT_LOCAL_ARCHIVE="${target_archive}"
  unset AGENT_INSTALL_ROOT AGENT_INSTALL_DIR
  "${agentctl}" --home "${AGENT_HOME}" self update --version "${target_version}"
  test "$("${agentctl}" --version)" = "agentctl ${target_version}"
  test "$("${gui}" --version)" = "agent-gui ${target_version}"
  "${agentctl}" --home "${AGENT_HOME}" self update --version "${target_version}"
  export AGENT_INSTALL_ROOT="${files_root}/install"
  export AGENT_INSTALL_DIR="${files_root}/bin"
  export AGENT_LOCAL_ARCHIVE="${old_archive}"
  export AGENT_VERSION="${old_version}"
  ./agentctl/install.sh
  test "$("${agentctl}" --version)" = "agentctl ${old_version}"
  test ! -e "${gui}"

  # Completed journals and dangling current links must not block recovery.
  cat > "${AGENT_INSTALL_ROOT}/update.json" <<EOF
{
  "formatVersion": 1,
  "previousRelease": "${AGENT_INSTALL_ROOT}/releases/missing-previous",
  "targetRelease": "${AGENT_INSTALL_ROOT}/releases/missing-target",
  "targetVersion": "${old_version}",
  "phase": "complete"
}
EOF
  "${agentctl}" --home "${AGENT_HOME}" self update --check --version "${old_version}"
  "${agentctl}" --home "${AGENT_HOME}" get agents
  ln -sfn "${AGENT_INSTALL_ROOT}/releases/missing-current" "${AGENT_INSTALL_ROOT}/current"
  ./agentctl/install.sh
  test "$("${agentctl}" --version)" = "agentctl ${old_version}"
  grep -q '^  "phase": "complete"$' "${AGENT_INSTALL_ROOT}/update.json"
  grep -q '^  "previousRelease": null,$' "${AGENT_INSTALL_ROOT}/update.json"
  "${agentctl}" --home "${AGENT_HOME}" get agents

  # The installer installs a release again when it is installed but does not start, as
  # happens when macOS refuses to run the file.
  release="$(readlink "${AGENT_INSTALL_ROOT}/current")"
  rm "${release}/agentctl"
  printf '#!/bin/sh\nkill -KILL $$\n' > "${release}/agentctl"
  chmod 0755 "${release}/agentctl"
  ./agentctl/install.sh
  test "$("${agentctl}" --version)" = "agentctl ${old_version}"
  "${agentctl}" --home "${AGENT_HOME}" get agents

  # An update from the last release before the GUI, with that release's own updater. It accepts only an archive of
  # agentctl and agentd, and the target's updater adds the GUI from the archive beside it.

  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) platform=linux-x86_64 ;;
    Linux-aarch64 | Linux-arm64) platform=linux-aarch64 ;;
    Darwin-arm64) platform=macos-aarch64 ;;
    *) echo "No release before the GUI for $(uname -s) $(uname -m)" >&2; exit 1 ;;
  esac
  pre_gui_archive="${files_root}/agent-${platform}.tar.gz"
  pre_gui_base="https://github.com/digdir/digdir-agents/releases/download/agentctl/${pre_gui_version}"
  curl -fsSL "${pre_gui_base}/agent-${platform}.tar.gz" -o "${pre_gui_archive}"
  curl -fsSL "${pre_gui_base}/agent-${platform}.tar.gz.sha256" -o "${pre_gui_archive}.sha256"
  export AGENT_INSTALL_ROOT="${files_root}/pre-gui"
  export AGENT_INSTALL_DIR="${files_root}/pre-gui/bin"
  export AGENT_HOME="${smoke_root}/pre-gui"
  export AGENT_VERSION="${pre_gui_version}"
  export AGENT_LOCAL_ARCHIVE="${pre_gui_archive}"
  ./agentctl/install.sh
  agentctl="${AGENT_INSTALL_DIR}/agentctl"
  gui="${AGENT_INSTALL_DIR}/agent-gui"
  test "$("${agentctl}" --version)" = "agentctl ${pre_gui_version}"
  test ! -e "${gui}"
  export AGENT_LOCAL_ARCHIVE="${target_archive}"
  unset AGENT_INSTALL_ROOT AGENT_INSTALL_DIR AGENT_VERSION
  "${agentctl}" --home "${AGENT_HOME}" self update --version "${target_version}"
  test "$("${agentctl}" --version)" = "agentctl ${target_version}"
  test "$("${gui}" --version)" = "agent-gui ${target_version}"
fi
