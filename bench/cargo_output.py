"""Find an executable from Cargo's JSON messages without starting another build."""

import json
from pathlib import Path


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
