"""Reference superseding archive parts without changing recorded evidence bytes."""

import argparse
import copy
import json
from pathlib import Path

from archive_campaign import read, safe_relative, save, sha, validate_index


def revise(index_path, replacements_path, output):
    original = read(index_path)
    changes = read(replacements_path)
    updated = copy.deepcopy(original)
    parts = {part["id"]: part for part in updated["parts"]}
    if not changes or not set(changes) <= set(parts):
        raise ValueError("Replacements must identify existing archive parts")
    for name, filename in changes.items():
        if len(safe_relative(filename).parts) != 1 or not filename.startswith(name + "-v"):
            raise ValueError("Replacement must name a version of the same archive part")
        parts[name]["file"] = filename
    validate_index(updated)
    assert updated["files"] == original["files"]
    assert [part["sha256"] for part in updated["parts"]] == [
        part["sha256"] for part in original["parts"]
    ]
    updated["metadata_revision"] = {
        "supersedes_index_sha256": sha(index_path),
        "producer_sha256": sha(Path(__file__).resolve()),
        "replacements_sha256": sha(replacements_path),
        "reason": "Superseding part versions correct two source ingredient locators to verified immutable snapshot copies. All archive object bytes and original path mappings are unchanged.",
        "changed_part_filenames": changes,
        "evidence_bytes_unchanged": True,
    }
    save(output, updated)
    return {
        "output": str(output),
        "changed_part_filenames": changes,
        "evidence_bytes_unchanged": True,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--index", type=Path, required=True)
    parser.add_argument("--replacements", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(revise(args.index, args.replacements, args.output)))


if __name__ == "__main__":
    main()
