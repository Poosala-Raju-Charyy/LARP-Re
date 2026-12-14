# Prompt icon sets

Each folder here is one icon set for the keyboard and mouse button prompts
(`LARP_PROMPTS=keys`). Every set is built into `larp.exe`; the player picks
one with `LARP_PROMPT_ICONS=<set>` or F10 → Controls → Key prompt icons.
`classic`, and any prompt a set has no file for, is drawn as without a set:
a white key cap lettered in the system font, or the mouse for a mouse
button. The default is `classic`. The choice is read at the start:
changing it needs a restart.

The build reads every file and fails with the file's name and the reason
when one breaks the rules below.

## Folder

- `assets/prompts/<set>/<name>.svg`. A set's name is lowercase letters,
  digits and `_`. `test` is the tests' own set and is never shown.
- `<name>` is one of the names listed below; any other `.svg` name fails the
  build. A set need not have every name.
- A `wide/` folder (96 by 64 versions of the word keys) is not read yet:
  whether a prompt may be drawn wider than its cell without covering the
  text next to it has not been checked in game.
- Other files (like this README) are not read.

## File

- `<svg viewBox="0 0 64 64">`: 64 units are one 64-pixel icon cell (1280
  twips in the game's movie). The viewBox must start at `0 0`.
- Exactly two `<path>` elements, `id="back"` and `id="front"`. The icon's
  backmost shape becomes `back`, the one in front of it `front`, and any
  further shapes of the icon are emptied. One icon cannot have more shapes.
- Each path is one flat colour: `fill="#rrggbb"` (`#rgb`, `black` and
  `white` work too), in the attribute or in `style`. `fill-opacity` and
  `opacity` lower its alpha. No stroke: convert strokes to fills.
- `fill-rule="evenodd"`, or none: holes are read by the even-odd rule
  either way (a contour inside an odd number of others is a hole).
- Path commands `M`, `L`, `Q`, `Z` and their lowercase forms only. Convert
  cubic curves and arcs to quadratics or lines, and `H`/`V` to `L`.
- No `transform` anywhere, and no `rect`, `circle`, `ellipse`, `line`,
  `polyline`, `polygon`, `text`, `tspan`, `image` or `use`: lettering is
  converted to outlines. Other elements (`g`, `title`, `defs`, metadata)
  are passed over, and so is anything inside comments.
- There is no limit on the number of points: a path of 600 straight
  segments around a 44-unit circle (about 8 KB of SVG) is drawn whole and
  adds about 1.1 KB to the movie.

## Names

| Names | Drawn for |
|---|---|
| `key_a` … `key_z` | a letter, as the player's keyboard prints it (forward on AZERTY is `key_z`) |
| `key_0` … `key_9`, `key_f1` … `key_f12` | digits and function keys |
| `key_shift`, `key_ctrl`, `key_alt`, `key_caps`, `key_tab`, `key_esc`, `key_space`, `key_enter`, `key_backspace` | either side's modifier for Shift, Ctrl and Alt |
| `key_up`, `key_down`, `key_left`, `key_right`, `key_pgup`, `key_pgdn`, `key_home`, `key_end`, `key_ins`, `key_del` | |
| `key_comma`, `key_period`, `key_slash`, `key_semicolon`, `key_apostrophe`, `key_bracketleft`, `key_bracketright`, `key_backslash`, `key_minus`, `key_equal`, `key_grave` | the US layout's punctuation keys |
| `mouse_left`, `mouse_right`, `mouse_middle`, `mouse_4`, `mouse_5` | mouse buttons |
| `combo_wasd`, `combo_arrows` | four directions on W, A, S and D or on the arrows |
| `combo_ad`, `combo_ws`, `combo_qe` | a pair of directions on those two letters (first: up or left) |
| `combo_updown`, `combo_leftright` | a pair of directions on two arrows |
| `mouse_move`, `mouse_move_h`, `mouse_move_v` | the right stick's directions when the bindings leave them empty (the mouse turns the camera): all four, left and right (or one of them), up and down (or one of them) |

An icon that pictures several controls without a combination file, and a
key without a file, are drawn as classic.
