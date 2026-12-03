//! `openswarm world registered --deployment <dir>`: the registered-native world server entry.
//!
//! It reads the root registry through the sealed boundary (the descriptor and the pinned
//! `world.json` as `root:root 0444` public files, the world's tag secret as the `root:<world gid>
//! 0440` run secret), builds `openswarm_world::access::NativeWorld` from the descriptor's role map,
//! the shared world endpoint directory (`agent.sock`, `control.sock`, `observer.sock` with their
//! per-socket endpoint gids) and the Witness's append client, and calls `run_native`. The world
//! crate never imports `openswarm-witness`: the client is handed in as `Box<dyn WitnessInputLog>`.
//! Nothing here takes a path, argv or environment from the command line beyond the registry dir.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context as _, Result};
use openswarm_service_auth::{
    sealed::{SealedReader, TrustedDir},
    ExpectedPeer,
};
use openswarm_world::{
    access::{EndpointGroups, NativeWorld, ObserverEndpoint, PinnedConfig, WitnessRegistration},
    GuestSlot, WorldSource,
};
use openswarm_world_guest::SharedExchange;

use super::{
    descriptor::{Descriptor, FileTrust, MAX_BYTES},
    peers::Peers,
};

/// The largest `world.json` accepted (the world crate's own bound).
const MAX_WORLD_CONFIG: usize = 1 << 20;

/// Build the native world from the registry at `deployment` and serve it until the run ends.
pub fn run_registered(deployment: &Path) -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!("the registered world server runs on Linux only (this is {})", std::env::consts::OS);
    }
    let registry = TrustedDir::public_registry(deployment).context("registry directory")?;
    let sealed = Descriptor::read(&deployment.join("deployment.json"), FileTrust::RootOwned)?;
    let d = &sealed.descriptor;
    let peers = Peers::native(d)?;
    let roles = d.roles.uids()?;
    // the world's three sockets share one endpoint directory (C10's NativeAccess)
    let control = &d.sockets["world-control"];
    let agent = d.sockets.get("world-agent").context("world-agent is not registered")?;
    let observer = &d.sockets["observer"];
    let directory: PathBuf =
        control.path.parent().context("world endpoint directory")?.to_path_buf();
    for (name, e) in [("world-agent", agent), ("observer", observer)] {
        if e.path.parent() != Some(directory.as_path()) {
            bail!("{name} is not in the world endpoint directory {}", directory.display());
        }
    }
    let groups = EndpointGroups { agent: agent.gid, control: control.gid, observer: observer.gid };
    // the pinned engine config and the world's sealed tag secret
    let public = SealedReader::public_descriptor(deployment)?;
    let config_bytes =
        public.read(Path::new("world.json"), MAX_WORLD_CONFIG.min(MAX_BYTES as usize * 4))?;
    let config = PinnedConfig::from_bytes(config_bytes.expose())?;
    let live = d.sockets.get("world-live").context("world-live is not registered")?;
    if live.server_uid != d.roles.world.uid || live.mode != "0600" {
        bail!("world-live must be a private socket owned by the registered world UID");
    }
    let secret_path = &d.secrets.tag_secret["world"];
    let secrets_dir = secret_path.parent().context("secrets directory")?;
    let secret_name = secret_path.file_name().context("secret file name")?;
    let secret = SealedReader::run_secret(secrets_dir, d.roles.world.gid)?
        .read(Path::new(secret_name), 4096)?;
    // the Witness's append client: the registered input socket, answered by the witness uid
    let witness_input =
        d.sockets.get("witness-input").context("witness-input is not registered")?;
    let witness = openswarm_witness::client::WitnessClient::new(
        witness_input.path.clone(),
        peers.for_endpoint("witness-input")?,
    )?;
    // Each synchronous client owns its runtime. Both connect only to the same registered
    // Witness; the engine serializes journal acknowledgments, calls and event publication.
    let exchange = openswarm_witness::client::WitnessClient::new(
        witness_input.path.clone(),
        peers.for_endpoint("witness-input")?,
    )?;
    let slot = GuestSlot::new(
        live.path.clone(),
        ExpectedPeer::native_helper()?,
        Duration::from_secs(d.limits.start_timeout_s + d.limits.ready_timeout_s),
        SharedExchange::new(Box::new(exchange)),
    );
    let state = d.receipts_dir.parent().and_then(Path::parent).context("state directory")?;
    let out = state.join("world");
    // the approved projection (LIVE_API N3): events, stats and the final state, pre-created by
    // registration as the world's own directory under `public/`
    let public = state.join("public").join("world");
    sealed.verify()?;
    registry.verify_identity()?;
    let world = NativeWorld::new(
        roles,
        directory,
        ObserverEndpoint::Unix,
        groups,
        config,
        secret,
        WitnessRegistration::Registered(Box::new(witness)),
        out,
        public,
        WorldSource::Guest(slot),
    )?;
    openswarm_world::run_native(world)
}
