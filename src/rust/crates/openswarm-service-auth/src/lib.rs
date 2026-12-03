//! openswarm-service-auth: kernel peer-UID checks for local host-service connections, and the
//! sealed-file reader for what root registration lays down (`RUST_SERVICE_COMPOSITION.md`).
//!
//! Every host service (the edge, the gateway, the world server, the Witness, the lifecycle
//! helper's clients) accepts and opens unix sockets, and each decides who is on the other end the
//! same way: the kernel's peer credentials, compared with an [`ExpectedPeer`] the service was
//! configured with. This crate is that one check, with no dependency in the workspace;
//! `openswarm-edge`, `openswarm-gateway`, `openswarm-world`, `openswarm-world-guest` and
//! `openswarm-witness` call it on every accepted and every connected socket.
//!
//! ```text
//!   accept() ──authorize(stream, &ExpectedPeer)──► AuthenticatedPeer | AuthError (dropped unread)
//!   connect_checked(path, &ExpectedPeer) ──► a stream whose peer is the expected UID, or an error
//!   sealed::SealedReader::read(name, max) ──openat walk, no follow, judge each inode──► Secret
//! ```
//!
//! The caller supplies the policy from its trusted deployment configuration: a native service peer
//! ([`ExpectedPeer::native_service`], a nonzero UID from the registered [`NativeRoleUids`] by
//! [`ServiceRole`]), the privileged lifecycle helper ([`ExpectedPeer::native_helper`]), or the
//! development profile's same-UID check ([`ExpectedPeer::development`]), which is useful for
//! portable contract tests and establishes no role separation ([`PeerProfile`] says which).
//! [`authorize`] runs on an accepted socket before a request is parsed or a response written;
//! [`connect_checked`] on a connected socket before a request is written. [`sealed::SealedReader`]
//! reads a root-sealed file (a run secret as root-owned `0440` under the service's group, the
//! deployment descriptor as `0444`) by walking every ancestor through directory descriptors and
//! judging the final inode on its opened descriptor: a regular file, one link, the expected owner,
//! group and exact mode, a bounded size; the bytes come back as a [`sealed::Secret`].
//! [`sealed::TrustedDir`] is the same judgement for a directory.
//!
//! What this does and does not establish. These checks authenticate the connected kernel peer, not
//! application routes, executables, inherited descriptors, socket paths or continued process
//! identity; a peer can pass an already connected descriptor to another process, and UID isolation
//! must prevent that. No constructor infers a policy from the current user or from socket
//! permissions. Integrators still own route authorization, trusted deployment paths, connection
//! bounds, task shutdown and native tests with real distinct UIDs.

mod policy;

#[cfg(unix)]
mod peer;

// C10 owns `sealed` (the root-sealed file reader) and this export; see RUST_SERVICE_COMPOSITION.md.
#[cfg(unix)]
pub mod sealed;

pub use policy::{AuthError, ExpectedPeer, NativeRoleUids, PeerProfile, ServiceRole};

#[cfg(unix)]
pub use peer::{authorize, connect_checked, AuthenticatedPeer};
