"""Encode timestamped, authentic browser screenshots without changing their content.

The input capture is made through the computer-use browser screenshot API.
Frame durations retain capture timing; the viewer itself labels replay speed.
This does not synthesize a run, interpolate model activity, or re-execute it.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import subprocess
from pathlib import Path


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def render(capture, output):
    if output.exists():
        raise ValueError("retain previous recordings")
    data = json.loads(capture.read_text())
    frames = data["frames"]
    if not 2 <= len(frames) <= 10000:
        raise ValueError("capture needs 2..10000 frames")
    output.mkdir(parents=True)
    durations = [(b["at_ms"] - a["at_ms"]) / 1000 for a, b in zip(frames, frames[1:])]
    if any(not 0 < duration <= 10 for duration in durations):
        raise ValueError("invalid or interrupted frame timing")
    lines, inputs = [], {str(capture): sha(capture)}
    for index, row in enumerate(frames):
        if not re.fullmatch(r"[0-9]{4}\.jpg", row["file"]):
            raise ValueError("unexpected frame filename")
        source = capture.parent / row["file"]
        if source.is_symlink():
            raise ValueError("frame symlink refused")
        destination = output / row["file"]
        shutil.copyfile(source, destination)
        inputs[str(source)] = sha(source)
        lines.extend(
            [
                f"file '{row['file']}'",
                f"duration {durations[index] if index < len(durations) else 0.2:.6f}",
            ]
        )
    lines.append(f"file '{frames[-1]['file']}'")
    (output / "frames.txt").write_text("\n".join(lines) + "\n")
    command = [
        "ffmpeg",
        "-nostdin",
        "-n",
        "-f",
        "concat",
        "-safe",
        "1",
        "-i",
        "frames.txt",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-fps_mode",
        "vfr",
        "-movflags",
        "+faststart",
        "calibration_solo_replay_4x.mp4",
    ]
    result = subprocess.run(command, cwd=output, capture_output=True, timeout=120, check=False)
    (output / "encode.log").write_bytes(result.stdout + result.stderr)
    if result.returncode:
        raise RuntimeError("encoding failed; inspect retained log")
    video = output / "calibration_solo_replay_4x.mp4"
    receipt = {
        "schema": "cooperbench-viewer-recording/1",
        "scope": __doc__,
        "producer_sha256": sha(Path(__file__)),
        "inputs": inputs,
        "command": command,
        "video_sha256": sha(video),
        "capture": data,
    }
    (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return {"video": str(video), "sha256": sha(video)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(render(args.capture, args.output)))


if __name__ == "__main__":
    main()
