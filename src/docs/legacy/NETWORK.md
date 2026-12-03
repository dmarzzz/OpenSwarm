> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: guests have no network interface at all: [ADR 0002](../../rust/docs/adr/0002-no-network-in-guests.md).

# Host network boundary

`openswarm.sandbox.network` separates per-guest TAP confinement from host-wide
runtime egress. It requires Linux, root, `iproute2`, and `nftables`. Provision
dependencies before sealing host egress. The module never downloads packages,
adds a provisioning bypass, or flushes the host ruleset.

## Guest connections

`HostNetwork.provision(vm_id, uid, slot, edge_port)` creates an owned
`NetworkLease`. Slots 0–16383 assign distinct /30 networks from `172.30.0.0/16`:
the host has address +1 and the guest +2. Existing overlapping host routes are
rejected. Owned leases reserve their subnet before any kernel route appears; a
reentrant lifecycle lock serializes provision, verification, and release across
worker threads. The TAP name, firewall table name, and locally administered guest MAC
are fresh random identities. The assigned VMM UID owns the persistent TAP.

The TAP stays down while an atomic nft transaction installs its rules. It has
no bridge master, exactly one assigned IPv4 address, and IPv6 disabled. Its
netdev ingress chain defaults to drop and permits only:

- IPv4 TCP from the assigned guest MAC/IP to that TAP's host IP and edge port.
  All IP fragments are refused, including first fragments.
- ARP whose sender MAC/IP and destination IP match the assigned guest/host pair.

Every other Ethernet protocol or destination is dropped. Separate inet chains
repeat the input restriction after prerouting, deny forwarding in both
directions, and permit only established edge replies toward the guest. The
guest may have a default route through the host; it does not gain Internet,
metadata, DNS, host-service, or cross-guest access.

`verify(lease)` accepts only the exact handle this owner created. It reads live
TAP ownership/type/state, addresses, the IPv6 sysctl, and both firewall tables.
It compares all policy semantics and rule order within each chain. Kernel
handles and counter values do not affect comparison; pure conjunction ordering
does not affect policy. nftables 1.0.9 omits the netdev device from its JSON dump,
so verification independently checks the device binding from its text dump.
It does not infer that binding from a configuration file or guest assertion.

A mismatch quarantines the owned TAP by bringing it down, then raises. The
Firecracker provider must verify the lease before attaching its single NIC.
Stop the VMM before `release(lease)`. Release deletes the owned TAP before its
rules, then verifies both absent. Only tables from a successful owned atomic
installation are eligible for deletion; a colliding foreign table is retained
and makes cleanup fail closed. Failed cleanup retains the handle for retry;
it cannot manufacture a successful teardown receipt.

## Trusted guest helpers

`guest_network.h` configures the one assigned eth0 interface from root PID1,
before dropping agent privileges. It compares the actual MAC, sets the assigned
IPv4 /30 address and default route using ioctls, and reads the kernel address,
mask, link state and route back. Failure brings the interface down. No shell,
DHCP, DNS client, or guest `ip` executable is required.

`guest_network_probe.h` runs in a separate child after the final agent profile
is applied. It requires real/effective UID and GID 1000. The root parent owns the
result pipe and verifies process status separately. The result bitmask requires
an HTTP 200 from the edge `/health`, failed TCP connections to host port 22,
public IPv4 port 443, metadata port 80, public IPv6 and link-local IPv6, plus
`EPERM` when creating AF_VSOCK. The positive deadline is 3 seconds and each of
five negative TCP deadlines is 750 milliseconds. Per-case errno values are
retained: route unavailability, refusal, seccomp denial and timeout are different
observations. A failed connection alone does not prove an nftables drop; combine
it with host rule readback and packet counters. No model request is sent.

## Sealed host runtime

`HostEgress` starts inactive. `verify()` rejects an inactive policy, so a host
still provisioning cannot satisfy runtime admission. After dependencies,
artifacts, exact model destination IPs, and service UIDs are ready, the
orchestrator calls `seal()` with at most 64 `EgressGrant(uid, address, port)`
entries and independently verifies the resulting table.

Each grant allows one unprivileged service UID to one canonical IP literal and
TCP port. Loopback grants additionally require the loopback interface. Root,
wildcard destinations, DNS names, multicast, and link-local endpoints cannot be
granted. A host model proxy needs explicit destination grants; credentials stay
in that host service. The module does not supply a proxy or establish TLS policy.
Off-host IPv6 neighbor discovery is not implicitly exempted; use provisioned
IPv4 model destinations until an explicitly bounded IPv6 transport is verified.

The inet output chain defaults to drop for IPv4 and IPv6. It permits
established/related **reply-direction** traffic, preserving responses to inbound
SSH and edge connections. Existing outbound connections do not receive a broad
established-flow exemption: they still need their UID/destination grant. There
is no general loopback, root, DNS, HTTP, or HTTPS exemption.

Keep this fence active throughout admitted runtime and guest/VMM teardown.
`release()` removes only the owned random table and verifies absence. Runtime
admission must require both `HostNetwork.verify(lease)` and
`HostEgress.verify()`, plus the separate guest identity/confinement/canary gates.

## Observed Linux proof, 2026-10-13

`python -m openswarm.sandbox.network_smoke` is a trusted, Linux-root kernel test,
not a VM or agent launch. It uses a real TAP descriptor to send controlled
Ethernet packets and receives a real ARP reply and edge TCP SYN-ACK. Each negative
case must increment the kernel's drop counter; a timeout alone cannot pass it.

On the disposable worker running Linux `6.8.0-142-generic` and nftables 1.0.9,
`.runs/linux-network/attempt-02.json` records:

- Positive assigned ARP and edge TCP responses.
- Observed drops for another host port, metadata, Internet, another guest,
  spoofed source IP, spoofed source MAC, IPv4 fragments, IPv6, and spoofed ARP.
- An exact host UID/loopback-port grant that connected successfully, and observed
  drops for another UID, root UID, external IPv4, and IPv6.
- Live policy read-back and successful removal of the owned TAP and all tables.

The combined test took 1.50 seconds. A separate 20-second watchdog could remove
only the canary's random host-egress table if the main process died. The receipt
includes source hashes and explicitly records `runtime_sealed_after_test=false`.
This test leaves the worker in provisioning mode; it is not runtime admission
evidence. Actual guest UID HTTP/model canaries and concurrent guest execution
remain provider/orchestrator gates. Attempt 01 is retained as a failed positive
response; bounded ARP/TCP retransmission was added before the passing attempt.

The local unit suite tests forged handles, modified or dormant rules, reordered
rules, altered ingress binding, ownership/bridge/address drift, failed atomic
installation, failed teardown retry, subnet collisions, grant bounds, and
inactive host-policy rejection. Mocked tests make no isolation claim.

Primary references: [Linux TUN/TAP driver](https://docs.kernel.org/networking/tuntap.html),
[nftables manual](https://netfilter.org/projects/nftables/manpage.html),
[Netfilter hook order](https://wiki.nftables.org/wiki-nftables/index.php/Netfilter_hooks),
[iproute2 address manual](https://man7.org/linux/man-pages/man8/ip-address.8.html).
