"""`openswarm-host`: build-kit | setup | run | view | export | recover | close | status | simulate.

    openswarm-host setup trial-3 --host root@203.0.113.7 --identity ~/.ssh/host_ed25519 \
        --known-hosts ./known_hosts --spec SPEC --kit KIT --kit-digest HEX
    openswarm-host run trial-3
    openswarm-host view trial-3
    openswarm-host export trial-3     # or, when execute never succeeded: openswarm-host recover trial-3
    openswarm-host close trial-3

The contract: a Linux/KVM x86_64 host you can reach as root over SSH with a pinned host key.
Creating and destroying hosts is outside OpenSwarm. Every verb is resumable. Outputs are JSON on
stdout. Exit codes: 0 success, 2 typed refusal (the code is printed), 1 unexpected error.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import tempfile
from pathlib import Path

from . import buildkit, deploy, workflow
from .core import RID, Refusal, Run, mint_rid, read_json, sha256_file
from .remote import SSH, FakeRemote, Local
from .simulate import fixture_plans, fixture_resolved_plan, make_fixture_kit, simulated_worker

DEFAULT_RUNS = workflow.REPO / ".runs" / "host"
DEFAULT_POLICY = workflow.SRC / "native-fixture" / "policy.example.json"
# None: the kit's own planner (`openswarm native kit plan`) runs on the run host; a command overrides it.
DEFAULT_ADMISSION = None


def open_run(runs: Path, run_id: str) -> Run:
    run = Run(runs / run_id)
    if run.config.get("simulated"):
        workers = []

        def fake_remote(r, user):
            if not workers:
                workers.append(simulated_worker(r))
            return FakeRemote(workers[0], user)

        run.remote_factory = fake_remote
    elif run.config.get("host") == "local":
        run.remote_factory = lambda r, user: Local(user)
    else:
        run.remote_factory = lambda r, user: SSH(r, user)
    return run


def new_config(args, scratch: Path = None) -> dict:
    """The frozen run config. A custom world's drive is built (or copied from --world-drive) into
    `scratch/world.drive`; the caller moves it into the run directory."""
    local = args.host == "local"  # already on the worker: no SSH identity or host key
    for name in ("host", "identity", "known_hosts", "spec", "kit", "kit_digest"):
        if local and name in ("identity", "known_hosts"):
            continue
        if not getattr(args, name):
            raise Refusal("missing-prerequisite", f"a new run needs --{name.replace('_', '-')}")
    spec_path = Path(args.spec).resolve()
    if not spec_path.is_file():
        raise Refusal("missing-prerequisite", f"spec {spec_path} does not exist")
    kit_path = Path(args.kit).resolve()
    kit = workflow.verify_kit_local(kit_path, args.kit_digest,
                                    manifest_only=bool(getattr(args, "kit_on_host", None)))
    manifest = kit.get("world_manifest")
    legacy = workflow.legacy_world_kit(kit)
    chosen = getattr(args, "resolver", None)
    if chosen is None and local and (kit_path / "artifacts" / "openswarm").is_file():
        chosen = str(kit_path / "artifacts" / "openswarm")  # on the worker the kit's own binary resolves
    if chosen == "host" and (not getattr(args, "kit_on_host", None) or local):
        raise Refusal("bad-input", "--resolver host needs --kit-on-host (the kit's binary is on the host)")

    def host_remote(tmp):
        from . import buildkit
        config = buildkit.ssh_config(Path(tmp), args.host, str(Path(args.identity).expanduser().resolve()),
                                     str(Path(args.known_hosts).expanduser().resolve()))
        return SSH(config=config, alias="osw-build")
    world, drive = None, None
    supplied = getattr(args, "world_drive", None)
    if legacy and supplied:
        raise Refusal("kit-mismatch", "this kit was built for one world; it takes no --world-drive "
                      "(kits now carry no world: src/docs/WORLD_DRIVES.md)")
    if not legacy and not getattr(args, "simulated", False):
        scratch = scratch or Path(tempfile.mkdtemp(prefix="osw-world-"))
        drive = scratch / workflow.WORLD_DRIVE
        if supplied:
            drive.write_bytes(Path(supplied).read_bytes())
            world = workflow.world_identity(drive)
        elif chosen == "host":  # the kit's binary builds it on the host from the uploaded world sources
            with tempfile.TemporaryDirectory(prefix="openswarm-drive-") as tmp:
                world = workflow.build_world_drive_on_host(spec_path, host_remote(tmp), args.kit_on_host, kit,
                                                           drive)
        else:
            world = workflow.build_world_drive(spec_path, chosen, drive)
        if world is None:
            drive = None
    if getattr(args, "simulated", False):
        plan, resolver = fixture_resolved_plan(spec_path.read_text()), {"simulated": True}
    else:
        if chosen == "host":  # the kit's binary resolves on the host that keeps the kit (a Mac has none)
            with tempfile.TemporaryDirectory(prefix="openswarm-resolve-") as tmp:
                kit["_manifest_path"] = str(kit_path / "kit.json")
                plan, resolver = workflow.resolve_spec_on_host(spec_path, host_remote(tmp), args.kit_on_host, kit,
                                                               args.kit_digest, manifest, drive)
                kit.pop("_manifest_path", None)
        else:
            plan, resolver = workflow.resolve_spec(spec_path, chosen, manifest, kit_path / "kit.json",
                                                   args.kit_digest, drive)
    workflow.check_kit_plan(plan, kit)
    spec = workflow.spec_summary(plan["spec"])
    policy = Path(args.policy).resolve()
    # the run's rid (LIVE_API §3), minted by `run --on` at the plan; a bare `setup` mints one here
    rid = getattr(args, "rid", None) or mint_rid()
    if not RID.match(rid):
        raise Refusal("bad-input", "--rid: a 26-character ULID")
    return {
        "host": args.host,
        "rid": rid,
        # `--no-archive`: the native controller writes the plan's archive block as disabled (ARCHIVE_CONTRACT.md §3)
        "no_archive": bool(getattr(args, "no_archive", False)),
        "identity": None if local else str(Path(args.identity).expanduser().resolve()),
        "known_hosts": None if local else str(Path(args.known_hosts).expanduser().resolve()),
        "spec": {"path": str(spec_path), "sha256": sha256_file(spec_path), "summary": spec,
                 "resolved_plan": plan, "resolver": resolver},
        "kit": {"path": str(kit_path), "digest": args.kit_digest,
                **({"on_host": args.kit_on_host} if getattr(args, "kit_on_host", None) else {})},
        "provider_key_file": str(Path(args.provider_key_file).resolve()) if args.provider_key_file else None,
        "faults": workflow.read_faults(getattr(args, "faults", None)),
        "policy": {"path": str(policy), "sha256": sha256_file(policy)},
        "admission_command": args.admission_command,
        "expect_actions": args.expect_actions,
        "world": world,
        "simulated": bool(getattr(args, "simulated", False)),
        "claims": workflow.controller_claims(getattr(args, "lock_sha256", None), getattr(args, "kit_pin", None),
                                             args.kit_digest),
        # a plugin lease's end (unix seconds), from `run --on`: the controller's wait ends EXPORT_RESERVE_S before
        # it (workflow.controller_deadline_s). Absent for hosts without a lease
        **({"lease_expires_at": float(args.lease_expires_at)}
           if getattr(args, "lease_expires_at", None) is not None else {}),
    }


def cmd_setup(args):
    runs = Path(args.runs_root)
    root = runs / args.run_id
    if not (root / "config.json").exists() or args.host:
        with tempfile.TemporaryDirectory(prefix="osw-world-") as scratch:
            config = new_config(args, Path(scratch))
            Run.create(root, config)
            built = Path(scratch) / workflow.WORLD_DRIVE
            if config.get("world") and not (root / workflow.WORLD_DRIVE).exists():
                (root / workflow.WORLD_DRIVE).write_bytes(built.read_bytes())
    run = open_run(runs, args.run_id)
    receipts = workflow.phase(run, "setup")
    return {"run_id": run.id, "phase": "setup", "ok": True, "host": run.config["host"],
            "steps": [r["step"] for r in receipts]}


def cmd_phase(name):
    def handler(args):
        run = open_run(Path(args.runs_root), args.run_id)
        receipts = workflow.phase(run, name)
        return {"run_id": run.id, "phase": name, "ok": True,
                "steps": {r["step"]: r.get("data") for r in receipts}}
    return handler


def cmd_status(args):
    return workflow.status(open_run(Path(args.runs_root), args.run_id))


def cmd_view(args):
    run = open_run(Path(args.runs_root), args.run_id)
    viz = Path(args.viz) if args.viz else workflow.stage_viewer(workflow.viewer_source())
    command = workflow.viewer_command(run, viz, port=args.port, allow_hosts=getattr(args, "allow_host", None) or ())
    if args.print_only:
        return command
    os.execve(command["argv"][0], command["argv"], dict(os.environ, **command["env"]))


def cmd_build_kit(args):
    return buildkit.build(host=args.host, identity=args.identity, known_hosts=args.known_hosts,
                          commit=args.commit, out_root=Path(args.out), check_only=args.check,
                          world=args.world, keep_on_host=args.keep_on_host)


def cmd_fixture_plans(args):
    probe = read_json(Path(args.probe))
    print(json.dumps(fixture_plans(probe["observed_utc"], args.agents)))
    raise SystemExit(0)


def cmd_simulate(args):
    """Every verb against a scripted host in a temporary directory; proves contracts only."""
    base = Path(tempfile.mkdtemp(prefix="osw-host-sim-"))
    kit = base / "kit"
    digest = make_fixture_kit(kit)
    spec = base / "spec.toml"
    spec.write_text((workflow.SRC / "native" / "specs" / "nanocodex-5-mock.toml").read_text())
    identity = base / "id_ed25519"
    identity.write_text("simulated\n")
    identity.chmod(0o600)
    known = base / "known_hosts"
    known.write_text("192.0.2.10 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeSimulatedHostKeyOnlyForTests0000\n")
    entry = Path(__file__).resolve().parents[1] / "openswarm-host"
    ns = argparse.Namespace(
        runs_root=str(base / "runs"), run_id="sim-1", host="root@192.0.2.10", identity=str(identity),
        known_hosts=str(known), spec=str(spec), kit=str(kit), kit_digest=digest,
        policy=str(DEFAULT_POLICY), provider_key_file=None, expect_actions=None, simulated=True,
        admission_command=f"{sys.executable} -I {entry} _fixture-plans {{probe}} {{agents}}")
    result = {"base": str(base), "setup": cmd_setup(ns)["ok"], "run": cmd_phase("run")(ns)["ok"]}
    try:
        cmd_phase("export")(ns)
        result["export"] = "accepted"
    except Refusal as refusal:
        result["export"] = f"refused as expected for simulated evidence ({refusal.code})"
    result["close"] = cmd_phase("close")(ns)["steps"]["close"]
    return result


def parser():
    p = argparse.ArgumentParser(prog="openswarm-host", description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--runs-root", default=str(DEFAULT_RUNS))
    sub = p.add_subparsers(dest="verb", required=True)

    bk = sub.add_parser("build-kit", help="build and pack a native kit on an x86_64 build host")
    bk.add_argument("--host", required=True, help="root@address of a disposable x86_64 Ubuntu 24.04 host")
    bk.add_argument("--identity", required=True)
    bk.add_argument("--known-hosts", required=True)
    bk.add_argument("--commit", default="HEAD", help="committed source to build (no dirty trees)")
    bk.add_argument("--out", default=str(workflow.REPO / ".runs" / "kits"))
    bk.add_argument("--check", action="store_true", help="local and remote first-stage checks only")
    bk.add_argument("--world", help="ignored for one release: kits carry no world; each run builds its own "
                    "world drive (src/docs/WORLD_DRIVES.md)")
    bk.add_argument("--keep-on-host", action="store_true",
                    help="download only kit.json; the kit stays on this host for a run there (setup --kit-on-host)")
    bk.set_defaults(handler=cmd_build_kit)

    setup = sub.add_parser("setup", help="preflight, connect, probe, admit, transfer")
    setup.add_argument("run_id")
    setup.add_argument("--rid", help="the run's rid, a ULID `openswarm run --on` minted at the plan; minted here when absent")
    setup.add_argument("--no-archive", action="store_true", help="this run opts out of the spec's [archive]")
    setup.add_argument("--host", help="root@address of the Linux/KVM x86_64 host")
    setup.add_argument("--identity", help="private key for root on the host (mode 0600)")
    setup.add_argument("--known-hosts", help="known_hosts file that already pins the host key")
    setup.add_argument("--spec")
    setup.add_argument("--kit")
    setup.add_argument("--kit-digest")
    setup.add_argument("--resolver", help="local Rust openswarm binary; otherwise OPENSWARM_RESOLVER or PATH")
    setup.add_argument("--world-drive", help="this run's world drive (`openswarm world drive`); by default the "
                       "resolver builds it from the spec's custom world (src/docs/WORLD_DRIVES.md)")
    setup.add_argument("--kit-on-host", help="the kit's directory on the host itself (build-kit --keep-on-host): "
                       "--kit then needs only kit.json, and transfer copies on the host and reads every pin back")
    setup.add_argument("--provider-key-file", help="real-provider key file (0600); sealed on the host only")
    setup.add_argument("--policy", default=str(DEFAULT_POLICY), help="reviewed admission policy JSON")
    setup.add_argument("--admission-command", default=DEFAULT_ADMISSION,
                       help="override the kit's planner with a local command; placeholders {probe} {policy} "
                            "{artifacts} {repo} {agents}")
    setup.add_argument("--expect-actions", type=int, help="exact accepted ping count for verify_native.py")
    setup.set_defaults(handler=cmd_setup)

    for verb, text in (("run", "prepare, register, egress, execute"),
                       ("export", "fetch, hash and verify evidence; host cleanup readback"),
                       ("recover", "after a run whose execute never succeeded: ownership check, stop, cleanup "
                                   "readback and diagnostics under one deadline, with an unresolved list"),
                       ("close", "revoke and delete the run's controller key")):
        s = sub.add_parser(verb, help=text)
        s.add_argument("run_id")
        s.set_defaults(handler=cmd_phase(verb))

    sv = sub.add_parser("salvage", help="best effort: copy a failed run's evidence before the host goes (unverified)")
    sv.add_argument("run_id")
    sv.set_defaults(handler=lambda args: workflow.salvage(open_run(Path(args.runs_root), args.run_id)))

    st = sub.add_parser("status", help="receipts for one run")
    st.add_argument("run_id")
    st.set_defaults(handler=cmd_status)

    view = sub.add_parser("view", help="mirror the run record into the local viewer (the carried copy of openswarm-viewer src/viewer)")
    view.add_argument("run_id")
    view.add_argument("--viz", help="the tap to run (default: OPENSWARM_VIZ, else the carried viewer, staged)")
    view.add_argument("--print", dest="print_only", action="store_true")
    view.add_argument("--port", type=int, default=8787, help="the viewer's local port")
    view.add_argument("--allow-host", action="append", metavar="NAME[:PORT]",
                      help="a further Host the viewer answers to (osviz serve --allow-host); repeatable")
    view.set_defaults(handler=cmd_view)

    sim = sub.add_parser("simulate", help="every verb against a scripted host; proves contracts only")
    sim.set_defaults(handler=cmd_simulate)

    deploy.parser(sub)  # run --on, ps, logs, stop, down: reached through `openswarm`, which prints for itself

    fixture = sub.add_parser("_fixture-plans")
    fixture.add_argument("probe")
    fixture.add_argument("agents", type=int)
    fixture.set_defaults(handler=cmd_fixture_plans)
    return p


def main(argv=None):
    args = parser().parse_args(argv)
    try:
        result = args.handler(args)
        if getattr(args, "raw", False):  # the verb printed its own screen; its result is the exit code
            return result
    except Refusal as refusal:
        if getattr(args, "raw", False):
            print(f"openswarm: {refusal.code}: {str(refusal).split(': ', 1)[-1]}", file=sys.stderr)
            return 2
        print(json.dumps({"ok": False, "refusal": refusal.code, "message": str(refusal)}))
        return 2
    print(json.dumps(result, indent=2, sort_keys=True, default=str))
    return 0
