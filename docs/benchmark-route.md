# The benchmark route (`LARP_BENCH_ROUTE=downtown`)

A fixed flight over the city, the same on every run and every machine, for
comparing builds and settings. Off unless the variable is set; with it unset
nothing is hooked. Setting it does not invalidate the pipeline warm manifest.
Game build 1.0.2.1 only: on another build, or if any of the title's code it uses
is not as expected, the log says why and nothing is placed.

> **Temporary switch:** `LARP_BENCH_ROUTE` is an opt-in diagnostic/benchmark
> switch planned for replacement or removal once the unified in-game benchmark
> harness (`#663` / `larp run` CLI option) lands.

## What it does

1. Load a save as usual. When the player appears in the world, the route waits
   15 seconds, then:
   - sets the clock to 12:00 and pauses it, sets clear weather and holds it,
     caps the wanted level at zero (a police chase would make every run
     different) and makes the player invincible;
   - holds the player 300 m over the route's corner (-2600, -1000) until the
     ground there has streamed in (up to 180 s), then puts a small car on it
     and the player in the car.
2. The flight: around a 2400 m square at 30 m/s, 40 m above the ground
   (followed and smoothed), the car's collision off, the camera sweeping 60
   degrees each way every 6 seconds. One lap is about 320 s; it keeps lapping.

Traffic and pedestrians still differ from run to run; the places, the height,
the speed, the light and the weather do not.

**It changes the game's state** (time, weather, wanted cap, the player's place
and car), and the title can autosave during free roam. Use a copy of your save
folder, restore the save snapshot between runs, and do not save during or after
a route run.

## Measuring a lap

The log marks the start and each lap:

```
bench route: downtown: start (corner -2600 -1000, 2400 m square, 40 m up, 30 m/s, a lap about 320 s)
bench route: downtown: lap 1 at 320 s
```

Leave the first 30 seconds after `start` out (first use of the area's
pipelines and textures), then give that window to `tools/frame-report`:

```
python tools/frame-report/frame_report.py play.log <start + 30 s> <start + 320 s> lap1
```

On POSIX, `tools/frame-report/route_bench.py` can drive paired A/B/B/A runs
against these log markers with a scene entry such as:

```json
{
  "name": "downtown",
  "snapshot": "snapshots/free-roam",
  "input_script": "input/enter-world.txt",
  "start_pattern": "bench route: downtown: start",
  "reject_pattern": "bench route: stopped:",
  "settle": 30,
  "duration": 290,
  "startup_timeout": 300,
  "min_draws": 100
}
```

(Run two laps when comparing close builds or settings if streaming variance
moves hitch counts between laps.)

Compare route runs with route runs only: the route runs a little code on
every script frame, so a free-roam run is not the same measurement.

## If it stops

`bench route: stopped: <why>` is logged and, if setup already began, the route
resumes the clock and restores freeze, collision, and invincibility for the
player and the route's mover vehicle. Because no checked native clears the
weather hold or restores the prior wanted cap, those remain in force for the
rest of the session. Causes seen or guarded against: the ground at the corner
not loading in 180 s, the script thread the route runs in ending, or a fault
inside one of the title's functions (caught; the route stops and the game goes
on, but restart before measuring again).

## How it works

The route calls the title's script functions (natives) the way its own
scripts do, from the title's script update: an entry hook on PLAYER_PED_ID's
handler, which nearly every script calls every frame, takes one step of the
route per game frame in one elected script thread (non-elected script threads
exit before locking while the elected thread is current). Each native's handler
is found at its 1.0.2.1 offset and checked to be that native (the id its error
path writes) before anything is hooked; every call runs under an exception
guard and title memory reads go through `larp_hle::memcheck`. Code:
`crates/larp-hle/src/benchroute.rs`.

## Credits

Ported from VIctory-xmem's benchmark route (GPL-3.0). The script hook, the
native-call guard, the thread election and the vehicle spawn follow ViceHook
(<https://github.com/0x000NULL/vicehook>, MIT, Copyright (c) 2026 Ethan
Aldrich); the flight follows ViceMenu's `flybench`. The native ids and argument
layouts follow the NativeDB carried by ViceHook's `sdk/inc/natives.h` (CC BY
4.0).
