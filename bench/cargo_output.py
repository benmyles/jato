"""Read executable paths and test results from the timed command."""

import json
from pathlib import Path
import re


def executable(lines, name):
    matches = set()
    for line in lines:
        event = json.loads(line)
        if event["reason"] == "compiler-artifact" and event.get("executable"):
            path = Path(event["executable"])
            if path.name == name:
                matches.add(path)
    if len(matches) != 1:
        raise ValueError(f"expected one executable named {name}, found {sorted(matches)}")
    return matches.pop()


def test_counts(output, errors, *, allow_skips):
    passed = sum(map(int, re.findall(r"test result: ok\. (\d+) passed; 0 failed", output)))
    skipped = len(re.findall(r"^jato: skipped .+ \(previously passed\)$", errors, re.MULTILINE))
    if skipped and not allow_skips:
        raise ValueError("expected every selected test executable to run")
    if not (passed or skipped):
        raise ValueError("no passing tests or previously passed executables reported")
    return passed, skipped
