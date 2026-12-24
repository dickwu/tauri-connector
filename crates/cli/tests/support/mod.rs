//! A fake connector plugin for CLI tests: a WebSocket server on a free port
//! that answers from a closure and records what it was asked. It runs on its
//! own thread, so it serves the built binary and an in-process client alike.
//!
//! ```ignore
//! let plugin = FakePlugin::start(|command| match command["type"].as_str()? {
//!     "execute_js" => Some(json!({"error": "Element not found: .x"}).into()),
//!     _ => None,
//! });
//! let run = plugin.cli(&["click", ".x"]);
//! assert_eq!(run.code, 1, "{run:?}");
//! ```
#![allow(dead_code)] // every test binary uses a different part

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use connector_client::outcome::{EffectStatus, ExecutionOutcome, WorkflowError};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

/// `appInstanceId` of the built-in `app_identity` answer.
pub const INSTANCE: &str = "fake-instance";

pub enum Reply {
    /// `{id, result}`
    Result(Value),
    /// `{id, error}`: a failure without a typed outcome.
    Error(String),
    /// `{id, error, outcome}`
    Outcome(Box<ExecutionOutcome>),
    /// Close the connection instead of answering.
    Drop,
    /// Keep the connection open and never answer.
    Silence,
}

impl Reply {
    /// The plugin rejected the command before anything ran.
    pub fn not_dispatched(code: &str, message: &str) -> Self {
        Self::Outcome(Box::new(ExecutionOutcome::not_dispatched(
            WorkflowError::new(code, "preparing", message),
        )))
    }

    /// The command ran and definitely failed.
    pub fn failed(code: &str, message: &str) -> Self {
        Self::Outcome(Box::new(ExecutionOutcome::failed(
            WorkflowError::new(code, "executing", message),
            EffectStatus::None,
        )))
    }
}

impl From<Value> for Reply {
    fn from(result: Value) -> Self {
        Self::Result(result)
    }
}

type Answer = dyn Fn(&Value) -> Option<Reply> + Send + Sync;

pub struct FakePlugin {
    pub port: u16,
    dir: PathBuf,
    app_dir: PathBuf,
    received: Arc<Mutex<Vec<Value>>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakePlugin {
    /// `answer` sees every command. `None` leaves it to the built-in answers:
    /// `ping`, `bridge_status` and `app_identity` succeed as in a current
    /// plugin, everything else fails and names the unanswered command.
    pub fn start(answer: impl Fn(&Value) -> Option<Reply> + Send + Sync + 'static) -> Self {
        Self::start_in("app", answer)
    }

    /// [`start`](Self::start) with the [`app_dir`](Self::app_dir) at this place
    /// below [`dir`](Self::dir).
    pub fn start_in(
        app_dir: &str,
        answer: impl Fn(&Value) -> Option<Reply> + Send + Sync + 'static,
    ) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "connector-fake-plugin-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let app_dir = dir.join(app_dir);
        std::fs::create_dir_all(&app_dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let (log, reported_dir) = (received.clone(), app_dir.clone());
        let answer: Arc<Answer> = Arc::new(answer);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let accept = async {
                    while let Ok((stream, _)) = listener.accept().await {
                        let app = (answer.clone(), log.clone(), reported_dir.clone());
                        tokio::spawn(serve(stream, app));
                    }
                };
                tokio::select! {
                    _ = accept => {}
                    _ = stopped => {}
                }
            });
        });
        Self {
            port,
            dir,
            app_dir,
            received,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    /// Private directory that is the home, cache, temp and working directory
    /// of every [`cli`](Self::cli) run, so what one run stores (the ref cache)
    /// is there for the next one. Removed with the plugin.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where the app says it keeps its logs and snapshots.
    pub fn app_dir(&self) -> PathBuf {
        self.app_dir.clone()
    }

    /// Everything received so far, in order and without the request ids.
    pub fn received(&self) -> Vec<Value> {
        self.received.lock().unwrap().clone()
    }

    /// The received commands of one `type`, or inspection calls of one
    /// `operation`.
    pub fn received_of(&self, name: &str) -> Vec<Value> {
        let mut commands = self.received();
        commands.retain(|command| command["type"] == name || command["operation"] == name);
        commands
    }

    /// An in-process client connected to this plugin.
    pub async fn client(&self) -> connector_client::ConnectorClient {
        let mut client = connector_client::ConnectorClient::new();
        client.connect("127.0.0.1", self.port).await.unwrap();
        client
    }

    /// The built CLI pointed at this plugin, ready to adjust and [`run`].
    pub fn command(&self, args: &[&str]) -> Command {
        let port = self.port.to_string();
        self.bare_command(&[&["--host", "127.0.0.1", "--port", &port], args].concat())
    }

    /// The built CLI, which has to find an app by itself: see
    /// [`write_record`](Self::write_record). A port scan reaches this plugin
    /// only. Cargo builds the binary for integration tests only.
    pub fn bare_command(&self, args: &[&str]) -> Command {
        let Some(binary) = option_env!("CARGO_BIN_EXE_tauri-connector") else {
            panic!("only integration tests can run the built CLI");
        };
        let mut command = Command::new(binary);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("TAURI_CONNECTOR_") {
                command.env_remove(name);
            }
        }
        for name in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            command.env(name, &self.dir);
        }
        command.env("TAURI_CONNECTOR_PORT_RANGE", self.port.to_string());
        // The CLI warns about other versions of itself. What this machine has
        // installed must not matter, so there is only a Homebrew formula, and
        // it has the current version.
        let homebrew = self.dir.join("homebrew");
        let formulas = homebrew.join("Library/Taps/dickwu/homebrew-tap/Formula");
        std::fs::create_dir_all(&formulas).unwrap();
        let version = format!("version \"{}\"\n", env!("CARGO_PKG_VERSION"));
        std::fs::write(formulas.join("tauri-connector.rb"), version).unwrap();
        command.env("PATH", "").env("HOMEBREW_REPOSITORY", homebrew);
        command.current_dir(&self.dir).args(args);
        command
    }

    /// Leave the `.connector.json` of this app where the CLI looks for it.
    pub fn write_record(&self, instance: &str) {
        let target = self.dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let record = json!({
            "pid": std::process::id(),
            "ws_port": self.port,
            "app_id": "dev.example.fake",
            "app_instance_id": instance,
            "log_dir": self.app_dir(),
        });
        std::fs::write(target.join(".connector.json"), record.to_string()).unwrap();
    }

    /// Run the built CLI against this plugin.
    pub fn cli(&self, args: &[&str]) -> Run {
        run(self.command(args))
    }
}

impl Drop for FakePlugin {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    /// Stdout as the one JSON value it must be.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }
}

pub fn run(mut command: Command) -> Run {
    let output = command.stdin(Stdio::null()).output().unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

type App = (Arc<Answer>, Arc<Mutex<Vec<Value>>>, PathBuf);

async fn serve(stream: tokio::net::TcpStream, (answer, log, app_dir): App) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let mut command: Value = serde_json::from_str(&text).unwrap();
        let id = command.as_object_mut().unwrap().remove("id");
        log.lock().unwrap().push(command.clone());
        let reply = answer(&command).unwrap_or_else(|| built_in(&command, &app_dir));
        let mut frame = match reply {
            Reply::Result(result) => json!({ "result": result }),
            Reply::Error(error) => json!({ "error": error }),
            Reply::Outcome(outcome) => json!({
                "error": outcome.error.as_ref().map(|error| error.message.as_str()),
                "outcome": outcome,
            }),
            Reply::Drop => return,
            Reply::Silence => continue,
        };
        frame["id"] = json!(id);
        if socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// What a plugin 0.17.12 says about itself: it does not count refused
/// handshakes, and it does not name its directory.
pub fn older_plugin(command: &Value) -> Option<Reply> {
    let mut answer = built_in_answer(name(command), Path::new(""))?;
    if let Some(fields) = answer.as_object_mut() {
        fields.insert("pluginVersion".into(), json!("0.17.12"));
        fields.remove("refusedHandshakes");
        fields.remove("logDir");
    }
    Some(answer.into())
}

fn name(command: &Value) -> &str {
    let name = command["operation"].as_str().or(command["type"].as_str());
    name.unwrap_or("?")
}

fn built_in(command: &Value, app_dir: &Path) -> Reply {
    let name = name(command);
    match built_in_answer(name, app_dir) {
        Some(answer) => answer.into(),
        None => Reply::Error(format!("the fake plugin has no answer for {name}")),
    }
}

fn built_in_answer(name: &str, app_dir: &Path) -> Option<Value> {
    Some(match name {
        "ping" => json!("pong"),
        "bridge_status" => json!({
            "connected": true,
            "clientCount": 1,
            "inspectionProtocolVersion": 1,
            "workflowProtocolVersion": 1,
            "pluginVersion": env!("CARGO_PKG_VERSION"),
            "refusedHandshakes": [],
        }),
        "app_identity" => json!({
            "appInstanceId": INSTANCE,
            "appId": "dev.example.fake",
            "pid": std::process::id(),
            "startedAt": 1,
            "inspectionProtocolVersion": 1,
            "pluginVersion": env!("CARGO_PKG_VERSION"),
            "logDir": app_dir,
        }),
        _ => return None,
    })
}
