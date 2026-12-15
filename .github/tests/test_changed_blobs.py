#!/usr/bin/env python3
"""Black-box tests for .github/security/check_changed_blobs.py."""

import hashlib
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "security" / "check_changed_blobs.py"


def pe_bytes() -> bytes:
    data = bytearray(0x80)
    data[0:2] = b"MZ"
    data[0x3C:0x40] = (0x40).to_bytes(4, "little")
    data[0x40:0x44] = b"PE\0\0"
    return bytes(data)


class BlobGuardTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self._tmp.name)
        self.git("init", "-q")
        self.git("commit", "--allow-empty", "-q", "-m", "base")
        self.base = self.head()
        # Inside .git so it is never part of the tracked diff.
        self.allowlist = self.repo / ".git" / "allowlist.txt"
        self.allowlist.write_text("", encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def git(self, *args: str) -> str:
        proc = subprocess.run(
            [
                "git",
                "-c", "user.name=Test",
                "-c", "user.email=test@example.com",
                "-c", "commit.gpgsign=false",
                *args,
            ],
            cwd=self.repo,
            check=True,
            capture_output=True,
            text=True,
        )
        return proc.stdout

    def head(self) -> str:
        return self.git("rev-parse", "HEAD").strip()

    def commit(self, files: dict[str, bytes | str], delete: tuple[str, ...] = ()) -> str:
        for rel, content in files.items():
            path = self.repo / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content.encode() if isinstance(content, str) else content)
        for rel in delete:
            (self.repo / rel).unlink()
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")
        return self.head()

    def run_guard(self, head: str, base: str | None = None) -> subprocess.CompletedProcess:
        env = os.environ.copy()
        env["BASE_SHA"] = base or self.base
        env["HEAD_SHA"] = head
        env["BLOB_ALLOWLIST"] = str(self.allowlist)
        return subprocess.run(
            [sys.executable, str(SCRIPT)],
            cwd=self.repo,
            env=env,
            capture_output=True,
            text=True,
        )

    def assert_rejected(self, result: subprocess.CompletedProcess, needle: str) -> None:
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn(needle, output)

    def blob_digest(self, rev: str, rel: str) -> str:
        proc = subprocess.run(
            ["git", "cat-file", "blob", f"{rev}:{rel}"],
            cwd=self.repo,
            check=True,
            capture_output=True,
        )
        return hashlib.sha256(proc.stdout).hexdigest()

    def commit_gitlink(self, rel: str) -> str:
        sha = self.head()
        self.git("update-index", "--add", "--cacheinfo", f"160000,{sha},{rel}")
        self.git("commit", "-q", "-m", "gitlink")
        return self.head()

    def commit_symlink(self, rel: str, target: str) -> str:
        proc = subprocess.run(
            ["git", "hash-object", "-w", "--stdin"],
            cwd=self.repo,
            input=target,
            text=True,
            capture_output=True,
            check=True,
        )
        blob = proc.stdout.strip()
        self.git("update-index", "--add", "--cacheinfo", f"120000,{blob},{rel}")
        self.git("commit", "-q", "-m", "symlink")
        return self.head()

    def test_text_change_passes(self) -> None:
        head = self.commit({"crates/example/src/lib.rs": "pub fn f() {}\n"})
        result = self.run_guard(head)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("no forbidden blobs", result.stdout)

    def test_dll_extension_rejected(self) -> None:
        head = self.commit({"assets/plugin.dll": b"not actually a dll"})
        self.assert_rejected(self.run_guard(head), "forbidden .dll")

    def test_static_library_rejected(self) -> None:
        # The #4646 case: a prebuilt .lib slipped through the old guard.
        head = self.commit({"vendor/opus.lib": b"prebuilt"})
        self.assert_rejected(self.run_guard(head), "forbidden .lib")

    def test_pe_content_with_text_extension_rejected(self) -> None:
        head = self.commit({"docs/notes.txt": pe_bytes()})
        self.assert_rejected(self.run_guard(head), "PE executable")

    def test_mz_prefixed_prose_passes(self) -> None:
        # A text file starting with "MZ" and >= 64 bytes: the bytes at the
        # PE-header offset are prose, not a header location. Only an actual
        # PE signature there rejects it.
        prose = b"MZ is a prefix that ordinary prose can start with. " * 4
        self.assertGreaterEqual(len(prose), 64)
        head = self.commit({"docs/mz.txt": prose})
        result = self.run_guard(head)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_zip_content_rejected(self) -> None:
        head = self.commit({"assets/data.dat": b"PK\x03\x04" + b"\x00" * 32})
        self.assert_rejected(self.run_guard(head), "ZIP archive")

    def test_ar_archive_content_rejected(self) -> None:
        head = self.commit({"vendor/table.bin": b"!<arch>\n" + b"\x00" * 32})
        self.assert_rejected(self.run_guard(head), "ar archive")

    def test_thin_ar_archive_content_rejected(self) -> None:
        head = self.commit({"vendor/thin-table.bin": b"!<thin>\n"})
        self.assert_rejected(self.run_guard(head), "thin ar archive")

    def test_opaque_nul_content_rejected(self) -> None:
        head = self.commit({"assets/unknown.blob": b"\x01\x02\x03\x00\x04"})
        self.assert_rejected(self.run_guard(head), "opaque binary")

    def test_nul_after_prefix_rejected(self) -> None:
        # The signature prefix is 32 KiB; the opaque check must cover the rest.
        head = self.commit({"docs/tail.txt": b"A" * 40960 + b"\x00" + b"tail"})
        self.assert_rejected(self.run_guard(head), "opaque binary")

    def test_zip_after_prefix_rejected(self) -> None:
        head = self.commit({"assets/tail.dat": b"A" * 40960 + b"PK\x03\x04" + b"\x00" * 32})
        self.assert_rejected(self.run_guard(head), "opaque binary")

    def test_bom_then_zip_rejected(self) -> None:
        head = self.commit({"docs/bom.txt": b"\xff\xfe" + b"PK\x03\x04" + b"\x00" * 32})
        self.assert_rejected(self.run_guard(head), "ZIP archive")

    def test_bom_then_thin_ar_archive_rejected(self) -> None:
        head = self.commit({"docs/bom-thin.txt": b"\xff\xfe!<thin>\n"})
        self.assert_rejected(self.run_guard(head), "thin ar archive")

    def test_big_endian_bom_then_thin_ar_archive_rejected(self) -> None:
        head = self.commit({"docs/bom-thin-be.txt": b"\xfe\xff!<thin>\n"})
        self.assert_rejected(self.run_guard(head), "thin ar archive")

    def test_bom_rechecks_every_known_binary_signature(self) -> None:
        signatures = {
            "pe": (pe_bytes(), "PE executable"),
            "elf": (b"\x7fELF" + b"\x00" * 32, "ELF binary"),
            "macho": (b"\xfe\xed\xfa\xcf", "Mach-O binary"),
            "java": (b"\xca\xfe\xba\xbe", "Java class"),
            "ar": (b"!<arch>\n", "ar archive"),
            "thin-ar": (b"!<thin>\n", "thin ar archive"),
            "zip": (b"PK\x03\x04", "ZIP archive"),
            "7z": (b"7z\xbc\xaf\x27\x1c", "7z archive"),
            "rar": (b"Rar!\x1a\x07", "RAR archive"),
            "gzip": (b"\x1f\x8b", "gzip archive"),
            "bzip2": (b"BZh", "bzip2 archive"),
            "xz": (b"\xfd7zXZ\x00", "xz archive"),
            "zstd": (b"\x28\xb5\x2f\xfd", "zstd archive"),
            "cab": (b"MSCF", "CAB archive"),
            "ole": (b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1", "OLE/CFB"),
            "wasm": (b"\x00asm", "WebAssembly"),
            "iso": (b"\x00" * 0x8001 + b"CD001" + b"\x00" * 10, "ISO 9660"),
        }
        boms = (
            ("utf16-le", b"\xff\xfe"),
            ("utf16-be", b"\xfe\xff"),
            ("utf32-le", b"\xff\xfe\x00\x00"),
            ("utf32-be", b"\x00\x00\xfe\xff"),
        )
        files = {}
        for bom_name, bom in boms:
            for name, (signature, _kind) in signatures.items():
                files[f"docs/{bom_name}-{name}.txt"] = bom + signature

        head = self.commit(files)
        result = self.run_guard(head)
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        for kind in {kind for _signature, kind in signatures.values()}:
            with self.subTest(kind=kind):
                self.assertIn(kind, output)

    def test_bom_then_pe_rejected(self) -> None:
        head = self.commit({"docs/bom-pe.txt": b"\xff\xfe" + pe_bytes()})
        self.assert_rejected(self.run_guard(head), "PE executable")

    def test_empty_file_passes(self) -> None:
        head = self.commit({"docs/empty.txt": b""})
        result = self.run_guard(head)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_iso_signature_rejected(self) -> None:
        data = b"\x00" * 0x8001 + b"CD001" + b"\x00" * 10
        head = self.commit({"docs/disc.txt": data})
        self.assert_rejected(self.run_guard(head), "ISO 9660 image")

    def test_gitlink_rejected(self) -> None:
        head = self.commit_gitlink("vendor/sub")
        self.assert_rejected(self.run_guard(head), "submodule or gitlink")

    def test_symlink_rejected(self) -> None:
        head = self.commit_symlink("docs/link.txt", "target")
        self.assert_rejected(self.run_guard(head), "symlink requires explicit review")

    def test_allowlisted_executable_rejected(self) -> None:
        head = self.commit({"vendor/opus.lib": b"prebuilt"})
        digest = self.blob_digest(head, "vendor/opus.lib")
        self.allowlist.write_text(f"{digest}  vendor/opus.lib\n", encoding="utf-8")
        self.assert_rejected(self.run_guard(head), "forbidden .lib")

    def test_large_blob_requires_allowlist(self) -> None:
        head = self.commit({"docs/large.txt": b"A" * (8 * 1024 * 1024 + 1)})
        self.assert_rejected(self.run_guard(head), "scan limit")

    def test_deleted_binary_passes(self) -> None:
        self.base = self.commit({"old.dll": pe_bytes()})
        head = self.commit({}, delete=("old.dll",))
        result = self.run_guard(head)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_rename_to_text_extension_rejected(self) -> None:
        self.base = self.commit({"bin/tool.exe": pe_bytes()})
        (self.repo / "bin" / "tool.exe").rename(self.repo / "bin" / "tool.txt")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "rename")
        self.assert_rejected(self.run_guard(self.head()), "PE executable")

    def test_allowlisted_digest_passes(self) -> None:
        head = self.commit({"assets/table.dat": b"\x00\x01\x02"})
        digest = self.blob_digest(head, "assets/table.dat")
        self.allowlist.write_text(f"{digest}  assets/table.dat\n", encoding="utf-8")
        result = self.run_guard(head)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("allowed by digest: assets/table.dat", result.stdout)

    def test_allowlisted_path_with_wrong_digest_rejected(self) -> None:
        head = self.commit({"assets/table.dat": b"\x00\x01\x02"})
        digest = "0" * 64
        self.allowlist.write_text(f"{digest}  assets/table.dat\n", encoding="utf-8")
        self.assert_rejected(self.run_guard(head), "allowlisted path changed")

    def test_missing_revisions_fail(self) -> None:
        env = os.environ.copy()
        env.pop("BASE_SHA", None)
        env.pop("HEAD_SHA", None)
        result = subprocess.run(
            [sys.executable, str(SCRIPT)],
            cwd=self.repo,
            env=env,
            capture_output=True,
            text=True,
        )
        self.assert_rejected(result, "BASE_SHA and HEAD_SHA are required")


if __name__ == "__main__":
    unittest.main()
