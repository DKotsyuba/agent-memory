#!/usr/bin/env bash
set -euo pipefail

URL="https://github.com/DKotsyuba/agent-memory/releases/download/v0.8.59/agent-memory-0.8.59-linux-x86_64.tar.gz"
SHA256="e12fbb478750b17563df02862c7bb94456c59efabe5a2369d8472098a0de3257"
MEMBER="agent-memory-0.8.59-linux-x86_64/release/agent-memory-x86_64-unknown-linux-gnu"
stage=""

die() { printf 'agent-memory install: %s\n' "$*" >&2; exit 1; }

main() {
  [[ $# -eq 0 ]] || die "unexpected arguments"
  [[ "$(uname -s)/$(uname -m)" == "Linux/x86_64" ]] || die "Linux x86_64 only"
  [[ -n "${HOME:-}" && "$HOME" == /* && "$HOME" != "/" && -d "$HOME" ]] || die "invalid HOME"

  local local_dir="${HOME%/}/.local"
  local bin_dir="${local_dir}/bin"
  local target="${bin_dir}/agent-memory"
  [[ ! -L "$local_dir" && ( ! -e "$local_dir" || -d "$local_dir" ) ]] || die "unsafe ${local_dir}"
  [[ ! -L "$bin_dir" && ( ! -e "$bin_dir" || -d "$bin_dir" ) ]] || die "unsafe ${bin_dir}"
  [[ ! -L "$target" && ( ! -e "$target" || -f "$target" ) ]] || die "refusing to overwrite ${target}"

  mkdir -p -- "$bin_dir"
  umask 077
  trap '[[ -z "$stage" ]] || rm -rf -- "$stage"' EXIT
  trap 'exit 130' INT; trap 'exit 143' TERM
  stage=$(mktemp -d "${bin_dir}/.agent-memory.XXXXXX")

  curl --disable -fsSL --proto '=https' --tlsv1.2 -o "${stage}/archive.tar.gz" -- "$URL" || die "download failed"
  local got
  got=$(sha256sum < "${stage}/archive.tar.gz")
  [[ "${got%% *}" == "$SHA256" ]] || die "SHA-256 verification failed"

  tar -xOzf "${stage}/archive.tar.gz" -- "$MEMBER" > "${stage}/agent-memory"
  [[ -s "${stage}/agent-memory" ]] || die "extracted binary is empty"
  chmod 0755 -- "${stage}/agent-memory"

  if ! ln -T -- "${stage}/agent-memory" "$target" 2>/dev/null; then
    if [[ ! -L "$target" && -f "$target" && -x "$target" ]] && cmp -s -- "${stage}/agent-memory" "$target"; then
      printf 'agent-memory 0.8.59 already installed at %s\n' "$target"
      return 0
    fi
    die "refusing to overwrite existing ${target}"
  fi
  printf 'Installed agent-memory 0.8.59 to %s\n' "$target"
}

main "$@"
