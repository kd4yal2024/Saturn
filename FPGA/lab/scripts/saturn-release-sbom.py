#!/usr/bin/env python3
"""Convert filtered Cargo metadata to CycloneDX while retaining exact source pins."""
import argparse
import json
from pathlib import Path


def component(package: dict) -> dict:
    value = {
        "type": "library" if package["source"] else "application",
        "bom-ref": package["id"],
        "name": package["name"],
        "version": package["version"],
    }
    if package["source"] and package["source"].startswith("registry+"):
        value["purl"] = f'pkg:cargo/{package["name"]}@{package["version"]}'
    if package["license"]:
        declared = package["license"].replace("/", " OR ")
        value["licenses"] = [{"expression": declared}]
    if package["repository"]:
        value["externalReferences"] = [{"type": "vcs", "url": package["repository"]}]
    return value


def make_bom(metadata: dict, native: list[dict], commit: str, target: str) -> dict:
    root = metadata["resolve"]["root"]
    packages = {entry["id"]: component(entry) for entry in metadata["packages"]}
    application = packages.pop(root)
    application["properties"] = [
        {"name": "saturn:source_commit", "value": commit},
        {"name": "saturn:cargo_target", "value": target},
    ]
    dependencies = []
    for node in metadata["resolve"]["nodes"]:
        references = list(node["dependencies"])
        if node["id"] == root:
            references.extend(entry["bom-ref"] for entry in native)
        dependencies.append({"ref": node["id"], "dependsOn": sorted(references)})
    return {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {"component": application},
        "components": sorted([*packages.values(), *native], key=lambda entry: entry["bom-ref"]),
        "dependencies": sorted(dependencies, key=lambda entry: entry["ref"]),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("metadata", type=Path)
    parser.add_argument("native", type=Path, help="CycloneDX native component list")
    parser.add_argument("commit")
    parser.add_argument("target")
    args = parser.parse_args()
    print(json.dumps(make_bom(json.loads(args.metadata.read_text()),
                              json.loads(args.native.read_text()), args.commit, args.target), indent=2))


if __name__ == "__main__":
    main()
