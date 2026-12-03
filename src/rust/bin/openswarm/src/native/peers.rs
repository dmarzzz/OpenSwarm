//! The one place an [`ExpectedPeer`] comes from. `Peers` is constructed from the descriptor's role
//! identities through `openswarm-service-auth`'s [`NativeRoleUids`] (which refuses root and any
//! shared UID) and every attach probe and every `call_checked` expectation asks it, by endpoint
//! name, so no socket is ever checked against a UID that the role map did not validate.

use openswarm_service_auth::{AuthError, ExpectedPeer, NativeRoleUids, PeerProfile, ServiceRole};
use thiserror::Error;

use super::descriptor::{Descriptor, ServerRole, ENDPOINTS, SERVICE_ENDPOINTS};

/// Why no expectation exists for an endpoint.
#[derive(Debug, Error)]
pub enum PeerError {
    /// The name is not a row of the identity matrix.
    #[error("endpoint {0:?} is not in the identity matrix")]
    UnknownEndpoint(String),
    /// The role map or platform refused the expectation.
    #[error(transparent)]
    Auth(#[from] AuthError),
}

/// Validated role UIDs plus the explicitly selected assurance profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peers {
    roles: NativeRoleUids,
    profile: PeerProfile,
}

impl Peers {
    /// Native Linux expectations from the descriptor's role map. Refuses a root or shared role
    /// UID and, through [`ExpectedPeer`], a non-Linux runtime at the first expectation.
    pub fn native(d: &Descriptor) -> Result<Self, AuthError> {
        Ok(Self { roles: d.roles.uids()?, profile: PeerProfile::NativeLinux })
    }

    /// Development expectations for portable contract tests: the same validated role map, the
    /// same lookups, but the profile that never claims native separation.
    #[cfg(test)]
    pub fn development(d: &Descriptor) -> Result<Self, AuthError> {
        Ok(Self { roles: d.roles.uids()?, profile: PeerProfile::DevelopmentUnix })
    }

    pub fn roles(&self) -> &NativeRoleUids {
        &self.roles
    }

    pub fn profile(&self) -> PeerProfile {
        self.profile
    }

    /// The validated UID of a role.
    pub fn uid(&self, role: ServiceRole) -> u32 {
        self.roles.uid(role)
    }

    /// The expectation for the role that serves `endpoint` (RUST_SERVICE_COMPOSITION.md matrix).
    /// The helper is root through its explicit constructor; every other endpoint resolves through
    /// the role map. An endpoint outside the matrix is refused.
    pub fn for_endpoint(&self, endpoint: &str) -> Result<ExpectedPeer, PeerError> {
        let Some((_, who)) =
            ENDPOINTS.iter().chain(SERVICE_ENDPOINTS.iter()).find(|(n, _)| *n == endpoint)
        else {
            return Err(PeerError::UnknownEndpoint(endpoint.to_owned()));
        };
        Ok(match (who, self.profile) {
            (ServerRole::Helper, PeerProfile::NativeLinux) => ExpectedPeer::native_helper()?,
            (ServerRole::Helper, PeerProfile::DevelopmentUnix) => ExpectedPeer::development(0)?,
            (ServerRole::Service(r), PeerProfile::NativeLinux) => self.roles.expected(*r)?,
            (ServerRole::Service(r), PeerProfile::DevelopmentUnix) => {
                ExpectedPeer::development(self.roles.uid(*r))?
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{super::descriptor::fixture, *};

    #[test]
    fn built_from_the_role_map_and_refusing_collisions() {
        let d = fixture::descriptor();
        let p = Peers::development(&d).unwrap();
        assert_eq!(p.uid(ServiceRole::World), 2003);
        for (name, who) in ENDPOINTS {
            let e = p.for_endpoint(name).unwrap();
            let want = match who {
                ServerRole::Helper => 0,
                ServerRole::Service(r) => p.roles().uid(r),
            };
            assert_eq!(e.uid(), want, "{name}");
            assert_eq!(e.profile(), PeerProfile::DevelopmentUnix);
        }
        assert!(
            matches!(p.for_endpoint("shell"), Err(PeerError::UnknownEndpoint(e)) if e == "shell")
        );
        let input = p.for_endpoint("witness-input").unwrap();
        assert_eq!(input.uid(), d.roles.witness.uid);
        assert_eq!(input.profile(), PeerProfile::DevelopmentUnix);
        let mut shared = fixture::descriptor();
        shared.roles.witness.uid = shared.roles.world.uid;
        assert!(matches!(Peers::native(&shared), Err(AuthError::SharedRoleUid { uid: 2003, .. })));
        assert!(matches!(Peers::development(&shared), Err(AuthError::SharedRoleUid { .. })));
        let mut root = fixture::descriptor();
        root.roles.gateway.uid = 0;
        assert!(matches!(
            Peers::native(&root),
            Err(AuthError::RoleUsesRoot { role: ServiceRole::Gateway })
        ));
    }

    #[test]
    fn native_profile_is_linux_only() {
        let d = fixture::descriptor();
        let p = Peers::native(&d).unwrap();
        let r = p.for_endpoint("witness-verify");
        if cfg!(target_os = "linux") {
            let e = r.unwrap();
            assert_eq!((e.uid(), e.profile()), (2005, PeerProfile::NativeLinux));
            assert_eq!(p.for_endpoint("lifecycle-stop").unwrap().uid(), 0);
            assert_eq!(p.for_endpoint("witness-input").unwrap().uid(), 2005);
        } else {
            assert!(matches!(r, Err(PeerError::Auth(AuthError::UnsupportedPlatform { .. }))));
        }
    }
}
