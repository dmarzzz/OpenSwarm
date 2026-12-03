#!/usr/bin/env python3
"""Build the documentation as a navigable site with mdBook, from the same files GitHub renders.

    python3 -I src/docs/build-book.py            # stages .build/book/ and runs `mdbook build`; opens nothing
    python3 -I src/docs/build-book.py --serve    # the same, then `mdbook serve` on 127.0.0.1:3000
    python3 -I src/docs/build-book.py --stage    # stage only (no mdbook needed), for inspection

The index, src/docs/README.md, is the table of contents: each `##` section becomes a part and each link in it a
chapter, in order. Every other Markdown page those chapters link, transitively, becomes a chapter in a final
"Also linked" part, so no link inside the book leads outside it. Pages are copied into .build/book/src/ at their
repository-relative paths, with the images they reference, so every relative link that works on GitHub works in
the book. Nothing under src/docs/ is changed; the book is an output, like `cargo doc`.

Needs `mdbook` and `mdbook-mermaid` on PATH (`cargo install mdbook mdbook-mermaid`); the Mermaid preprocessor
renders the diagrams in the concept pages. The output is .build/book/book/index.html.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
INDEX = ROOT / "src" / "docs" / "README.md"
BOOK = ROOT / ".build" / "book"
STAGE = BOOK / "src"
LINK = re.compile(r"(?<!\!)\[((?:[^\]]|\\\])*)\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
IMAGE = re.compile(r"!\[[^\]]*\]\(([^)\s]+)\)")
FENCE = re.compile(r"^(```|~~~).*?^\1\s*$", re.M | re.S)
TITLE = re.compile(r"^#\s+(.*)$", re.M)


def title_of(path: Path) -> str:
    text = FENCE.sub("", path.read_text(encoding="utf-8", errors="replace"))
    m = TITLE.search(text)
    t = m.group(1).strip() if m else path.stem
    t = re.sub(r"`([^`]*)`", r"\1", t)
    return re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", t)


def md_links(path: Path) -> list[Path]:
    text = FENCE.sub("", path.read_text(encoding="utf-8", errors="replace"))
    out = []
    for _, target in LINK.findall(text):
        if target.startswith(("http://", "https://", "mailto:", "#")):
            continue
        p = (path.parent / target.split("#")[0]).resolve()
        if p.suffix.lower() == ".md" and p.is_file() and ROOT in p.parents:
            out.append(p)
    return out


def images(path: Path) -> list[Path]:
    text = path.read_text(encoding="utf-8", errors="replace")
    out = []
    for target in IMAGE.findall(text):
        if target.startswith(("http://", "https://")):
            continue
        p = (path.parent / target).resolve()
        if p.is_file() and ROOT in p.parents:
            out.append(p)
    return out


def rel(p: Path) -> str:
    return p.relative_to(ROOT).as_posix()


def summary() -> tuple[str, list[Path]]:
    """SUMMARY.md text and every page it names, from the index's sections and links."""
    text = INDEX.read_text(encoding="utf-8")
    lines = ["# Summary", "", f"[OpenSwarm documentation]({rel(INDEX)})", ""]
    pages: list[Path] = [INDEX]
    section = None
    for line in text.splitlines():
        h = re.match(r"^##\s+(.*)", line)
        if h:
            section = h.group(1).strip()
            lines += ["", f"# {section}", ""]
            continue
        if section is None:
            continue
        for label, target in LINK.findall(line):
            if target.startswith(("http://", "https://", "#")):
                continue
            p = (INDEX.parent / target.split("#")[0]).resolve()
            if p.suffix != ".md" or not p.is_file() or p in pages:
                continue
            pages.append(p)
            label = re.sub(r"`([^`]*)`", r"\1", label)
            lines.append(f"- [{label}]({rel(p)})")
    # everything reachable from those pages that is not yet a chapter
    seen = set(pages)
    stack = list(pages)
    extra: list[Path] = []
    while stack:
        cur = stack.pop()
        for nxt in md_links(cur):
            if nxt not in seen:
                seen.add(nxt)
                extra.append(nxt)
                stack.append(nxt)
    if extra:
        lines += ["", "# Also linked", ""]
        for p in sorted(extra, key=rel):
            lines.append(f"- [{title_of(p)}]({rel(p)})")
    return "\n".join(lines) + "\n", pages + extra


def stage() -> int:
    if STAGE.exists():
        shutil.rmtree(STAGE)
    STAGE.mkdir(parents=True)
    text, pages = summary()
    (STAGE / "SUMMARY.md").write_text(text, encoding="utf-8")
    copied = 0
    for p in pages:
        dst = STAGE / rel(p)
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(p, dst)
        copied += 1
        for img in images(p):
            d = STAGE / rel(img)
            d.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(img, d)
    (BOOK / "book.toml").write_text(
        '[book]\ntitle = "OpenSwarm"\ndescription = "Shared, real-time worlds for agent swarms."\n'
        'src = "src"\nlanguage = "en"\n\n'
        '[build]\ncreate-missing = false\n\n'
        '[preprocessor.mermaid]\ncommand = "mdbook-mermaid"\n\n'
        '[output.html]\ndefault-theme = "light"\npreferred-dark-theme = "ayu"\nadditional-js = ["mermaid.min.js", "mermaid-init.js"]\n'
        'fold = { enable = true, level = 1 }\n',
        encoding="utf-8",
    )
    print(f"staged {copied} pages into {BOOK.relative_to(ROOT)}/src")
    return copied


def main(argv: list[str]) -> int:
    n = stage()
    if "--stage" in argv:
        return 0 if n else 1
    for tool in ("mdbook", "mdbook-mermaid"):
        if shutil.which(tool) is None:
            sys.exit(f"{tool} is not on PATH: cargo install mdbook mdbook-mermaid")
    subprocess.run(["mdbook-mermaid", "install", str(BOOK)], check=True, capture_output=True)
    subprocess.run(["mdbook", "build", str(BOOK)], check=True)
    print(f"built {BOOK.relative_to(ROOT)}/book/index.html")
    if "--serve" in argv:
        subprocess.run(["mdbook", "serve", str(BOOK), "-n", "127.0.0.1", "-p", "3000"])
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
