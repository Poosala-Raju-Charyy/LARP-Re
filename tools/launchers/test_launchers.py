"""The play launchers read `game-dir.txt` twice: as the dialog writes it, and as a user
who followed `1-Select-Game-Folder.bat`'s advice to create it by hand would.

`set /p` does not convert, so the text has to be read under a code page that matches how
the file was written. The dialog writes UTF-8 without a mark; Notepad writes the system
ANSI code page. These tests run the shared helper's read block over both encodings and verify all wrappers delegate to it.
"""

import ctypes
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

LAUNCHERS = Path(__file__).resolve().parents[2] / "docs" / "launchers"
PLAY = [
    "3-Play-SeriesS-KBM.bat",
    "3-Play-SeriesX-KBM.bat",
    "4-Play-SeriesS-Gamepad-Xbox.bat",
    "4-Play-SeriesX-Gamepad-Xbox.bat",
    "5-Play-SeriesS-Gamepad-PS.bat",
    "5-Play-SeriesX-Gamepad-PS.bat",
]
START = "rem game-dir.txt is UTF-8"
END = 'if not exist "%LAUNCH_GAME_EXE%" goto :fail11'
GAME = "game_scarlett_master.exe"
# A space and a letter outside ASCII. The dialog fixture keeps this name:
# UTF-8 encodes it on every host. The hand-written fixture picks its own
# letter (see CANDIDATES), because no one letter exists in every ANSI code
# page (\u00e9 is absent from CP932, CP949, CP950, CP874 and CP1251).
FOLDER = "game dir \u00e9"
CANDIDATES = "\u00e9\u00fc\u00df\u00f8\u03b1\u044f\u0e01\u05d0"


def read_block(launcher):
    """The shared helper's own lines that turn game-dir.txt into LAUNCH_GAME_EXE."""
    lines = launcher.read_text(encoding="utf-8").splitlines()
    start = next(i for i, line in enumerate(lines) if line.startswith(START))
    end = next(i for i, line in enumerate(lines) if line.strip() == END)
    return "\r\n".join(lines[start:end])


def system_ansi():
    return ctypes.windll.kernel32.GetACP()


def _encodes(letter, acp):
    try:
        letter.encode("cp%d" % acp)
    except UnicodeEncodeError:
        return False
    return True


def resolves(block, root, data):
    """Write `data` as game-dir.txt and run `block` against it: does the game exe resolve?"""
    (root / "game-dir.txt").write_bytes(data)
    script = root / "read.bat"
    script.write_text(
        "@echo off\r\nsetlocal\r\n"
        'set "LAUNCH_ROOT=%~1"\r\n'
        'if "%LAUNCH_ROOT:~-1%"=="\\" set "LAUNCH_ROOT=%LAUNCH_ROOT:~0,-1%"\r\n'
        + block
        + '\r\nif exist "%LAUNCH_GAME_EXE%" exit /b 0\r\nexit /b 1\r\n',
        encoding="utf-8",
    )
    done = subprocess.run(
        ["cmd", "/c", str(script), str(root)], capture_output=True, text=True
    )
    return done.returncode == 0


class GameDirEncoding(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if sys.platform != "win32":
            raise unittest.SkipTest("the launchers are batch files")
        cls.tmp = tempfile.TemporaryDirectory()
        cls.root = Path(cls.tmp.name)
        (cls.root / FOLDER).mkdir()
        (cls.root / FOLDER / GAME).write_bytes(b"")

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def test_every_play_wrapper_delegates_to_the_shared_helper(self):
        for name in PLAY:
            with self.subTest(launcher=name):
                text = (LAUNCHERS / name).read_text(encoding="utf-8")
                self.assertIn('call "%~dp0_larp-launch.bat"', text)

    def test_helper_internal_variables_do_not_enter_the_game_namespace(self):
        helper = (LAUNCHERS / "_larp-launch.bat").read_text(encoding="utf-8")
        assigned = set(re.findall(r'(?im)^set "LARP_([^=]+)=', helper))
        allowed = {
            "CACHE_DIR", "CONTROLS", "CONTROLS_INI", "DATA_DIR", "DISPLAY_MODE",
            "DLSS_PATH", "DS_TRIGGERS", "FSR_PATH", "KEYBOARD_DRIVING",
            "MOUSE_CAMERA", "NOPAUSE", "PRELOAD_THREADS", "PROMPTS",
            "SHADER_REPLACE", "VEHICLE_AUTO_CENTER",
        }
        self.assertEqual(assigned, allowed)

    def test_pause_switch_is_explicit_and_delayed_expansion_is_disabled(self):
        files = [LAUNCHERS / "1-Select-Game-Folder.bat"] + [LAUNCHERS / name for name in PLAY] + [
            LAUNCHERS / "_larp-launch.bat",
            LAUNCHERS / "2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat",
            LAUNCHERS / "2b-Optional-Defender-Exclusion-RunAsAdmin.bat",
        ]
        for path in files:
            with self.subTest(path=path.name):
                text = path.read_text(encoding="utf-8")
                self.assertIn("setlocal DisableDelayedExpansion", text)
                self.assertIn('if /i "%LARP_NOPAUSE%"=="1" set "LAUNCH_PAUSE=rem"', text)
                self.assertNotIn("if defined LARP_NOPAUSE", text)

    def test_nvidia_profile_verification_checks_command_and_readback(self):
        text = (LAUNCHERS / "2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat").read_text(encoding="utf-8")
        command_check = text.index('if not "%VERIFY_RC%"=="0" goto :verify_command_failed')
        profile_check = text.index('findstr /i /l /c:"Larp (shader heap)"')
        heap_check = text.index('findstr /i /l /c:"shader heap %HEAP_MB% MiB"')
        mismatch_check = text.index('if errorlevel 1 goto :verify_mismatch', heap_check)
        success = text.index("Done! The profile and %HEAP_MB% MiB shader heap were read back successfully.")
        self.assertLess(command_check, profile_check)
        self.assertLess(profile_check, heap_check)
        self.assertLess(heap_check, mismatch_check)
        self.assertLess(mismatch_check, success)

    def test_defender_path_is_environment_only_and_read_back(self):
        text = (LAUNCHERS / "2b-Optional-Defender-Exclusion-RunAsAdmin.bat").read_text(encoding="utf-8")
        self.assertIn("$env:LARP_PIPELINE_CACHE_DIR", text)
        self.assertNotIn("%LARP_PIPELINE_CACHE_DIR%", text)
        self.assertIn("Get-MpPreference -ErrorAction Stop", text)
        self.assertIn("Defender did not retain the requested exclusion", text)
        self.assertIn("Defender still reports the removed exclusion", text)

    def test_helper_preserves_crash_logs_and_caps_regular_log_files(self):
        text = (LAUNCHERS / "_larp-launch.bat").read_text(encoding="utf-8")
        self.assertIn("Get-ChildItem -LiteralPath $dir -File -Filter", text)
        self.assertIn("Select-Object -Skip 29", text)
        self.assertIn('"%LAUNCH_ROOT%\\bin\\larp.exe" zip-logs', text)
        self.assertIn("original exit code is preserved", text)
        self.assertLess(text.index('set "LARP_NOPAUSE="'), text.index("powershell.exe"))

    def test_shared_helper_reads_the_dialog_file(self):
        data = (str(self.root / FOLDER) + "\r\n").encode("utf-8")
        self.assertTrue(resolves(read_block(LAUNCHERS / "_larp-launch.bat"), self.root, data))

    def test_shared_helper_reads_a_hand_written_file(self):
        acp = system_ansi()
        if acp == 65001:
            # The hand-written bytes are then the dialog bytes, so this case
            # would pass on the first read alone; the dialog test above is
            # the one that covers UTF-8 hosts.
            raise unittest.SkipTest("ACP is UTF-8: legacy bytes are the dialog bytes")
        letter = next((c for c in CANDIDATES if _encodes(c, acp)), None)
        if letter is None:
            raise unittest.SkipTest("no candidate letter encodes in the system ANSI code page")
        folder = self.root / ("game dir " + letter)
        folder.mkdir(exist_ok=True)
        (folder / GAME).write_bytes(b"")
        text = str(folder) + "\r\n"
        data = text.encode("cp%d" % acp)
        self.assertTrue(resolves(read_block(LAUNCHERS / "_larp-launch.bat"), self.root, data))


if __name__ == "__main__":
    unittest.main()
