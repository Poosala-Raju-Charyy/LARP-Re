#!/usr/bin/env bash
# Tests linux/fetch-ffx.sh in a stand-in checkout whose build.rs lists fixture
# files, against a stand-in `curl` that serves them from a folder. Needs no
# network.
#
#   ./linux/tests/fetch-ffx.sh
#
# No `set -e`: a failed assertion must not stop the ones after it.
set -uo pipefail

TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
LINUX_DIR="$TESTS_DIR/.."

WORK="$(cd "$(mktemp -d)" && pwd -P)"
trap 'rm -rf "$WORK"' EXIT

FAILED=0

fail() {
  printf 'FAIL: %s\n' "$1" >&2
  FAILED=1
}

assert_eq() {
  local what="$1" expected="$2" actual="$3"
  if [[ "$expected" == "$actual" ]]; then
    printf 'ok: %s\n' "$what"
  else
    fail "$what"
    printf '  expected: %s\n  actual:   %s\n' "$expected" "$actual" >&2
  fi
}

# The bytes of file $1, as printf escapes, so CR and a missing last newline show.
bytes() {
  od -An -c "$1" 2>/dev/null | tr -s ' \n' ' ' | sed 's/^ //; s/ $//'
}

# A stand-in for `curl -fsSL --retry 3 <url> -o <file>`: serves
# $UPSTREAM/<commit>/<path> for .../FidelityFX-SDK/<commit>/<path>, records
# the URL, and fails as `curl -f` does when there is no such file.
mkdir -p "$WORK/bin"
cat > "$WORK/bin/curl" <<'EOF'
#!/usr/bin/env bash
url="" out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) [[ "$1" == --retry ]] && shift; shift ;;
    *) url="$1"; shift ;;
  esac
done
printf '%s\n' "$url" >> "$CURL_LOG"
from="$UPSTREAM/${url#https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/}"
[[ "$url" == https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/* && -f "$from" ]] || exit 22
cp "$from" "$out"
EOF
chmod +x "$WORK/bin/curl"

SDK=0123456789abcdef0123456789abcdef01234567
A=Kits/FidelityFX/api/internal/gpu/a.h
B=Kits/FidelityFX/framegeneration/fsr3/internal/shaders/b.hlsl
C=Kits/c.h

# Upstream's bytes: LF; lines already CRLF; one file without a last newline.
UPSTREAM="$WORK/upstream"
mkdir -p "$UPSTREAM/$SDK/$(dirname "$A")" "$UPSTREAM/$SDK/$(dirname "$B")"
printf 'one\ntwo\n' > "$UPSTREAM/$SDK/$A"
printf 'one\r\ntwo\n\nlast' > "$UPSTREAM/$SDK/$B"
printf 'x\r\ny\n' > "$UPSTREAM/$SDK/$C"
sha() { sha256sum "$UPSTREAM/$SDK/$1" | cut -d' ' -f1; }

# A checkout: the scripts, and a build.rs in build.rs's layout (rustfmt splits
# a pair over lines) with one pair on a single line, and quoted strings around
# FILES that are not entries.
new_checkout() {
  local repo="$WORK/$1"
  mkdir -p "$repo/linux" "$repo/crates/larp-gpu"
  cp "$LINUX_DIR/fetch-ffx.sh" "$LINUX_DIR/common.sh" "$repo/linux/"
  cat > "$repo/crates/larp-gpu/build.rs" <<EOF
/// FidelityFX SDK v2.4.0, the commit the passes are built from.
const SDK: &str = "$SDK";

const DECOY: &str = "Kits/decoy.h";

const FILES: [(&str, &str); 3] = [
    // sha256: $(sha "$A")
    (
        "$A",
        "5f57281bc64747b52dbfd20b80b2f9a55b87a9b9b009aece3f435060ef5eb294",
    ),
    // sha256: $(sha "$B")
    ("$B", "294589cbe3bcca068060616093573cb8e9c349df11f710b11482f4bd66e32535"),
    // sha256: $(sha "$C")
    (
        "$C",
        "56a0c89dabaf89047925b29f17eb1e616ef60a54cd4658f5fdae35d6ea8ca88c",
    ),
];

const PATCHES: &[&str] = &["fsr3-edge-fade", "fsr3-car-disocclusion"];
EOF
  printf '%s\n' "$repo"
}

# Runs the checkout $1's fetch-ffx.sh with the arguments that follow; prints
# its exit status. Its output goes to $WORK/out, the URLs asked for to $WORK/urls.
fetch() {
  local repo="$1"
  shift
  : > "$WORK/urls"
  PATH="$WORK/bin:$PATH" CURL_LOG="$WORK/urls" UPSTREAM="$UPSTREAM" \
    bash "$repo/linux/fetch-ffx.sh" "$@" > "$WORK/out" 2>&1
  printf '%s\n' "$?"
}

# Every file under $1, in byte order.
listing() {
  (cd "$1" 2>/dev/null && find . -type f | LC_ALL=C sort | tr '\n' ' ' | sed 's/ $//')
}

STOCK_FILES="./$A ./$B ./$C"

# Fetched into stock, CRLF, at the SDK's paths.
REPO="$(new_checkout repo)"
STOCK="$REPO/target/ffx-fg-v2.4.0/stock"
assert_eq "before: --check says missing" "1" "$(fetch "$REPO" --check)"
assert_eq "fetch: exits 0" "0" "$(fetch "$REPO")"
assert_eq "fetch: asks for each file at the commit, in order" \
  "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/$SDK/$A|https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/$SDK/$B|https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/$SDK/$C" \
  "$(tr '\n' '|' < "$WORK/urls" | sed 's/|$//')"
assert_eq "fetch: the files, and nothing else, are in stock" "$STOCK_FILES" "$(listing "$STOCK")"
printf 'one\r\ntwo\r\n' > "$WORK/expected-a"
printf 'one\r\ntwo\r\n\r\nlast' > "$WORK/expected-b"
printf 'x\r\ny\r\n' > "$WORK/expected-c"
assert_eq "fetch: LF becomes CRLF" "$(bytes "$WORK/expected-a")" "$(bytes "$STOCK/$A")"
assert_eq "fetch: CRLF stays CRLF; no CR without a newline" \
  "$(bytes "$WORK/expected-b")" "$(bytes "$STOCK/$B")"
assert_eq "fetch: CRLF stays CRLF before a last newline" "$(bytes "$WORK/expected-c")" "$(bytes "$STOCK/$C")"
assert_eq "fetch: nothing temporary is left" "stock" \
  "$(cd "$REPO/target/ffx-fg-v2.4.0" && ls)"
assert_eq "after: --check says present" "0" "$(fetch "$REPO" --check)"

# --dest: the same files, in that folder.
REPO="$(new_checkout repo-dest)"
assert_eq "--dest: exits 0" "0" "$(fetch "$REPO" --dest "$WORK/ffx dir")"
assert_eq "--dest: the files are in that folder" "$STOCK_FILES" "$(listing "$WORK/ffx dir")"
assert_eq "--dest: nothing in stock" "" "$(listing "$REPO/target/ffx-fg-v2.4.0/stock")"
assert_eq "--dest: --check reads that folder" "0" "$(fetch "$REPO" --check -d "$WORK/ffx dir")"

# --dest with a trailing slash, to a folder that does not exist yet.
REPO="$(new_checkout repo-dest-slash)"
assert_eq "--dest with a trailing slash: exits 0" "0" "$(fetch "$REPO" --dest "$WORK/new dir/")"
assert_eq "--dest with a trailing slash: the files are in that folder" "$STOCK_FILES" "$(listing "$WORK/new dir")"
assert_eq "--dest with a trailing slash: nothing temporary is left" "new dir" \
  "$(cd "$WORK" && ls -d new\ dir*)"

# A file whose SHA-256 differs: nothing is written, and the file is named.
REPO="$(new_checkout repo-sha)"
cp -r "$UPSTREAM" "$WORK/upstream-good"
printf 'two\n' >> "$UPSTREAM/$SDK/$B"
assert_eq "SHA-256 differs: exits non-zero" "1" "$(fetch "$REPO")"
assert_eq "SHA-256 differs: no file is written" "" "$(listing "$REPO/target/ffx-fg-v2.4.0")"
assert_eq "SHA-256 differs: the file is named" "yes" \
  "$(grep -q "^$B: SHA-256 [0-9a-f]\{64\}, expected $(sha256sum "$WORK/upstream-good/$SDK/$B" | cut -d' ' -f1)\$" "$WORK/out" && echo yes || echo no)"

# A file that cannot be downloaded (offline): nothing is written.
rm -rf "$UPSTREAM"
mv "$WORK/upstream-good" "$UPSTREAM"
REPO="$(new_checkout repo-offline)"
rm "$UPSTREAM/$SDK/$A"
assert_eq "download fails: exits non-zero" "1" "$(fetch "$REPO")"
assert_eq "download fails: no file is written" "" "$(listing "$REPO/target/ffx-fg-v2.4.0")"
assert_eq "download fails: the file is named" "yes" \
  "$(grep -q "^error: 1 of 3 files .*: $A\$" "$WORK/out" && echo yes || echo no)"
printf 'one\ntwo\n' > "$UPSTREAM/$SDK/$A"

# The real build.rs: every FILES entry is read, at its commit (a change of
# build.rs's layout that the script no longer reads fails here).
REPO="$(new_checkout repo-real)"
cp "$LINUX_DIR/../crates/larp-gpu/build.rs" "$REPO/crates/larp-gpu/build.rs"
REAL_SDK="$(grep -o '^const SDK: &str = "[0-9a-f]*"' "$REPO/crates/larp-gpu/build.rs" | cut -d'"' -f2)"
REAL_COUNT="$(grep -c '^ *// sha256: [0-9a-f]\{64\}$' "$REPO/crates/larp-gpu/build.rs")"
REAL_PATHS="$(grep -o '^ *"Kits/[^"]*",$' "$REPO/crates/larp-gpu/build.rs" | tr -d '", ' | tr '\n' '|')"
assert_eq "real build.rs: it lists files" "yes" "$([[ "$REAL_COUNT" -gt 0 ]] && echo yes || echo no)"
fetch "$REPO" > /dev/null
assert_eq "real build.rs: each file is asked for at the SDK commit" \
  "$REAL_PATHS" \
  "$(sed "s|^https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/$REAL_SDK/||" "$WORK/urls" | tr '\n' '|')"
assert_eq "real build.rs: as many as it has SHA-256 lines" "$REAL_COUNT" "$(wc -l < "$WORK/urls" | tr -d ' ')"

if [[ "$FAILED" -ne 0 ]]; then
  printf '\nfetch-ffx: FAILED\n' >&2
  exit 1
fi
printf '\nfetch-ffx: all passed\n'
