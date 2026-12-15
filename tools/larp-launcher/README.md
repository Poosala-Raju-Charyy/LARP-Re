# Larp Launcher (Windows GUI)

Lightweight native Windows desktop launcher for `larp` (`bin\larp.exe`). Built in pure C# 5 using the .NET Framework `csc.exe` shipped with every Windows 10/11 install — zero third-party packages, zero network calls, and zero external runtimes.

## Features

- **Universal hardware detection & first-run auto-tuning:** Probes GPU vendor and generation (NVIDIA RTX 20/30/40/50, AMD Radeon, Intel Arc), dedicated VRAM (DXGI), primary monitor resolution, system RAM / Windows commit headroom (`GlobalMemoryStatusEx`), and connected controllers (Sony DualSense / DualSense Edge / DualShock 4 via native Raw Input HID + Xbox/XInput via `xinput1_4.dll`).
- **Four one-click hardware profiles:** `Auto-Tuned`, `Max FPS`, `Visual Clarity`, and `Safe Mode`, adapting console profile (Series X vs Series S), resolution, VRAM budgets, upscaler, DLSS preset (`K` on RTX 40/50, `E` on RTX 20/30), Frame Generation backend, RAM-safe compile threads, and input mode to the user's PC.
- **Searchable, hardware-aware settings:** Filterable `Graphics & Perf` and `Input & DualSense` pages with 1-click dropdown menus, keyboard navigation (`Tab`, `Left`/`Right`, `Enter`/`Space`), vendor tags (`NVIDIA`, `DualSense`), and an option inspector displaying the exact `LARP_*` environment variable for every control.
- **Maintenance & diagnostics:** Game folder picker (`game-dir.txt`, UTF-8 without BOM), NVIDIA shader heap one-time admin setup (`larp.exe nv-profile --install`), cache size probe and clear, expandable live log console, and one-click `larp.exe zip-logs` bug-report export.
- **Portable, non-intrusive configuration:** Stores settings in `launcher.ini` beside `LarpLauncher.exe`, stays in sync with `game-dir.txt` and `options.ini`, leaves experimental switches off by default, and exports only explicit non-default `LARP_*` overrides so in-game `F10` (`settings.ini`) controls remain editable and `warm-manifest-v1.bin` stays compatible with the batch launchers.

## Building & Testing

From the repository root on Windows (no Visual Studio or .NET SDK needed):

```powershell
powershell -ExecutionPolicy Bypass -File tools\larp-launcher\build.ps1
powershell -ExecutionPolicy Bypass -File tools\larp-launcher\test.ps1
```

`build.ps1` outputs `target\launcher\LarpLauncher.exe`. `test.ps1` builds with `-warn:4 -warnaserror+`, checks every `LARP_*` reference against `docs/environment-variables.md`, and runs `LarpLauncher.exe --self-test`. Copy `LarpLauncher.exe` to the root of your `Larp\` folder (next to `bin\larp.exe`, `cache\`, `data\`, and `logs\`).
