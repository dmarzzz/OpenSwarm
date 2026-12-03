"""Offline tests for openswarm-target-gcp against a scripted `gcloud` (no Google Cloud account touched).

    python3 -m unittest src/targets/gcp/test_target_gcp.py
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
PLUGIN = HERE / "openswarm-target-gcp"

# A scripted gcloud: state in $FAKE_STATE (JSON), every call appended to $FAKE_LOG.
FAKE = r'''#!/usr/bin/env python3
import json, os, sys
state_path = os.environ["FAKE_STATE"]
state = json.load(open(state_path)) if os.path.exists(state_path) else {"instances": {}, "firewalls": {}}
args = [a for a in sys.argv[1:] if a != "--quiet"]
open(os.environ["FAKE_LOG"], "a").write(json.dumps(args) + "\n")
def flag(name, default=None):
    for i, a in enumerate(args):
        if a == name:
            return args[i + 1]
        if a.startswith(name + "="):
            return a.split("=", 1)[1]
    return default
def save(): json.dump(state, open(state_path, "w"))
def notfound(what):
    sys.stderr.write(f"ERROR: (gcloud) The resource '{what}' was not found\n"); sys.exit(1)
cmd = args[:3]
if args[:2] == ["config", "get-value"]:
    print(""); sys.exit(0)
if cmd == ["compute", "firewall-rules", "create"]:
    state["firewalls"][args[3]] = {"source": flag("--source-ranges")}; save(); print("[]"); sys.exit(0)
if cmd == ["compute", "firewall-rules", "update"]:
    state["firewalls"][args[3]]["source"] = flag("--source-ranges"); save(); sys.exit(0)
if cmd == ["compute", "firewall-rules", "delete"]:
    state["firewalls"].pop(args[3], None); save(); sys.exit(0)
if cmd == ["compute", "firewall-rules", "describe"]:
    if args[3] not in state["firewalls"]: notfound(args[3])
    print(args[3]); sys.exit(0)
if cmd == ["compute", "instances", "create"]:
    zone = flag("--zone")
    if zone in os.environ.get("FAKE_EXHAUSTED", "").split(","):
        sys.stderr.write("ERROR: (gcloud.compute.instances.create) Could not fetch resource: - The zone 'x' does not have enough resources available to fulfill the request. ZONE_RESOURCE_POOL_EXHAUSTED\n"); sys.exit(1)
    state["instances"][args[3]] = {"zone": zone, "machine": flag("--machine-type"), "args": args,
                                   "nested": "--enable-nested-virtualization" in args}
    save(); print("[]"); sys.exit(0)
if cmd == ["compute", "instances", "describe"]:
    i = state["instances"].get(args[3])
    if i is None: notfound(args[3])
    fmt = flag("--format", "")
    if fmt == "json":
        print(json.dumps({"networkInterfaces": [{"accessConfigs": [{"natIP": "203.0.113.9"}]}]}))
    elif "status" in fmt: print("RUNNING")
    else: print(args[3])
    sys.exit(0)
if cmd == ["compute", "instances", "get-serial-port-output"]:
    kvm = os.environ.get("FAKE_KVM", "yes")
    text = ("OSW-KERNEL installing 6.8.0-142-generic\n...reboot...\nOSW-READY kernel=6.8.0-1015-gcp kvm=yes\n"
            f"OSW-READY kernel=6.8.0-142-generic kvm={kvm}\n")
    print(json.dumps({"contents": text, "next": len(text)})); sys.exit(0)
if cmd == ["compute", "instances", "get-guest-attributes"]:
    print(json.dumps([{"key": "ssh-ed25519", "namespace": "hostkeys", "value": "AAAAC3NzaC1lZDI1NTE5AAAAIFAKE"}])); sys.exit(0)
if cmd == ["compute", "instances", "stop"]:
    state["instances"][args[3]]["stopped"] = True; save(); sys.exit(0)
if cmd == ["compute", "images", "create"]:
    state.setdefault("images", []).append({"name": args[3], "description": flag("--description"), "status": "READY"})
    save(); sys.exit(0)
if cmd == ["compute", "images", "list"]:
    import re as _re
    pat = flag("--filter", "name~^").split("~", 1)[1]
    print(json.dumps([i for i in state.get("images", []) if _re.match(pat, i["name"])])); sys.exit(0)
if cmd == ["compute", "instances", "delete"]:
    state["instances"].pop(args[3], None); save(); sys.exit(0)
sys.stderr.write(f"fake gcloud: unhandled {args}\n"); sys.exit(3)
'''


class Plugin(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="osw-gcp-"))
        shutil.copy(PLUGIN, self.tmp / "openswarm-target-gcp")
        (self.tmp / "gcloud").write_text(FAKE)
        (self.tmp / "gcloud").chmod(0o755)
        self.env = dict(os.environ, OPENSWARM_GCP_GCLOUD=str(self.tmp / "gcloud"),
                        OPENSWARM_GCP_PROJECT="osw-test", OPENSWARM_GCP_ZONES="us-central1-a,us-central1-b",
                        OPENSWARM_GCP_READY_TIMEOUT_S="20",
                        FAKE_STATE=str(self.tmp / "state.json"), FAKE_LOG=str(self.tmp / "log.jsonl"))

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def call(self, op, **req):
        out = subprocess.run([sys.executable, "-B", str(self.tmp / "openswarm-target-gcp")],
                             input=json.dumps(dict(req, protocol="openswarm.target/1", op=op)),
                             capture_output=True, text=True, env=self.env, timeout=60)
        return json.loads(out.stdout)

    def calls(self):
        return [json.loads(l) for l in (self.tmp / "log.jsonl").read_text().splitlines()]

    def state(self):
        return json.loads((self.tmp / "state.json").read_text())

    def test_plan_picks_the_smallest_nested_machine_that_fits(self):
        r = self.call("plan", need={"vcpus": 20, "memory_mib": 80 * 1024})
        self.assertTrue(r["ok"], r)
        self.assertEqual(r["size"], "n2-standard-32")
        self.assertEqual(r["kvm"], "nested virtualization")
        self.env["OPENSWARM_GCP_MACHINE"] = "metal"
        self.assertEqual(self.call("plan", need={"vcpus": 20})["size"], "c3-standard-192-metal")
        r = self.call("plan", need={"vcpus": 4000})
        self.assertFalse(r["ok"])

    def test_up_falls_through_an_exhausted_zone_waits_for_the_kernel_and_pins_the_host_key(self):
        self.env["FAKE_EXHAUSTED"] = "us-central1-a"
        r = self.call("up", lease="l1", need={"vcpus": 16, "memory_mib": 32768, "disk_gib": 80}, ttl_s=3600,
                      root_public_key="ssh-ed25519 AAAAroot me", ssh_cidr="198.51.100.7/32")
        self.assertTrue(r["ok"], r)
        self.assertEqual((r["host"], r["port"], r["region"], r["size"]),
                         ("203.0.113.9", 22, "us-central1-b", "n2-standard-16"))
        self.assertEqual(r["host_key"], "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFAKE")
        create = [c for c in self.calls() if c[:3] == ["compute", "instances", "create"]][-1]
        line = " ".join(create)
        for want in ("--enable-nested-virtualization", "--max-run-duration 3600s",
                     "--instance-termination-action DELETE", "block-project-ssh-keys=TRUE",
                     "enable-guest-attributes=TRUE", "--tags osw-l1", "--image-family ubuntu-2404-lts-amd64"):
            self.assertIn(want, line)
        self.assertEqual(self.state()["firewalls"]["osw-l1"]["source"], "198.51.100.7/32")
        userdata = (self.tmp / "leases/l1/user-data").read_text()
        self.assertIn("linux-image-6.8.0-142-generic", userdata)
        self.assertIn("AAAAroot", userdata)
        # status: up, and the firewall re-pinned to the controller's address
        self.assertEqual(self.call("status", lease="l1", ssh_cidr="198.51.100.8/32")["state"], "up")
        self.assertEqual(self.state()["firewalls"]["osw-l1"]["source"], "198.51.100.8/32")
        # down: instance and firewall deleted, both read back 404
        d = self.call("down", lease="l1")
        self.assertTrue(d["ok"] and d["verified"], d)
        self.assertEqual({x["http_status"] for x in d["readback"]}, {404})
        self.assertEqual(self.call("status", lease="l1")["state"], "gone")

    def test_a_host_without_kvm_is_torn_down_and_refused(self):
        self.env["FAKE_KVM"] = "no"
        r = self.call("up", lease="l2", need={"vcpus": 8}, ttl_s=900, root_public_key="ssh-ed25519 AAAA k",
                      ssh_cidr="198.51.100.7/32")
        self.assertFalse(r["ok"])
        self.assertIn("/dev/kvm", r["error"])
        self.assertEqual(self.state()["instances"], {})
        self.assertEqual(self.state()["firewalls"], {})

    def test_no_capacity_anywhere_cleans_up_the_firewall(self):
        self.env["FAKE_EXHAUSTED"] = "us-central1-a,us-central1-b"
        r = self.call("up", lease="l3", need={"vcpus": 70}, ttl_s=900, root_public_key="ssh-ed25519 AAAA k",
                      ssh_cidr="198.51.100.7/32")
        self.assertFalse(r["ok"])
        self.assertIn("no capacity", r["error"])
        self.assertEqual(self.state()["firewalls"], {})
        tried = [(c[c.index("--zone") + 1], c[c.index("--machine-type") + 1]) for c in self.calls()
                 if c[:3] == ["compute", "instances", "create"]]
        self.assertEqual(tried, [("us-central1-a", "n2-standard-80"), ("us-central1-b", "n2-standard-80"),
                                 ("us-central1-a", "n2-highmem-96"), ("us-central1-b", "n2-highmem-96"),
                                 ("us-central1-a", "n2-standard-128"), ("us-central1-b", "n2-standard-128")])

    def test_a_baked_kit_image_is_offered_in_plan_and_booted_by_up(self):
        src, dig = "a" * 64, "b" * 64
        self.assertNotIn("kit", self.call("plan", need={"vcpus": 8, "kit": {"source": src}}))
        r = self.call("up", lease="b1", need={"vcpus": 8}, ttl_s=3600, root_public_key="ssh-ed25519 AAAA k",
                      ssh_cidr="198.51.100.7/32")
        self.assertTrue(r["ok"], r)
        out = subprocess.run([sys.executable, "-B", str(self.tmp / "openswarm-target-gcp"), "bake", "b1",
                              "--source", src, "--digest", dig], capture_output=True, text=True, env=self.env)
        self.assertEqual(out.returncode, 0, out.stderr)
        image = json.loads(out.stdout)["image"]
        self.assertEqual(image, f"projects/osw-test/global/images/osw-kit-{src[:12]}-{dig[:12]}")
        plan = self.call("plan", need={"vcpus": 8, "kit": {"source": src}})
        self.assertEqual(plan["kit"], {"prebuilt": True, "digest": dig, "source": src, "image": image})
        # another kit source: not offered
        self.assertNotIn("kit", self.call("plan", need={"vcpus": 8, "kit": {"source": "c" * 64}}))
        r = self.call("up", lease="b2", need={"vcpus": 8, "kit": {"source": src}}, ttl_s=3600,
                      root_public_key="ssh-ed25519 AAAA k", ssh_cidr="198.51.100.7/32")
        self.assertTrue(r["ok"], r)
        create = [c for c in self.calls() if c[:3] == ["compute", "instances", "create"] and "osw-b2" in c][-1]
        self.assertEqual(create[create.index("--image") + 1], image)
        self.assertNotIn("--image-family", create)

    def test_bad_input_is_refused(self):
        self.assertFalse(self.call("up", lease="../x", need={}, ttl_s=60, root_public_key="k", ssh_cidr="1.2.3.4/32")["ok"])
        self.assertFalse(self.call("up", lease="l4", need={}, ttl_s=60, root_public_key="k", ssh_cidr="0.0.0.0/0")["ok"])


if __name__ == "__main__":
    unittest.main()
