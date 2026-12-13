#!/usr/bin/env python3
"""Reject executable, library, archive and otherwise opaque blobs in a change.

The guard reads BASE_SHA and HEAD_SHA from the environment, lists the paths that
were added, copied, modified or type-changed between the merge base and HEAD,
and inspects each path's *Git blob* (never the working tree, which on a pull
request is a synthetic merge commit). A path is rejected when:

  * its extension is executable/object/archive-like, or
  * its leading bytes match a known executable/archive signature, or
  * it is a Git LFS pointer, or
  * it contains NUL bytes anywhere in the blob (i.e. it is opaque). A real
    UTF-16 file must be allowlisted by digest; a BOM does not exempt it.

A data file can be permitted by adding its SHA-256 and path to
.github/security/allowed_blobs.txt (or the file named by BLOB_ALLOWLIST).
A path in the allowlist is accepted only when the digest matches, so a later
edit to that file is caught instead of silently trusted. Executable, library
and archive extensions cannot be allowlisted; the allowlist is only for opaque
data files that a build genuinely needs.

This is a tripwire, not a malware scanner. It cannot prove a text change is
benign; it only makes "binary with a harmless extension" and "prebuilt archive
in a PR" fail loudly.
"""

from __future__ import annotations

import hashlib
import os
import subprocess
import sys
from pathlib import Path

# Extensions that are executable, object code, installers, or archives. The
# check is case-insensitive and uses the end of the path, so ".tar.gz" is
# covered by ".gz". Keep this list in sync with the tests.
FORBIDDEN_SUFFIXES = (
    ".exe", ".dll", ".pdb", ".so", ".dylib", ".sys", ".scr", ".msi", ".cab",
    ".hta", ".vbs", ".com", ".pif", ".lnk", ".jar", ".zip", ".7z", ".rar",
    ".tar", ".gz", ".tgz", ".bz2", ".xz", ".zst", ".iso", ".xvd", ".img",
    ".vhd", ".vhdx", ".lib", ".a", ".o", ".obj", ".class", ".pyc", ".pyo",
    ".whl", ".nupkg", ".deb", ".rpm", ".apk", ".dmg", ".msix", ".appx",
    ".wasm",
)

LFS_POINTER = b"version https://git-lfs.github.com/spec/v1"
# Read the complete blob up to this bound. The largest tracked text shader is
# about 3 MiB, so a 1 MiB cap would reject legitimate edits; above this bound
# the changed path must be allowlisted by digest.
MAX_SCAN_BYTES = 8 * 1024 * 1024


def run_git(args: list[str], *, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["git", *args],
        check=check,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def resolve_commit(ref: str) -> str:
    """Resolve a revision to a full commit id, rejecting option-looking input."""
    if not ref or ref.startswith("-"):
        raise SystemExit(f"invalid revision: {ref!r}")
    proc = run_git(["rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}"], check=False)
    if proc.returncode != 0:
        raise SystemExit(
            f"cannot resolve {ref!r}: {proc.stderr.decode('utf-8', 'replace').strip()}"
        )
    return proc.stdout.decode("ascii").strip()


def merge_base(base: str, head: str) -> str:
    proc = run_git(["merge-base", base, head], check=False)
    if proc.returncode != 0:
        # Falling back to `base` would silently compare two unrelated trees.
        raise SystemExit(f"cannot find a merge base between {base} and {head}")
    return proc.stdout.decode("ascii").strip()


def changed_paths(base: str, head: str) -> list[str]:
    # --no-renames turns a rename into an add+delete pair so the new path is
    # inspected; deleted paths are intentionally ignored.
    proc = run_git(
        [
            "-c", "core.quotepath=false",
            "diff", "--name-only", "-z", "--no-renames",
            "--diff-filter=ACMT", base, head, "--",
        ]
    )
    return [p for p in proc.stdout.decode("utf-8", "surrogateescape").split("\0") if p]


def object_mode(rev: str, path: str) -> str | None:
    """Return the Git tree mode for rev:path, or None when it is not present."""
    proc = run_git(["ls-tree", "-z", rev, "--", path], check=False)
    if proc.returncode != 0 or not proc.stdout:
        return None
    entry = proc.stdout.split(b"\0", 1)[0]
    meta = entry.split(b"\t", 1)[0].split()
    if len(meta) < 2:
        return None
    return meta[0].decode("ascii")


def object_size(rev: str, path: str) -> int | None:
    proc = run_git(["cat-file", "-s", f"{rev}:{path}"], check=False)
    if proc.returncode != 0:
        return None
    try:
        return int(proc.stdout.strip())
    except ValueError:
        return None


def read_blob(rev: str, path: str) -> bytes | None:
    proc = run_git(["cat-file", "blob", f"{rev}:{path}"], check=False)
    if proc.returncode != 0:
        return None
    return proc.stdout


def sha256_blob(rev: str, path: str) -> str | None:
    """Hash a blob without assuming it fits in memory."""
    proc = subprocess.Popen(
        ["git", "cat-file", "blob", f"{rev}:{path}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    digest = hashlib.sha256()
    try:
        while True:
            chunk = proc.stdout.read(1024 * 1024) if proc.stdout else b""
            if not chunk:
                break
            digest.update(chunk)
    finally:
        if proc.stdout is not None:
            proc.stdout.close()
        proc.wait()
    if proc.returncode != 0:
        return None
    return digest.hexdigest()


def forbidden_suffix(path: str) -> str | None:
    low = path.lower()
    for suffix in FORBIDDEN_SUFFIXES:
        if low.endswith(suffix):
            return suffix
    return None


def _classify_at(data: bytes) -> str | None:
    """Return a kind for a known signature at the start of ``data``."""
    if data.startswith(b"MZ"):
        # Require a PE header so a text file that happens to start with "MZ"
        # (e.g. "MZ is a prefix...") is not rejected.
        if len(data) >= 0x40:
            e_lfanew = int.from_bytes(data[0x3C:0x40], "little")
            if data[e_lfanew:e_lfanew + 4] == b"PE\0\0":
                return "PE executable/DLL"
            # No PE signature at the claimed header offset: ordinary prose
            # starting with "MZ" is not an executable (its bytes at 0x3c are
            # text, and a beyond-blob offset proves nothing).
    if data.startswith(b"\x7fELF"):
        return "ELF binary"
    if data[:4] in (
        b"\xfe\xed\xfa\xce", b"\xce\xfa\xed\xfe",
        b"\xfe\xed\xfa\xcf", b"\xcf\xfa\xed\xfe",
    ):
        return "Mach-O binary"
    if data.startswith(b"\xca\xfe\xba\xbe"):
        return "Java class or Mach-O universal binary"
    if data.startswith(b"!<arch>\n"):
        return "ar archive (static library)"
    if data.startswith(b"!<thin>\n"):
        return "thin ar archive (static library)"
    if data.startswith((b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08")):
        return "ZIP archive"
    if data.startswith(b"7z\xbc\xaf\x27\x1c"):
        return "7z archive"
    if data.startswith(b"Rar!\x1a\x07"):
        return "RAR archive"
    if data.startswith(b"\x1f\x8b"):
        return "gzip archive"
    if data.startswith(b"BZh"):
        return "bzip2 archive"
    if data.startswith(b"\xfd7zXZ\x00"):
        return "xz archive"
    if data.startswith(b"\x28\xb5\x2f\xfd"):
        return "zstd archive"
    if data.startswith(b"MSCF"):
        return "CAB archive"
    if data.startswith(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"):
        return "OLE/CFB compound file"
    if data.startswith(b"\x00asm"):
        return "WebAssembly module"
    if data[0x8001:0x8006] == b"CD001":
        return "ISO 9660 image"
    return None


def classify(data: bytes) -> str | None:
    """Check the blob start and, after a UTF-16 BOM, the bytes that follow it."""
    kind = _classify_at(data)
    if kind:
        return kind
    # Check UTF-32 before UTF-16: the UTF-32 LE BOM starts with the
    # complete UTF-16 LE BOM, so stripping only two bytes misses signatures.
    if data.startswith((b"\xff\xfe\x00\x00", b"\x00\x00\xfe\xff")):
        return _classify_at(data[4:])
    if data.startswith((b"\xff\xfe", b"\xfe\xff")):
        return _classify_at(data[2:])
    return None


def load_allowlist(path: Path) -> dict[str, set[str]]:
    allowed: dict[str, set[str]] = {}
    if not path.exists():
        return allowed
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2 or len(parts[0]) != 64:
            print(annotation("warning", str(path), "ignoring malformed allowlist line"))
            continue
        digest, rel = parts
        try:
            int(digest, 16)
        except ValueError:
            print(annotation("warning", str(path), "ignoring non-hex allowlist digest"))
            continue
        allowed.setdefault(rel.strip(), set()).add(digest.lower())
    return allowed


def _escape(value: str, *, property_value: bool = False) -> str:
    value = value.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    if property_value:
        value = value.replace(":", "%3A").replace(",", "%2C")
    return value


def annotation(level: str, path: str, message: str) -> str:
    return f"::{level} file={_escape(path, property_value=True)}::{_escape(message)}"


def describe(path: str, data: bytes) -> str | None:
    suffix = forbidden_suffix(path)
    if suffix:
        return f"forbidden {suffix} file"
    if data.startswith(LFS_POINTER):
        return "Git LFS pointer (content is not in the repository)"
    kind = classify(data)
    if kind:
        return f"{kind} content"
    if b"\x00" in data:
        return "opaque binary content (NUL bytes)"
    return None


def main() -> int:
    base_env = os.environ.get("BASE_SHA", "").strip()
    head_env = os.environ.get("HEAD_SHA", "").strip()
    if not base_env or not head_env:
        print("::error::BASE_SHA and HEAD_SHA are required")
        return 1

    base = resolve_commit(base_env)
    head = resolve_commit(head_env)
    paths = changed_paths(merge_base(base, head), head)

    default_allowlist = Path(__file__).resolve().parent / "allowed_blobs.txt"
    allowlist = load_allowlist(Path(os.environ.get("BLOB_ALLOWLIST", default_allowlist)))

    errors: list[str] = []
    permitted: list[str] = []

    for path in paths:
        # An allowlisted executable, library or archive is still rejected: the
        # exception is for opaque data, not for shipping code.
        suffix = forbidden_suffix(path)
        if suffix:
            errors.append(annotation("error", path, f"forbidden {suffix} file"))
            continue

        mode = object_mode(head, path)
        if mode is None:
            errors.append(annotation("error", path, "changed path is not present in the reviewed tree"))
            continue
        if mode == "120000":
            errors.append(annotation("error", path, "symlink requires explicit review"))
            continue
        if mode == "160000":
            errors.append(annotation("error", path, "submodule or gitlink requires explicit review"))
            continue
        if mode not in ("100644", "100755"):
            errors.append(annotation("error", path, f"unexpected Git mode {mode}"))
            continue

        hashes = allowlist.get(path)
        if hashes:
            digest = sha256_blob(head, path)
            if digest is None:
                errors.append(annotation("error", path, "allowlisted path could not be read"))
                continue
            if digest in hashes:
                permitted.append(path)
                continue
            errors.append(
                annotation(
                    "error",
                    path,
                    f"allowlisted path changed (sha256 {digest}); update the allowlist after review",
                )
            )
            continue

        size = object_size(head, path)
        if size is None:
            errors.append(annotation("error", path, "changed path is not a readable blob"))
            continue
        if size > MAX_SCAN_BYTES:
            errors.append(
                annotation(
                    "error",
                    path,
                    f"blob is {size} bytes, over the {MAX_SCAN_BYTES}-byte scan limit; "
                    "add a reviewed path + sha256 exception for opaque data",
                )
            )
            continue

        data = read_blob(head, path)
        if data is None:
            errors.append(annotation("error", path, "changed path could not be read"))
            continue

        reason = describe(path, data)
        if reason:
            errors.append(annotation("error", path, reason))

    for path in permitted:
        print(f"allowed by digest: {path}")

    if errors:
        print("Committed binaries, libraries, archives and opaque blobs are not allowed in this repository.")
        print("If a data file is genuinely required, add its path and SHA-256 to .github/security/allowed_blobs.txt")
        print("with the source, license and regeneration instructions in the pull request.")
        for error in errors:
            print(error)
        return 1

    print(f"Checked {len(paths)} changed path(s); no forbidden blobs found.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
