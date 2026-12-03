# 0002. No network stack in guests; the socket is the identity

Status: accepted (2026-10-13)

## Context
The lab gave each guest a tap device and a /30, then fenced it with iptables (29 probes to prove the fence). Identity
was the source IP. Every rule was one more thing to get wrong.

## Decision
Guests get no network interface at all. Each agent's only way out is one socket:
- `firecracker`: vsock (guest → CID 2 port 4000, mapped by Firecracker to a per-VM unix socket);
- `apple`: a host unix socket relayed into the VM by `container run --ssh`, with `--network none`
  (verified 2026-10-13 on macOS 27 / container 1.5.0: loopback only, round trip works);
- `docker`: a bind-mounted unix socket, `--network none`.

The edge listens on one socket per agent, so the socket a request arrives on is the agent's identity. Facts travel on a
second, root-only channel the host dials into.

## Consequences
- No fence to maintain; the "internet unreachable" probes check absence, not rules.
- Spoofing another agent requires reaching its socket, which is not in the guest.
- Clients that need a URL use `127.0.0.1:4000`, served by `swarm-init`'s forwarder.
- `--ssh` is an unusual carrier for the `apple` relay; if Apple changes it, the fallback is a small Swift helper on the
  Containerization framework's socket relay.
