# Reproducible x86-64-v3 performance and PGO builds

The normal `release` profile and the existing x86-64-v3 release output are unchanged. PR #5407, which proposed an opt-in `fast` profile (Fat LTO, one codegen unit), was closed without merging; the current workspace does not define `[profile.fast]`. This PGO tooling deliberately does not add a duplicate Cargo profile. Use `release` for now. The scripts validate the selected profile against the workspace Cargo.toml and reject `fast` early until a future profile is actually added.

## Optional x86-64-v3 fast profile

A `fast` profile is not currently available because PR #5407 closed without merging. If a future change adds `[profile.fast]` to the workspace Cargo.toml, run this from the repository root:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\build-windows-x86-64-v3.ps1 -BuildProfile fast
```

The executable is written to `target\x86-64-v3-fast\larp.exe`. The default invocation still builds the ordinary release profile and writes to `target\x86-64-v3`. Both variants target the x86-64-v3 CPU baseline; run them only on CPUs that support that baseline.

## Build with PGO

The workflow creates a unique run directory under `target\pgo\<run-id>`. Instrumented and final Cargo artifacts use separate target directories, so they cannot overwrite each other or evict the normal release build. Raw profiles, merged profile data and the provenance manifest remain under the ignored `target` directory.

The PGO workflow currently requires the `x86_64-pc-windows-msvc` Rust host and a matching Cargo build target. It defaults to `release`. If a future change adds `[profile.fast]`, pass `-BuildProfile fast` consistently to `instrument`, `merge` and `final` to combine Fat LTO with PGO; otherwise the scripts reject that profile before creating a run. Start from a clean Git worktree. The merge and final stages refuse to continue if the Git commit, branch, Rust toolchain, target triple or selected Cargo profile differs from the instrumentation stage.

1. Build the instrumented executable:

   ```powershell
   .\tools\perf\pgo.ps1 -Mode instrument
   # If [profile.fast] is added in a future change, opt into Fat LTO with:
   # .\tools\perf\pgo.ps1 -Mode instrument -BuildProfile fast
   ```

   The script prints the run ID and the path to `dist-instrumented\larp.exe`. Save the run ID. Install that executable in the same runtime location as the baseline build, keeping a copy of the original executable so it can be restored after capture.

2. Run the instrumented executable using the same game build, save, graphics settings, resolution and cache state as the baseline. Complete both the Prologue and the open-world City scenario. Let shader compilation and asset streaming settle before measuring, then close normally so LLVM flushes the `.profraw` files. Restore the normal executable before ordinary A/B measurements.

3. Merge the profiles:

   ```powershell
   .\tools\perf\pgo.ps1 -Mode merge -RunId <run-id> -TrainingScenario Prologue,City
   # If instrument used -BuildProfile fast, pass it here too.
   ```

   The active Rust toolchain must include `llvm-tools`. If it does not, install it with:

   ```powershell
   rustup component add llvm-tools
   ```

   The script verifies the installed component and the matching `llvm-profdata.exe`, merges every non-empty raw profile with `--failure-mode=any`, and records each input hash plus the merged profile hash. It refuses to merge unless both required scenarios are declared and raw profiles exist.

4. Build the final PGO executable:

   ```powershell
   .\tools\perf\pgo.ps1 -Mode final -RunId <run-id>
   # If instrument used -BuildProfile fast, pass it here too.
   ```

   The final executable is written to `target\pgo\<run-id>\dist-final\larp.exe`. Its SHA-256 is recorded in `manifest.json`.

Use a new run ID for a fresh capture. The workflow never overwrites an existing run. A profile is tied to the exact source commit and Rust/Cargo toolchain that produced the instrumented binary; it must not be reused after source or toolchain changes.

## Separate the Fat-LTO and PGO effects

Do not attribute the combined result to PGO alone. Compare three builds on each machine:

1. Existing x86-64-v3 `release` (Thin LTO, no PGO).
2. x86-64-v3 `fast` (Fat LTO, one codegen unit, no PGO; only when [profile.fast] exists).
3. x86-64-v3 `fast` with the merged PGO profile (only when [profile.fast] exists).

For each comparison, keep the same scene/route, save, cache state, graphics settings, resolution and driver. Alternate baseline/candidate order and collect at least three runs per variant for both Prologue and City. Compare median/mean FPS, 1% lows, p95/p99 frame time, CPU preparation time, GPU utilization and hitch counts. Do not compare absolute frame times between machines; compare baseline versus candidate separately on each host.

Reuse the repository measurement pipeline rather than creating a second benchmark format:

- Capture with `tools\measure\Measure-Scene.ps1`.
- Validate and redact each capture with `tools\measure\analyze.py`.
- Compare reports with `tools\measure\compare.py`.
- For existing LARP logs, use `tools\frame-report\frame_report.py` with matching scene/time windows.

The acceptance target is the user's Ryzen 7 5700X + RTX 5070 and at least one other supported x86-64-v3 system. Keep the raw captures and analysis output with the task evidence. A successful build or a synthetic microbenchmark is not evidence of an in-game FPS gain. Do not claim a runtime improvement until same-scene alternating runs beat run-to-run variance on both systems.

## Provenance

`target\pgo\<run-id>\manifest.json` records:

- Rust compiler version, Cargo version, active toolchain, host target, effective Cargo build target and selected Cargo profile;
- source commit and branch, worktree cleanliness, OS version/build, processor model and processor count;
- x86-64-v3 target, selected Cargo profile, its LTO/codegen-unit settings, and whether the separate `pgo-gen` flush feature was enabled;
- instrumented executable hash, declared training scenario names, profile-flush limitation, and raw profile names/sizes/hashes;
- `llvm-profdata` version/component, merged profile hash and final executable hash.

The profile scripts preserve and restore caller-provided `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS` and `CARGO_TARGET_DIR`. They reuse the existing x86-64-v3 flag path instead of maintaining a second target-CPU flag implementation.

## Smoke-test the build-script flag plumbing

Run the built-in PowerShell test without compiling LARP:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\perf\test-build-script.ps1
```

It substitutes a mock `cargo` command and checks plain/encoded flag preservation, PGO generate/use arguments (including paths with spaces), output copying, and the unchanged default release/diagnostics behavior.

Run the full PGO orchestration smoke test (requires the active toolchain's `llvm-tools` component and a clean named Git branch):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\perf\test-pgo.ps1
```

This compiles and runs a tiny synthetic Rust fixture to create a real `.profraw`, runs the real `llvm-profdata merge`, and uses mocked Cargo outputs for the instrumented/final LARP build steps. It validates orchestration and provenance only; it does not build LARP, exercise the game, validate the hard-exit flush paths, or provide A/B performance evidence.