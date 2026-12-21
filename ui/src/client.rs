//! Asynchronous IPC client for the read-only graph RPCs.
//!
//! One worker thread owns the connection and runs queries in order. The egui
//! thread only enqueues requests and drains replies, so a slow aggregate never
//! blocks a frame. Duplicate pending requests are coalesced, and replies that
//! arrive after an invalidation are dropped.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use mementofs::ipc::{self, Endpoint, IpcStream};
use serde_json::Value;
use tokio::io::{BufReader, ReadHalf, WriteHalf};
use tokio::runtime::Runtime;
use tokio::time::timeout;

use crate::graph::{GraphQuery, GraphReply};

/// Timeout for one round-trip; a hung daemon must not pin the worker forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Executes graph queries, one at a time. Implemented over IPC in production
/// and by test doubles in unit tests.
pub trait GraphTransport: Send {
    fn call(&mut self, query: &GraphQuery) -> Result<GraphReply, String>;

    /// Drop any cached connection; the next call reconnects.
    fn reset(&mut self) {}
}

/// One NDJSON JSON-RPC connection to the daemon.
pub struct IpcTransport {
    runtime: Runtime,
    endpoint: Endpoint,
    connection: Option<Connection>,
    next_id: u64,
}

struct Connection {
    reader: BufReader<ReadHalf<IpcStream>>,
    writer: WriteHalf<IpcStream>,
}

impl IpcTransport {
    pub fn new(endpoint: Endpoint) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime is always available");
        Self {
            runtime,
            endpoint,
            connection: None,
            next_id: 0,
        }
    }
}

impl GraphTransport for IpcTransport {
    fn call(&mut self, query: &GraphQuery) -> Result<GraphReply, String> {
        let (method, params) = query.to_rpc();
        self.next_id += 1;
        let id = self.next_id;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        // Split the fields so the runtime borrow and the connection borrow are
        // disjoint inside the future.
        let Self {
            runtime,
            endpoint,
            connection,
            ..
        } = self;

        runtime.block_on(async move {
            if connection.is_none() {
                let stream = ipc::connect(endpoint)
                    .await
                    .map_err(|error| error.to_string())?;
                let (reader, writer) = tokio::io::split(stream);
                *connection = Some(Connection {
                    reader: BufReader::new(reader),
                    writer,
                });
            }

            let round_trip = async {
                let connection = connection.as_mut().expect("connected above");
                ipc::write_message(&mut connection.writer, &request.to_string())
                    .await
                    .map_err(|error| error.to_string())?;
                loop {
                    let line = ipc::read_message(&mut connection.reader)
                        .await
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "daemon closed the connection".to_string())?;
                    let value: Value =
                        serde_json::from_str(&line).map_err(|error| error.to_string())?;
                    if value.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    if let Some(error) = value.get("error") {
                        return Err(error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("daemon error")
                            .to_string());
                    }
                    return GraphReply::from_result(
                        query,
                        value.get("result").cloned().unwrap_or(Value::Null),
                    );
                }
            };

            match timeout(REQUEST_TIMEOUT, round_trip).await {
                Ok(Ok(reply)) => Ok(reply),
                Ok(Err(error)) => {
                    *connection = None;
                    Err(error)
                }
                Err(_) => {
                    *connection = None;
                    Err("graph request timed out".to_string())
                }
            }
        })
    }

    fn reset(&mut self) {
        self.connection = None;
    }
}

#[derive(Default)]
struct Shared {
    queue: VecDeque<GraphQuery>,
    /// Queries queued or in flight; prevents duplicate work.
    pending: HashSet<GraphQuery>,
    replies: VecDeque<GraphReply>,
    generation: u64,
    /// Drop the transport's cached connection before the next call.
    reset: bool,
    shutdown: bool,
}

/// Handle to the worker; all methods are cheap and non-blocking.
pub struct GraphClient {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl GraphClient {
    /// Start the worker. `wake` is called after each accepted reply (the UI
    /// passes `egui::Context::request_repaint`).
    pub fn spawn(
        transport: impl GraphTransport + 'static,
        wake: impl Fn() + Send + 'static,
    ) -> Self {
        let shared = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::spawn(move || worker_loop(worker_shared, transport, wake));
        Self {
            shared,
            worker: Some(worker),
        }
    }

    /// Queue a query unless an identical one is already pending.
    pub fn request(&self, query: GraphQuery) {
        let (lock, condvar) = &*self.shared;
        let mut shared = lock.lock().unwrap();
        if shared.pending.insert(query.clone()) {
            shared.queue.push_back(query);
            condvar.notify_one();
        }
    }

    /// Drain the replies received since the last poll.
    pub fn poll(&self) -> Vec<GraphReply> {
        let mut shared = self.shared.0.lock().unwrap();
        shared.replies.drain(..).collect()
    }

    /// Drop queued work, discard replies still in flight and reconnect on the
    /// next request (the daemon may have restarted).
    pub fn invalidate(&self) {
        let (lock, condvar) = &*self.shared;
        let mut shared = lock.lock().unwrap();
        shared.generation += 1;
        shared.queue.clear();
        shared.pending.clear();
        shared.replies.clear();
        shared.reset = true;
        condvar.notify_all();
    }
}

impl Drop for GraphClient {
    fn drop(&mut self) {
        {
            let (lock, condvar) = &*self.shared;
            let mut shared = lock.lock().unwrap();
            shared.shutdown = true;
            condvar.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn worker_loop(
    shared: Arc<(Mutex<Shared>, Condvar)>,
    mut transport: impl GraphTransport,
    wake: impl Fn(),
) {
    loop {
        let (query, generation, reset) = {
            let (lock, condvar) = &*shared;
            let mut state = lock.lock().unwrap();
            while state.queue.is_empty() && !state.shutdown {
                state = condvar.wait(state).unwrap();
            }
            if state.shutdown {
                return;
            }
            (
                state.queue.pop_front().expect("non-empty"),
                state.generation,
                std::mem::take(&mut state.reset),
            )
        };
        if reset {
            transport.reset();
        }

        let reply = transport
            .call(&query)
            .unwrap_or_else(|error| GraphReply::Failed {
                query: query.clone(),
                error,
            });

        let mut state = shared.0.lock().unwrap();
        state.pending.remove(&query);
        if state.generation == generation {
            state.replies.push_back(reply);
            drop(state);
            wake();
        }
        // Otherwise the reply belongs to an invalidated view: drop it.
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};

    use mementofs::store::GraphLevel;

    use super::*;

    /// Records calls and blocks each one until the test releases it.
    struct GatedTransport {
        calls: Arc<Mutex<Vec<GraphQuery>>>,
        resets: Arc<AtomicUsize>,
        started: Sender<()>,
        release: Receiver<()>,
    }

    impl GraphTransport for GatedTransport {
        fn call(&mut self, query: &GraphQuery) -> Result<GraphReply, String> {
            self.calls.lock().unwrap().push(query.clone());
            self.started.send(()).unwrap();
            self.release.recv().unwrap();
            Ok(GraphReply::Level {
                prefix: match query {
                    GraphQuery::Level { prefix } => prefix.clone(),
                    _ => None,
                },
                level: GraphLevel::default(),
                truncated_groups: 0,
            })
        }

        fn reset(&mut self) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Gated {
        client: GraphClient,
        release: Sender<()>,
        started: Receiver<()>,
        calls: Arc<Mutex<Vec<GraphQuery>>>,
        resets: Arc<AtomicUsize>,
    }

    fn gated_client() -> Gated {
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let resets = Arc::new(AtomicUsize::new(0));
        let client = GraphClient::spawn(
            GatedTransport {
                calls: Arc::clone(&calls),
                resets: Arc::clone(&resets),
                started: started_tx,
                release: release_rx,
            },
            || {},
        );
        Gated {
            client,
            release: release_tx,
            started: started_rx,
            calls,
            resets,
        }
    }

    fn next_reply(client: &GraphClient) -> Option<GraphReply> {
        for _ in 0..1_000 {
            if let Some(reply) = client.poll().into_iter().next() {
                return Some(reply);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    #[test]
    fn identical_pending_requests_are_coalesced() {
        let Gated {
            client,
            release,
            started,
            calls,
            ..
        } = gated_client();
        let query = GraphQuery::Level {
            prefix: Some("/".to_string()),
        };

        client.request(query.clone());
        started.recv().unwrap();
        // The first query is in flight, so this one is dropped.
        client.request(query);
        release.send(()).unwrap();

        assert!(next_reply(&client).is_some());
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn replies_after_invalidate_are_discarded() {
        let Gated {
            client,
            release,
            started,
            calls,
            ..
        } = gated_client();

        client.request(GraphQuery::Level {
            prefix: Some("/a".to_string()),
        });
        started.recv().unwrap();
        client.invalidate();
        release.send(()).unwrap();

        // Different key, so it is queued after the stale one.
        client.request(GraphQuery::Level {
            prefix: Some("/b".to_string()),
        });
        started.recv().unwrap();
        release.send(()).unwrap();

        let reply = next_reply(&client).expect("second reply arrives");
        assert_eq!(
            reply.cache_key(),
            Some(crate::cache::CacheKey::Level(Some("/b".to_string())))
        );
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert!(client.poll().is_empty());
    }

    #[test]
    fn invalidate_reconnects_before_the_next_call() {
        let Gated {
            client,
            release,
            started,
            resets,
            ..
        } = gated_client();

        client.request(GraphQuery::Level {
            prefix: Some("/a".to_string()),
        });
        started.recv().unwrap();
        release.send(()).unwrap();
        assert!(next_reply(&client).is_some());

        client.invalidate();
        assert_eq!(resets.load(Ordering::SeqCst), 0);

        client.request(GraphQuery::Level {
            prefix: Some("/b".to_string()),
        });
        started.recv().unwrap();
        release.send(()).unwrap();
        assert!(next_reply(&client).is_some());
        assert_eq!(
            resets.load(Ordering::SeqCst),
            1,
            "the transport must drop its cached connection after invalidate"
        );
    }
}
