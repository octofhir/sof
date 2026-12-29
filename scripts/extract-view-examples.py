"""Collect named ViewDefinitions from local FHIR IG archives without unpacking files."""

import argparse
import base64
import json
import sys
import tarfile
from pathlib import Path


def views(archive):
    with tarfile.open(archive, "r:gz") as package:
        for entry in package:
            if not entry.isfile() or not entry.name.endswith(".json"):
                continue
            if entry.size > 16 * 1024 * 1024:
                print(f"Skipping large entry {entry.name}", file=sys.stderr)
                continue
            obj = json.load(package.extractfile(entry))
            if not isinstance(obj, dict):
                continue
            if obj.get("resourceType") == "Binary":
                if "json" not in obj.get("contentType", "") or "data" not in obj:
                    continue
                obj = json.loads(base64.b64decode(obj["data"]))
            if not isinstance(obj, dict):
                continue
            kind = str(obj.get("resourceType", "")).split("/")[-1]
            if kind == "ViewDefinition" or (not kind and "resource" in obj and "select" in obj):
                yield f"{archive.name}/{entry.name}", obj


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("packages", type=Path, nargs="+")
    cases = {}
    for archive in parser.parse_args().packages:
        for key, view in views(archive):
            if key in cases:
                parser.error(f"Duplicate entry {key}. Give the archives distinct names.")
            cases[key] = view
    if not cases:
        parser.error("No ViewDefinitions found")
    json.dump(cases, sys.stdout, indent=2)


if __name__ == "__main__":
    main()
