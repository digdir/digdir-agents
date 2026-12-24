#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
  echo "Usage: $0 ARCHIVE BINARY_DIRECTORY" >&2
  exit 1
fi

archive="$1"
binary_directory="$2"
executable_suffix=""
if [ -f "${binary_directory}/agentctl.exe" ] && [ -f "${binary_directory}/agentd.exe" ]; then
  executable_suffix=".exe"
fi

for binary in agentctl agentd; do
  if [ ! -f "${binary_directory}/${binary}${executable_suffix}" ]; then
    echo "Missing agentctl binary: ${binary_directory}/${binary}${executable_suffix}" >&2
    exit 1
  fi
done

archive_directory="$(dirname "${archive}")"
archive_name="$(basename "${archive}")"
mkdir -p "${archive_directory}"
temporary="$(mktemp -d -t agentctl-package.XXXXXXXX)"
trap 'rm -rf "${temporary}"' EXIT HUP INT TERM

# gzip's level. Releases keep its default. `make user-install` passes 1, since the installer unpacks the archive at
# once: it packages in about a third of the time, for an archive about a tenth larger.
compression_level="${AGENT_PACKAGE_COMPRESSION_LEVEL:-6}"
case "${compression_level}" in
  [1-9]) ;;
  *) echo "AGENT_PACKAGE_COMPRESSION_LEVEL must be a gzip level from 1 to 9" >&2; exit 1 ;;
esac
# tar on macOS otherwise stores a file's extended attributes as a `._<name>` entry beside it, and the updater accepts
# an archive that holds only the binaries. Other tars ignore the variable.
export COPYFILE_DISABLE=1

# Packs the binaries named after the first argument into the archive it names, with its checksum beside it.
pack() {
  target="$1"
  shift
  rm -rf "${temporary}/pack"
  mkdir "${temporary}/pack"
  for binary in "$@"; do
    cp "${binary_directory}/${binary}" "${temporary}/pack/"
  done
  tar -cf "${temporary}/agent.tar" -C "${temporary}/pack" "$@"
  gzip "-${compression_level}" -c "${temporary}/agent.tar" > "${target}"
  if command -v sha256sum >/dev/null 2>&1; then
    digest="$(sha256sum "${target}" | awk '{ print $1 }')"
  else
    digest="$(shasum -a 256 "${target}" | awk '{ print $1 }')"
  fi
  printf '%s  %s\n' "${digest}" "$(basename "${target}")" > "${target}.sha256"
}

# Updaters from before the GUI accept an archive of exactly agentctl and agentd, so the GUI has an archive of its own
# beside it, named `agent-gui-` in place of the leading `agent-`. The release's updater adds it to the release.
pack "${archive}" "agentctl${executable_suffix}" "agentd${executable_suffix}"
if [ -f "${binary_directory}/agent-gui${executable_suffix}" ]; then
  case "${archive_name}" in
    agent-*) ;;
    *) echo "The archive's name must start with agent-, so that the GUI's archive can be found beside it" >&2; exit 1 ;;
  esac
  pack "${archive_directory}/agent-gui-${archive_name#agent-}" "agent-gui${executable_suffix}"
else
  # The installers take a GUI archive beside this one for its GUI, so one an earlier package left there goes.
  case "${archive_name}" in
    agent-*) rm -f "${archive_directory}/agent-gui-${archive_name#agent-}" "${archive_directory}/agent-gui-${archive_name#agent-}.sha256" ;;
  esac
fi
