#!/bin/sh
set -eu
umask 077

repository="${AGENT_GITHUB_REPOSITORY:-digdir/digdir-agents}"
version="${AGENT_VERSION:-}"
install_mode="${AGENT_INSTALL_MODE:-managed}"
bin_directory="${AGENT_INSTALL_DIR:-${HOME}/.local/bin}"
install_root="${AGENT_INSTALL_ROOT:-${XDG_DATA_HOME:-${HOME}/.local/share}/agent}"
agent_home="${AGENT_HOME:-${HOME}/.agent}"
local_archive="${AGENT_LOCAL_ARCHIVE:-}"

case "${install_mode}" in
  managed | standalone) ;;
  *) echo "AGENT_INSTALL_MODE must be \"managed\" or \"standalone\"" >&2; exit 1 ;;
esac
case "${install_root}" in /*) ;; *) install_root="$(pwd)/${install_root}" ;; esac
case "${bin_directory}" in /*) ;; *) bin_directory="$(pwd)/${bin_directory}" ;; esac
case "${agent_home}" in /*) ;; *) agent_home="$(pwd)/${agent_home}" ;; esac
if [ -n "${local_archive}" ]; then
  case "${local_archive}" in /*) ;; *) local_archive="$(pwd)/${local_archive}" ;; esac
fi
journal="${install_root}/update.json"

resume_update() {
  target="$(sed -n 's/^  "targetRelease": "\(.*\)",$/\1/p' "${journal}")"
  target_version="$(sed -n 's/^  "targetVersion": "\(.*\)",$/\1/p' "${journal}")"
  previous="$(sed -n 's/^  "previousRelease": "\(.*\)",$/\1/p' "${journal}")"
  if [ -z "${target}" ] || [ -z "${target_version}" ] || [ ! -x "${target}/agentctl" ]; then
    echo "The agentctl update journal does not name a usable staged release: ${journal}" >&2
    exit 1
  fi
  set -- --home "${agent_home}" self __complete-update \
    --install-root "${install_root}" --bin-directory "${bin_directory}" \
    --target-release "${target}" \
    --target-version "${target_version}" --repository "${repository}"
  if [ -n "${previous}" ]; then
    set -- "$@" --previous-release "${previous}"
  fi
  "${target}/agentctl" "$@"
}

if [ "${install_mode}" = managed ] && [ -f "${journal}" ] && ! grep -q '^  "phase": "complete"$' "${journal}"; then
  resume_update
  echo "Installed agentctl to ${bin_directory}"
  exit 0
fi

if [ -n "${local_archive}" ] && [ -z "${version}" ]; then
  echo "AGENT_VERSION is required when AGENT_LOCAL_ARCHIVE is set" >&2
  exit 1
fi
if [ -z "${version}" ]; then
  page=1
  while [ -z "${version}" ]; do
    releases="$(curl -fsSL "https://api.github.com/repos/${repository}/releases?per_page=100&page=${page}")"
    # GitHub returns compact or pretty-printed JSON, so put each tag on a line of its own. The C
    # locale keeps sed from stopping at bytes that are not valid in the user's locale.
    tags="$(printf '%s\n' "${releases}" \
      | LC_ALL=C sed 's/"tag_name"/\
&/g' \
      | LC_ALL=C sed -n 's/^"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    [ -n "${tags}" ] || break
    version="$(printf '%s\n' "${tags}" | LC_ALL=C sed -n 's/^agentctl\/\(v.*\)$/\1/p' | head -n 1)"
    page=$((page + 1))
  done
fi
if [ -z "${version}" ]; then
  echo "Could not resolve the latest agentctl release" >&2
  exit 1
fi
case "${version}" in
  v*) ;;
  *) version="v${version}" ;;
esac

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) platform=linux-x86_64 ;;
  Linux-aarch64 | Linux-arm64) platform=linux-aarch64 ;;
  Darwin-arm64) platform=macos-aarch64 ;;
  *) echo "Unsupported agentctl host: $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac

temporary="$(mktemp -d -t agentctl-install.XXXXXXXX)"
source_release="${temporary}/release"
trap 'rm -rf "${temporary}"' EXIT HUP INT TERM

target="${install_root}/releases/${version}-${platform}"
# An installed release that does not start is installed again, as new files. macOS can refuse to
# run a file that was written to while a process had it open, until every such process exits, and
# a new file runs regardless. The subshell keeps the shell's report of a killed command quiet.
release_starts() {
  (
    "${target}/agentctl" --version || exit 1
    "${target}/agentd" --version || exit 1
    if [ -e "${target}/agent-gui" ]; then
      "${target}/agent-gui" --version || exit 1
    fi
  ) >/dev/null 2>&1
}
install_release=false
if [ "${install_mode}" = standalone ] || [ ! -d "${target}" ]; then
  install_release=true
elif ! release_starts; then
  echo "agentctl ${version} is installed but does not start, so it is installed again" >&2
  install_release=true
fi
if [ "${install_release}" = true ]; then
  if [ -n "${local_archive}" ]; then
    archive="$(basename "${local_archive}")"
    cp "${local_archive}" "${temporary}/${archive}"
    cp "${AGENT_LOCAL_ARCHIVE_SHA256:-${local_archive}.sha256}" "${temporary}/${archive}.sha256"
  else
    archive="agent-${platform}.tar.gz"
    base="https://github.com/${repository}/releases/download/agentctl/${version}"
    curl -fsSL "${base}/${archive}" -o "${temporary}/${archive}"
    curl -fsSL "${base}/${archive}.sha256" -o "${temporary}/${archive}.sha256"
  fi
  verify() {
    if command -v sha256sum >/dev/null 2>&1; then
      (cd "${temporary}" && sha256sum -c "$1.sha256")
    else
      (cd "${temporary}" && shasum -a 256 -c "$1.sha256")
    fi
  }
  verify "${archive}"
  mkdir "${source_release}"
  tar -xzf "${temporary}/${archive}" -C "${source_release}"
  chmod 0755 "${source_release}/agentctl" "${source_release}/agentd"
  if [ "${install_mode}" = standalone ]; then
    # A GUI keeps running from the program it started as, holds the home and refuses the new agentd, so nothing
    # changes while one runs. It holds gui.lock in the home while it does. This shell keeps the lock until it exits, so
    # no GUI starts from the old program meanwhile. An installed GUI that has not run yet makes the home when it starts,
    # so the home is made for the lock then.
    if [ -d "${agent_home}" ] || [ -e "${bin_directory}/agent-gui" ]; then
      mkdir -p "${agent_home}"
      exec 9>>"${agent_home}/gui.lock"
      if command -v flock >/dev/null 2>&1; then
        flock -n 9 && locked=0 || locked=$?
      elif command -v perl >/dev/null 2>&1; then
        # macOS has no flock command. The lock belongs to the file this shell has open, so it outlives perl.
        perl -MFcntl=:flock -e 'open(my $f, ">>&=", 9) or exit 2; exit(flock($f, LOCK_EX | LOCK_NB) ? 0 : 1)' &&
          locked=0 || locked=$?
      else
        echo "Install flock or perl, which tell whether agent-gui is running, then install again" >&2
        exit 1
      fi
      case "${locked}" in
        0) ;;
        1)
          echo "agent-gui is running for ${agent_home}. Quit it from its icon in the menu bar or the tray, then install again" >&2
          exit 1
          ;;
        *)
          echo "Could not tell whether agent-gui is running for ${agent_home}" >&2
          exit 1
          ;;
      esac
    fi
    binaries="agentctl agentd"
    # The GUI's archive is beside the release's, named agent-gui- in place of agent-, and a release from before the
    # GUI has none. A managed install gets the GUI from the release's own updater instead.
    gui_archive="agent-gui-${archive#agent-}"
    if [ -n "${local_archive}" ]; then
      gui_source="$(dirname "${local_archive}")/${gui_archive}"
      if [ -f "${gui_source}" ]; then
        cp "${gui_source}" "${gui_source}.sha256" "${temporary}/"
      fi
    else
      # Only a release without the GUI answers 404. Any other failure stops the install before it changes anything.
      status="$(curl -sSL -o "${temporary}/${gui_archive}" -w '%{http_code}' "${base}/${gui_archive}")" || {
        echo "Could not download ${gui_archive}" >&2
        exit 1
      }
      case "${status}" in
        200) curl -fsSL "${base}/${gui_archive}.sha256" -o "${temporary}/${gui_archive}.sha256" ;;
        404) rm -f "${temporary}/${gui_archive}" ;;
        *)
          echo "Could not download ${gui_archive}: HTTP ${status}" >&2
          exit 1
          ;;
      esac
    fi
    if [ -f "${temporary}/${gui_archive}" ]; then
      verify "${gui_archive}"
      tar -xzf "${temporary}/${gui_archive}" -C "${source_release}" agent-gui
      chmod 0755 "${source_release}/agent-gui"
      binaries="${binaries} agent-gui"
    else
      # A GUI that a newer release left would run against this release's agentd.
      rm -f "${bin_directory}/agent-gui"
    fi
    mkdir -p "${bin_directory}"
    for binary in ${binaries}; do
      install -m 0755 "${source_release}/${binary}" "${bin_directory}/${binary}"
    done
    echo "Installed standalone ${binaries} to ${bin_directory}"
    exit 0
  fi
  "${source_release}/agentctl" --home "${agent_home}" self __publish-release \
    --install-root "${install_root}" --bin-directory "${bin_directory}" \
    --source-release "${source_release}" --target-version "${version}"
fi

previous=""
if [ -L "${install_root}/current" ]; then
  previous="$(readlink "${install_root}/current")"
  case "${previous}" in
    /*) ;;
    *) previous="${install_root}/${previous}" ;;
  esac
  [ -d "${previous}" ] || previous=""
fi
set -- --home "${agent_home}" self __complete-update \
  --install-root "${install_root}" --bin-directory "${bin_directory}" \
  --target-release "${target}" \
  --target-version "${version}" --repository "${repository}"
if [ -n "${previous}" ]; then
  set -- "$@" --previous-release "${previous}"
fi
"${target}/agentctl" "$@"
echo "Installed agentctl to ${bin_directory}"
