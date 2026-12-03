//! The lifecycle helper's wire contract (`openswarm-lifecycle`) and the controller's client for it.
//!
//! Every type here is the helper's own: `protocol::*` for the verbs, `config::*` for the root
//! registration that `openswarm native register` writes, `store::Receipt` for the immutable
//! receipts the Witness verifies, `frame` for the bounded framing. Registration derives recipe
//! digests with the helper's own `Config::public`, so the digests in the descriptor are the ones
//! DESCRIBE answers to.
//!
//! [`HelperClient`] speaks `openswarm.lifecycle.v1`: one request per connection, the root helper
//! authenticated by kernel peer credentials before any byte is written, the crate's bounded frames,
//! and every reply correlated to its request (handle, request id, recipe, cursor, page bounds)
//! before it is believed. STOP goes through the reserved `stop.sock` lane.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

// Re-exported whole so registration, the controller and the fake helper in the tests name the
// helper's types from one place; not every name is used outside the tests.
#[allow(unused_imports, reason = "the helper's public contract, re-exported for every caller")]
pub use openswarm_lifecycle::{
    config::{Artifact, Config, Faults, Limits, Recipe, SocketSlot},
    frame::{
        read_request, read_response, write_request, write_response, FrameError, FRAME_DEADLINE,
    },
    protocol::{
        Command, FactsPage, FactsState, Failure, Handle, HostReadback, PublicRecipe, RecipeDigest,
        Reply, Request, RequestId, Response, Role, RootFact, Selector, State, Status, Version,
        MAX_PAGE_FACTS, MAX_REQUEST, MAX_RESPONSE,
    },
    store::Receipt,
};
use openswarm_sandbox::BoxFut;
use openswarm_service_auth::{authorize, ExpectedPeer};
use tokio::net::UnixStream;

use super::{
    client::{
        ClientError, Described, FactsEnd, FactsPage as ClientPage, LifecycleClient, Started,
        StopReport,
    },
    descriptor::{Digest, RecipeRole},
};

/// The helper's configuration protocol string.
pub const CONFIG_PROTOCOL: &str = "openswarm.lifecycle.config.v1";
/// The normal lane's socket name under the helper's socket directory.
pub const CONTROL_SOCKET: &str = "control.sock";
/// The reserved STOP lane's socket name.
pub const STOP_SOCKET: &str = "stop.sock";

/// The file name of a receipt by sequence: `event-<12-digit sequence>.json`.
#[cfg(test)]
pub fn receipt_file_name(sequence: u64) -> String {
    format!("event-{sequence:012}.json")
}

/// The descriptor's `sha256:<hex>` form of a helper digest.
pub fn prefixed(d: &RecipeDigest) -> Digest {
    Digest::parse(&format!("sha256:{}", d.as_str())).expect("64 hex")
}

/// A helper digest from the descriptor's `sha256:<hex>` form.
pub fn unprefixed(d: &Digest) -> RecipeDigest {
    serde_json::from_value(serde_json::Value::String(
        d.as_str().trim_start_matches("sha256:").to_owned(),
    ))
    .expect("a validated descriptor digest is 64 lowercase hex")
}

/// Parse a canonical 32-hex handle, refusing anything else.
pub fn parse_handle(s: &str) -> Result<Handle, ClientError> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|_| ClientError::Invalid)
}

/// Parse a canonical 32-hex request id, refusing anything else.
pub fn parse_request_id(s: &str) -> Result<RequestId, ClientError> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|_| ClientError::Invalid)
}

impl From<RecipeRole> for Role {
    fn from(r: RecipeRole) -> Self {
        match r {
            RecipeRole::Agent => Self::Agent,
            RecipeRole::WorldLive => Self::LiveWorld,
            RecipeRole::WorldReplay => Self::ReplayWorld,
        }
    }
}

/// `None` for `Role::Template`: templates are root-built and never a client recipe (the helper's
/// config refuses them), so a described template is a malformed reply.
fn recipe_role(r: Role) -> Option<RecipeRole> {
    match r {
        Role::Agent => Some(RecipeRole::Agent),
        Role::LiveWorld => Some(RecipeRole::WorldLive),
        Role::ReplayWorld => Some(RecipeRole::WorldReplay),
        Role::Template => None,
    }
}

/// The controller's lifecycle client: the registered socket paths from the descriptor, the
/// expected root peer from [`super::peers::Peers`], and the control deadline for every verb. The
/// START deadline is the caller's (`drive` wraps it); the connection stays open until the reply is
/// read, because dropping it is how the helper learns that the original START was cancelled.
pub struct HelperClient {
    control: PathBuf,
    stop: PathBuf,
    expected: ExpectedPeer,
    limit: Duration,
    /// Recipes registered templated (descriptor `warm`): START asks for a warm restore for these
    /// only; every other recipe starts cold.
    warm: BTreeSet<RecipeDigest>,
}

impl HelperClient {
    pub fn new(control: &Path, stop: &Path, expected: ExpectedPeer, limit: Duration) -> Self {
        Self {
            control: control.to_path_buf(),
            stop: stop.to_path_buf(),
            expected,
            limit,
            warm: BTreeSet::new(),
        }
    }

    /// Start these recipes warm (`START { warm: true }`); the descriptor's `warm` recipes.
    pub fn with_warm<'a>(mut self, recipes: impl IntoIterator<Item = &'a Digest>) -> Self {
        self.warm = recipes.into_iter().map(unprefixed).collect();
        self
    }

    async fn exchange(&self, command: Command, emergency: bool) -> Result<Reply, ClientError> {
        let path = if emergency { &self.stop } else { &self.control };
        // START replies once the guest is staged and launched, which takes longer than a control
        // verb (the drives are linked or copied into the jail first). Its deadline is the
        // caller's (`drive` wraps START in `bounds.start`); every other verb keeps `limit`.
        let reply_limit =
            if matches!(command, Command::Start { .. }) { None } else { Some(self.limit) };
        let mut socket = tokio::time::timeout(self.limit, UnixStream::connect(path))
            .await
            .map_err(|_| ClientError::Deadline)?
            .map_err(|e| ClientError::Peer(format!("connect: {e}")))?;
        // the kernel peer credential check before any byte
        authorize(&socket, self.expected).map_err(|e| ClientError::Peer(e.to_string()))?;
        write_request(&mut socket, &Request::new(command)).await.map_err(frame_error)?;
        match reply_limit {
            Some(limit) => tokio::time::timeout(limit, socket.readable())
                .await
                .map_err(|_| ClientError::Deadline)?,
            None => socket.readable().await,
        }
        .map_err(|e| ClientError::Peer(e.to_string()))?;
        let response = read_response(&mut socket).await.map_err(frame_error)?;
        match response.reply {
            Reply::Refused { code } => Err(refusal(code)),
            reply => Ok(reply),
        }
    }
}

fn frame_error(e: FrameError) -> ClientError {
    match e {
        FrameError::Deadline => ClientError::Deadline,
        FrameError::Io(e) => ClientError::Peer(format!("frame: {e}")),
        _ => ClientError::Malformed,
    }
}

fn refusal(code: Failure) -> ClientError {
    match code {
        Failure::Refused => ClientError::Refused,
        Failure::Busy => ClientError::Busy,
        Failure::Invalid => ClientError::Invalid,
        Failure::UnknownOutcome => ClientError::UnknownOutcome,
        Failure::CleanupIncomplete => ClientError::CleanupIncomplete,
        Failure::StorageFailed => ClientError::StorageFailed,
        Failure::EvidenceIncomplete => ClientError::EvidenceIncomplete,
    }
}

fn matches_target(status: &Status, target: &Selector) -> bool {
    match target {
        Selector::Handle { handle } => status.handle == *handle,
        Selector::Request { request_id } => status.request_id == *request_id,
    }
}

fn selector(sel: &super::client::Selector) -> Result<Selector, ClientError> {
    Ok(match sel {
        super::client::Selector::Handle(h) => {
            Selector::Handle { handle: parse_handle(h.as_str())? }
        }
        super::client::Selector::StartId(id) => {
            Selector::Request { request_id: parse_request_id(id.as_str())? }
        }
    })
}

fn stop_report(status: &Status) -> StopReport {
    let readback = status.readback.as_ref();
    StopReport {
        host_cleanup_proven: status.state == State::Stopped &&
            readback.is_some_and(HostReadback::complete),
        guest_facts_complete: status.facts == FactsState::Complete,
        readback: readback.map_or_else(Vec::new, |r| {
            [
                ("vmm_gone", r.vmm_gone),
                ("cgroup_removed", r.cgroup_removed),
                ("jail_removed", r.jail_removed),
                ("namespace_removed", r.namespace_removed),
                ("uid_claim_released", r.uid_claim_released),
                ("uid_processes_gone", r.uid_processes_gone),
                ("tasks_drained", r.tasks_drained),
                ("transient_files_removed", r.transient_files_removed),
            ]
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect()
        }),
    }
}

fn vm_state(s: State) -> super::client::VmState {
    use super::client::VmState;
    match s {
        State::Registered => VmState::Registered,
        State::Starting => VmState::Starting,
        State::Running => VmState::Running,
        State::Stopping => VmState::Stopping,
        State::Stopped => VmState::Stopped,
        State::Failed => VmState::Failed,
        // Template/clone states (receipt v2) are never a client handle's; never "running".
        State::Sealing | State::Publishing | State::Parked | State::Binding => VmState::Starting,
        State::Retiring => VmState::Stopping,
    }
}

impl LifecycleClient for HelperClient {
    fn describe<'a>(&'a self, recipe: &'a Digest) -> BoxFut<'a, Result<Described, ClientError>> {
        Box::pin(async move {
            let wanted = unprefixed(recipe);
            match self.exchange(Command::Describe { recipe: wanted.clone() }, false).await? {
                Reply::Described { recipe: r } if r.recipe == wanted => Ok(Described {
                    recipe: prefixed(&r.recipe),
                    role: recipe_role(r.role).ok_or(ClientError::Malformed)?,
                    participant: r.participant,
                    image: prefixed(&r.image_sha256),
                }),
                _ => Err(ClientError::Malformed),
            }
        })
    }

    fn start<'a>(
        &'a self,
        recipe: &'a Digest,
        id: &'a super::client::StartId,
    ) -> BoxFut<'a, Result<Started, ClientError>> {
        Box::pin(async move {
            let wanted = unprefixed(recipe);
            let request_id = parse_request_id(id.as_str())?;
            match self
                .exchange(
                    Command::Start {
                        recipe: wanted.clone(),
                        request_id: request_id.clone(),
                        warm: self.warm.contains(&wanted),
                    },
                    false,
                )
                .await?
            {
                Reply::Started { status }
                    if status.request_id == request_id && status.recipe == wanted =>
                {
                    Ok(Started {
                        handle: super::client::VmHandle::parse(status.handle.as_str())?,
                        state: vm_state(status.state),
                    })
                }
                _ => Err(ClientError::Malformed),
            }
        })
    }

    fn status<'a>(
        &'a self,
        sel: &'a super::client::Selector,
    ) -> BoxFut<'a, Result<super::client::Status, ClientError>> {
        Box::pin(async move {
            let target = selector(sel)?;
            match self.exchange(Command::Status { target: target.clone() }, false).await? {
                Reply::Status { status } if matches_target(&status, &target) => {
                    Ok(super::client::Status {
                        state: vm_state(status.state),
                        handle: Some(super::client::VmHandle::parse(status.handle.as_str())?),
                    })
                }
                _ => Err(ClientError::Malformed),
            }
        })
    }

    fn facts<'a>(
        &'a self,
        handle: &'a super::client::VmHandle,
        cursor: u64,
    ) -> BoxFut<'a, Result<ClientPage, ClientError>> {
        Box::pin(async move {
            let h = parse_handle(handle.as_str())?;
            match self.exchange(Command::Facts { handle: h.clone(), cursor }, false).await? {
                Reply::Facts { page }
                    if page.handle == h && page.cursor == cursor && page.valid_bounds() =>
                {
                    Ok(ClientPage {
                        facts: page.facts,
                        next: page.next_cursor,
                        end: match page.state {
                            FactsState::Pending | FactsState::Streaming => FactsEnd::Open,
                            FactsState::Complete => FactsEnd::Complete,
                            FactsState::Missing | FactsState::Failed => FactsEnd::Failed,
                        },
                    })
                }
                _ => Err(ClientError::Malformed),
            }
        })
    }

    fn stop<'a>(
        &'a self,
        sel: &'a super::client::Selector,
    ) -> BoxFut<'a, Result<StopReport, ClientError>> {
        Box::pin(async move {
            let target = selector(sel)?;
            match self.exchange(Command::Stop { target: target.clone() }, false).await? {
                Reply::Stopped { status } if matches_target(&status, &target) => {
                    Ok(stop_report(&status))
                }
                _ => Err(ClientError::Malformed),
            }
        })
    }

    fn emergency_stop<'a>(
        &'a self,
        sel: &'a super::client::Selector,
    ) -> BoxFut<'a, Result<StopReport, ClientError>> {
        Box::pin(async move {
            let target = selector(sel)?;
            match self.exchange(Command::Stop { target: target.clone() }, true).await? {
                Reply::Stopped { status } if matches_target(&status, &target) => {
                    Ok(stop_report(&status))
                }
                _ => Err(ClientError::Malformed),
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A fake helper speaking the crate's wire types: one request per connection, scripted replies.

    use std::sync::{Arc, Mutex};

    use tokio::net::UnixListener;

    use super::*;

    pub type Script = Arc<dyn Fn(&Request) -> Reply + Send + Sync>;

    /// Serves `control.sock` and `stop.sock` under `dir`; records every request by lane.
    pub struct FakeHelper {
        pub dir: PathBuf,
        pub seen: Arc<Mutex<Vec<(bool, Request)>>>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }

    impl FakeHelper {
        pub fn start(tag: &str, script: Script) -> Self {
            let dir = std::env::temp_dir().join(format!("osw-lc-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut tasks = Vec::new();
            for (name, emergency) in [(CONTROL_SOCKET, false), (STOP_SOCKET, true)] {
                let listener = UnixListener::bind(dir.join(name)).unwrap();
                let (script, seen) = (script.clone(), seen.clone());
                tasks.push(tokio::spawn(async move {
                    loop {
                        let Ok((mut s, _)) = listener.accept().await else { return };
                        let Ok(req) = read_request(&mut s).await else { continue };
                        seen.lock().unwrap().push((emergency, req.clone()));
                        // On the blocking pool: a script may sleep to model a slow helper, and
                        // must not stall the runtime's timers while it does.
                        let reply = {
                            let script = script.clone();
                            tokio::task::spawn_blocking(move || script(&req)).await.unwrap()
                        };
                        let _ = write_response(&mut s, &Response::new(reply)).await;
                    }
                }));
            }
            Self { dir, seen, tasks }
        }

        pub fn client(&self) -> HelperClient {
            let expected = ExpectedPeer::development_current().unwrap();
            HelperClient::new(
                &self.dir.join(CONTROL_SOCKET),
                &self.dir.join(STOP_SOCKET),
                expected,
                Duration::from_secs(2),
            )
        }
    }

    impl Drop for FakeHelper {
        fn drop(&mut self) {
            for t in &self.tasks {
                t.abort();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub fn readback() -> HostReadback {
        HostReadback {
            vmm_gone: true,
            cgroup_removed: true,
            jail_removed: true,
            namespace_removed: true,
            uid_claim_released: true,
            uid_processes_gone: true,
            tasks_drained: true,
            transient_files_removed: true,
        }
    }

    pub fn status(
        handle: Handle,
        request_id: RequestId,
        recipe: RecipeDigest,
        state: State,
    ) -> Status {
        Status {
            handle,
            request_id,
            recipe,
            role: Role::Agent,
            state,
            failure: None,
            facts: if state == State::Stopped {
                FactsState::Complete
            } else {
                FactsState::Streaming
            },
            readback: (state == State::Stopped).then(readback),
            startup: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        super::client::{Selector as CSel, StartId, VmHandle, VmState},
        fake::*,
        *,
    };

    fn recipe() -> RecipeDigest {
        RecipeDigest::from_bytes([7; 32])
    }

    fn handle() -> Handle {
        Handle::from_bytes([1; 16])
    }

    fn public(recipe: RecipeDigest) -> PublicRecipe {
        PublicRecipe {
            recipe,
            run: "run-1".into(),
            participant: "local/agent-1".into(),
            role: Role::Agent,
            image_sha256: RecipeDigest::from_bytes([9; 32]),
            launches_digest: RecipeDigest::from_bytes([8; 32]),
            settings_sha256: RecipeDigest::from_bytes([6; 32]),
            cpus: 1,
            memory_mib: 512,
        }
    }

    #[test]
    fn digest_forms_and_ids() {
        let d = recipe();
        assert_eq!(prefixed(&d).as_str(), format!("sha256:{}", "07".repeat(32)));
        assert_eq!(unprefixed(&prefixed(&d)), d);
        assert_eq!(receipt_file_name(7), "event-000000000007.json");
        assert!(parse_handle("abc").is_err());
        assert!(parse_handle(&"A".repeat(32)).is_err());
        assert_eq!(parse_handle(&"a".repeat(32)).unwrap().as_str(), "a".repeat(32));
        assert_eq!(Role::from(RecipeRole::WorldReplay), Role::ReplayWorld);
    }

    #[tokio::test]
    async fn describe_and_start_are_correlated() {
        let r = recipe();
        let h = handle();
        let script: Script = Arc::new({
            let h = h.clone();
            move |req: &Request| match &req.command {
                Command::Describe { recipe } => Reply::Described { recipe: public(recipe.clone()) },
                Command::Start { recipe, request_id, .. } => Reply::Started {
                    status: status(h.clone(), request_id.clone(), recipe.clone(), State::Running),
                },
                _ => Reply::Refused { code: Failure::Invalid },
            }
        });
        let fake = FakeHelper::start("describe", script);
        let c = fake.client();
        let d = c.describe(&prefixed(&r)).await.unwrap();
        assert_eq!((d.participant.as_str(), d.role), ("local/agent-1", RecipeRole::Agent));
        assert_eq!(d.recipe, prefixed(&r));
        let id = StartId::fresh().unwrap();
        let s = c.start(&prefixed(&r), &id).await.unwrap();
        assert_eq!((s.handle.as_str(), s.state), (h.as_str(), VmState::Running));
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|(emergency, _)| !emergency));
        assert!(
            matches!(&seen[1].1.command, Command::Start { request_id, .. } if request_id.as_str() == id.as_str())
        );
    }

    /// A START that takes longer than the control limit (staging the drives into the jail) is
    /// bounded by the caller, not cancelled at `limit`; every other verb keeps `limit`.
    #[tokio::test]
    async fn a_slow_start_outlives_the_control_limit_but_a_slow_describe_does_not() {
        let r = recipe();
        let h = handle();
        let script: Script = Arc::new({
            let h = h.clone();
            move |req: &Request| {
                // The client's limit is 2 s (FakeHelper::client); answer after it.
                std::thread::sleep(Duration::from_millis(2600));
                match &req.command {
                    Command::Describe { recipe } => {
                        Reply::Described { recipe: public(recipe.clone()) }
                    }
                    Command::Start { recipe, request_id, .. } => {
                        let state = State::Running;
                        Reply::Started {
                            status: status(h.clone(), request_id.clone(), recipe.clone(), state),
                        }
                    }
                    _ => Reply::Refused { code: Failure::Invalid },
                }
            }
        });
        let fake = FakeHelper::start("slow-start", script);
        let c = fake.client();
        let id = StartId::fresh().unwrap();
        let s = c.start(&prefixed(&r), &id).await.unwrap();
        assert_eq!((s.handle.as_str(), s.state), (h.as_str(), VmState::Running));
        assert!(matches!(c.describe(&prefixed(&r)).await, Err(ClientError::Deadline)));
    }

    #[tokio::test]
    async fn start_is_warm_only_for_a_recipe_registered_warm() {
        let h = handle();
        let script: Script = Arc::new({
            let h = h.clone();
            move |req: &Request| match &req.command {
                Command::Start { recipe, request_id, .. } => Reply::Started {
                    status: status(h.clone(), request_id.clone(), recipe.clone(), State::Starting),
                },
                _ => Reply::Refused { code: Failure::Invalid },
            }
        });
        let fake = FakeHelper::start("warm", script);
        let (warm, cold) = (recipe(), RecipeDigest::from_bytes([9; 32]));
        let c = fake.client().with_warm([&prefixed(&warm)]);
        c.start(&prefixed(&warm), &StartId::fresh().unwrap()).await.unwrap();
        c.start(&prefixed(&cold), &StartId::fresh().unwrap()).await.unwrap();
        // the default client never asks for warm
        fake.client().start(&prefixed(&warm), &StartId::fresh().unwrap()).await.unwrap();
        let asked: Vec<bool> = fake
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, r)| match &r.command {
                Command::Start { warm, .. } => *warm,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(asked, [true, false, false]);
    }

    #[tokio::test]
    async fn a_miscorrelated_reply_is_refused() {
        let script: Script = Arc::new(|req: &Request| match &req.command {
            // answers with another recipe's description
            Command::Describe { .. } => {
                Reply::Described { recipe: public(RecipeDigest::from_bytes([42; 32])) }
            }
            Command::Start { recipe, .. } => Reply::Started {
                status: status(
                    handle(),
                    RequestId::from_bytes([0; 16]),
                    recipe.clone(),
                    State::Running,
                ),
            },
            _ => Reply::Refused { code: Failure::Invalid },
        });
        let fake = FakeHelper::start("miscorrelated", script);
        let c = fake.client();
        assert_eq!(c.describe(&prefixed(&recipe())).await, Err(ClientError::Malformed));
        assert_eq!(
            c.start(&prefixed(&recipe()), &StartId::fresh().unwrap()).await,
            Err(ClientError::Malformed)
        );
    }

    #[tokio::test]
    async fn status_facts_and_both_stop_lanes() {
        let h = handle();
        let script: Script = Arc::new({
            let h = h.clone();
            move |req: &Request| match &req.command {
                Command::Status { target: Selector::Request { request_id } } => Reply::Status {
                    status: status(h.clone(), request_id.clone(), recipe(), State::Running),
                },
                Command::Facts { handle, cursor: 0 } => Reply::Facts {
                    page: FactsPage {
                        handle: handle.clone(),
                        role: Role::Agent,
                        cursor: 0,
                        next_cursor: 2,
                        state: FactsState::Streaming,
                        facts: vec![
                            RootFact::Probe {
                                name: "root/cgroup-v2".into(),
                                ok: true,
                                detail: String::new(),
                            },
                            RootFact::Ready {},
                        ],
                    },
                },
                Command::Facts { handle, cursor } => Reply::Facts {
                    page: FactsPage {
                        handle: handle.clone(),
                        role: Role::Agent,
                        cursor: *cursor,
                        next_cursor: *cursor,
                        state: FactsState::Complete,
                        facts: vec![],
                    },
                },
                Command::Stop { target: Selector::Handle { handle } } => Reply::Stopped {
                    status: status(
                        handle.clone(),
                        RequestId::from_bytes([3; 16]),
                        recipe(),
                        State::Stopped,
                    ),
                },
                _ => Reply::Refused { code: Failure::Invalid },
            }
        });
        let fake = FakeHelper::start("status", script);
        let c = fake.client();
        let id = StartId::fresh().unwrap();
        let st = c.status(&CSel::StartId(id)).await.unwrap();
        assert_eq!(st.handle.as_ref().map(VmHandle::as_str), Some(h.as_str()));
        let vh = VmHandle::parse(h.as_str()).unwrap();
        let p = c.facts(&vh, 0).await.unwrap();
        assert_eq!((p.facts.len(), p.next, p.end), (2, 2, FactsEnd::Open));
        let p = c.facts(&vh, 2).await.unwrap();
        assert_eq!((p.facts.len(), p.end), (0, FactsEnd::Complete));
        let normal = c.stop(&CSel::Handle(vh.clone())).await.unwrap();
        assert!(normal.host_cleanup_proven && normal.guest_facts_complete);
        assert_eq!(normal.readback.len(), 8);
        let emergency = c.emergency_stop(&CSel::Handle(vh)).await.unwrap();
        assert!(emergency.host_cleanup_proven);
        let seen = fake.seen.lock().unwrap().clone();
        let lanes: Vec<bool> = seen
            .iter()
            .filter(|(_, r)| matches!(r.command, Command::Stop { .. }))
            .map(|(e, _)| *e)
            .collect();
        assert_eq!(
            lanes,
            vec![false, true],
            "normal STOP on control.sock, emergency STOP on stop.sock"
        );
    }

    #[tokio::test]
    async fn refusal_codes_and_a_lying_readback_are_typed() {
        let script: Script = Arc::new(|req: &Request| match &req.command {
            Command::Describe { .. } => Reply::Refused { code: Failure::Refused },
            Command::Start { .. } => Reply::Refused { code: Failure::UnknownOutcome },
            Command::Stop { target: Selector::Handle { handle } } => {
                // stopped, but the host readback is incomplete: never a proven cleanup
                let mut st = status(
                    handle.clone(),
                    RequestId::from_bytes([3; 16]),
                    recipe(),
                    State::Stopped,
                );
                st.readback.as_mut().unwrap().cgroup_removed = false;
                st.facts = FactsState::Missing;
                Reply::Stopped { status: st }
            }
            Command::Facts { .. } => Reply::Refused { code: Failure::EvidenceIncomplete },
            _ => Reply::Refused { code: Failure::Busy },
        });
        let fake = FakeHelper::start("refusals", script);
        let c = fake.client();
        assert_eq!(c.describe(&prefixed(&recipe())).await, Err(ClientError::Refused));
        assert_eq!(
            c.start(&prefixed(&recipe()), &StartId::fresh().unwrap()).await,
            Err(ClientError::UnknownOutcome)
        );
        let vh = VmHandle::parse(handle().as_str()).unwrap();
        let r = c.stop(&CSel::Handle(vh.clone())).await.unwrap();
        assert!(!r.host_cleanup_proven && !r.guest_facts_complete);
        assert!(r.readback.contains(&"cgroup_removed=false".to_string()));
        assert_eq!(c.facts(&vh, 0).await, Err(ClientError::EvidenceIncomplete));
        assert_eq!(c.status(&CSel::Handle(vh)).await, Err(ClientError::Busy));
    }

    #[tokio::test]
    async fn a_wrong_peer_gets_no_request_bytes() {
        let dir = std::env::temp_dir().join(format!("osw-lc-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = tokio::net::UnixListener::bind(dir.join(CONTROL_SOCKET)).unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf),
            )
            .await;
            buf.len()
        });
        let own = ExpectedPeer::development_current().unwrap().uid();
        let wrong = ExpectedPeer::development(own ^ 1).unwrap();
        let c = HelperClient::new(
            &dir.join(CONTROL_SOCKET),
            &dir.join(STOP_SOCKET),
            wrong,
            Duration::from_secs(1),
        );
        let r = c.describe(&prefixed(&recipe())).await;
        assert!(matches!(r, Err(ClientError::Peer(ref m)) if m.contains("mismatch")), "{r:?}");
        assert_eq!(server.await.unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
