//! Server-sent events: the framing (SPEC §4) and the per-client queue whose depth, in events,
//! decides when a client has fallen behind.

use std::{
    convert::Infallible,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use http_body::Frame;
use tokio::sync::{mpsc, Notify};

/// Append one message: `id: <id>` when given, `event: <event>`, then `data:` lines (a newline in
/// `data` starts another `data:` line, so any payload frames correctly), then a blank line.
pub fn frame(out: &mut Vec<u8>, id: Option<u64>, event: &str, data: &[u8]) {
    if let Some(id) = id {
        out.extend_from_slice(b"id: ");
        out.extend_from_slice(id.to_string().as_bytes());
        out.push(b'\n');
    }
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.push(b'\n');
    let data = data.strip_suffix(b"\n").unwrap_or(data);
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.push(b'\n');
}

/// The keep-alive comment.
pub const HEARTBEAT: &[u8] = b": hb\n\n";

struct Shared {
    queued: AtomicUsize,
    drained: Notify,
}

/// The sending side of one client's queue.
pub struct Queue {
    tx: mpsc::UnboundedSender<(Bytes, usize)>,
    shared: Arc<Shared>,
}

/// The reply body that drains a [`Queue`].
pub struct QueueBody {
    rx: mpsc::UnboundedReceiver<(Bytes, usize)>,
    shared: Arc<Shared>,
}

/// A new queue and its body.
pub fn queue() -> (Queue, QueueBody) {
    let (tx, rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared { queued: AtomicUsize::new(0), drained: Notify::new() });
    (Queue { tx, shared: shared.clone() }, QueueBody { rx, shared })
}

/// The client went away.
#[derive(Debug)]
pub struct Closed;

impl Queue {
    /// Queue `bytes` holding `events` events. The caller bounds the depth with [`Queue::queued`];
    /// the channel itself is unbounded so that a full queue is a decision, not a wait.
    pub fn push(&self, bytes: Bytes, events: usize) -> Result<(), Closed> {
        self.shared.queued.fetch_add(events, Ordering::AcqRel);
        self.tx.send((bytes, events)).map_err(|_| {
            self.shared.queued.fetch_sub(events, Ordering::AcqRel);
            Closed
        })
    }

    /// Events queued and not yet taken by the connection.
    pub fn queued(&self) -> usize {
        self.shared.queued.load(Ordering::Acquire)
    }

    /// Whether the client went away.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Wait until the connection takes something (or the client goes away), at most `d`.
    pub async fn drained(&self, d: std::time::Duration) {
        let _ = tokio::time::timeout(d, self.shared.drained.notified()).await;
    }
}

impl http_body::Body for QueueBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some((b, n))) => {
                self.shared.queued.fetch_sub(n, Ordering::AcqRel);
                self.shared.drained.notify_waiters();
                Poll::Ready(Some(Ok(Frame::data(b))))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for QueueBody {
    fn drop(&mut self) {
        self.shared.drained.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        let mut out = Vec::new();
        frame(&mut out, Some(7), "probe", b"{\"seq\":7}\n");
        frame(&mut out, None, "row", b"a\nb");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "id: 7\nevent: probe\ndata: {\"seq\":7}\n\nevent: row\ndata: a\ndata: b\n\n"
        );
    }

    #[tokio::test]
    async fn the_queue_counts_events_until_taken() {
        use http_body_util::BodyExt as _;
        let (q, mut body) = queue();
        q.push(Bytes::from_static(b"x"), 3).unwrap();
        q.push(Bytes::from_static(b"y"), 2).unwrap();
        assert_eq!(q.queued(), 5);
        let f = body.frame().await.unwrap().unwrap();
        assert_eq!(f.into_data().unwrap(), Bytes::from_static(b"x"));
        assert_eq!(q.queued(), 2);
        drop(body);
        assert!(q.is_closed());
        assert!(q.push(Bytes::new(), 1).is_err());
        assert_eq!(q.queued(), 2);
    }
}
