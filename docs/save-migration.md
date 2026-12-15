# Finding, Checking & Backing Up Game Saves

Saves are shared by Darner, VIctory, FoxHound and Larp: each keeps a profile as
**two folders side by side**, `saves\` and `storage\`, under the title's data
folder (`data\7952987A\`). Larp can find those folders, check them, and archive
them **without starting the game**.

> [!IMPORTANT]
> If you only copy `saves` without `storage`, or accidentally create an extra
> nested folder (`Larp\data\7952987A\7952987A\saves`), the game will treat the
> profile as empty, start from scratch, and overwrite it! Always keep a backup
> copy first.

> [!IMPORTANT]
> Do **NOT** copy `settings.ini` or `temp\` from another port. Only `saves\`
> and `storage\` belong to the profile. An extra nested folder
> (`Larp\data\7952987A\7952987A\saves`) has the same effect as an empty
> profile.

## 1. Find candidate profiles

```powershell
larp.exe saves locate
larp.exe saves locate --json
```

`locate` checks, in order:

| Label | Folder |
|---|---|
| `LARP_DATA_DIR` / `larp data (default)` | `LARP_DATA_DIR\7952987A` (default `%LOCALAPPDATA%\larp\data\7952987A`) |
| `beside larp.exe` | `<Larp root>\data\7952987A` |
| `Darner` | `%LOCALAPPDATA%\darner\data\7952987A` |
| `VIctory` | `%LOCALAPPDATA%\victory\data\7952987A` |
| `FoxHound` | `%LOCALAPPDATA%\foxhound\data\7952987A` |

For every candidate it shows whether `saves` and `storage` exist, the number of
save slots and files, the total size, and the last-modified time. A missing
folder is normal for a port you never used.

## 2. Check a profile before launching

Point `verify` at either the profile folder or the `data` folder above it:

```powershell
larp.exe saves verify "C:\Larp\data\7952987A"
larp.exe saves verify "C:\Larp\data"
larp.exe saves verify "C:\Larp\data\7952987A" --json
```

`verify` reports **PASS**, **WARN** or **FAIL** with a one-line fix for each
problem, and exits with code `1` on `FAIL`:

- **FAIL — missing `storage\`:** the profile would be treated as empty and
  overwritten. Copy `storage\` next to `saves\` before launching.
- **FAIL — extra nested `7952987A` folder:** move its `saves\` and `storage\`
  up one level, then delete the nested folder.
- **FAIL — another port's `settings.ini`:** the file mentions Darner, VIctory or
  FoxHound. Delete it; Larp writes its own settings file.
- **FAIL — unreadable files, incomplete slots, or duplicate slots in one
  provider:** restore the affected slot from a backup.
- **WARN — `temp\` present:** it is not part of a save transfer. Delete it if it
  was copied from another port.
- **WARN — empty slot or no save slots found:** check that you copied the right
  profile.

## 3. Back up both folders

```powershell
larp.exe saves backup
larp.exe saves backup --root "D:\Darner\data\7952987A"
larp.exe saves backup --root "D:\Darner\data\7952987A" --out "E:\backups\saves.zip" --json
```

With no `--root`, `backup` uses `LARP_DATA_DIR`'s `7952987A` folder. With no
`--out`, it writes `%LOCALAPPDATA%\larp\backups\saves-<timestamp>.zip`.

The zip is a standard uncompressed (Store) zip containing:

- `saves/...`
- `storage/...`
- `manifest.txt` — one line per file: BLAKE3, size, CRC-32, relative path

`--json` prints the zip path, file count, total bytes and the BLAKE3 hash of the
manifest. Safety rules:

- Both `saves` and `storage` must exist; a missing `storage` is refused with the
  data-loss warning above.
- The output is never overwritten. An explicit `--out` that exists is refused;
  the default timestamped name gets a `-2`, `-3`, ... suffix instead.
- The output is refused inside any folder that contains a `.larp-root` marker
  (a Larp source tree).
- The game is not started.
- Each file is read once while being archived. If a save changes during the
  backup (for example, the game or a sync tool writes to it), the backup aborts
  and the partial zip is removed instead of leaving a backup that does not match
  the manifest.

**Restoring is manual for now:** extract the zip and copy its `saves\` and
`storage\` folders into `Larp\data\7952987A\`, keeping the same level. Do not copy
`settings.ini` or `temp\`. An `larp saves import`/`apply` command is a follow-up;
this MVP only makes safe backups so data loss is avoidable today.
