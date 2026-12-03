# Carried viewer provenance

`src/viewer/` is a pinned copy of the OpenSwarm viewer (the `osviz` tap and its page), so that an installed
`openswarm view` needs no checkout of another repository. The source is `src/viewer/` in the author's separate
viewer repository (not published), at commit `adb1e6ee04612baa2ea647dafc1d6dcff132c1e4` (committed
2026-10-25: slow-start recovery, complete bounded replay buffers and
native close timestamps and recorded replay host attribution, on top of the prior mirror, totals and gap resync fixes), imported on 2026-10-25.
The owner approved carrying the viewer here on 2026-10-21.
[`vendor.json`](vendor.json) is the record: the commit, and for each of the 30 imported files its SHA-256,
size and git mode (1,695,551 bytes in all). One local edit differs from upstream: `tap/osviz.py`'s default run roots
were made machine-independent for the open-source release; `vendor.json` records the edited bytes.

## What is imported

| Upstream path under `src/viewer/` | Why |
| --- | --- |
| `tap/osviz.py` | the tap: `serve` mirrors and tails a run and serves the page |
| `tap/v1proxy.py`, `tap/archiveproxy.py` | imported by `serve` for `--api` and `--archive-url` |
| `web/` except `web/proto/` | the page, its three.js r160 build and its fonts |

Not imported: `web/proto/` (the UI ADR's design prototype, never loaded by the page), `tap/live/` and
`tap/osviz-live.py` (the reference live provider), the tests, samples, tools and design notes. Upstream
remains the place the viewer is developed; changes here are a fresh import, never an edit.

## Third-party components

| Component | Files | Licence |
| --- | --- | --- |
| three.js r160 | `web/vendor/three/` | MIT; [`LICENSE-three.txt`](LICENSE-three.txt) preserves the notice (also in the header of `three.module.js`) |
| IBM Plex Mono and Sans (latin subsets) | `web/vendor/fonts/*.woff2` | SIL Open Font License 1.1; `web/vendor/fonts/OFL-IBM-Plex.txt` is imported with them |

The rest of the viewer is the author's code under the same terms as OpenSwarm: the MIT licence in
[`LICENSE`](../../LICENSE). The upstream `package.json` names `ISC`, npm's default; it is not imported and selects nothing.

## Refresh and check

`sync.py` and the files it writes are the only way the imported files change:

```sh
python3 -I src/viewer/sync.py import --source ~/openswarm-viewer --rev main   # or: just viewer-sync
python3 -I src/viewer/sync.py check --source ~/openswarm-viewer               # or: just viewer-check
```

`import` reads blobs from the named commit with `git cat-file`, never the source's working tree, and rewrites
`vendor.json`. `check` refuses a file that is missing, edited or unrecorded; with `--source` it also compares
every file and mode with the recorded commit. The host tests run the offline half on every run. After an
import, update the commit, date and totals above in the same commit.
