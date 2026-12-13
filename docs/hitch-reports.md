# Hitch reports (`LARP_SPIKE_MS`)

The frame line and F9 panel summarize over seconds; a single long frame disappears in them. With `LARP_SPIKE_MS` set, the layer writes up to `LARP_SPIKE_MOST` full reports for frames at or above the threshold, plus a summary. It uses only counters the host already keeps and changes no rendering, scheduling or cache behavior.

## When to use it

Use it for a stutter or hitch that the normal `times between presents` / F9 numbers do not explain. It answers a first-order question: was this frame the **card**, our **submission CPU**, or the **title not feeding the card**? It also lists the copy, pipeline, heap and pager work in that frame.

It is not a crash log, a thread profiler, or a substitute for PresentMon/F9 pacing data.

## Capture

Set it in `Larp\bin\launch.ps1` or in the shell before `larp.exe run`:

```powershell
$env:LARP_SPIKE_MS = "50"     # report frames of 50 ms or more (default 0: off)
$env:LARP_SPIKE_MOST = "8"    # optional: full reports per run (default 8, max 32)
```

- **Pick a threshold above your normal frame time.** At 60 fps a normal frame is about 16.7 ms; `50` is a good start. At 30 fps a normal frame is about 33.3 ms; **do not use `30`** — it reports every frame. Use `50` or `100`.
- **`LARP_SPIKE_MOST` is per run, not per minute.** Startup hitches can use all 8 full reports; later hitches then appear only in the summary. There is no mid-run reset. For a late hitch, raise it to `32`, use a higher threshold, or start a fresh run from a save in the affected area.
- **The first report may say `previous 0.0 ms`** and the first summary may cover only the first few seconds.
- Reproduce the hitch, then run `larp zip-logs` and attach the ZIP. The reports are in `logs\play.log`; `zip-logs` includes it and strips the Windows username. Do not attach the game, saves or a raw memory dump.
- A frame over five seconds is written as a `gap:` report (a pause, alt-tab or freeze) and counted apart from the hitches, even if `LARP_SPIKE_MS` is higher than that. The record still has to be on. A gap's counters span the whole gap.

To find the reports in a log:

```powershell
Select-String -Path logs\play.log -Pattern 'hitch: ' -Context 0,2
```

The head line contains `hitch:`; the next two indented lines are its details.

## Read a report

Example from a startup run (values are illustrative, not a performance claim):

```text
hitch: 228.6 ms (previous 77.4 ms) at title frame 3, present 3; card busy 7.1 ms, our CPU 2.9 ms, title idle 218.6 ms; submitting stood 0.0 ms
  prepare 3.8 ms; copies 0.0 ms 0.00 MB; copy-back 0.1 ms 0.00 MB; lasting pipeline waits 0.0 ms; sweep 0.0 ms
  heap 0.0 ms (0 passes); pager 0.0 ms (1 commits, 0 decommits, 0 refused); translations 508.7 ms; pipelines 0 made, 36 loaded, 0 made here, 12 making, 60407 waiting; draws 2, dispatches 0, submissions 4; the submitting thread is between submissions (of 0 lists) for 2.4 ms
```

Notes on this sample: `translations 508.7 ms` is summed over worker threads, so it can exceed the 228.6 ms frame; `60407 waiting` is the title's pipeline queue, not frames waiting; `title idle 218.6 ms` here is startup loading, not a paused title.

A report is exactly three lines: a head starting `hitch:` or `gap:`, then two lines starting with two spaces.

### The head

- **`card busy`** is `frame ms - card idle`: the card was not idle. It does not mean 100% busy.
- **`our CPU`** is time the card was idle while the submitting thread was preparing or copying back. It is not total CPU time and does not include the title's own CPU work.
- **`title idle`** is time the card was idle while the submitting thread was not working: the title had not submitted yet, or was busy elsewhere, loading, I/O-bound, or waiting for its next tick. At a 30/60 fps cap most of a normal frame is `title idle`; that is expected, not a defect.
- **These three are a partition of the frame.** Do not add `prepare` or `copies` to them; those are parts of the work, not extra shares.
- **`submitting stood`** is how long the submitting thread itself waited for the card. It overlaps `card busy`, not an extra share.
- **`card clock unknown`** means the clock's threads had not watched both queues (early start, or Wine). The split is unavailable, not zero.

### The detail lines

| Field | Unit / kind | What it means |
|---|---|---|
| `prepare` | ms, interval | All submission preparation (recording, copies, detiling), not just copies. `copies` / `copy-back` are subsets. |
| `copies` | ms, MB, interval | Title-memory copies made during preparation. |
| `copy-back` | ms, MB, interval | The copy back into title memory after submissions. |
| `lasting pipeline waits` | ms, interval | Waits past the frame budget for draws/dispatches whose writes would be lost, and compute pipelines. |
| `sweep` | ms, interval | The submission-time sweep (staged views and the once-a-second idle copies); usually 0. |
| `heap` | ms, passes, interval | Heap-buffer view refresh passes for shaders that pick views by index; 0 is normal. |
| `pager` | ms, commits, decommits, refused, interval | Streamed-memory page operations; `refused` means the pager declined a page for budget, not a crash. |
| `translations` | ms, interval | Shader translation. Summed over worker threads, so it can exceed the frame's wall time. |
| `pipelines made/loaded/made here` | counts, interval | Pipelines created, loaded from a blob, or made by a title thread during the frame. |
| `making` / `waiting` | gauges, current | Pipelines being made now, and the title's pipeline queue. `60407 waiting` at startup is normal; it is not frames waiting. |
| `draws`, `dispatches`, `submissions` | counts, interval | Work recorded in the frame. |
| `the submitting thread ...` | phase | What the submission thread was doing at the present. |

### Cause and summary

A summary follows at most once a minute:

```text
hitches: 12 >= 50 ms since the last report, 2.3 s in all, the worst 228.6 ms at frame 3 (title idle); 12 hitches and 0 gaps since the start (2.3 s and 0.0 s)
```

- The cause is the half-frame share: `our CPU`, `card busy`, `title idle`, or `mixed` (no share reached half; an unknown card clock is also `mixed`).
- **“2.3 s in all”** is the sum of the reported frames' durations, **not** time lost versus a normal frame.
- **“the worst … (cause)”** is only the worst frame's cause, not a breakdown by cause. A later summary does not repeat an earlier worst.
- `gaps over 5 s:` counts pause/alt-tab/freeze intervals separately. A gap is not a normal hitch.

## What to do next

| Report says | Likely meaning | Next step |
|---|---|---|
| high `our CPU` / high `prepare` | Layer submission CPU, not the card | Attach the report; for a long session compare summaries. Splitting `prepare` further needs a profiler. |
| high `card busy` | GPU-bound frame | Lower settings/upscaler; not a layer CPU issue. |
| high `title idle` on a normal-length frame | The title did not feed the card (cap, loading, I/O, title CPU) | Not a layer hitch by itself; check the title's state and frame cap. |
| `lasting pipeline waits` | A draw/dispatch waited past the budget | Look for the existing `waited for its pipeline` lines; check cache/preload. |
| `gap:` | Pause, alt-tab or freeze | Not a normal hitch; its counters span the gap. |
| `card clock unknown` | Split unavailable | Early start or Wine; do not read the split as zero. |
| summary only, no full report | `LARP_SPIKE_MOST` was used up | Raise it to 32, raise the threshold, or start a fresh run from the affected save. |

## What it cannot tell you

- Which thread, stack, code location or GPU pass was responsible.
- How `prepare` splits into recording, copies, detiling or lock contention.
- DLSS/FSR context rebuilds, driver/shader-cache paging, or per-pass GPU timing.
- A per-minute `prepare` trend; the summary keeps only the worst cause.
- Display-frame pacing; use F9, PresentMon or the measurement tools for that.
- Proof of a regression. This is diagnosis only.
- A high `title idle` on a normal-length frame is expected at a frame cap.

## For scripts and agents

- A report is exactly three lines: `^(hitch|gap): ` then two lines beginning with two spaces. Continuation lines have no timestamp/level; join them to the preceding head.
- Labels are stable and values are in fixed order; the only free text is the trailing `the submitting thread ...` clause.
- Summaries start `hitches:` or `gaps over 5 s:`. A naive `grep "hitch:"` misses `hitches:`; search both.
- Example: `Select-String -Path logs\play.log -Pattern '^(hitch|gap): |hitches: |gaps over 5 s: ' -Context 0,2`.

## Long-session recipe

For a slowdown that appears after N minutes (`#633`/`#692`): set `LARP_SPIKE_MS=100` and `LARP_SPIKE_MOST=32`, start from a save in the affected area, note the wall-clock time when it slows, then attach `zip-logs`. If the full reports are used up, the minute summary still counts and names the worst; a fresh run from the affected save gives the detail.
