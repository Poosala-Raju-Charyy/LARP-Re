"""The play launchers read `game-dir.txt` twice: as the dialog writes it, and as a user
who followed `1-Select-Game-Folder.bat`'s advice to create it by hand would.

`set /p` does not convert, so the text has to be read under a code page that matches how
the file was written. The dialog writes UTF-8 without a mark; Notepad writes the system
ANSI code page. These tests run the shared helper's read block over both encodings and verify all wrappers delegate to it.
"""

import ctypes
import os
import re
import subprocess
import shutil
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
END = "rem end game-dir reader"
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
                self.assertIn('pushd "%~dp0"', text)
                self.assertIn("call _larp-launch.bat", text)
                self.assertNotIn('call "%~dp0_larp-launch.bat"', text)

    def test_helper_internal_variables_do_not_enter_the_game_namespace(self):
        helper = (LAUNCHERS / "_larp-launch.bat").read_text(encoding="utf-8")
        assigned = set(re.findall(r'(?im)^(?:if not defined \w+ )?set "LARP_([^=]+)=', helper))
        allowed = {
            "CONTROLS", "CONTROLS_INI", "DATA_DIR", "DISPLAY_MODE", "GAME_DIR",
            "DLSS_PATH", "DS_TRIGGERS", "FSR_PATH", "KEYBOARD_DRIVING",
            "MOUSE_CAMERA", "NOPAUSE", "PRELOAD_THREADS", "PROMPTS",
            "SHADER_REPLACE", "VEHICLE_AUTO_CENTER",
        }
        self.assertEqual(assigned, allowed)
        self.assertNotIn('set "LARP_CACHE_DIR=', helper)
        self.assertIn('if not defined LARP_DATA_DIR set "LARP_DATA_DIR=', helper)
        self.assertIn('for %%D in (data logs mods)', helper)

    def test_pause_switch_is_explicit_and_delayed_expansion_is_disabled(self):
        files = [LAUNCHERS / "1-Select-Game-Folder.bat"] + [LAUNCHERS / name for name in PLAY] + [
            LAUNCHERS / "_larp-launch.bat",
            LAUNCHERS / "2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat",
            LAUNCHERS / "2b-Optional-Defender-Exclusion-RunAsAdmin.bat",
            LAUNCHERS / "6-Play-Safe-Mode.bat",
        ]
        for path in files:
            with self.subTest(path=path.name):
                text = path.read_text(encoding="utf-8")
                self.assertIn("setlocal DisableDelayedExpansion", text)
                self.assertIn('if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal', text)
                self.assertNotIn("if defined LAUNCH_NOPAUSE", text)

    def test_pause_switch_does_not_execute_environment_contents(self):
        launcher = (LAUNCHERS / "1-Select-Game-Folder.bat").read_text(encoding="utf-8")
        start = launcher.index('set "LAUNCH_PAUSE=pause"')
        end = launcher.index('set "LAUNCH_NOPAUSE="', start)
        switch = launcher[start:end]
        harness = "@echo off\r\nsetlocal DisableDelayedExpansion\r\n" + switch + "echo LAUNCH_PAUSE=%LAUNCH_PAUSE%\r\n"
        with tempfile.TemporaryDirectory() as folder:
            script = Path(folder) / "pause-switch.bat"
            script.write_text(harness, encoding="ascii")
            for value, expected in (("1", "rem"), ("0", "pause"), ('" & echo INJECTED & rem "', "pause")):
                with self.subTest(value=value):
                    env = os.environ.copy()
                    env["LAUNCH_NOPAUSE"] = value
                    env["LARP_NOPAUSE"] = '" & echo LEGACY_INJECTED & rem "'
                    result = subprocess.run(
                        ["cmd", "/d", "/c", str(script)],
                        capture_output=True,
                        text=True,
                        env=env,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn(f"LAUNCH_PAUSE={expected}", result.stdout)
                    self.assertNotIn("INJECTED", result.stdout)


    def test_helper_prints_untrusted_paths_as_data(self):
        helper = (LAUNCHERS / "_larp-launch.bat").read_text(encoding="utf-8")
        self.assertIn('echo( Game:     "!LAUNCH_GAME_DIR!"', helper)
        self.assertIn('echo( Data:     "!LARP_DATA_DIR!"', helper)
        self.assertIn('echo( Cache:    "!LARP_CACHE_DIR!"', helper)
        self.assertNotIn('echo Data:     "%LARP_DATA_DIR%"', helper)

    def test_safe_mode_uses_and_clears_launcher_pause_switch(self):
        text = (LAUNCHERS / "6-Play-Safe-Mode.bat").read_text(encoding="utf-8")
        self.assertIn('if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal', text)
        self.assertLess(text.index('set "LAUNCH_NOPAUSE="'), text.index("powershell.exe"))
        self.assertLess(text.index('set "LARP_NOPAUSE="'), text.index("powershell.exe"))
        self.assertIn("call _larp-launch.bat --load-game-dir", text)

    def test_full_wrapper_preserves_percent_and_ampersand_paths_with_stub_game(self):
        with tempfile.TemporaryDirectory() as folder:
            parent = Path(folder)
            root = parent / "%USERNAME% & launcher"
            root.mkdir()
            game = root / "Game & Dir"
            binary = root / "bin"
            game.mkdir()
            binary.mkdir()
            (game / "game_scarlett_master.exe").write_text("run\r\n", encoding="ascii")
            (root / "--execute").write_text("run\r\n", encoding="ascii")
            (root / "game-dir.txt").write_text(str(game) + "\r\n", encoding="utf-8")
            shutil.copy2(LAUNCHERS / "_larp-launch.bat", root / "_larp-launch.bat")
            shutil.copy2(LAUNCHERS / "3-Play-SeriesS-KBM.bat", root / "3-Play-SeriesS-KBM.bat")
            findstr = Path(os.environ["SystemRoot"]) / "System32" / "findstr.exe"
            shutil.copy2(findstr, binary / "larp.exe")

            harness = parent / "invoke-wrapper.bat"
            harness.write_text(
                '@echo off\r\n'
                'setlocal EnableDelayedExpansion\r\n'
                'pushd "!LAUNCH_DIR!"\r\n'
                'if errorlevel 1 exit /b 14\r\n'
                'call 3-Play-SeriesS-KBM.bat\r\n'
                'set "RC=%ERRORLEVEL%"\r\n'
                'popd\r\n'
                'exit /b %RC%\r\n',
                encoding="ascii",
            )
            env = os.environ.copy()
            env["LAUNCH_DIR"] = str(root)
            env["LAUNCH_NOPAUSE"] = "1"
            env["LARP_NOPAUSE"] = '" & echo LEGACY_INJECTED & rem "'
            env["LARP_GAME_DIR"] = r"C:\Stale Game"
            env["LARP_DATA_DIR"] = r'"C:\Data & echo DATA_INJECTED & folder"'
            env["LARP_CACHE_DIR"] = r'"C:\Cache & echo CACHE_INJECTED & folder"'
            result = subprocess.run(
                ["cmd", "/d", "/c", str(harness)],
                cwd=parent,
                capture_output=True,
                text=True,
                env=env,
            )
            output = result.stdout + result.stderr
            self.assertEqual(result.returncode, 0, output)
            self.assertIn("%USERNAME% & launcher", output)
            self.assertIn("Game & Dir", output)
            self.assertIn("DATA_INJECTED", output)
            self.assertIn("CACHE_INJECTED", output)
            self.assertNotIn("LEGACY_INJECTED", output)
            self.assertFalse(any(line.strip() == "DATA_INJECTED" for line in output.splitlines()))
            self.assertFalse(any(line.strip() == "CACHE_INJECTED" for line in output.splitlines()))
    def test_choice_menus_reject_zero_and_255(self):
        def run_block(block, result):
            with tempfile.TemporaryDirectory() as folder:
                root = Path(folder)

                script = root / "choice-test.bat"
                script.write_text("@echo off\r\n" + block + "\r\n", encoding="ascii")
                env = os.environ.copy()
                env["CHOICE_RESULT"] = str(result)
                return subprocess.run(
                    ["cmd", "/d", "/c", str(script)],
                    cwd=folder,
                    capture_output=True,
                    text=True,
                    env=env,
                )

        nvidia = (LAUNCHERS / "2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat").read_text(encoding="utf-8")
        start = nvidia.index('choice /c 12')
        end = nvidia.index('echo Applying NVIDIA profile', start)
        nvidia_block = nvidia[start:end].replace('choice /c 12 /n /m "Press 1 or 2: "', "cmd /c exit /b %CHOICE_RESULT%")
        for result, expected in ((1, "HEAP=2048"), (2, "HEAP=1024")):
            block = nvidia_block + f'echo HEAP=%HEAP_MB%\r\nexit /b 0'
            run = run_block(block, result)
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            self.assertIn(expected, run.stdout)
        for result in (0, 255):
            run = run_block(nvidia_block + 'echo HEAP=%HEAP_MB%\r\nexit /b 0', result)
            self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
            self.assertNotIn("HEAP=", run.stdout)

        defender = (LAUNCHERS / "2b-Optional-Defender-Exclusion-RunAsAdmin.bat").read_text(encoding="utf-8")
        start = defender.index('choice /c 123')
        marker = chr(10) + ':apply'
        end = defender.index(marker, start) + len(marker)
        defender_block = defender[start:end].replace('choice /c 123 /n /m "Press 1, 2 or 3: "', "cmd /c exit /b %CHOICE_RESULT%")
        for result, expected in ((1, "OP=Add"), (2, "OP=Remove")):
            run = run_block(
                defender_block + '\r\necho OP=%LAUNCH_DEFENDER_OP%\r\nexit /b 0\r\n:choice_invalid\r\nexit /b 1',
                result,
            )
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
            self.assertIn(expected, run.stdout)
        run = run_block(
            defender_block + '\r\necho OP=%LAUNCH_DEFENDER_OP%\r\nexit /b 0\r\n:choice_invalid\r\nexit /b 1',
            3,
        )
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertNotIn("OP=", run.stdout)
        for result in (0, 255):
            run = run_block(
                defender_block + '\r\necho OP=%LAUNCH_DEFENDER_OP%\r\nexit /b 0\r\n:choice_invalid\r\nexit /b 1',
                result,
            )
            self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
            self.assertNotIn("OP=", run.stdout)

    def test_ci_runs_windows_launchers_on_windows_and_stops_on_failure(self):
        workflow = (LAUNCHERS.parents[1] / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        windows_start = workflow.index("  windows-build-test:")
        windows_end = workflow.index("\n  wine-tests:", windows_start)
        windows_job = workflow[windows_start:windows_end]
        hygiene_start = workflow.index("  hygiene:")
        hygiene_end = workflow.index("\n  linux-scripts:", hygiene_start)
        hygiene_job = workflow[hygiene_start:hygiene_end]
        self.assertIn("runs-on: windows-latest", windows_job)
        self.assertIn("actions/setup-python@v5", windows_job)
        self.assertIn("shell: powershell", windows_job)
        self.assertIn("Test Defender exclusion launcher", windows_job)
        self.assertIn("Test launcher crash-log exit preservation", windows_job)
        self.assertIn("Test NVIDIA profile read-back verification", windows_job)
        self.assertIn("Test shared Windows launchers and queue-report contract", windows_job)
        self.assertNotIn("Test Defender exclusion launcher", hygiene_job)
        self.assertNotIn("Test shared Windows launchers", hygiene_job)
        first = windows_job.index("python tools/launchers/test_launchers.py")
        first_check = windows_job.index("if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }", first)
        second = windows_job.index("python tools/queue-report/test_queue_timing.py", first_check)
        second_check = windows_job.index("if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }", second)
        self.assertLess(first, first_check)
        self.assertLess(first_check, second)
        self.assertLess(second, second_check)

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
        self.assertIn("$env:LAUNCH_PIPELINES", text)
        self.assertIn("config --get pipelines", text)
        self.assertIn("catch { continue }", text)
        self.assertIn("-match '[*?]'", text)
        self.assertNotIn("$env:LARP_PIPELINE_CACHE_DIR", text)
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
        self.assertLess(text.index('set "LAUNCH_NOPAUSE="'), text.index("powershell.exe"))
        self.assertLess(text.index('set "LARP_NOPAUSE="'), text.index("powershell.exe"))
        self.assertIn('set "LARP_GAME_DIR=%LAUNCH_GAME_DIR%"', text)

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
