//! A fake app for connection and discovery tests.
#![allow(dead_code)] // every test binary uses a different part

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use connector_client::discovery::ConnectionOptions;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::tungstenite::Message;

/// Answers on a free local port until it is dropped, which also closes its
/// connections, as when the process exits.
pub struct FakeApp {
    pub port: u16,
    connections: Arc<AtomicUsize>,
    server: JoinHandle<()>,
}

impl FakeApp {
    /// Sends what `reply` returns, with the id of the request unless it has
    /// one. `None` leaves the request unanswered.
    pub async fn start(reply: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let (reply, count) = (Arc::new(reply), connections.clone());
        let server = tokio::spawn(async move {
            let mut open = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let reply = reply.clone();
                open.spawn(async move { serve(stream, reply.as_ref()).await });
            }
        });
        Self {
            port,
            connections,
            server,
        }
    }

    /// An app that says it is `identity`.
    pub async fn with_identity(identity: Value) -> Self {
        Self::start(move |request| {
            Some(match request["type"].as_str() {
                Some("ping") => json!({"result":"pong"}),
                Some("bridge_status") => json!({"result":{"inspectionProtocolVersion":1}}),
                _ => json!({"result":identity}),
            })
        })
        .await
    }

    /// How many connections it has accepted.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for FakeApp {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn serve(stream: TcpStream, reply: impl Fn(&Value) -> Option<Value>) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    while let Some(Ok(message)) = socket.next().await {
        let Ok(request) = serde_json::from_str::<Value>(message.to_text().unwrap_or_default())
        else {
            continue;
        };
        let Some(mut answer) = reply(&request) else {
            continue;
        };
        if answer.get("id").is_none() {
            answer["id"] = request["id"].clone();
        }
        let _ = socket.send(Message::Text(answer.to_string().into())).await;
    }
}

/// The identity of a fake app, which runs in this process.
pub fn identity(instance: &str, app_id: &str, workspace: &Path) -> Value {
    json!({
        "appInstanceId": instance, "appId": app_id, "appName": "Fake",
        "pid": std::process::id(), "startedAt": 1, "pluginVersion": "0.17.5-test",
        "workspacePath": workspace, "inspectionProtocolVersion": 1,
    })
}

/// Writes the record that an app with `identity` on `port` leaves.
pub fn write_record(path: &Path, port: u16, identity: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = json!({
        "pid": identity["pid"], "ws_port": port, "app_name": identity["appName"],
        "app_id": identity["appId"], "app_instance_id": identity["appInstanceId"],
        "started_at": identity["startedAt"],
    });
    std::fs::write(path, record.to_string()).unwrap();
}

pub fn options(cwd: &Path) -> ConnectionOptions {
    ConnectionOptions {
        cwd: cwd.to_path_buf(),
        ..ConnectionOptions::from_current_dir()
    }
}

/// A new directory, by its canonical path. The test removes it.
pub fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "connector-{name}-{}",
        connector_client::inspection::new_request_key()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}
