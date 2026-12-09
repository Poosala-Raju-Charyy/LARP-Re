# Reuse a warmed benchmark snapshot

`warm_snapshot.py` wraps a launcher on POSIX. The first invocation runs a
preparation command and saves the result locally. Later invocations use the
same snapshot, including across separate benchmark commands.

Keep the configuration, runtime inputs, cache, logs, and trial output
outside the source checkout. For example, save `warm.json` in a local
benchmark directory:

```json
{
  "snapshot": "local-cache/route-1",
  "prepare": ["/outside/bench/warm-route", "{snapshot}"],
  "launch": ["/outside/bench/launch-trial", "{snapshot}"]
}
```

```sh
python tools/frame-report/warm_snapshot.py /outside/bench/warm.json baseline.exe
```

The paths in the command arrays run as given. The `snapshot` path is
relative to the configuration file. The wrapper passes trailing arguments
such as the binary, scene, or log path to the launcher unchanged. In a
paired benchmark, use the wrapper as the configured launcher command and
pass its normal trial arguments after the path to `warm.json`.

The preparation command receives a temporary path on the same filesystem.
Create that directory and populate it with the save, settings, and pipeline
data after warming the full measured route. Exit successfully once all
writes have finished. The wrapper publishes the complete directory and
serializes concurrent initial launches. A failed preparation can be retried
on the next invocation. Preparation output goes to stderr so it stays out
of the trial's stdout capture. If preparation creates a Btrfs subvolume,
leave it writable so the wrapper can rename it into place.

The launch command receives the published path. Keep the seed read-only by
convention and restore it into a writable trial directory before each
launch. Use a new snapshot path when the route inputs, settings, or driver
change. The launcher can overlay a matching warm manifest for each executable
on its trial copy. LARP recreates live GPU objects in each process, so also
check startup logs and shader-cache misses when validating a warmed run.
Allow time for the initial preparation in the runner's startup timeout.
