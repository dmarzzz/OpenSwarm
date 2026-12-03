# CooperBench on the Firecracker path

One kit and one controller binary run every ported task. The pair, the arm and the number of
agents are arguments of a run, so nothing is rebuilt between cells.

```
python3 mktasks.py                 # src/native/cooperbench-task: all task environments, one image layer
./build.sh                         # ~/osw-projects/cb/bin/openswarm (history-free commit, embeds the layer)
python3 cb.py run pallets_click-2068 2,9 comm
python3 cb.py run pallets_click-2068 1,2,3,4 comm        # four agents, one feature each
python3 cb.py run pallets_click-2068 1,2,3,4 solo        # one agent, four features
python3 cb.py batch cells.txt --lanes 3                  # one leased host per lane
python3 cb.py table
```

| File | Role |
| --- | --- |
| `mktasks.py` | Writes the Docker context `build_kit.sh` layers onto the agent image: per task a baseline, every feature description, a venv and an `env.sh`. |
| `build.sh` | Builds the controller binary from a history-free commit of the worktree plus that context. |
| `cb.py` | Writes the spec for a cell, runs it with `openswarm run --on do`, extracts the sealed patches, merges and grades them. |
| `prompt-pair.txt` | The cooperation prompt with its two placeholders; `guest_client.py --task` renders assignments from it in the guest. |
| `snapshots.py` | Reads the workspace snapshots a kept-going agent recorded and grades any of them: result against tokens and minutes. |

Arms: `comm` (one agent per feature, messages on), `no-comm` (one agent per feature, no messages),
`solo` (one agent, all features). For two features the rendered assignments are byte-identical to
`prepare_assignments.py` output and grading uses the unchanged pair and solo scorers. For any other
count, `cb.py` merges the patches with git in agent order, leaves out a patch that conflicts, and
runs each feature's hidden tests on the result (`campaign_grader.py --mode multi`).

An agent stops when it says it is finished, after 20 to 45 shell commands whatever it holds. Cell keys
that make it keep working, for any arm and any task set (the loop is in `guest_client.py`, which holds
the exact words the agent is told):

| Key | Effect |
| --- | --- |
| `keep=TOKENS` | When the agent says it is finished it is told that budget remains and to continue, until this many tokens (input plus output, as `run.json` counts them) are spent. |
| `keep_s=SECONDS` | The same as a limit on coding time. Either or both. |
| `fresh=1` | With a keep limit: each continuation is a new conversation that gets the workspace and the notes file `/work/NOTES.md`, nothing else. |
| `marks=A,B` | Also record the workspace when these token counts are crossed. |
| `snapshots=1` | Record the end state of an agent that is not kept going. |
| `every_s=SECONDS` | Also record the workspace every this many seconds of coding time (checked between model steps). |
| `context=TOKENS` | Remove old tool output from the conversation when one request passes this size (default 200000 with a keep limit). |
| `shell_timeout=SECONDS` | Time one shell command may run (default 30). |
| `parallel=1` | The model may send several bash commands in one turn (`parallel_tool_calls`). They run in the order given, each returns its own output and each counts toward the action limit. Off by default. |

The workspace is recorded every time the agent says it is finished, at each mark and at the end, with the
tokens, seconds, model calls and commands at that moment. `python3 snapshots.py RUN` lists the points,
`--at TOKENS ...` or `--grade K ...` grades them (`cb.py grade RUN/snapshots/K`). One run to four times a
budget gives the points at one and two times as well. Snapshots travel in the world's draft record, so
a cell cannot combine them with `share=1` or `integrator=1`. `CB_PROJECT` selects a project folder other
than `~/osw-projects/cb`.

A host builds the kit once (about 20 min, 2026-11-11, g-16vcpu-64gb); later cells on that host
start in about 8 min of setup and export around the game. The first cell of a lane sizes its host,
so `batch` runs the largest cells first. Lanes start 20 s apart: lease names carry the second.

Not ported: tiktoken (Rust build) and react-hook-form (Node). The kit change that layers the
context is on branch `claude/cooperbench-native-kit` (`src/host/worker/build_kit.sh`).

Long display names include a hash of the exact ordered feature list. Reusing an existing run
requires identical input-cell metadata, including model, feature set and explicit allowances;
a matching display name alone is insufficient. Existing identical cells retain their original
run names. `again=1` requests another execution.

The cost/resource readers accept `gateway/bodies.jsonl` or its lossless `.jsonl.gz` replacement.
Both forms present together are ambiguous and refused. `adopt_batch.accepted_export` verifies
the decompressed bytes against the original manifest hash; compression never changes that
seal. Corrupt gzip files and indirect paths are refused, and no decompressed copy is written.
The finite campaign continuation scripts retain their historical source pins and are archived
operational evidence, not authorization to repin and restart completed experiments.

## CodeProjectEval (whole projects written from requirement documents)

`mkcpe.py` writes the same task layer for six projects of CodeProjectEval (the set shipped in the Co-Coder
repository, Apache-2.0) in place of the CooperBench tasks: task names `cpe_<project>-1`, one feature (the
whole project). The grading tests stay on the controller (`~/osw-projects/ta-faster/hidden`), and
`cpe_grade.py` runs them in an Apple container from an image with the guest's pinned packages; the result
is the share of hidden unit tests passed. A `cpe_` cell hands its diff in compressed (`--pack`) because a
whole project does not fit the world's patch limit as text, and its shell commands may run 120 s.

```
python3 mkcpe.py && ./build.sh ~/osw-projects/cb/bin-ta-faster
python3 cpe_grade.py build && python3 cpe_grade.py reference cpe_flask-1 OUT     # the port check
CB_PROJECT=~/osw-projects/ta-faster CB_BIN_DIR=~/osw-projects/cb/bin-ta-faster \
  python3 cb.py run cpe_flask-1 1 solo tag=TAF0 duration=7200 output_tokens=65536 actions=400 snapshots=1
```

## ProgramBench tasks (rebuild a program from a working copy and its documentation)

A second task set uses the same runner (arXiv:2605.03546; pins in `programbench/pins.json`). As of
2026-11-16 it is written and tested on toy data only: no kit has been built from it and no run made.

```
python3 mkprogrambench.py                                  # agents' kit: the benchmark's image and starting workspaces
./build.sh ~/osw-projects/cb/bin-ta-better                 # select with CB_BIN_DIR; CB_PROJECT=~/osw-projects/ta-better
python3 cb.py run pb-xq 1 solo deadline=7200 duration=7800
python3 cb.py run pb-xq 1 comm agents=4 integrator=1 prompt=pbint0 deadline=7200 duration=7800
python3 pb_grade.py collect BATCH RUN... --reference       # hand-ins of finished runs
python3 mkprogrambench.py --grade BATCH && ./build.sh BIN_GRADE   # grading kit: adds the hidden tests and the hand-ins
CB_BIN_DIR=BIN_GRADE python3 cb.py run pb-grade 1 no-comm duration=10800 tag=G1
python3 pb_grade.py score GRADE_RUN
```

| File | Role |
| --- | --- |
| `mkprogrambench.py` | Writes the task layer for the agents' kit or, with `--grade`, for a grading kit. |
| `../pb_guest.py` | Guest side: starting state, assignment, hand-in, and the grader that repeats the benchmark's evaluation. |
| `pb_grade.py` | Lays out a grading batch, reads a grading run's record, applies the benchmark's scoring rule. |
| `programbench/` | Pins, the benchmark's prompt text and test lists (MIT, `LICENSE.programbench`), the retry plugin. |

`agents=N` is the number of agents that write the program (`integrator=1` adds one). The hidden test archives
contain the original source code and are only ever part of a grading kit. Grading runs on a rented host.
