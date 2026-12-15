# Diagnostics Fault Injection (`LARP_FAULT`)

`LARP_FAULT` injects one failure into the GPU layer so a failure path can be
tested without the game, a GPU, or a real D3D12 device. It is compiled only
with the `diagnostics` feature:

```powershell
cargo build --profile diag -p larp --features diagnostics
$env:LARP_FAULT = "fence-hang@submit"
```

A plain release build has no `faults` module: `LARP_FAULT` is inert there and
nothing extra is compiled. An unset or empty value is inert in a diagnostics
build too. An unknown value — an unknown kind, or a target the kind has no
hook for (see the Contracts table) — is inert as well, but writes one
warning, so a typo'd target cannot look like a successful run with no fault.

## Syntax

```
LARP_FAULT = <kind>[@<target>]
```

* `<kind>` is one of the names below (case-insensitive; `_` is read as `-`).
* `<target>` narrows the hook to one of that kind's Targets below. It is
  matched case-insensitively and exactly, and `@*` is the same as no target.
  A target the kind has no hook for is rejected (one warning, nothing
  injected), never silently accepted.
* A fault fires **once per process**. Every hook is inert afterwards, so a run
  produces **exactly one line beginning `larp-fault: `**. The existing path may
  still write its own diagnostics (for example the placed-buffer fallback
  warning after `alloc-oom@host-heap`); those are not fault reports.

Example report line (one line, no line ending in the value):

```
larp-fault: fence-hang (code 73, target submit): waiting for a submission waited for at once
```

## Contracts

| Kind | Targets | Hook | Result and code |
|---|---|---|---|
| `device-removal` | `submit`, `land` | `host.rs`, before the host-device removal probe after a submission / relay landing | **Terminal**: one line, then the process ends with exit code **70**. The probe and the real `fail(...)` path are not run. |
| `alloc-oom` | `heap`, `resource`, `host-heap` | `resource::create_heap` (title heap), `Memory::for_resource` (committed resource memory), `heaps::take` (the layer's placed-buffer heap) | **Recoverable**: one line. `heap` and `resource` return `E_OUTOFMEMORY` (`0x8007000E`); `host-heap` returns `None` and that heap kind's buffers fall back to committed buffers, exactly as a real failed creation. Code **71**. No allocation of the failed object happens. |
| `corrupt-warm-blob` | `compute`, `graphics`, `mesh` | `pipeline::blobs::read` | **Recoverable**: one line. A queued blob is reported `Found::Damaged`, which counts it and replaces its entry; a blob on disk gets one byte flipped so the existing header/hash check calls it `Found::Damaged` too. Either way the host is never handed it; the pipeline is compiled without it and its entry replaced. Code **72**. |
| `fence-hang` | `submit`, `relay`, `readback` | `host.rs::wait_card`, before the wait | **Terminal**: one line, then the process ends with exit code **73** instead of blocking in the wait. No wait is entered, and the real `fail(...)` path is not run. |
| `descriptor-exhaustion` | `dynamic` | `descriptor::host::HostHeap::dynamic`, a view heap's dynamic run | **Recoverable**: one line. The run is refused with `None`, as when no free run exists; no slot is taken. Code **74**. |

Every contract is enforced by the hook's placement before the operation or
wait it replaces, plus the module's one-shot state.

### Terminal faults

`device-removal` and `fence-hang` report the line and call
`host::fault_exit`, which writes the line once and ends the process with the
documented code (`TerminateProcess`, so no destructors or further host work).
The hooks fire before the host's device-removal probe (`GetDeviceRemovedReason`)
and before `wait_card` enters the wait. They intentionally do not call the real
`host::fail(...)` path: that path needs an actual device removal or a card that
never signals, which an injected fault cannot produce deterministically (and a
real hang would never give a result at all). Instead the one line names the
injected fault and the process ends with the documented code, so a test can
tell the injection from a real failure. The real `fail(...)` path is unchanged
for actual failures. Use these faults to check that the code around a removal
or card wait has a defined end.

### Recoverable faults

`alloc-oom`, `corrupt-warm-blob`, and `descriptor-exhaustion` return the same
failure the real path produces (`E_OUTOFMEMORY`, a damaged cache entry, a
refused descriptor run) after writing their one line. The caller's existing
handling runs unchanged; later operations are not faulted.

## Why these faults, and what is not included

These are the smallest set that covers the four failure shapes asked for:

* device removal (the terminal host-device path),
* allocation out of memory (both the title's allocator and the layer's placed
  heaps),
* a damaged warm pipeline blob (the cache's own validation and rebuild path),
* a fence/submission hang (the card wait),
* descriptor exhaustion (the cheapest recoverable descriptor path).

Not included:

* **A true unbounded hang.** The `fence-hang` fault ends at the wait with a
  code; it does not leave the process blocked forever. Reproducing a real hang
  needs the game and the stall observer, not a unit-testable hook.
* **GPU memory corruption / page faults** (`0x887A0006`). Reaching those needs
  a real device and real shaders; a synthetic page fault would test the D3D12
  debug layer, not this layer.
* **Descriptor-heap creation failure.** `descriptor-exhaustion` covers the
  dynamic-slot run, which is the path a long session actually exhausts; failing
  `CreateDescriptorHeap` would only exercise `HostHeap::new`'s existing `None`.

## Tests

The contract is tested in `larp-gpu` with the `diagnostics` feature:

```powershell
cargo test -p larp-gpu --features diagnostics
```

* `faults::tests` parses every kind and target, rejects unknown and
  foreign-kind targets (e.g. the typo `alloc-oom@host-hepa`), checks the
  unique codes `70..=74`, proves the line is exactly one line, proves
  one-shot firing and that the detail is not built (and the following work
  does not run) when the fault is unset, and exercises the real descriptor
  hook once.
* `resource::fault_tests` calls the real committed-memory path and proves
  `alloc-oom@resource` returns `E_OUTOFMEMORY` without allocating, and that
  another target is left alone.
* `pipeline::blobs::tests` writes a valid warm blob, arms
  `corrupt-warm-blob@graphics`, and proves the driver is handed no blob
  (`Compiled`) once, then the repaired entry is used.

The terminal hooks (`device-removal`, `fence-hang`) are tested through the
shared `hit`/`Fired` contract: the test proves the fault fires once with the
documented code and line before the work that follows it, without ending the
test process.

## Adding a fault

1. Add a `Kind` variant, its `name()` and `targets()`, and a code (the next
   number) in `crates/larp-gpu/src/faults.rs`; update `Kind::ALL`, the parse
   match and the docs table.
2. Put `crate::faults::hit(...)` at the existing failure path, **before** the
   work it replaces. Terminal faults call `crate::host::fault_exit`; recoverable
   ones call `crate::faults::trip(...)` (which reports the one line) and return
   the real error.
3. Add the target to the module doc and this table.
4. Add a test that proves the one-shot, the code, the line, and that no work
   follows.
