"""Run four controlled readers against a provider's existing loopback tunnel."""

import argparse
import asyncio
from dataclasses import fields
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.readers import Settings, run_readers
from performance.readers.protocol import Refused


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--rid", required=True)
    parser.add_argument("--out", required=True, type=Path)
    for field in fields(Settings):
        parser.add_argument("--" + field.name.replace("_", "-"), default=field.default,
                            type=float if field.name.endswith("_s") else int)
    args = vars(parser.parse_args())
    url, rid, out = args.pop("url"), args.pop("rid"), args.pop("out")
    try:
        result = asyncio.run(run_readers(url, rid, out, Settings(**args)))
    except (Refused, OSError):
        print('{"load_complete":false,"failure":"LOCAL_ADMISSION_OR_EVIDENCE_FAILURE"}')
        return 1
    print(json.dumps({key: result[key] for key in ("load_complete", "failure", "requests",
                                                  "body_bytes", "connections_remaining")}))
    return 0 if result["load_complete"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
