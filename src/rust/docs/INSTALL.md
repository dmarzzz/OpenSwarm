# Installing OpenSwarm

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616), reduced to a
> pointer. The donor's one-line installer (`scripts/install.sh`), release binaries, checksum files and build
> attestations were not imported and do not exist for this repository; the donor's text is in the import pin's
> history for whoever builds the release pipeline (product roadmap S7).

There is no published release of OpenSwarm. The binary is built from source, once, and carries everything else it
needs (the catalog, the world SDK, the host workflow and its own source), so it runs from any directory without a
checkout. The steps, by platform, are in [Install](../../docs/getting-started/install.md); what a machine needs for
each sandbox is in [Host requirements](../../docs/reference/host-requirements.md).

```sh
cd src/rust
CARGO_TARGET_DIR=../../.build/target cargo build --locked --release -p openswarm
cp ../../.build/target/release/openswarm ~/.local/bin/
openswarm --version
```
