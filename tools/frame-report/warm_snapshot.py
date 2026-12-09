"""Prepare a private benchmark snapshot once, then exec the trial launcher."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def command(config, name):
    args = config[name]
    if (not isinstance(args, list) or not args
            or not all(isinstance(arg, str) for arg in args)
            or not any("{snapshot}" in arg for arg in args)):
        raise ValueError(f"{name} must be an argument array containing {{snapshot}}")
    return args


def with_snapshot(args, snapshot):
    return [arg.replace("{snapshot}", str(snapshot)) for arg in args]


def prepare_snapshot(snapshot, prepare):
    import fcntl

    if any((parent / ".larp-root").exists() for parent in (snapshot, *snapshot.parents)):
        raise ValueError("snapshot must be outside the LARP checkout")
    snapshot.parent.mkdir(parents=True, exist_ok=True)
    # The lock stays outside the seed so trial launchers never copy it.
    lock_path = snapshot.with_name(f".{snapshot.name}.lock")
    with lock_path.open("a", encoding="utf-8") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if snapshot.is_dir():
            return
        if snapshot.exists():
            raise ValueError(f"snapshot is not a directory: {snapshot}")
        temporary = Path(tempfile.mkdtemp(prefix=f".{snapshot.name}-", dir=snapshot.parent))
        staging = temporary / "snapshot"
        try:
            subprocess.run(with_snapshot(prepare, staging), stdout=sys.stderr, check=True)
            if not staging.is_dir() or not any(staging.iterdir()):
                raise ValueError("prepare did not create a populated snapshot directory")
            # Both paths are on the same filesystem. No trial sees partial state.
            staging.rename(snapshot)
        finally:
            shutil.rmtree(temporary, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    parser.add_argument("launcher_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if os.name != "posix":
        parser.error("requires POSIX")
    try:
        config_path = args.config.resolve(strict=True)
        config = json.loads(config_path.read_text(encoding="utf-8"))
        snapshot = (config_path.parent / config["snapshot"]).resolve()
        prepare = command(config, "prepare")
        launch = command(config, "launch")
        prepare_snapshot(snapshot, prepare)
        launch = with_snapshot(launch, snapshot) + args.launcher_args
        os.execvp(launch[0], launch)
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as err:
        parser.error(str(err))
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())
