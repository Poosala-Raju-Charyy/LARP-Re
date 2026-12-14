# Switch Pro-style pads: hardware validation record

The native HID reader for Nintendo Switch Pro-style pads (`gameinput/switch.rs`) is unit-tested
against the report layouts, but a unit test cannot tell whether a given pad really sends them.
This file records what has been checked on real hardware. **A row stays "not validated" until
someone has run the checklist below on that pad and connection and pasted the log lines.**
Do not promote the reader to a release as supported for a pad that has no validated row.

| Pad | Connection | Buttons | Sticks and calibration | Status | Tester, larp build |
|---|---|---|---|---|---|
| GameSir Nova (Switch mode) | USB | | | not validated | |
| GameSir Nova (Switch mode) | Bluetooth | all 14 buttons, ZL and ZR | user (left) and factory (right) calibration read; full travel; rest drift about 0.01 | validated | 2026-12-06 in game, 2026-12-07 `live_switch_pad`, Windows 11 |
| Nintendo Switch Pro Controller | USB | | | not validated | |
| Nintendo Switch Pro Controller | Bluetooth | | | not validated | |

## Results so far

**GameSir Nova in Switch mode (reports as "Pro Controller", `057e:2009`), Bluetooth, Windows 11.**

In game, 2026-12-06, without `SDL3.dll` (so this reader fed the title), with a build from before the
calibration read was added: the pad worked. One session logged `Switch pad disconnected
why="read failed"` and `Switch pad connected` again 20 s later.

With the `live_switch_pad` test and guided variants of it, 2026-12-07:

- All 14 buttons registered, and ZL and ZR went from 0 to 1.
- Both sticks reached full travel in all four directions (lowest maximum 0.991, right stick, to the
  right).
- At rest: at most 0.011 off centre. With `LARP_SWITCH_DEADZONE=0.1` both sticks read 0.000.
- Switching the pad off and on again was detected both ways.
- Calibration: left stick `user` (centre 2048/2032), right stick `factory` (centre 2048, travel
  1792). With a single request, three of four readings missed the left stick's user calibration and
  fell back to the factory's. Unanswered reads are now sent again (up to five times, 250 ms apart),
  and five readings in a row ended with both calibrations.

```
Switch pad connected id=4611686018427387904
Switch pad stick calibration id=4611686018427387904 left="user" right="factory" calibration=Calibration { left: [Axis { centre: 2048.0, above: 2032.0, below: 2048.0 }, Axis { centre: 2032.0, above: 2048.0, below: 2032.0 }], right: [Axis { centre: 2048.0, above: 1792.0, below: 1792.0 }, Axis { centre: 2048.0, above: 1792.0, below: 1792.0 }] }
```

## Checklist for one pad and connection

1. Put the pad in Switch mode (GameSir Nova), connect it, close Steam and BetterJoy, set
   `LARP_SWITCH=1`, and start `series-s.cmd` without `SDL3.dll` beside `larp.exe` (with it, SDL
   reads the pad instead).
2. `logs\play.log` has `Switch pad connected` and, within a few seconds, `Switch pad stick
   calibration` with `left=` and `right=` set to `"user"`, `"factory"` or `"default"`.
   `"default"` means the pad did not answer the calibration read or has none stored: say so below.
3. At rest, neither stick moves the camera or the menu cursor. If one drifts, note it and whether
   `LARP_SWITCH_DEADZONE=0.1` cures it.
4. Each stick reaches full travel in all four directions (menu or camera), and the click of each
   stick works.
5. Every face button, `-`, `+`, both bumpers, both triggers and the D-pad register, mapped by
   position (the pad's bottom button is the console `A`).
6. Unplug or switch the pad off: the log says `Switch pad disconnected`; connect it again and it
   comes back within about 2 seconds.

## Recording a result

Fill the row and add the two log lines (`Switch pad connected` and `Switch pad stick calibration`)
below, with the pad's firmware or revision if it shows one, the larp build, and anything odd.

## Reading a pad without the game

With the pad connected and `LARP_SWITCH=1` set,
`cargo test -p larp-hle live_switch_pad -- --ignored --nocapture` prints each button and trigger
press, the range of each stick and trigger over the sampling time, and the buttons seen. It does
not initialize a tracing subscriber; to capture connection and calibration-source lines, run the
app without `SDL3.dll` and read `logs\play.log` as in the checklist above. `SWITCH_PROBE_SECONDS=30`
gives time to move everything; `LARP_SWITCH_DEADZONE=0.1` applies the dead zone as in the game.

## Environment overrides: when they are removed or promoted

The four controls exist because the reader has not been proven on enough pads. Each has an exit:

| Variable | Plan | When |
|---|---|---|
| `LARP_SWITCH` | Turn on by default, later remove | Default on once all four rows above are validated; removed after one release on by default with no report of the reader breaking another pad. |
| `LARP_SWITCH_CALIBRATION` | Remove (calibration is always read) | Same condition. If a pad is found that misbehaves on the read, it is skipped by id in code instead. |
| `LARP_SWITCH_DEADZONE` | Promote to a `controls.ini` key if testers need it; otherwise remove | Decided once the four rows are filled: promoted if any pad drifts with its stored calibration. |
| `LARP_SWITCH_IDS` | Remove, moving reported ids into the built-in list | After the release that follows the four validated rows; until then it is how a new pad is reported. |

