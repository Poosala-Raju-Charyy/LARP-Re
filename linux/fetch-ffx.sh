#!/usr/bin/env bash
# Fetches the FidelityFX SDK v2.4.0 files crates/larp-gpu/build.rs compiles the
# FSR 3.1 frame-interpolation passes from: the Linux counterpart of
# tools/fetch-ffx.ps1. linux/build.sh runs it when the files are missing; the
# build itself never fetches.
#
# Reads the SDK commit and the files (FILES, with the SHA-256 beside each) from
# build.rs, downloads each from the SDK's repository on GitHub and checks its
# SHA-256. The files are put in place only once every one has matched, so a
# failed run leaves nothing half done. By default they go to
# target/ffx-fg-v2.4.0/stock, where build.rs reads them, with CRLF line endings
# as the patches expect; with --dest, to that folder in the SDK's layout, for
# LARP_FFX_DIR (e.g. to copy to an offline builder).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# shellcheck source=/dev/null
source "$SCRIPT_DIR/common.sh"

REPO_ROOT="$(larp_repo_root)"
BUILD_RS="$REPO_ROOT/crates/larp-gpu/build.rs"
DEST="$REPO_ROOT/target/ffx-fg-v2.4.0/stock"
CHECK=0

usage() {
  cat <<'EOF'
Usage: linux/fetch-ffx.sh [options]

Fetch the FidelityFX SDK v2.4.0 files the FSR 3.1 frame generation fixes are
built from (needs network).

Options:
  -d, --dest <dir>  Put the files in <dir>, in the SDK's layout, for LARP_FFX_DIR
                    (default: target/ffx-fg-v2.4.0/stock)
  --check           Fetch nothing: exit 0 if every file is there, else 1
  -h, --help        Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -d|--dest)
      if [[ $# -lt 2 || -z "$2" ]]; then
        printf 'error: %s needs a folder\n' "$1" >&2
        exit 2
      fi
      DEST="$2"
      shift 2
      ;;
    --check)
      CHECK=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'error: unknown option %s\n\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done
# Without trailing slashes ("/" itself kept): the staging folder is made
# beside DEST, as "$DEST.part.*", not inside a DEST that may not exist yet.
while [[ "$DEST" == */ && "$DEST" != / ]]; do
  DEST="${DEST%/}"
done

# The commit, then "<sha256> <path>" for each file: the comment above each
# FILES entry, then the first quoted string after it (rustfmt splits the pair
# over lines).
sdk="$(sed -n 's/^const SDK: &str = "\([0-9a-f]*\)";.*$/\1/p' "$BUILD_RS")"
if [[ ! "$sdk" =~ ^[0-9a-f]{40}$ ]]; then
  printf 'error: %s: no SDK commit\n' "$BUILD_RS" >&2
  exit 1
fi
mapfile -t files < <(awk '
  $1 == "//" && $2 == "sha256:" { sha = $3; next }
  sha != "" && match($0, /"[^"]+"/) { print sha, substr($0, RSTART + 1, RLENGTH - 2); sha = "" }
' "$BUILD_RS")
if [[ "${#files[@]}" -eq 0 ]]; then
  printf 'error: %s: no FILES\n' "$BUILD_RS" >&2
  exit 1
fi
for entry in "${files[@]}"; do
  if [[ ! "$entry" =~ ^[0-9a-f]{64}\ [A-Za-z0-9_][A-Za-z0-9_./-]*$ || "$entry" == *..* ]]; then
    printf 'error: %s: not a FILES entry: %s\n' "$BUILD_RS" "$entry" >&2
    exit 1
  fi
done

if [[ "$CHECK" -eq 1 ]]; then
  for entry in "${files[@]}"; do
    [[ -f "$DEST/${entry#* }" ]] || exit 1
  done
  exit 0
fi

mkdir -p "$(dirname "$DEST")"
STAGING="$(mktemp -d "$DEST.part.XXXXXX")"
trap 'rm -rf "$STAGING"' EXIT

failed=()
for entry in "${files[@]}"; do
  sum="${entry%% *}"
  path="${entry#* }"
  to="$STAGING/$path"
  mkdir -p "$(dirname "$to")"
  url="https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/$sdk/$path"
  if ! curl -fsSL --retry 3 "$url" -o "$to.lf"; then
    printf '%s: download failed\n' "$path" >&2
    failed+=("$path")
    continue
  fi
  if ! printf '%s  %s\n' "$sum" "$to.lf" | sha256sum -c --status; then
    actual="$(sha256sum "$to.lf")"
    printf '%s: SHA-256 %s, expected %s\n' "$path" "${actual%% *}" "$sum" >&2
    failed+=("$path")
    continue
  fi
  # As a Windows checkout of the SDK has them and the patches expect: LF as
  # CRLF. A last line without a newline gets no CR, as in tools/fetch-ffx.ps1.
  if [[ -z "$(tail -c 1 "$to.lf")" ]]; then
    sed -E 's/\r?$/\r/' "$to.lf" > "$to"
  else
    sed -E '$!s/\r?$/\r/' "$to.lf" > "$to"
  fi
  rm -f "$to.lf"
  printf 'ok  %s\n' "$path"
done

if [[ "${#failed[@]}" -gt 0 ]]; then
  printf 'error: %d of %d files did not arrive or did not match, nothing was written: %s\n' \
    "${#failed[@]}" "${#files[@]}" "${failed[*]}" >&2
  exit 1
fi

for entry in "${files[@]}"; do
  path="${entry#* }"
  mkdir -p "$(dirname "$DEST/$path")"
  mv -f "$STAGING/$path" "$DEST/$path"
done
printf '%d files of FidelityFX SDK v2.4.0 (%s) in %s\n' "${#files[@]}" "$sdk" "$DEST"
