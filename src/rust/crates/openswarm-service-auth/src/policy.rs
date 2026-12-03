use std::io;

use thiserror::Error;

/// The explicitly selected assurance profile for a peer check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerProfile {
    /// Kernel credentials on Linux, with separately registered host identities.
    NativeLinux,
    /// Linux/macOS contract checks; does not claim distinct native service identities.
    DevelopmentUnix,
}

/// A trusted expectation for one connected peer. Fields cannot be altered after validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpectedPeer {
    uid: u32,
    profile: PeerProfile,
}

impl ExpectedPeer {
    /// Expect an ordinary nonroot native service. Refuses unsupported platforms immediately.
    ///
    /// Use [`NativeRoleUids`] first when assembling a deployment to reject role collisions too.
    pub fn native_service(uid: u32) -> Result<Self, AuthError> {
        if uid == 0 {
            return Err(AuthError::RootServiceUid);
        }
        Self::checked(uid, PeerProfile::NativeLinux)
    }

    /// Expect the privileged lifecycle helper (UID 0), explicitly separate from ordinary services.
    pub fn native_helper() -> Result<Self, AuthError> {
        Self::checked(0, PeerProfile::NativeLinux)
    }

    /// Expect a specified Unix peer for development and portable contract tests.
    ///
    /// UID 0 is permitted for an explicit development fixture. This profile never upgrades itself
    /// to native assurance, even on Linux or when every configured UID happens to be distinct.
    pub fn development(uid: u32) -> Result<Self, AuthError> {
        Self::checked(uid, PeerProfile::DevelopmentUnix)
    }

    fn checked(uid: u32, profile: PeerProfile) -> Result<Self, AuthError> {
        let supported = match profile {
            PeerProfile::NativeLinux => cfg!(target_os = "linux"),
            PeerProfile::DevelopmentUnix => cfg!(any(target_os = "linux", target_os = "macos")),
        };
        if !supported {
            return Err(AuthError::UnsupportedPlatform { profile, platform: std::env::consts::OS });
        }
        Ok(Self { uid, profile })
    }

    /// Expected kernel UID.
    pub fn uid(self) -> u32 {
        self.uid
    }

    /// Selected assurance profile; callers must preserve it in their evidence.
    pub fn profile(self) -> PeerProfile {
        self.profile
    }
}

/// Host roles that must have distinct nonroot UIDs in the native service deployment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceRole {
    /// The nonroot controller, with world-control authority only.
    Coordinator,
    /// Infrastructure participant identity and signed request forwarding.
    Edge,
    /// Sequencing and world execution coordination.
    World,
    /// Model access and accounting.
    Gateway,
    /// Independent durable recording and verification.
    Witness,
    /// Read-only observer client role.
    Observer,
}

impl ServiceRole {
    /// Every required native service role, in a stable order.
    pub const ALL: [Self; 6] =
        [Self::Coordinator, Self::Edge, Self::World, Self::Gateway, Self::Witness, Self::Observer];

    const fn index(self) -> usize {
        match self {
            Self::Coordinator => 0,
            Self::Edge => 1,
            Self::World => 2,
            Self::Gateway => 3,
            Self::Witness => 4,
            Self::Observer => 5,
        }
    }
}

/// A complete native role map with no root identity or shared UID.
///
/// Validation is pure and may run on development hosts; creating a native peer policy still
/// requires Linux. This map does not allocate UIDs, inspect running processes, or prove OS
/// isolation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRoleUids {
    uids: [u32; 6],
}

impl NativeRoleUids {
    /// Validate exactly one entry for every role. Entries may arrive in any order.
    pub fn new(entries: [(ServiceRole, u32); 6]) -> Result<Self, AuthError> {
        let mut uids = [0; 6];
        for (role, uid) in entries {
            if uids[role.index()] != 0 {
                return Err(AuthError::DuplicateRole { role });
            }
            if uid == 0 {
                return Err(AuthError::RoleUsesRoot { role });
            }
            if let Some(first) = ServiceRole::ALL.into_iter().find(|r| uids[r.index()] == uid) {
                return Err(AuthError::SharedRoleUid { first, second: role, uid });
            }
            uids[role.index()] = uid;
        }
        // Six unique enum values exhaust the six required roles; zero was rejected above.
        Ok(Self { uids })
    }

    /// The registered UID for a role.
    pub fn uid(&self, role: ServiceRole) -> u32 {
        self.uids[role.index()]
    }

    /// Create a native expectation for this role. Refuses a non-Linux runtime.
    pub fn expected(&self, role: ServiceRole) -> Result<ExpectedPeer, AuthError> {
        ExpectedPeer::native_service(self.uid(role))
    }
}

/// Typed refusal and transport failures. Messages contain no request data or secret material.
#[derive(Debug, Error)]
pub enum AuthError {
    /// The selected assurance profile is unavailable on this platform.
    #[error("peer profile {profile:?} is unsupported on {platform}")]
    UnsupportedPlatform {
        /// Requested assurance profile.
        profile: PeerProfile,
        /// Compile target's OS name.
        platform: &'static str,
    },
    /// Ordinary native service expectations cannot grant root access.
    #[error("ordinary native service peer must have a nonzero UID")]
    RootServiceUid,
    /// A role map attempted to assign root to an ordinary service.
    #[error("native service role {role:?} must not use root")]
    RoleUsesRoot {
        /// Invalid role.
        role: ServiceRole,
    },
    /// The same role appeared twice, so another required role is missing.
    #[error("native service role {role:?} appears more than once")]
    DuplicateRole {
        /// Duplicated role.
        role: ServiceRole,
    },
    /// Two roles would share one kernel identity.
    #[error("native service roles {first:?} and {second:?} share UID {uid}")]
    SharedRoleUid {
        /// Previously assigned role.
        first: ServiceRole,
        /// Conflicting role.
        second: ServiceRole,
        /// Shared UID.
        uid: u32,
    },
    /// The explicit development-current convenience was called outside a Tokio runtime.
    #[error("development_current requires a Tokio runtime with I/O enabled")]
    MissingRuntime,
    /// Creating the socket pair used to discover the current development identity failed.
    #[error("cannot create development identity socket pair: {source}")]
    DevelopmentSocketPair {
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// The kernel could not provide the connected peer's credentials.
    #[error("cannot obtain Unix peer credentials: {source}")]
    PeerCredentials {
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// The connected peer has a different identity from the registered expectation.
    #[error("Unix peer UID mismatch: expected {expected}, received {actual}")]
    PeerUidMismatch {
        /// Registered UID.
        expected: u32,
        /// Kernel-reported UID.
        actual: u32,
    },
    /// Connecting to the configured endpoint failed before any application data was sent.
    #[error("cannot connect to Unix service endpoint: {source}")]
    Connect {
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// The connection deadline elapsed before an authenticated stream was returned.
    #[error("Unix service connection deadline elapsed")]
    DeadlineElapsed,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> [(ServiceRole, u32); 6] {
        ServiceRole::ALL.map(|role| (role, 2000 + role.index() as u32))
    }

    #[test]
    fn native_roles_are_complete_nonroot_and_distinct() {
        let mut reordered = entries();
        reordered.reverse();
        let roles = NativeRoleUids::new(reordered).unwrap();
        for (role, uid) in entries() {
            assert_eq!(roles.uid(role), uid);
        }
        for i in 0..6 {
            let mut bad = entries();
            bad[i].1 = 0;
            assert!(
                matches!(NativeRoleUids::new(bad), Err(AuthError::RoleUsesRoot { role }) if role == bad[i].0)
            );
            for j in 0..i {
                let mut bad = entries();
                bad[i].1 = bad[j].1;
                assert!(
                    matches!(NativeRoleUids::new(bad), Err(AuthError::SharedRoleUid { first, second, uid })
                    if first == bad[j].0 && second == bad[i].0 && uid == bad[j].1)
                );
                let mut bad = entries();
                bad[i].0 = bad[j].0;
                assert!(
                    matches!(NativeRoleUids::new(bad), Err(AuthError::DuplicateRole { role }) if role == bad[j].0)
                );
            }
        }
    }

    #[test]
    fn root_helper_requires_its_explicit_constructor() {
        assert!(matches!(ExpectedPeer::native_service(0), Err(AuthError::RootServiceUid)));
        #[cfg(target_os = "linux")]
        {
            let helper = ExpectedPeer::native_helper().unwrap();
            assert_eq!(helper.uid(), 0);
            assert_eq!(helper.profile(), PeerProfile::NativeLinux);
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(matches!(
                ExpectedPeer::native_helper(),
                Err(AuthError::UnsupportedPlatform { profile: PeerProfile::NativeLinux, .. })
            ));
            assert!(matches!(
                ExpectedPeer::native_service(2000),
                Err(AuthError::UnsupportedPlatform { profile: PeerProfile::NativeLinux, .. })
            ));
        }
    }
}
