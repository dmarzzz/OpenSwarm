# Documentation style

How a page in this repository is written, so that every page reads the same way and a reader can predict where
a fact lives. The rules borrow from three sources that do this well: Cloudflare's developer docs style guide
(page types, prerequisites blocks, callouts, code conventions), the reth and Foundry books (generated
references, one owner per fact, defaults stated beside the knob) and Firecracker's and gVisor's docs (threat
models that name exclusions, FAQs keyed by the literal error). `python3 -I src/docs/check.py` enforces the
mechanical rules: every relative link and anchor resolves, every page under `src/docs/` is reachable from
[`src/docs/README.md`](README.md), every command in prose exists with its flags, every spec key has an entry,
every marked snippet equals its captured file, and the generated pages carry their banners. The Smithers target
`//:docs` runs it.

## One owner per fact

Every fact has one page that owns it; every other mention links there. The owners:

| Fact | Owner |
|---|---|
| what a command does, its flags and defaults | [`reference/cli.md`](reference/cli.md), generated from `--help`; the clap doc comment in `src/rust/bin/openswarm/src/main.rs` is the source |
| a spec key, its type, range and default | [`reference/spec.md`](reference/spec.md); the source is `spec.rs` and `spec_validation.rs` |
| a file in a run directory | [`reference/run-record.md`](reference/run-record.md) |
| what a host needs | [`reference/host-requirements.md`](reference/host-requirements.md) |
| a refusal code and its fix | [`reference/refusals.md`](reference/refusals.md); check.py ties it to every raise site |
| a word's meaning | [`reference/glossary.md`](reference/glossary.md) |
| a built-in world's rules, actions, knobs and policies | [`reference/worlds.md`](reference/worlds.md), generated from the SDK's registry |
| which crate owns what | [`contributing/repo-layout.md`](contributing/repo-layout.md) and each crate's `//!` doc in its `lib.rs` |
| what is and is not a security boundary | [`concepts/threat-model.md`](concepts/threat-model.md) |
| the protocols between host processes and guests | [`../rust/docs/SPEC.md`](../rust/docs/SPEC.md) |
| what is built, what is proven, what is open | [`STATUS.md`](STATUS.md) |
| a decision and its alternatives | the design doc for that subsystem, or an ADR under `../rust/docs/adr/` |

A page that needs a fact it does not own states it in one clause and links the owner. Generated pages are
never edited by hand; change the source and regenerate (`just docs` in `src/rust/`).

## Page types

Each page is one of these, and says so in its first paragraph by what it does, not by a label.

- **Get started**: the shortest honest path to a first working result. One sentence of what the reader will
  have at the end, a prerequisites list, numbered steps each with the command and its expected output, then
  "Next steps". No alternatives inside the steps; they go after.
- **Guide**: one task, start to finish (write a world, rerun a lab experiment, deploy to a host). Same shape
  as a get-started page, longer, with the decisions the task involves.
- **Concept**: how one part works and why it is shaped that way. Opens with a definition the reader could
  quote, has one diagram or table where a picture helps, says what the thing is not, and ends with related
  pages. Recommendations belong here, not in a reference.
- **Reference**: complete for its scope, uniform in shape, generated from code where the code is the truth.
  A quick-reference table, then one entry per item with a fixed definition line (type, default, required,
  constraints). A reference never explains why; it links the concept.
- **Design**: a decision record for contributors: the problem, the options, the choice, the gates it must
  pass, and a status line saying what is implemented and what is still the target. The `RUST_*.md` migration
  documents and the ADRs are this type.
- **Status and roadmap**: dated. Every claim of what works names its evidence (a test, a run record, a commit).

## Voice

- Declarative and restrained. State the fact; do not sell it. No "powerful", "seamless", "simply",
  "it is important to note". One idea per sentence.
- No "you" in body text; imperative mood for steps ("Run `openswarm doctor`"). The reader of a professional
  document is addressed by the task, not by name.
- Present tense, active voice. "The edge drops the header", not "the header will be dropped by the edge".
- Define a term before the first command that uses it, or link the glossary. Use the glossary's word every
  time: *spec*, not "config"; *guest*, not "VM" or "container" unless the sandbox kind matters; *kit*, *drive*,
  *target*, *lease* as defined.
- Numbers carry their provenance: measured in which run, on what host, on what date. A claim of "fast" or
  "secure" without a number and a source is removed.
- Say plainly what is unbuilt or unproven, once, in the place the reader would otherwise assume it works.
  Do not hedge the vision; hedge the specific.
- Headings are sentence case and name their subject; the first sentence under a heading names it again, since
  sections are read out of order.
- Punctuation is commas, colons, periods and parentheses. No em dashes, no exclamation marks, no emoji.
- Sign a page with nothing. Attribution lives in git.

## Recorded output and real code

A page never shows output the binary did not produce or code that was not run. Two markers make that checkable:

- `<!-- snippet: NAME -->` before a fenced block means the block equals `src/docs/snippets/NAME.txt`.
  `src/docs/snippets/capture.py BINARY` writes the quickstart's files by running its commands; `--check` fails
  when a fresh capture differs (the `time:` line and the version line are ignored).
- `<!-- file: PATH -->` before a fenced block means the block equals `src/docs/snippets/PATH`, the file a
  tutorial step actually ran.

`check.py` compares every marked block with its file. A hand-trimmed excerpt is fine when it says so and carries
no marker; a marked block is the file, byte for byte.

## Commands in prose

Every `openswarm VERB ... --flag` inside a fenced block of a hand-written page is checked against the generated CLI
reference: the verb path must exist and every long flag must appear in that command's help. A command that the
binary does not have cannot be documented as if it did; a target-experience verb is written in prose with
"(target; not shipped)" and never in a `sh` block.

## Code blocks

- Commands are copy-pasteable: no `$` prompt, no `...` inside a command block, one command per line.
  Placeholders are `<ALL_CAPS>`.
- Expected output goes in its own block tagged `text`, directly after the command, trimmed to the lines that
  matter. Output that was actually observed is preferred to output that was imagined; say which when it is not
  obvious.
- Fence languages are lowercase: `sh`, `toml`, `json`, `python`, `text`.
- A spec excerpt shows the whole table it comes from, so a reader can paste it.
- Paths are relative to the repository root unless the block begins with `cd`.

## Callouts

GitHub's `> [!NOTE]`, `> [!WARNING]` and `> [!CAUTION]` only, at most one of each per section, at most three
sentences each. A warning is for data loss, security or a platform limit; a note is for a default the reader
would not expect; a caution is for an irreversible or billable action.

## Links

- Relative paths, so GitHub and local checkouts both resolve them. Anchors use GitHub's slug rules.
- Link the owner of a fact, not a page that mentions it.
- Every page under `src/docs/` is linked from `README.md`, directly or through a section index. An unlinked
  page is a check failure.
- External links sit next to the claim they support, with the date they were read when the content may move.

## Status banners

A page that documents imported or historical material carries its banner at the top, as the pages under
`src/rust/docs/` do. A page that documents something partly built says so in its first section with the
word "Status:" and a date, and points at [`STATUS.md`](STATUS.md) for the whole picture.

## Checks before a documentation change lands

```sh
cd src/rust && just docs                # regenerate cli.md, worlds.md, the quickstart captures, llms.txt; then check.py
cd src/rust && just docs-check          # the same as a check: fail when anything generated is stale
python3 -I src/docs/check.py            # the checker alone (no build needed)
cd src/rust && just book                # the same pages as a site, .build/book/book/index.html (mdbook + mdbook-mermaid)
typos                                   # spelling, with the repository's typos.toml
```
