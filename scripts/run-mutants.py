#!/usr/bin/env python3
"""Run source mutants of a Cargo project against its tests and report which tests catch each.

Usage: python3 -B run-mutants.py MUTANTS.json [--project DIR] [--only NAME]... [--keep]

MUTANTS.json is a list of objects with "name", "file" (relative to the project),
"old" (a string that must occur exactly once in that file), "new", and "expect"
(names of the tests meant to catch it, as `cargo test` prints them). DIR is the
project, a Git work tree; it defaults to the folder above this script's, for a
copy kept in a project's scripts/ folder.

The project, as committed plus uncommitted and untracked files, is copied to
bin/<os>-<arch>/mutants/src with a target folder seeded from target/debug, so
only this crate rebuilds and no mutant build lands in the project's own
target. An unmutated control run must pass first. Each mutant is then reported
as CAUGHT (every expected test failed), MISSED (some expected test passed),
SURVIVED (no test failed), BAD MUTANT (its text does not occur exactly once) or
BUILD ERROR, with the panic location of each failing test: a mutant caught only
by a helper's panic has not reached the assertion meant to catch it. The copy
is deleted afterwards unless --keep is given.

Exit status: 0 when every mutant is caught, 1 otherwise, 2 for bad usage.

Run it inside the build slice with limited jobs, for example:
  CARGO_BUILD_JOBS=8 systemd-run --user --scope --quiet \\
    --slice=agent-builds.slice -- python3 -B scripts/run-mutants.py scripts/mutants/save.json

Needs git, tar, cp (GNU, for --reflink) and cargo. This file is kept in the
build-with-gpui-kit skill and copied into projects; change the copies together.
"""

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
from pathlib import Path

ARCH = {"x86_64": "amd64", "aarch64": "arm64"}


def work_dir(project: Path) -> Path:
    system = platform.system().lower()
    host = "darwin" if system == "darwin" else system
    arch = ARCH.get(platform.machine(), platform.machine())
    return project / "bin" / f"{host}-{arch}" / "mutants"


def copy_project(project: Path, src: Path) -> None:
    """Extracts HEAD into `src`, then copies uncommitted and untracked files over it."""
    src.mkdir(parents=True)
    archive = subprocess.run(
        ["git", "-C", str(project), "archive", "HEAD"], check=True, capture_output=True
    ).stdout
    subprocess.run(["tar", "-x", "-C", str(src)], input=archive, check=True)
    listed = subprocess.run(
        ["git", "-C", str(project), "ls-files", "-z", "--modified", "--others", "--exclude-standard"],
        check=True,
        capture_output=True,
    ).stdout
    for name in filter(None, listed.decode().split("\0")):
        source, target = project / name, src / name
        if source.is_file():
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, target)
        elif target.exists():
            target.unlink()
    if not (src / "Cargo.toml").is_file():
        sys.exit(f"run-mutants: the copy in {src} has no Cargo.toml")


def seed_target(project: Path, seed: Path) -> None:
    """Copies the project's debug build so only this crate recompiles."""
    project_target = Path(os.environ.get("CARGO_TARGET_DIR", project / "target"))
    seed.mkdir(parents=True)
    debug = project_target / "debug"
    if debug.is_dir():
        subprocess.run(["cp", "-a", "--reflink=auto", str(debug), str(seed)], check=True)


def run_tests(src: Path, seed: Path, log: Path) -> tuple[int, str]:
    env = dict(os.environ, CARGO_TARGET_DIR=str(seed))
    result = subprocess.run(
        ["cargo", "test", "--locked"],
        cwd=src,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    log.write_text(result.stdout)
    return result.returncode, result.stdout


def failures(output: str) -> dict[str, str]:
    """Maps each failed test to where it panicked."""
    failed = re.findall(r"^test (\S+) \.\.\. FAILED$", output, re.MULTILINE)
    panics = dict(re.findall(r"^thread '([^']+)' \(\d+\) panicked at (\S+):$", output, re.MULTILINE))
    return {name: panics.get(name, "?") for name in failed}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("mutants", type=Path)
    parser.add_argument(
        "--project",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="the Cargo project (default: the folder above this script's)",
    )
    parser.add_argument("--only", action="append", default=[], help="run only this mutant")
    parser.add_argument("--keep", action="store_true", help="keep the copy and its logs")
    args = parser.parse_args()
    # Show each result as it comes, also when the output goes to a file or a
    # pipe, which Python otherwise fills in blocks.
    sys.stdout.reconfigure(line_buffering=True)

    mutants = json.loads(args.mutants.read_text())
    names = {mutant["name"] for mutant in mutants}
    unknown = [name for name in args.only if name not in names]
    if unknown:
        parser.error(f"unknown mutant: {', '.join(unknown)}")
    if args.only:
        mutants = [mutant for mutant in mutants if mutant["name"] in args.only]

    project = args.project.resolve()
    work = work_dir(project)
    if work.exists():
        shutil.rmtree(work)
    src, seed, logs = work / "src", work / "target", work / "logs"
    all_caught = True
    try:
        copy_project(project, src)
        seed_target(project, seed)
        logs.mkdir()
        code, output = run_tests(src, seed, logs / "control.log")
        if code != 0:
            print(f"control run failed; see {logs / 'control.log'}" if args.keep else output)
            return 1
        print("control: passed")
        for mutant in mutants:
            path = src / mutant["file"]
            original = path.read_text()
            count = original.count(mutant["old"])
            if count != 1:
                print(f"{mutant['name']}: BAD MUTANT, its text occurs {count} times")
                all_caught = False
                continue
            path.write_text(original.replace(mutant["old"], mutant["new"]))
            try:
                code, output = run_tests(src, seed, logs / f"{mutant['name']}.log")
            finally:
                path.write_text(original)
            failed = failures(output)
            if code != 0 and "test result:" not in output:
                error = next((line for line in output.splitlines() if line.startswith("error")), "?")
                print(f"{mutant['name']}: BUILD ERROR {error}")
                all_caught = False
            elif not failed:
                print(f"{mutant['name']}: SURVIVED")
                all_caught = False
            else:
                missed = [name for name in mutant["expect"] if name not in failed]
                verdict = f"MISSED {', '.join(missed)}" if missed else "CAUGHT"
                all_caught &= not missed
                print(f"{mutant['name']}: {verdict}")
                for name, place in sorted(failed.items()):
                    print(f"    {name} at {place}")
    finally:
        if args.keep:
            print(f"kept {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
    return 0 if all_caught else 1


if __name__ == "__main__":
    sys.exit(main())
