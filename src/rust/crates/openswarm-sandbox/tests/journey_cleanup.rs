//! Failure paths of the shared real-provider fixture must stop every allocated sandbox.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, Result};
use common::{agent, try_journey, FakeEdge};
use openswarm_proto::Fact;
use openswarm_sandbox::{
    AgentSandbox, BoxFut, EdgeAddr, FactStream, ImageSpec, PreparedImage, Provider, Sandbox,
    StopProof,
};
use tokio::sync::{mpsc, Notify};

struct Fixture {
    fault: &'static str,
    first_stopped: Arc<Notify>,
    events: Arc<Mutex<Vec<String>>>,
}

struct Owned {
    id: String,
    fault: &'static str,
    first_stopped: Arc<Notify>,
    events: Arc<Mutex<Vec<String>>>,
    pending: Option<mpsc::Sender<Result<Fact>>>,
}

impl Provider for Fixture {
    fn kind(&self) -> &'static str {
        "fixture"
    }

    fn prepare<'a>(&'a self, _: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>> {
        Box::pin(async { unreachable!("the cleanup fixture does not prepare an image") })
    }

    fn start<'a>(&'a self, a: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            if a.agent.ends_with('2') {
                self.first_stopped.notified().await;
            }
            self.events.lock().unwrap().push(format!("start {}", a.agent));
            Ok(Box::new(Owned {
                id: a.agent.clone(),
                fault: self.fault,
                first_stopped: self.first_stopped.clone(),
                events: self.events.clone(),
                pending: None,
            }) as Box<dyn Sandbox>)
        })
    }
}

impl Sandbox for Owned {
    fn id(&self) -> &str {
        &self.id
    }

    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>> {
        Box::pin(async move {
            let first = self.id.ends_with('1');
            if first && self.fault == "acquire" {
                return Err(anyhow!("injected facts acquisition failure"));
            }
            let (tx, rx) = mpsc::channel(1);
            if first && self.fault == "timeout" {
                self.pending = Some(tx);
            } else if first {
                tx.try_send(Err(anyhow!("injected facts read failure"))).unwrap();
            } else {
                tx.try_send(Ok(Fact::Survivors { n: 0 })).unwrap();
            }
            Ok(FactStream::from_receiver(rx))
        })
    }

    fn stop(&mut self, _: Duration) -> BoxFut<'_, Result<StopProof>> {
        Box::pin(async move {
            self.pending = None;
            self.events.lock().unwrap().push(format!("stop {}", self.id));
            if self.id.ends_with('1') {
                self.first_stopped.notify_one();
            }
            Ok(StopProof {
                provider: "fixture",
                sandbox: self.id.clone(),
                checks: vec!["stopped".into()],
            })
        })
    }
}

#[tokio::test]
async fn facts_failures_and_timeout_stop_the_owner_and_drain_a_later_allocation() {
    for fault in ["acquire", "read", "timeout"] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(Fixture {
            fault,
            first_stopped: Arc::new(Notify::new()),
            events: events.clone(),
        });
        let image = PreparedImage {
            reference: "fixture".into(),
            digest: "fixture".into(),
            digest_of: "fixture",
            index_digest: None,
            runtime: "fixture".into(),
        };
        let mut agents = Vec::new();
        for n in 1..=2 {
            let (edge, addr) = FakeEdge::tcp(&format!("local/agent-{n}")).await;
            agents
                .push((agent(fault, n, EdgeAddr::Tcp(addr), "/unused/facts".into(), &image), edge));
        }
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            try_journey(provider, agents, Duration::from_millis(20)),
        )
        .await
        .expect("cleanup must finish even when a reader fails");
        let error = result.err().expect("the original read failure must remain a failure");
        let expected = match fault {
            "acquire" => "facts: injected facts acquisition failure",
            "read" => "facts: injected facts read failure",
            _ => "no survivors fact within",
        };
        assert!(error.starts_with(&format!("local/agent-1: {expected}")), "{error}");
        assert_eq!(
            *events.lock().unwrap(),
            [
                "start local/agent-1",
                "stop local/agent-1",
                "start local/agent-2",
                "stop local/agent-2",
            ]
        );
    }
}
