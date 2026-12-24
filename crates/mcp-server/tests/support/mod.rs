//! A fake app and the built server, talking over real sockets and pipes.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::tungstenite::Message;

/// Long enough for a loaded machine; no test waits for it to pass.
const PATIENCE: Duration = Duration::from_secs(120);

/// A directory with nothing but what the test puts there. The server runs in
/// it, so it sees no real app.
pub struct Project {
    pub dir: PathBuf,
}

impl Project {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "connector-mcp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join("target")).unwrap();
        Self { dir }
    }

    /// Leave the record that a running app writes.
    pub fn record(&self, app: &App) {
        self.record_as(".connector.json", app);
    }

    /// The same under another name, as further apps do.
    pub fn record_as(&self, file: &str, app: &App) {
        let identity = &app.identity;
        let record = json!({
            "pid": identity["pid"],
            "ws_port": app.port,
            "app_id": identity["appId"],
            "app_name": identity["appName"],
            "app_instance_id": identity["appInstanceId"],
            "started_at": identity["startedAt"],
        });
        std::fs::write(self.dir.join("target").join(file), record.to_string()).unwrap();
    }

    pub fn record_file(&self) -> PathBuf {
        self.dir.join("target/.connector.json")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn listener() -> std::net::TcpListener {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap()
}

/// Listen where a stopped app did. The system can keep a port for a moment
/// after it was closed.
pub async fn listen_again(port: u16) -> std::net::TcpListener {
    for _ in 0..PATIENCE.as_millis() / 10 {
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            return listener;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("port {port} stays in use");
}

pub fn port_of(listener: &std::net::TcpListener) -> u16 {
    listener.local_addr().unwrap().port()
}

type Answer = dyn Fn(&Value) -> Value + Send + Sync;

/// An app with the connector plugin. Dropping it ends its process: the port
/// and every connection close.
pub struct App {
    pub port: u16,
    pub identity: Value,
    received: Arc<Mutex<Vec<Value>>>,
    exit: watch::Sender<()>,
    task: JoinHandle<()>,
}

impl App {
    pub fn start(name: &str, instance: &str) -> Self {
        Self::on(listener(), name, instance)
    }

    pub fn on(listener: std::net::TcpListener, name: &str, instance: &str) -> Self {
        Self::answering(listener, name, instance, |_| None)
    }

    /// An app that names `root` as its project.
    pub fn in_project(
        listener: std::net::TcpListener,
        root: &Path,
        name: &str,
        instance: &str,
    ) -> Self {
        let mut identity = identity(name, instance);
        identity["projectRoot"] = json!(root.canonicalize().unwrap());
        Self::with_identity(listener, identity, |_| None)
    }

    /// `answer` gives the reply (`result`, or `error` and `outcome`) to a
    /// command; `null` keeps silent. `None` leaves it to the app: it says who
    /// it is, and has no result for everything else.
    pub fn answering(
        listener: std::net::TcpListener,
        name: &str,
        instance: &str,
        answer: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        Self::with_identity(listener, identity(name, instance), answer)
    }

    pub fn with_identity(
        listener: std::net::TcpListener,
        identity: Value,
        answer: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        listener.set_nonblocking(true).unwrap();
        let port = port_of(&listener);
        let received = Arc::new(Mutex::new(Vec::new()));
        let answer: Arc<Answer> = {
            let identity = identity.clone();
            Arc::new(move |command| {
                answer(command).unwrap_or_else(|| {
                    let result = match command["type"].as_str() {
                        Some("ping") => json!("pong"),
                        Some("bridge_status") => json!({
                            "inspectionProtocolVersion": 1,
                            "workflowProtocolVersion": 1,
                            "pluginVersion": "0.17.12",
                            "refusedHandshakes": [],
                        }),
                        _ if command["operation"] == "app_identity" => identity.clone(),
                        _ => Value::Null,
                    };
                    json!({ "result": result })
                })
            })
        };
        let log = received.clone();
        let (exit, mut exited) = watch::channel(());
        let task = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let mut connections = JoinSet::new();
            loop {
                let stream = tokio::select! {
                    Ok((stream, _)) = listener.accept() => stream,
                    _ = exited.changed() => break,
                };
                let client = serve(stream, answer.clone(), log.clone(), exited.clone());
                connections.spawn(client);
            }
            drop(listener);
            while connections.join_next().await.is_some() {}
        });
        Self {
            port,
            identity,
            received,
            exit,
            task,
        }
    }

    /// The commands received since the last call, without their ids, and
    /// without the questions who the app is and what it can do.
    pub fn received(&self) -> Vec<Value> {
        let mut commands = std::mem::take(&mut *self.received.lock().unwrap());
        commands.retain(|command| {
            command["type"] != "bridge_status" && command["operation"] != "app_identity"
        });
        commands
    }

    /// End the process. Its port is free then, and its clients have noticed:
    /// what they send before that is lost, and they cannot tell why.
    pub async fn stop(mut self) {
        self.exit.send(()).unwrap();
        let ended = tokio::time::timeout(PATIENCE, &mut self.task).await;
        ended.expect("the clients hang up").unwrap();
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn identity(name: &str, instance: &str) -> Value {
    let started_at = std::time::UNIX_EPOCH.elapsed().unwrap().as_micros() as u64;
    json!({
        "appInstanceId": instance,
        "appId": format!("dev.example.{name}"),
        "appName": name,
        "pid": std::process::id(),
        "startedAt": started_at,
        "inspectionProtocolVersion": 1,
        "pluginVersion": "0.17.12",
    })
}

async fn serve(
    stream: TcpStream,
    answer: Arc<Answer>,
    log: Arc<Mutex<Vec<Value>>>,
    mut exited: watch::Receiver<()>,
) {
    let accepted = tokio::select! {
        accepted = tokio_tungstenite::accept_async(stream) => accepted,
        _ = exited.changed() => return,
    };
    let Ok(mut socket) = accepted else { return };
    loop {
        let message = tokio::select! {
            message = socket.next() => message,
            _ = exited.changed() => {
                // A process that ends does not say goodbye.
                let _ = socket.get_mut().shutdown().await;
                while let Some(Ok(_)) = socket.next().await {}
                return;
            }
        };
        let text = match message {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(_)) => continue,
            _ => return,
        };
        let mut command: Value = serde_json::from_str(&text).unwrap();
        let id = command.as_object_mut().unwrap().remove("id");
        log.lock().unwrap().push(command.clone());
        let mut reply = answer(&command);
        if reply.is_null() {
            continue;
        }
        reply["id"] = json!(id);
        if socket
            .send(Message::Text(reply.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// The built server, spoken to like an MCP client does.
pub struct Mcp {
    _process: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    last_id: u64,
    /// Send every request as 2026-07-28 has them: without a handshake, but with
    /// its own metadata.
    pub stateless: bool,
}

impl Mcp {
    /// Start in `dir`. Ports are scanned only where `env` says so.
    pub fn start(dir: &Path, env: &[(&str, String)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tauri-connector-mcp"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("TAURI_CONNECTOR_") {
                command.env_remove(name);
            }
        }
        let mut process = command
            .current_dir(dir)
            .env("TAURI_CONNECTOR_APP_DATA_ROOT", dir)
            // Port 1 is privileged, so nothing answers there.
            .env("TAURI_CONNECTOR_PORT_RANGE", "1")
            // Half of what its threads have otherwise, so that these tests
            // notice first when its calls nest too deeply.
            .env("RUST_MIN_STACK", "1048576")
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: process.stdin.take().unwrap(),
            output: BufReader::new(process.stdout.take().unwrap()).lines(),
            _process: process,
            last_id: 0,
            stateless: false,
        }
    }

    pub async fn send(&mut self, line: &str) {
        self.input.write_all(line.as_bytes()).await.unwrap();
        self.input.write_all(b"\n").await.unwrap();
        self.input.flush().await.unwrap();
    }

    /// The next line the server writes.
    pub async fn receive(&mut self) -> Value {
        let line = tokio::time::timeout(PATIENCE, self.output.next_line()).await;
        let line = line.expect("the server answers").unwrap();
        serde_json::from_str(&line.expect("the server still runs")).unwrap()
    }

    /// Send nothing more. The server then answers what it still has, and ends:
    /// this returns what it writes until then.
    pub async fn finish(mut self) -> Vec<Value> {
        drop(self.input);
        let mut rest = Vec::new();
        loop {
            let line = tokio::time::timeout(PATIENCE, self.output.next_line()).await;
            match line.expect("the server ends").unwrap() {
                Some(line) => rest.push(serde_json::from_str(&line).unwrap()),
                None => return rest,
            }
        }
    }

    pub async fn send_request(&mut self, method: &str, mut params: Value) -> u64 {
        self.last_id += 1;
        let id = self.last_id;
        if self.stateless {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            });
        }
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&request.to_string()).await;
        id
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let reply = self.receive().await;
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    pub async fn initialize(&mut self, version: &str) -> Value {
        let params = json!({
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" }
        });
        let reply = self.request("initialize", params).await;
        self.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        reply["result"].clone()
    }

    pub async fn send_call(&mut self, tool: &str, args: Value) -> u64 {
        let params = json!({ "name": tool, "arguments": args });
        self.send_request("tools/call", params).await
    }

    /// The `tools/call` result.
    pub async fn call(&mut self, tool: &str, args: Value) -> Value {
        let id = self.send_call(tool, args).await;
        let reply = self.receive().await;
        assert_eq!(reply["id"], id, "{reply}");
        reply["result"].clone()
    }

    /// The text of a call that must succeed.
    pub async fn text(&mut self, tool: &str, args: Value) -> String {
        let result = self.call(tool, args).await;
        assert_ne!(result["isError"], true, "{result}");
        result["content"][0]["text"].as_str().unwrap().to_owned()
    }

    /// Code and message of a call that must fail.
    pub async fn failure(&mut self, tool: &str, args: Value) -> (String, String) {
        let result = self.call(tool, args).await;
        assert_eq!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let report: Value = serde_json::from_str(text).unwrap();
        let error = &report["outcome"]["error"];
        let field = |name: &str| match error[name].as_str() {
            Some(value) => value.to_owned(),
            None => panic!("{tool}: no {name} in {report}"),
        };
        (field("code"), field("message"))
    }
}
