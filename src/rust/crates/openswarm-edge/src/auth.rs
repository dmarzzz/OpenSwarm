//! Resolve the explicitly configured peer policy before opening edge files or listeners.

use anyhow::{bail, Result};
use openswarm_service_auth::ExpectedPeer;

use crate::config::{EdgeAuth, RootRelay};

pub(crate) struct Peers {
    pub(crate) own_uid: u32,
    pub(crate) relay: ExpectedPeer,
    pub(crate) world: ExpectedPeer,
    pub(crate) gateway: Option<ExpectedPeer>,
}

impl EdgeAuth {
    pub(crate) fn resolve(&self, has_gateway: bool) -> Result<Peers> {
        match *self {
            Self::Development {} => {
                let current = ExpectedPeer::development_current()?;
                Ok(Peers {
                    own_uid: current.uid(),
                    relay: current,
                    world: current,
                    gateway: has_gateway.then_some(current),
                })
            }
            Self::NativeLinux {
                edge_uid,
                world_uid,
                gateway_uid,
                relay: RootRelay::RootHelper,
                ..
            } => {
                // Construct native policies first so unsupported platforms fail before any I/O.
                let relay = ExpectedPeer::native_helper()?;
                let world = ExpectedPeer::native_service(world_uid)?;
                let gateway = gateway_uid.map(ExpectedPeer::native_service).transpose()?;
                let current = ExpectedPeer::development_current()?;
                if current.uid() != edge_uid {
                    bail!(
                        "native edge UID mismatch: expected {edge_uid}, received {}",
                        current.uid()
                    );
                }
                Ok(Peers { own_uid: edge_uid, relay, world, gateway })
            }
        }
    }
}
