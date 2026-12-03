# Host service peer authentication

This crate checks Unix socket kernel credentials before application I/O. It does
not start services, provision identities or authorize application routes.

- `ExpectedPeer::native_service(uid)` requires a nonzero UID and Linux.
- `ExpectedPeer::native_helper()` explicitly expects the privileged root helper.
- `ExpectedPeer::development(uid)` selects portable Linux/macOS contract checks.
- `ExpectedPeer::development_current()` selects the current development identity
  using a fresh socket pair. Call it inside a Tokio runtime with I/O enabled.
- `authorize(&stream, expected)` checks an accepted or connected socket without
  reading or writing application bytes. Drop the stream on any error.
- `connect_checked(path, expected, deadline)` authenticates a connected server
  before returning its stream. Cancellation, mismatch and timeout release the
  connection without sending application data.
- `NativeRoleUids::new([(role, uid); 6])` validates all coordinator, edge, world,
  gateway, witness and observer roles as nonroot and pairwise distinct. Its
  validation is portable; `expected(role)` still refuses a non-Linux runtime.

There are no policy defaults, automatic current-UID grants or implicit root
exceptions. Keep the selected profile in acceptance evidence. A valid UID check
does not authenticate the peer executable or prevent descriptor passing. Trusted
deployment paths, OS process isolation and request-level authorization remain
separate obligations.

## Integration and native acceptance

Servers must authenticate before parsing HTTP or spawning an application task.
World-agent/model listeners still require valid edge tags after the UID check.
Control, observer and gateway-administration sockets grant only their documented
routes. Clients must authenticate before writing any signed headers, control
requests or secret data. Set bounded connection pools and retain task ownership.

Portable tests use actual sockets under the test process's single UID. They
prove refusal and byte-ordering contracts, not native separation. The Linux
campaign must additionally:

1. Run services and controller as their real distinct registered UIDs. Exercise
   every allowed endpoint pair and refuse every disallowed pair, including root
   on ordinary service endpoints and valid-HMAC calls from the gateway to world.
2. Verify no request parsing or protocol response occurs for an unauthorized
   connection that sends no bytes; flood these connections without starving
   authorized control/shutdown capacity.
3. Bind an impostor service under a different UID and prove edge/controller/relay
   clients send zero application bytes before refusing it.
4. Verify the helper endpoint explicitly accepts its root server identity while
   the ordinary-service policy rejects UID zero and all role collisions.
5. Authenticate each Firecracker relay ingress against its registered VMM UID,
   preserve its immutable participant slot, and reject cross-slot attempts. A
   common root relay UID alone does not identify the participant.
6. Inspect directory/socket permissions, service UIDs and deployment identity
   independently; missing prerequisites or zero native assertions fail the gate.

The canonical integration contract is `src/docs/RUST_SERVICE_COMPOSITION.md`.
