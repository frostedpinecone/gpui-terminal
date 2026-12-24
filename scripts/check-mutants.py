"""Check mutation definitions against the current sources and Cargo test list.

Run `python3 -B scripts/check-mutants.py` from the project root. Needs Python 3
and Cargo.
Only the slow run-mutants.py runner verifies that tests catch each change.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path


def main() -> int:
    argparse.ArgumentParser(description=__doc__).parse_args()
    suites = sorted(Path("scripts/mutants").glob("*.json"))
    if not suites:
        sys.exit("No mutation suites found in scripts/mutants")
    result = subprocess.run(
        ["cargo", "test", "--locked", "--", "--list"], stdout=subprocess.PIPE, text=True
    )
    if result.returncode:
        return result.returncode
    tests = {
        line.removesuffix(": test") for line in result.stdout.splitlines() if line.endswith(": test")
    }
    if not tests:
        sys.exit("Cargo listed no tests")

    errors = []
    for suite in suites:
        cases = json.loads(suite.read_text())
        if not cases:
            errors.append(f"{suite}: empty suite")
        names = set()
        for case in cases:
            name = case["name"]
            label = f"{suite}: {name}"
            if not name or name in names:
                errors.append(f"{label}: missing or duplicate name")
            names.add(name)
            source = Path(case["file"])
            count = source.read_text().count(case["old"])
            if count != 1:
                errors.append(f"{label}: expected one match in {source}, found {count}")
            if case["old"] == case["new"]:
                errors.append(f"{label}: replacement changes nothing")
            if not case["expect"]:
                errors.append(f"{label}: no expected failures")
            for test in case["expect"]:
                if test not in tests:
                    errors.append(f"{label}: no such test: {test}")
    if errors:
        sys.exit("\n".join(errors))
    print("Mutation definitions match the sources and test names.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
