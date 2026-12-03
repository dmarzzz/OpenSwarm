# OpenSwarm on Google Cloud

`openswarm-target-gcp` is a target plugin (`openswarm.target/1`): `openswarm run --on gcp` leases one Compute Engine
VM, runs the project on Firecracker there, and the VM is deleted by `openswarm down` or, at the latest, by Compute
Engine itself when the lease's TTL ends. Why it works the way it does: [Targets](../../docs/concepts/targets.md).

## Set up

1. `gcloud` on `PATH`, signed in (`gcloud auth login`), and a project with the Compute Engine API enabled and
   quota for the machine types below (N2 vCPUs in the zones you list).
2. Copy this directory outside the repository and allowlist the plugin:

```sh
cp -r src/targets/gcp ~/osw-target-gcp && chmod -R go-w ~/osw-target-gcp
cat > ~/osw-target-gcp/gcp.json <<'EOF'
{"project": "my-project", "zones": ["us-central1-a", "us-central1-b", "us-central1-c"]}
EOF
cat >> ~/.config/openswarm/targets.toml <<'EOF'
[targets.gcp]
path = "/home/me/osw-target-gcp/openswarm-target-gcp"
EOF
```

3. `openswarm run --on gcp --plan` shows the machine type and zone it would take; `openswarm run --on gcp` runs.

## Settings (`gcp.json`, or `OPENSWARM_GCP_<KEY>` in `pass_env`)

| Key | Default | Meaning |
|---|---|---|
| `project` | `gcloud config get-value project` | the project leases are created in |
| `zones` | us-central1-a/b/c, us-west1-a/b, us-east1-b | tried in order; a zone out of the machine type moves on |
| `machine` | `nested` | `nested` (Intel N2 with nested virtualization), `metal` (C3 bare metal), or one machine type |
| `image` | none | a baked image to boot instead of Ubuntu 24.04 |
| `kernel` | `6.8.0-142-generic` | the reviewed kernel cloud-init installs and boots |
| `network` | `default` | the VPC network |
| `disk_type` | `pd-ssd` | the boot disk type |
| `ready_timeout_s` | 900 | how long `up` waits for the host to report the kernel and `/dev/kvm` |

## Fast deploys: bake an image

After a `run --on gcp` built its kit on a lease, turn that host into an image; later leases with the same kit
sources boot it with the kit and the kernel in place (no build, no reboot):

```sh
openswarm ps                                     # the lease id
~/osw-target-gcp/openswarm-target-gcp bake LEASE \
  --source "$(jq -r .kit.source openswarm.lock)" --digest "$(jq -r .kit.digest openswarm.lock)"
openswarm down --on gcp
```

The image is `osw-kit-<source>-<digest>` in family `openswarm-kit`; `plan` offers it as `kit.prebuilt` and
OpenSwarm adopts it only after the host's kit manifest hashes to the digest.

## Tests

```sh
python3 -m unittest src/targets/gcp/test_target_gcp.py     # against a scripted gcloud; no account touched
```
