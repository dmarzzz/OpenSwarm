"""`openswarm-host build-kit`: committed source -> native kit, on a disposable x86_64 build host.

Re-run it whenever the code is ready. One commit maps to one kit under
`.runs/kits/<commit>/`: a verified existing kit is reused without contacting any host, and the
remote build resumes at its first unstamped stage (src/host/worker/build_kit.sh). Only a
committed tree is built: a git bundle of the named ref is cloned on the build host and the exact
commit checked out, so a dirty checkout never leaks into a kit and the binaries embed the real
commit (src/rust/bin/openswarm/build.rs reads it from git).
"""
from __future__ import annotations

import subprocess
import time
from pathlib import Path

from .core import Refusal, read_json, sha256_file, write_atomic
from .remote import SSH, Retrying, detached, host_key_pinned, split_host
from .workflow import REPO, WORKER, carried_source, last_json, remote_ok, verify_kit_local

REMOTE = "/opt/openswarm-build"


def resolve_commit(ref: str) -> str:
    out = subprocess.run(["git", "-C", str(REPO), "rev-parse", "--verify", f"{ref}^{{commit}}"],
                         capture_output=True, text=True)
    if out.returncode:
        raise Refusal("bad-input", f"{ref} is not a commit in {REPO}")
    return out.stdout.strip()


def kit_source_of(ref: str, carried: bool) -> str | None:
    """The kit source id (workflow.kit_source) of what was built: the binary's own when it carried the source,
    else git's answer for the ref; None when neither can say (an older checkout layout)."""
    from .workflow import kit_source
    try:
        return kit_source("HEAD" if carried else ref)
    except Refusal:
        return None


def ssh_config(out: Path, host: str, identity: str, known_hosts: str) -> Path:
    _, addr = split_host(host)
    identity, known_hosts = Path(identity).expanduser().resolve(), Path(known_hosts).expanduser().resolve()
    if not identity.is_file() or identity.stat().st_mode & 0o077:
        raise Refusal("secret-exposure", f"--identity {identity} must exist with mode 0600")
    if not known_hosts.is_file() or not host_key_pinned(known_hosts, addr):
        raise Refusal("unpinned-host-key", f"{known_hosts} has no entry for {addr}")
    path = out / "ssh_config"
    path.write_text("\n".join([
        "Host osw-build", f"  HostName {addr}", "  User root", f"  IdentityFile {identity}",
        f"  UserKnownHostsFile {known_hosts}", "  GlobalKnownHostsFile /dev/null", "  StrictHostKeyChecking yes", "  IdentitiesOnly yes",
        "  ForwardAgent no", "  ServerAliveInterval 30", "  ConnectTimeout 5", ""]))
    path.chmod(0o600)
    return path


def wait_for_ssh(remote, sleep, attempts: int = 120, pause: float = 3.0):
    """A just-provisioned host refuses SSH until its sshd is up (setup's `connect` waits the same way). Short
    attempts (the ssh_config's ConnectTimeout, a 15 s bound here) and a short pause: on a fresh droplet sshd
    answers within seconds of `up`, and every second here is on the user's clock (up to 6 min in all)."""
    for attempt in range(1, attempts + 1):
        if remote.run("true", timeout=15).rc == 0:
            return attempt
        if attempt == attempts:
            raise Refusal("host-unreachable", "SSH with the pinned host key never succeeded")
        sleep(pause)


def build(host, identity, known_hosts, commit, out_root: Path, check_only=False, transport=None, world=None,
          sleep=time.sleep, keep_on_host=False):
    # `openswarm` carries a git bundle of the commit it was built from: HEAD is that commit, no checkout needed
    carried = carried_source() if commit == "HEAD" else None
    ref, commit = commit, carried[0] if carried else resolve_commit(commit)
    # A kit carries no world: one kit runs any world from a per-run drive (src/docs/WORLD_DRIVES.md).
    # `world` is accepted for one release so existing callers keep working; it changes nothing.
    del world
    key = commit
    # a kit kept on its host belongs to that host: its local record is keyed by the address too
    out = Path(out_root) / (key + (f"-onhost-{split_host(host)[1]}" if keep_on_host else ""))
    out.mkdir(parents=True, exist_ok=True, mode=0o700)
    receipt_path = out / "build-kit.json"
    if receipt_path.exists() and not check_only:
        receipt = read_json(receipt_path)
        verify_kit_local(out / "kit", receipt["kit_digest"], manifest_only=bool(receipt.get("kit_on_host")))
        return dict(receipt, reused=True)
    # a given transport (`Local` for `run --on local`) needs no SSH identity or host key
    remote = Retrying(transport or SSH(config=ssh_config(out, host, identity, known_hosts), alias="osw-build"), sleep)
    wait_for_ssh(remote, sleep)
    work = f"{REMOTE}/{commit}"
    remote_ok(remote.run(f"install -d -m 0755 {REMOTE} {work}"), "build directory")  # builder traverses it
    for name in ("build_kit.sh", "render_registration.py"):
        data = (WORKER / name).read_bytes()
        remote_ok(remote.run(f"install -d -m 0755 {work} && cat > {work}/{name} && chmod 0500 {work}/{name}",
                             stdin=data), f"upload {name}")
    checked = remote.run(f"bash {work}/build_kit.sh check")
    result = last_json(checked.text) if checked.text.strip() else {"ok": False, "failed": ["no output"]}
    write_atomic(out / "build-check.json", result)
    if checked.rc != 0 or not result.get("ok"):
        raise Refusal("build-host-not-admitted", f"build host checks failed: {result.get('failed')}")
    if check_only:
        return {"commit": commit, "check": result, "built": False}
    bundle = carried[1] if carried else out / "source.bundle"
    if not bundle.exists():
        made = subprocess.run(["git", "-C", str(REPO), "bundle", "create", str(bundle), ref],
                              capture_output=True)
        if made.returncode:
            raise Refusal("bad-input", f"cannot bundle {ref}; pass a branch, tag or HEAD "
                          "(a bare commit id has no ref to bundle)")
    bundle_sha = sha256_file(bundle)
    remote_ok(remote.run(f"cat > {work}/source.bundle", stdin_path=bundle, timeout=1800), "source upload")
    # detached on the host: the build (15+ minutes) survives a dropped controller connection, and a rerun
    # resumes it at its first unstamped stage
    built = detached(remote, f"bash {work}/build_kit.sh build {commit} {bundle_sha}",
                     f"{work}/build.rc", f"{work}/build.log", sleep, 4 * 3600, restart_if_dead=True)
    (out / "build.log").write_bytes(built.out + built.err)
    remote_ok(built, "build_kit.sh build", "build-failed")
    remote_digest = last_json(built.text)["kit_digest"]
    kit = out / "kit"
    if keep_on_host:  # only the manifest comes down; its digest pins every artifact the host keeps
        kit.mkdir(parents=True, exist_ok=True, mode=0o700)
        if (kit / "kit.json").exists():
            (kit / "kit.json").unlink()
        remote_ok(remote.fetch(f"{work}/kit/kit.json", kit / "kit.json"), "kit manifest")
    else:
        remote_ok(remote.pull_tree(f"{work}/kit", kit), "kit download")
    if (out / "build-receipt.json").exists():
        (out / "build-receipt.json").unlink()
    remote_ok(remote.fetch(f"{work}/build-receipt.json", out / "build-receipt.json"), "build receipt")
    verify_kit_local(kit, remote_digest, manifest_only=keep_on_host)
    receipt = {"schema": "openswarm.host.build-kit-local.v1", "commit": commit, "kit": str(kit),
               "kit_digest": remote_digest, "kit_source": kit_source_of(ref, carried is not None),
               "ref": ref, "source_bundle_sha256": bundle_sha,
               "remote_receipt_sha256": sha256_file(out / "build-receipt.json"),
               "independent_local_verify": not keep_on_host,
               "kit_on_host": f"{work}/kit" if keep_on_host else None}
    write_atomic(receipt_path, receipt)
    on_host = f" --kit-on-host {work}/kit" if keep_on_host else ""
    return dict(receipt, reused=False,
                next=f"openswarm-host setup <run> --kit {kit} --kit-digest {remote_digest}{on_host} ...")

