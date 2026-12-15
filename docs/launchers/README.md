# Windows Launcher Templates (KB+M, Xbox, PlayStation)

Ready-to-use, pure-ASCII `.bat` launchers for the root of a LarpCity `Larp\` runtime folder (next to `bin\`, `controls.ini`, and `data\`).

Each launcher pairs the right input mode (`LARP_CONTROLS`) with matching on-screen button prompts (`LARP_PROMPTS`) and writes timestamped logs under `logs\`. When a game run exits non-zero, the play helper calls `larp.exe zip-logs` and prints the archive path for a report. The console window of each play launcher is titled `LarpCity - Series S/X (...)`; folder, file and game-facing `LARP_*` variable names are unchanged.

## Quick Usage

Copy **all** the `.bat` files from this folder (including `_larp-launch.bat`, the shared helper the `3-`/`4-`/`5-` files call) into the root of your `Larp\` folder, then:

Each play launcher leaves `LARP_CACHE_DIR` unset by default so `larp.exe` can place derived caches beside the configured game folder (`<game-dir-name>.larp-cache`, falling back to `%LOCALAPPDATA%\larp\cache` when unavailable or read-only); an inherited explicit `LARP_CACHE_DIR` still wins. Persistent data defaults to the runtime's `data\` folder, while an inherited explicit `LARP_DATA_DIR` still wins.

1. **`1-Select-Game-Folder.bat`** — opens a folder picker for the directory containing `game_scarlett_master.exe` and writes `game-dir.txt`.
   - *Creating `game-dir.txt` by hand:* put the full path of the game folder on the first line and save the file as UTF-8 without a BOM (Notepad: **UTF-8**, not *UTF-8 with BOM* or *ANSI*), the same way the folder picker writes it. With another encoding, letters outside English (e.g. Cyrillic) can be misread, and older copies of these launchers reject any path saved with a BOM.
2. **`2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat`** *(NVIDIA GPUs only, run once as Administrator)* — sets the NVIDIA driver shader heap (`2048 MiB` for 12 GB+ VRAM or `1024 MiB` for 8–10 GB VRAM) via `larp.exe nv-profile`.
   - *Optional:* **`2b-Optional-Defender-Exclusion-RunAsAdmin.bat`** *(run as Administrator, after one successful normal launch)* - excludes the active pipeline cache folder resolved by `larp.exe config --get pipelines` (honoring `LARP_PIPELINE_CACHE_DIR`, `pipeline_cache_dir` in `settings.ini`, `LARP_CACHE_DIR`, junctions, and read-only fallback) from Windows Defender real-time scanning, or removes that exclusion again. The first start writes about 75,000 small files there; Defender used about 4.5% of all processor time during a measured first compilation, so the gain is a few percent at most.
3. **Launch normally (NOT as Administrator)** using the file that matches your console profile and controller:

| Launcher | Profile | Input Mode | On-Screen Prompts | Notes |
|---|---|---|---|---|
| `3-Play-SeriesS-KBM.bat` / `3-Play-SeriesX-KBM.bat` | Series S / X | `LARP_CONTROLS=mnk` | PC key caps (`LARP_PROMPTS=keys`) | Direct 1:1 mouse (`LARP_MOUSE_CAMERA=direct`), `LARP_KEYBOARD_DRIVING=1`, `LARP_VEHICLE_AUTO_CENTER=0`, uses `controls.ini` |
| `4-Play-SeriesS-Gamepad-Xbox.bat` / `4-Play-SeriesX-Gamepad-Xbox.bat` | Series S / X | `LARP_CONTROLS=pad` | Xbox (`A/B/X/Y`, `LARP_PROMPTS=xbox`) | Pure gamepad mode, mouse cursor stays free |
| `5-Play-SeriesS-Gamepad-PS.bat` / `5-Play-SeriesX-Gamepad-PS.bat` | Series S / X | `LARP_CONTROLS=pad` | PlayStation (`LARP_PROMPTS=playstation`) | Native DualSense / DualShock 4 over USB & Bluetooth (no DS4Windows needed) + `LARP_DS_TRIGGERS=1` adaptive triggers |
| `6-Play-Safe-Mode.bat` | Series S (Safe Mode fallback) | unset (auto) | unset (auto) | Crash recovery: starts normally, then relaunches once with `LARP_SAFE_MODE=1` if the first run exits non-zero. Prints the logs to attach to a report. Safe Mode suppresses Larp's mod/MFG loading, not every DLL Windows can load; a `winmm.dll` proxy beside `larp.exe` can still be pulled in by NVIDIA's API. |

To check the Safe Mode retry behaviour without starting the game, run `pwsh -NoProfile -ExecutionPolicy Bypass -File docs/launchers/safe-mode.tests.ps1`. It copies the launcher into a temporary runtime with a mock `bin\larp.exe` and checks a clean exit, a controlled non-zero retry, both attempt logs, and that `cache\pipelines` is unchanged.

## Optional: External MFG Unlocker (RTX 20/30)

RTX 40 (Ada) and RTX 50 (Blackwell) GPUs use `larp`'s built-in MFG unlocker (`LARP_MFG_UNLOCKER=1` or `F10` -> **MFG Unlocker**) without any external DLL.

If you use a third-party `MFGUnlocker.dll` or `winmm.dll` (for example on RTX 20/30 alongside NVIDIA Streamline DLLs in `bin\streamline\`):

1. **Auto-discovery (recommended):** Place `MFGUnlocker.dll` or `winmm.dll` in `Larp\mfg\`, `Larp\bin\mfg\`, or `%LOCALAPPDATA%\larp\mfg-unlocker\`, and enable `LARP_MFG_UNLOCKER=1` (or `F10` -> **MFG Unlocker**).
2. **Custom folder via `LARP_MFG_UNLOCKER_DLL`:** If you place the DLL at `Larp\bin\mfg-unlocker\MFGUnlocker.dll`, use a launcher-relative path rather than a hardcoded drive letter:
   - In `user.ps1`:
     ```powershell
     $env:LARP_MFG_UNLOCKER = '1'
     $env:LARP_MFG_UNLOCKER_DLL = Join-Path $bin 'mfg-unlocker\MFGUnlocker.dll'
     ```
   - In the `3-`/`4-`/`5-Play-*.bat` file you start, before its `call _larp-launch.bat ...` line (`%~dp0` is the Larp folder; the shared helper preserves caller-supplied settings such as `LARP_MFG_UNLOCKER` and `LARP_MFG_UNLOCKER_DLL`):
     ```bat
     set "LARP_MFG_UNLOCKER=1"
     set "LARP_MFG_UNLOCKER_DLL=%~dp0bin\mfg-unlocker\MFGUnlocker.dll"
     ```

> [!NOTE]
> On RTX 20/30, an external unlocker's NGX detours can break DLSS SuperSampling (`0xBAD00004`, `#818`/`#1080`) while Streamline Frame Generation continues to work; see [docs/environment-variables.md](../environment-variables.md) for details.

## Exit codes and automation

The launchers return meaningful exit codes, so they can be scripted:

| Code | Meaning |
|---|---|
| `0` | Game exited normally (otherwise `larp.exe`'s own exit code is passed through) |
| `2` | Bad arguments to `_larp-launch.bat` (usage: `_larp-launch.bat <series-s\|series-x> <kbm\|xbox\|ps>`) |
| `10` | `game-dir.txt` missing or empty - run `1-Select-Game-Folder.bat` |
| `11` | `game_scarlett_master.exe` not found in the saved folder |
| `12` | `bin\larp.exe` not found |
| `13` | `data\`, `logs\` or `mods\` could not be created |
| `14` | A `Play` wrapper cannot find `_larp-launch.bat` next to it |

`1-Select-Game-Folder.bat` returns `0` saved / `1` exe not found / `2` cancelled; `2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat` returns `0` done / `1` not run as Administrator / `12` `bin\larp.exe` not found, or `larp.exe nv-profile`'s own code if the apply fails (the shader heap is then left unchanged), or `1` if read-back does not confirm the dedicated profile and selected value; `2b-Optional-Defender-Exclusion-RunAsAdmin.bat` returns `0` done or cancelled / `1` not run as Administrator, if game-dir.txt is missing/invalid, or if the active pipeline cache cannot be resolved / `3` refused without asking Defender when the resolved folder is not a full path or is a drive or share root (or Defender's own code on failure). Set `LAUNCH_NOPAUSE=1` to skip every `pause` prompt (for scripts and CI); `0` or any other value leaves pauses enabled. Before each launch, only regular log files for that console+mode beyond the newest 29 existing logs are deleted, so the new run becomes the 30th retained log.
