# Source acknowledgements

OpenSwarm is released under the MIT licence in [LICENSE](LICENSE). The notices
below cover code and data that came from elsewhere.

The deterministic worlds derive from the author's earlier private research
harness (the lab), at the revision and file list in
[their provenance record](src/openswarm/worlds/PROVENANCE.md). The author releases
them here under the same MIT licence. Their historical fixtures retain source
behaviour and are used for parity checks.

Smithers provides the development build graph under its MIT licence. Nanocodex's
library boundaries and agent development workflow informed this repository; its
runtime was not copied. See [the workflow research](src/docs/SMITHERS.md).

Firecracker is an external Apache-2.0 component. The Python provider speaks its
API; Firecracker binaries and guest kernels are not bundled in the Python wheel.
Their licences and notices must accompany any future distributed runtime images.

OpenEnv is a BSD-3-Clause project referenced by the compatibility design. No
OpenEnv implementation has been copied. Harbor's Apache-2.0 project is a reference
for future client adapters. No Harbor code is bundled. The LiteLLM runtime an
earlier Python version bundled was retired in October 2026 (ADR 0003); no LiteLLM
code ships.

`src/third_party/reth/` carries MIT-licensed portions of Reth with their notice
([provenance](src/third_party/reth/PROVENANCE.md)).

The viewer under `src/viewer/` is a pinned copy of the author's separate viewer
code, at the commit in [its provenance record](src/viewer/PROVENANCE.md), and is
released under the same MIT licence. It bundles three.js r160 (MIT,
[notice](src/viewer/LICENSE-three.txt)) and IBM Plex font subsets (SIL Open Font
License 1.1, notice beside the fonts).

Runtime and development dependencies retain their own licences.
