> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_ADMISSION.md`](../RUST_ADMISSION.md).

# KVM timer accounting investigation

Status: the exact `fdf3eaa` integration passed the eleven-case native matrix
and an installed Mac CLI run with three agent guests and two world guests.
The fifty-guest strict-provider gate remains pending. The candidate uses a
separate installed wheel environment; the installed `58be238` baseline remains
unchanged. Physical-host mitigation admission remains open regardless of these
timer results.

The read-only observation in `.runs/security-control-audit/kvm-timer-observation.json`
found fourteen `kvm-pit/1` kernel tasks in the host root cgroup on Linux
`6.8.0-142-generic`. The provider limits VMM tasks but does not account for this
timer work. Physical host mitigation requirements are separate and still open.

## A configuration-only PIT removal is unavailable

Pinned [Firecracker 1.17 x86 VM setup](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/src/vmm/src/arch/x86_64/vm.rs)
unconditionally creates the PIT in `setup_irqchip()`, before vCPU creation. The
same module saves/restores PIT state for snapshots. The speaker flag selects
port emulation; it does not suppress the timer worker. There is no provider API
configuration that skips this initialization. Removing it would require a
Firecracker fork and fresh boot/snapshot/security validation.

The [Linux 6.8 PIT implementation](https://github.com/torvalds/linux/blob/v6.8/arch/x86/kvm/i8254.c)
creates its worker unconditionally and derives its name from `pid_vnr()`. A
jailed VMM at PID 1 therefore produces the ambiguous `kvm-pit/1` name. Disabling
reinjection changes interrupt handling; it does not destroy that worker. The
[KVM API](https://docs.kernel.org/virt/kvm/api.html#kvm-reinject-control) describes
that setting as a delivery mode, not worker removal. Do not drop the PID
namespace or rely on guest boot arguments to work around this host requirement.

## Candidate ownership proof

A before/after process-name scan alone is insufficient: another VM may start,
and a process ID can be reused. A root-only host-wide launch lock can serialize
OpenSwarm creation, but cannot compel unrelated VM supervisors to use it. The
candidate below must refuse ambiguity rather than attach an arbitrary thread.

1. Acquire a root-owned, no-follow lifecycle lock with a fixed deadline. Snapshot
   genuine kernel PIT tasks using PID, process start time and `PF_KTHREAD`.
   Retain existing identities, including tasks owned by other supervisors.
2. Launch only the verified jailer/Firecracker pair, boot the trusted init (or
   pristine trusted snapshot), and obtain the existing owned VMM pidfd. No agent
   workload is admitted during this interval.
3. Find exactly one KVM VM file descriptor in that owned process, duplicate it
   with `pidfd_getfd`, and verify the returned descriptor is a KVM VM file.
   Refuse unsupported/denied duplication, changed VMM identity or ambiguous FDs.
4. Successful pinned Firecracker initialization must have created one persistent
   PIT worker. The after-snapshot must contain exactly one new kernel PIT task.
   Zero or multiple candidates means stop the owned VM and fail admission;
   never move any candidate on that failure path.
5. While holding the duplicated KVM file description, place that exact task in
   the VM cgroup. Verify PID/start time, kernel-task flag, name, cgroup placement
   and original VMM identity before and after the write. Record the helper's
   identity with the owned VM handle; subsequent host checks require the same
   helper and cgroup. The helper's name is only an additional check.
6. Close the duplicate before releasing the launch lock and before any teardown.
   Normal teardown kills the VMM and proves both its cgroup and recorded helper
   are gone. Never send a guessed signal to a kernel task. An error must close
   the duplicate before attempting host cleanup, including cancellation paths.

The FD hold is essential to the ownership argument. The
[pidfd_getfd contract](https://man7.org/linux/man-pages/man2/pidfd_getfd.2.html)
duplicates the same open file description, subject to ptrace permission checks.
In [Linux 6.8 KVM](https://github.com/torvalds/linux/blob/v6.8/virt/kvm/kvm_main.c),
the VM file's final release decrements the VM reference count, and destruction
occurs only at zero. The x86 destruction path invokes
[`kvm_arch_sync_events()`](https://github.com/torvalds/linux/blob/v6.8/arch/x86/kvm/x86.c),
which frees the PIT worker. Holding the owned VM file preserves its worker during
placement even if the VMM exits: this source-derived lifetime argument was also
observed by the initial native diagnostic below. A pidfd by itself does not
keep the helper alive or make a numeric-PID cgroup write race-free.

This proposal depends on the pinned initialization behavior and kernel worker
lifetime. Unexpected kernel behavior, a different architecture or a modified
VMM must refuse admission until reviewed. It must not silently revert to
name-only matching. The global interrupt-period knob is not changed here;
changing it affects unrelated VMs and requires a separate reviewed host policy.

`TimerAccountingProvider` is the strict runtime class. It requires the
reviewed host kernel release and exact Firecracker, jailer and guest-kernel
digests. It retains the helper's full identity with the exact returned handle;
all later admission checks require that helper's identity and cgroup. It never
performs another numeric helper write after publication. Its emergency path
acquires neither the creation lock nor a guest-control lock. The diagnostic
`TimerAccountingCandidate` name aliases this same class. The general
`FirecrackerProvider` remains available for isolated diagnostics and does not
claim timer accounting; the one-box orchestrator explicitly selects the strict
provider for agents and its world/recorder/scorer guest group.

The temporary KVM duplicate is closed before the final membership check and
before a handle can escape. On Linux, a late
[close error](https://man7.org/linux/man-pages/man2/close.2.html) still releases
the descriptor; retrying that number could close an unrelated newly allocated
file. The candidate therefore attempts close once and fails publication on an
error. This is a Linux-specific rule, not a portable POSIX assumption.

## Native evidence and remaining acceptance checks

Use a separate source directory and disposable owned VM IDs/cgroups. No provider
credentials or model calls are needed. Do not modify installed runtime files or
the global host firewall for the first proof.

The initial reproducible diagnostic is `python -m openswarm.sandbox.timer_smoke
<runtime-manifest.json>`, using an isolated source overlay staged through
the deployment tooling's `openswarm-timer-proof.yml`. It checks two-VM ambiguity refusal,
one cold helper's cgroup placement, FD-pinned lifetime and cleanup. On the fresh
worker, `.runs/linux-capacity-rebuild-02/timer-proof-01.json` passed all of these:
two simultaneous genuine helpers caused refusal without either being moved;
the owned helper survived VMM death while the duplicate was held and disappeared
after its final close. Three VMM cohorts were proved empty. The separate explicit
`timer-cgroup-cleanup-01.json` verifies removal of only those empty cgroup
directories; the root-only jails were retained.

The extended candidate entry point is `python -m
openswarm.sandbox.timer_candidate_smoke <runtime-manifest> <stress-manifest>`.
The separate the deployment tooling `openswarm-timer-candidate.yml` builds a static,
trusted guest-root PIT pressure fixture without mounting its image. It never
changes the installed runtime, model service or global timer-period parameter.
Candidate receipts live under `.runs/linux-timer-candidate/`. Attempt 01 passed
the acquisition failure/cancellation cases, cold/restore accounting and a 42 ms
emergency kill with both locks held. Its stress fixture failed to boot because
the builder used `/sbin/init` instead of the pinned `/sbin/swarm-init`; the failed
receipt and complete cleanup observations are retained. That attempt is not a
timer-load proof.

Attempt 02, after correcting that fixture filename, passed all eight cases on
Linux `6.8.0-142-generic`: five injected acquisition/failure cases using real
jailed VMMs, emergency teardown with both locks held, pristine restore with a
fresh helper identity, and bounded timer pressure. The pressure lasted 10.001
seconds; the owned helper accumulated nine scheduler CPU ticks and its shared
VM cgroup recorded 97 additional throttled periods. The existing host minimum
timer period stayed at 200 microseconds. This demonstrates accounting and quota
for that helper and VMM, not attribution of every host hard/soft interrupt cost.
No model calls or arbitrary agent episodes occurred.

The independently collected `after-02.json` found no Firecracker processes,
TAPs, nft rules or populated service/test cohorts. All 18 attempted VM IDs from
both runs retain empty cgroup directories and root-only jails. No VM-file
duplicates or new PIT helpers remained. At that checkpoint the candidate was
opt-in source; the installed 58be238 runtime was unchanged. A later local-only change aligns
failed unpublished-launch cleanup with the existing `Cleanup not fully proven:`
fence-retention marker, with a dedicated regression; it does not change the
native ownership or teardown algorithm exercised by attempt 02.

Reserve an exclusive VM-creation window; the diagnostic also refuses unexpected
concurrent lifecycle activity. Unit tests prove discovery decisions, userspace
name rejection, publication/refusal and cleanup-marker contracts only. Native
receipts establish the observed KVM behavior within the stated host scope.

- Demonstrate one cold jailed trusted guest and one pristine restored guest,
  with helper identities tied to successful VM creation and read back inside
  each VM's cgroup before agent admission.
- Hold the duplicate while deliberately ending the owned VMM. Observe that the
  helper persists with the recorded identity, then disappears only after the
  duplicate is closed. If this lifetime assertion fails, reject this design.
- Deliberately create a second PIT in the discovery interval. Prove ambiguity
  refusal and that neither unowned helper's cgroup was modified. Also reject
  a userspace process with a matching name, a stale PID/start time, missing
  helper, denied FD duplication and a VMM that exits before acquisition.
- Exercise failure and cancellation at each acquisition stage; read back no
  leaked duplicate, VMM, helper or populated cgroup. Empty cgroup directories and
  root-only jails remain retained for explicit owned cleanup. Emergency kill must never wait for
  this creation lock or a guest control lock.
- After attribution is established, run a separate bounded timer-stress guest
  fixture and show aggregate cgroup CPU includes its helper, quota throttling
  occurs, and all owned tasks disappear. An idle helper-placement proof alone
  is not a hostile timer-load resource-bound result.

Primary source snapshots and SHA-256 hashes are retained under
`.runs/security-control-audit/upstream/`; they are research inputs, not vendored
runtime code. The inspected upstream Linux 6.8 source is not an attestation that
Ubuntu's complete patched kernel is identical. Actual target-kernel behavior
and failure paths must be verified before this gate can close.

## Teardown publication review and integration boundary

The independent review of `a4d22cf` found two receipt-publication gaps. The base
provider cached VMM/cgroup success before the candidate's final PIT readback;
a readback exception or concurrent observer could therefore see incomplete
cleanup as success. A failed unpublished launch also attached that weaker
receipt even when a discovered helper had never left the root cgroup.

The strict provider keeps complete teardown receipts in a separate authoritative
store. The base lifecycle now calls `_verify_final_teardown()` after exact VMM
death and an empty cgroup, before network release, pidfd close, active-handle
removal or success caching. Other callers retain the existing base behavior via
a no-op hook. Any helper readback failure records explicit incomplete evidence
and retains the exact handle, pidfd and owned network for recovery. Failed
launches close the placement descriptor first, kill only their
owned VMM, and check both any identified helper and the bounded prelaunch/new
helper difference. A remaining helper, ambiguous ownership or readback error
preserves the exact `Cleanup not fully proven` marker through the runner's
`acquire()` wrapper. The caller must retain its fence. An unrelated supervisor's
new surviving helper can conservatively trigger this refusal; it is never moved
or killed. These additional failure/publication checks have local regressions and were
exercised by the exact-revision eleven-case matrix below; the earlier eight-case
native matrix does not cover them.

Shared bounded identity/lifetime primitives live in `timer_primitives.py`;
runtime accounting does not import a diagnostic entry point. Discovery stops
after 32,768 process-directory entries or 4,096 VMM descriptors. One-box uses the
same strict lifecycle for its agent and world/recorder/scorer VMs; cold and
pristine restore both enter this provider's bootstrap. Installation must preserve
these gates:

- Linux x86_64, the exact reviewed `6.8.0-142-generic` host release, and the
  recorded Firecracker, jailer and guest-kernel SHA-256 values. Unknown targets
  fail before VM creation. Do not turn the release check into a version range;
  retain the target's kernel build/package identity in deployment evidence.
- Both cold and restore paths serialize discovery and close the VM-file duplicate
  before publishing a handle or admitting workload. Later admission readbacks
  verify the retained helper identity and cgroup. Do not hold a lifetime VM-file
  duplicate, which would prevent emergency destruction.
- Shared base teardown should offer a final-verification hook before caching any
  complete proof or releasing owned networking. The timer hook requires helper
  absence and must be independent of the creation lock and guest-control lock.
  The public complete-proof store additionally prevents a concurrent observer
  from seeing any partially published result. Incomplete ownership remains
  available for explicit operator recovery. An early jailer failure without a
  handle still retains incomplete discovery evidence and the fence marker if
  new helper absence cannot be verified; it never invents an owner or kills a
  foreign task.
- The installed receipt must say that VMM tasks and the identified PIT worker
  share the verified cgroup quota. This does not prove that all guest-induced
  hard interrupts, soft interrupts or other host work are bounded. Physical-host
  mitigation admission remains a separate unsatisfied gate on the tested host.

The expanded native matrix adds three cases: final-readback failure retaining
network and ownership, concurrent observation during that hook, and unpublished
placement failure with cleanup-readback denial followed by explicit recovery.
The fifty-guest strict-provider run remains required. The creation lock has a
ten-second wait bound and currently covers the full bootstrap, including
staging; concurrent launch throughput must be measured before widening scheduler
concurrency.


## Exact integration validation: fdf3eaa

The frozen revision `fdf3eaaa6ae519dbc9f0240d3a232efe0094e7da` passed a fresh
Smithers graph: all five targets executed, with 908 tests passed and 20 skipped.
The independently rebuilt wheel was byte-identical, SHA-256
`3b5d7acac0826acc0cae2c02d1c1c5a312b77b859e1324b91b6c7f076b903016`.
The retained worktree and receipts are under `.runs/smithers-fdf3eaa/`; this
remains a development checkpoint, with separately scoped native evidence.

The Git source archive (`2ea70d5c…`) contains 332 regular files and two tracked
symlinks, all checked against that exact commit. The native staging archive
(`79746231…`) is a different five-file package: the wheel, expected inventory,
staging and matrix scripts, and trusted PIT fixture source. Its wheel's 176
package files match the Git archive exactly. `native-preparation.json` records
both full archive digests and these comparisons. The independent native
`after-01.json` calls the latter `candidate_source_archive_sha256`; it denotes
the staging bundle, not another source revision.

Deployment tooling commit `5bea038` staged the wheel offline into
`/opt/openswarm/timer-fdf3eaa-01/venv`. Its locked dependencies are reused from
the unchanged baseline environment because the dependency lock is identical.
Actual imports from UIDs 65010, 65011, 65013, 65014 and 65015 resolve the candidate
package. Baseline package, dependency and worker-profile inventories match
before and after both native tests.

`.runs/linux-timer-integrated/matrix-01.json` passed all eleven cases on the
reviewed kernel and VMM pins. Emergency teardown with the creation and guest
locks held took 41.5 ms. The trusted guest-root PIT fixture ran for 10.001 seconds,
accumulated nine helper CPU ticks and 94 additional throttled periods in the
shared cgroup; the host minimum timer period stayed at 200 microseconds. No
active handles, new helpers or VM-file duplicates remained. The injected
readback failures retained ownership and networking until explicit recovery;
a concurrent observer could not obtain a partial success receipt.

The installed candidate Mac CLI then completed job
`16268b959fcb4e568fcf192ae09d033b`, run `onebox-b3b51b95261f`, with three
Nanocodex guests and the two-guest world bundle. All three participants completed
one episode with exit 0; nine native local-mock calls reconciled to 180,000
simulated nUSD with zero held reservations. World replay agreed on five inputs
and seventeen events. All five guest teardown receipts prove the identified
PIT helper gone in addition to VMM/cohort cleanup.

Independent `after-01.json` readback found no Firecracker processes, PIT helpers,
TAPs or nft tables, and all 109 retained VM/service cohorts empty. The 35 regular
run files were copied and checked against remote SHA-256 values; the controller
result matches the host receipt. `raw-copy-01.json` records that comparison and
archive digest `56d954695535031b8d32d5260906b1b1184add64f88fec31163328b8b4ed1f2b`.
Stage, matrix, readback, controller and raw receipts are retained together under
`.runs/linux-timer-integrated/`.

These results establish the tested VMM-plus-identified-PIT quota and teardown
behavior. They do not bound all guest-induced host interrupt work, satisfy the
separate physical-host mitigation gate, or validate later runtime revisions.

The same frozen candidate subsequently completed the strict fifty-guest run
`onebox-8dc66910002c`. All fifty Nanocodex guests completed one episode, 150
mock calls reconciled with zero held reservations, and independent replay matched
53 inputs and 321 events. Every VMM and identified PIT helper was gone at teardown;
fresh readback found no remaining VMM/PIT, nft table or populated service cgroup.
All 273 regular run files were copied and remote-hash verified. The
third development archive
retains the result, summary, host readback and replayable recording. Its scope
remains VMM plus identified PIT on the pinned profile.
