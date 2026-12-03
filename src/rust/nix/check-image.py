"""Check a built guest drive against the image contract (GUEST_IMAGES_NIX.md, RUST_GUEST.md). Run as root:

  python3 -I check-image.py <image output dir> [<sdk-wheel output dir>]

Mounts <name>.ext4 read-only on a loop device, checks paths, owners and modes, zero setuid/setgid files, every
launches.json row as write-manifest.sh and init check it, the pinned executable digests, the CA bundle digest,
sdk.sha256 (world), the ext4 determinism flags, and runs nanocodex / the world interpreter under chroot. Prints one
JSON object; exits 1 on any failure.
"""
import glob
import hashlib
import json
import os
import stat
import subprocess
import sys
import tempfile

NANOCODEX = "1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869"
PYTHON = "021044895e95be79dc2f110367607e684119afbc8ce75f6f0eec94844e0acec7"


def sha(p):
    return hashlib.sha256(open(p, "rb").read()).hexdigest()


def main(out, wheel_dir=None):
    img = glob.glob(os.path.join(out, "*.ext4"))[0]
    inputs = json.load(open(os.path.join(out, "inputs.json")))
    role = inputs["target"]
    fails, facts = [], {"image": os.path.basename(img), "role": role}

    def need(ok, what):
        if not ok:
            fails.append(what)

    need(sha(img) == open(img + ".sha256").read().strip() == inputs["drive_sha256"], "drive sha256 files agree")
    need(stat.S_IMODE(os.stat(img).st_mode) == 0o444, "drive mode 0444")
    dump = subprocess.run(["dumpe2fs", "-h", img], capture_output=True, text=True).stdout
    feats = next(line for line in dump.splitlines() if line.startswith("Filesystem features:"))
    need("has_journal" not in feats, "no journal")
    for key in ("Filesystem created:", "Last write time:"):
        line = next((x for x in dump.splitlines() if x.startswith(key)), "")
        need(line == "" or "1970" in line, f"{key} is the epoch (dumpe2fs omits a zero creation time)")
    facts["features"] = feats.split(":", 1)[1].split()
    mnt = tempfile.mkdtemp()
    subprocess.run(["mount", "-o", "ro,loop,noload", "-t", "ext4", img, mnt], check=True)
    try:
        def st(p):
            return os.lstat(mnt + p)

        expect = {  # path: (uid, gid, mode)
            "/usr/local/bin/swarm-init": (0, 0, 0o755), "/usr/local/bin/swarm": (0, 0, 0o755),
            "/usr/local/lib/openswarm/write-manifest.sh": (0, 0, 0o755),
            "/etc/openswarm": (0, 0, 0o700), "/etc/openswarm/launches.json": (0, 0, 0o600),
            "/etc/openswarm/image-role": (0, 0, 0o644), "/etc/openswarm/ca-certificates.sha256": (0, 0, 0o644),
            "/etc/ssl/certs/ca-certificates.crt": (0, 0, 0o644), "/etc/ssl/certs": (0, 0, 0o755),
            "/work": (1000, 1000, 0o700), "/root": (0, 0, 0o700), "/run/openswarm": (0, 0, 0o700),
            "/tmp": (0, 0, 0o1777), "/": (0, 0, 0o755),
        }
        if role == "agent" or os.path.exists(mnt + "/usr/local/bin/nanocodex"):
            expect["/usr/local/bin/nanocodex"] = (0, 0, 0o755)
        if role == "world":
            expect["/etc/openswarm/sdk.sha256"] = (0, 0, 0o600)
            expect["/opt/python/bin/python3.12"] = (0, 0, 0o755)
        for p, want in expect.items():
            s = st(p)
            got = (s.st_uid, s.st_gid, stat.S_IMODE(s.st_mode))
            need(got == want, f"{p} is {got[0]}:{got[1]} {got[2]:o}, want {want[0]}:{want[1]} {want[2]:o}")
        need(open(mnt + "/etc/openswarm/image-role").read() == role + "\n", "image-role")
        passwd = open(mnt + "/etc/passwd").read()
        need("agent:x:1000:1000:" in passwd and "runner:x:1001:1001:" in passwd, "passwd agent 1000, runner 1001")
        # Zero setuid/setgid anywhere (files and directories), and no file owned by anyone but root except /work.
        special, foreign = [], []
        for top, dirs, files in os.walk(mnt):
            for n in dirs + files:
                p = os.path.join(top, n)
                s = os.lstat(p)
                if s.st_mode & 0o6000:
                    special.append(p[len(mnt):])
                if (s.st_uid, s.st_gid) != (0, 0) and p != mnt + "/work":
                    foreign.append(p[len(mnt):])
        xattrs = [p[len(mnt):] or "/" for p in [mnt, *(os.path.join(t, n) for t, ds, fs in os.walk(mnt)
                                                       for n in ds + fs)]
                  if os.listxattr(p, follow_symlinks=False)]
        need(not xattrs, f"extended attributes (an ACL overrides the mode): {xattrs[:5]}")
        facts["xattrs"] = len(xattrs)
        need(not special, f"setuid/setgid: {special[:5]}")
        need(not foreign, f"non-root owners: {foreign[:5]}")
        facts["setuid_setgid"] = len(special)
        # launches.json: format, rows, and every row checked as init checks it.
        raw = open(mnt + "/etc/openswarm/launches.json", "rb").read()
        doc = json.loads(raw)
        canon = hashlib.sha256(json.dumps(doc, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        need(canon == inputs["launches_digest"], "launches_digest matches inputs.json")
        want_rows = ["swarm", "sh", "world-host"] if role == "world" else ["swarm", "sh", "nanocodex"]
        need(list(doc["rows"]) == want_rows and doc["v"] == 1 and doc["arch"] == "x86_64", f"rows {list(doc['rows'])}")
        sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
        from image import init_accepts  # swarm-init's ROOTS/EXACT path rule
        for ident, row in doc["rows"].items():
            need(init_accepts(row["path"]), f"row {ident}: {row['path']} is a path swarm-init accepts")
            p = mnt + row["path"]
            s = os.lstat(p)
            need(stat.S_ISREG(s.st_mode) and s.st_uid == 0 and s.st_nlink == 1 and not s.st_mode & 0o022,
                 f"row {ident}: regular, root's, one link, not g/o-writable")
            need(open(p, "rb").read(4) == b"\x7fELF", f"row {ident}: ELF")
            need(sha(p) == row["sha256"], f"row {ident}: sha256")
        facts["launches_digest"] = canon
        facts["rows"] = {k: v["path"] for k, v in doc["rows"].items()}
        ca = sha(mnt + "/etc/ssl/certs/ca-certificates.crt")
        need(ca == open(mnt + "/etc/openswarm/ca-certificates.sha256").read().strip() == inputs["ca_bundle_sha256"],
             "CA bundle digest")
        if os.path.exists(mnt + "/usr/local/bin/nanocodex"):
            need(sha(mnt + "/usr/local/bin/nanocodex") == NANOCODEX, "nanocodex sha256")
            r = subprocess.run(["chroot", mnt, "/usr/local/bin/nanocodex", "--help"], capture_output=True, text=True)
            need(r.returncode == 0, f"nanocodex --help under chroot: {r.returncode} {r.stderr[-200:]}")
            facts["nanocodex_runs"] = r.returncode == 0
        r = subprocess.run(["chroot", mnt, "/bin/sh", "-c", "echo ok; /bin/bash -c 'ls / | grep -qx usr && echo ok'"],
                           capture_output=True, text=True)
        need(r.stdout == "ok\nok\n", f"sh and bash run (the chroot has an empty /dev): {r.stdout!r} {r.stderr[-200:]}")
        # The launch rows run as uid 1000 in the guest: exec each as that uid, cwd /work.
        as_agent = ["chroot", "--userspec=1000:1000", mnt]
        r = subprocess.run(as_agent + ["/bin/sh", "-c", "cd /work && /bin/bash -c 'echo ok' && "
                                       "/usr/local/bin/swarm-init --help >/dev/null 2>&1; echo $?"],
                           capture_output=True, text=True)
        need(r.stdout.startswith("ok\n"), f"uid 1000 runs sh, bash: {r.stdout!r} {r.stderr[-200:]}")
        need(r.stdout.strip().endswith(("0", "1", "2")), f"uid 1000 execs swarm-init: {r.stdout!r}")
        rows_run = {}
        for ident, row in doc["rows"].items():
            argv = {"world-host": [row["path"], "-IB", "-c", "import openswarm.host"],
                    "sh": [row["path"], "-c", "true"]}.get(ident, [row["path"], "--help"])
            rr = subprocess.run(as_agent + argv, capture_output=True, text=True)
            rows_run[ident] = rr.returncode != 126 and "Permission denied" not in rr.stderr
            if ident in ("sh", "world-host", "nanocodex"):
                need(rr.returncode == 0, f"uid 1000 runs row {ident}: {rr.returncode} {rr.stderr[-200:]}")
            else:
                need(rows_run[ident], f"uid 1000 can exec row {ident}: {rr.stderr[-200:]}")
        facts["rows_exec_as_uid_1000"] = rows_run
        if role == "world":
            need(sha(mnt + "/opt/python/bin/python3.12") == PYTHON, "python3.12 sha256")
            sdk = open(mnt + "/etc/openswarm/sdk.sha256").read()
            need(sdk == inputs["sdk_wheel_sha256"] + "\n", "sdk.sha256 matches inputs.json")
            if wheel_dir:
                whl = glob.glob(os.path.join(wheel_dir, "openswarm-*.whl"))[0]
                need(sha(whl) + "\n" == sdk, "sdk.sha256 is the wheel's digest")
            r = subprocess.run(["chroot", mnt, "/opt/python/bin/python3.12", "-IB", "-c",
                                "import openswarm.host, sys; print(sys.prefix)"], capture_output=True, text=True)
            need(r.returncode == 0 and r.stdout.strip() == "/opt/python", f"world-host imports the SDK: {r.stderr[-300:]}")
            pyc = glob.glob(mnt + "/opt/python/lib/python3.12/site-packages/openswarm/**/*.pyc", recursive=True)
            need(not pyc, "no SDK .pyc")
            facts["sdk_sha256"] = sdk.strip()
    finally:
        subprocess.run(["umount", mnt], check=True)
        os.rmdir(mnt)
    facts["drive_sha256"] = inputs["drive_sha256"]
    facts["ok"] = not fails
    facts["failures"] = fails
    print(json.dumps(facts, indent=1, sort_keys=True))
    return 0 if not fails else 1


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
