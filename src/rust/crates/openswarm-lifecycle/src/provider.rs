//! Unprivileged sandbox adapter. Privileged launch inputs are never sent on the wire.

use crate::{client::Client, protocol::*};
use anyhow::{bail, Context, Result};
use openswarm_sandbox::{
    AgentSandbox, BoxFut, FactStream, ImageSpec, PreparedImage, Provider, Sandbox, StopProof,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch, Mutex},
    task::JoinHandle,
};

/// Recipes are supplied by the trusted run registration step, then authenticated by DESCRIBE.
pub struct RemoteProvider {
    client: Client,
    recipes: BTreeMap<String, PublicRecipe>,
    owned: Arc<Mutex<BTreeMap<RequestId, Option<Handle>>>>,
}

impl RemoteProvider {
    pub fn new(client: Client, recipes: Vec<PublicRecipe>) -> Result<Self> {
        let mut registered = BTreeMap::new();
        for recipe in recipes {
            if recipe.role != Role::Agent ||
                registered.insert(recipe.participant.clone(), recipe).is_some()
            {
                bail!("remote provider requires unique agent recipes");
            }
        }
        if registered.is_empty() || registered.len() > crate::config::MAX_GUESTS {
            bail!("invalid remote recipe count");
        }
        Ok(Self { client, recipes: registered, owned: Arc::new(Mutex::new(BTreeMap::new())) })
    }

    /// Stop every attempted START, including requests whose reply was lost.
    pub async fn shutdown(&self) -> Result<()> {
        let requests: Vec<_> = self.owned.lock().await.keys().cloned().collect();
        let mut failed = 0;
        for request_id in requests {
            if self.client.stop(Selector::Request { request_id: request_id.clone() }).await.is_ok()
            {
                self.owned.lock().await.remove(&request_id);
            } else {
                failed += 1;
            }
        }
        if failed != 0 {
            bail!("{failed} retained remote requests have incomplete teardown");
        }
        Ok(())
    }
}

impl Provider for RemoteProvider {
    fn kind(&self) -> &'static str {
        "firecracker"
    }
    fn prepare<'a>(&'a self, image: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>> {
        Box::pin(async move {
            let recipe = self
                .recipes
                .values()
                .find(|r| image.reference == format!("sha256:{}", r.image_sha256.as_str()))
                .context("image has no registered root recipe")?;
            if self.client.describe(&recipe.recipe).await? != *recipe {
                bail!("registered recipe differs from expected run");
            }
            Ok(PreparedImage {
                reference: image.reference.clone(),
                digest: image.reference.clone(),
                digest_of: "rootfs",
                index_digest: None,
                runtime: "root-authenticated lifecycle.v1 / pinned Firecracker".into(),
            })
        })
    }
    fn start<'a>(&'a self, agent: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            let recipe = self.recipes.get(&agent.agent).context("participant is not registered")?;
            let settings = RecipeDigest::from_bytes(
                Sha256::digest(serde_json::to_vec(&agent.settings)?).into(),
            );
            if agent.run != recipe.run ||
                agent.cpus != recipe.cpus ||
                agent.memory_mib != recipe.memory_mib ||
                settings != recipe.settings_sha256 ||
                agent.image.digest != format!("sha256:{}", recipe.image_sha256.as_str())
            {
                bail!("sandbox request differs from its frozen recipe");
            }
            if self.client.describe(&recipe.recipe).await? != *recipe {
                bail!("registered recipe mismatch");
            }
            let request_id = RequestId::from_bytes(rand::random());
            // Retain the request before sending any START bytes; root admission owns resource
            // durability.
            self.owned.lock().await.insert(request_id.clone(), None);
            let status = self.client.start(&recipe.recipe, &request_id).await?;
            if status.role != recipe.role || status.state != State::Running {
                bail!("owned START did not reach Running; request remains retained for cleanup");
            }
            self.owned.lock().await.insert(request_id.clone(), Some(status.handle.clone()));
            let (stop, _) = watch::channel(false);
            Ok(Box::new(RemoteSandbox {
                id: status.handle.as_str().into(),
                handle: status.handle,
                role: recipe.role,
                request_id,
                client: self.client.clone(),
                owned: self.owned.clone(),
                stop,
                facts_task: None,
                facts_taken: false,
            }) as Box<dyn Sandbox>)
        })
    }
}

struct RemoteSandbox {
    id: String,
    handle: Handle,
    role: Role,
    request_id: RequestId,
    client: Client,
    owned: Arc<Mutex<BTreeMap<RequestId, Option<Handle>>>>,
    stop: watch::Sender<bool>,
    facts_task: Option<JoinHandle<Result<()>>>,
    facts_taken: bool,
}
impl Sandbox for RemoteSandbox {
    fn id(&self) -> &str {
        &self.id
    }
    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>> {
        Box::pin(async move {
            if std::mem::replace(&mut self.facts_taken, true) {
                bail!("facts already taken");
            }
            let client = self.client.clone();
            let handle = self.handle.clone();
            let role = self.role;
            let mut stop = self.stop.subscribe();
            let (sender, receiver) = mpsc::channel(64);
            self.facts_task = Some(tokio::spawn(async move {
                let mut cursor = 0;
                let outcome = async {
                    loop {
                        let page = tokio::select! { result = client.facts(&handle, role, cursor) => result?, _ = stop.changed() => bail!("remote facts cancelled before terminal proof") };
                        let empty = page.facts.is_empty(); cursor = page.next_cursor;
                        for fact in page.facts {
                            tokio::select! { sent = sender.send(Ok(fact.into())) => sent.context("facts consumer closed")?, _ = stop.changed() => bail!("remote facts cancelled") }
                        }
                        if empty {
                            match page.state {
                                FactsState::Complete => return Ok(()),
                                FactsState::Missing | FactsState::Failed => bail!("guest-root facts incomplete"),
                                _ => tokio::select! { _ = tokio::time::sleep(Duration::from_millis(100)) => {}, _ = stop.changed() => bail!("remote facts cancelled") },
                            }
                        }
                    }
                }.await;
                if let Err(error) = outcome {
                    let _sent = sender.send(Err(error)).await;
                }
                Ok(())
            }));
            Ok(FactStream::from_receiver(receiver))
        })
    }
    fn stop(&mut self, _: Duration) -> BoxFut<'_, Result<StopProof>> {
        Box::pin(async move {
            let _sent = self.stop.send(true);
            let status = self.client.stop(Selector::Handle { handle: self.handle.clone() }).await?;
            if let Some(mut task) = self.facts_task.take() {
                match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
                    Ok(result) => result??,
                    Err(_) => {
                        task.abort();
                        let _joined = task.await;
                        bail!("remote facts task did not drain");
                    }
                }
            }
            self.owned.lock().await.remove(&self.request_id);
            Ok(StopProof {
                provider: "firecracker",
                sandbox: self.id.clone(),
                checks: vec![format!(
                    "root-authenticated retained teardown: {:?}",
                    status.readback.context("missing host readback")?
                )],
            })
        })
    }
}
impl Drop for RemoteSandbox {
    fn drop(&mut self) {
        let _sent = self.stop.send(true);
        if let Some(task) = self.facts_task.take() {
            task.abort();
        }
        // Requests stay in provider ownership until explicit successful STOP/shutdown.
    }
}
