//! The connection to one running app: found on the first call, and found again
//! after the app restarted.

use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use connector_client::discovery::{
    self, env_value, ConnectionOptions, ConnectionSource, InstanceStatus, ResolvedConnection,
};
use connector_client::identity::{same_app, AppIdentity};
use connector_client::mcp_protocol::BoxFuture;
use connector_client::project::ProjectFacts;
use connector_client::tool_command::tool_arguments;
use connector_client::{ConnectorClient, ConnectorError};
use serde_json::{json, Value};
use tokio::sync::Mutex;

/// One connection. A call holds the link it started on, so that replacing the
/// session's link never interrupts it.
pub struct Link {
    pub client: ConnectorClient,
    pub app: ResolvedConnection,
}

#[derive(Default)]
struct State {
    link: Option<Arc<Link>>,
    /// The app this session works with. It stays selected while the app is
    /// away, so another one is never used by accident.
    selected: Option<ResolvedConnection>,
}

pub struct Session {
    options: ConnectionOptions,
    state: StdMutex<State>,
    /// Held while connecting. Keeps the last failure for the calls that
    /// waited for it.
    connecting: Mutex<Option<(Instant, String)>>,
}

impl Session {
    /// Without a selection, `options` say which app to look for.
    pub fn new(options: ConnectionOptions) -> Self {
        Self {
            options,
            state: StdMutex::default(),
            connecting: Mutex::default(),
        }
    }

    /// Another session with these options, but only for this instance if one is
    /// named.
    pub fn for_instance(&self, app_instance_id: Option<String>) -> Self {
        Self::new(ConnectionOptions {
            app_instance_id,
            ..self.options.clone()
        })
    }

    fn selected(&self) -> Option<ResolvedConnection> {
        self.state.lock().unwrap().selected.clone()
    }

    fn current(&self) -> Option<Arc<Link>> {
        let state = self.state.lock().unwrap();
        state.link.clone().filter(|link| link.client.is_connected())
    }

    fn adopt(&self, link: Link) -> Arc<Link> {
        let link = Arc::new(link);
        let mut state = self.state.lock().unwrap();
        state.selected = Some(link.app.clone());
        state.link = Some(link.clone());
        eprintln!("[tauri-connector-mcp] Connected to {}", describe(&link.app));
        link
    }

    /// Where the selected app is, or where one would be looked for.
    pub fn host(&self) -> String {
        self.selected()
            .map(|app| app.host)
            .or_else(|| env_value("TAURI_CONNECTOR_HOST"))
            .unwrap_or_else(|| "127.0.0.1".into())
    }

    /// The selected app, for the `initialize` result.
    pub fn served(&self) -> Option<Value> {
        let app = self.selected()?;
        let facts = ProjectFacts::of(app.identity.as_ref(), app.instance.as_ref());
        Some(json!({
            "appId": facts.app_id,
            "appName": facts.app_name,
            "projectName": facts.label(),
            "projectRoot": facts.root,
            "host": app.host,
            "port": app.port,
        }))
    }

    /// The connection, made first if there is none.
    pub async fn link(&self) -> Result<Arc<Link>, String> {
        let asked = Instant::now();
        if let Some(link) = self.current() {
            return Ok(link);
        }
        let mut last_failure = self.connecting.lock().await;
        if let Some(link) = self.current() {
            return Ok(link);
        }
        if let Some((_, error)) = last_failure.as_ref().filter(|(at, _)| *at > asked) {
            return Err(error.clone());
        }
        let found = match self.selected() {
            Some(app) if self.options.app_instance_id.is_none() => self.find_again(&app).await,
            // An instance does not come back after a restart.
            _ => connect(self.options.clone()).await,
        };
        *last_failure = found
            .as_ref()
            .err()
            .map(|error| (Instant::now(), error.clone()));
        Ok(self.adopt(found?))
    }

    /// The `driver_session` tool.
    pub async fn control(&self, args: &Value) -> Result<String, String> {
        let args = tool_arguments("driver_session", args)
            .map_err(|error| format!("{}: {error}", error.code()))?;
        match args["action"].as_str() {
            Some("start") => {
                let link = self.start(&args).await?;
                Ok(format!("Connected to {}", describe(&link.app)))
            }
            Some("stop") => {
                self.state.lock().unwrap().link = None;
                Ok("Disconnected".into())
            }
            Some("status") => Ok(match (self.current(), self.selected()) {
                (Some(link), _) => format!("Connected to {}", describe(&link.app)),
                (None, Some(app)) => {
                    format!("Not connected. The next call looks for {}", describe(&app))
                }
                (None, None) => "Not connected".into(),
            }),
            _ => Err("invalid_arguments: 'action' must be start, stop or status".into()),
        }
    }

    /// Connect to the app that `args` name; else to the selected one, or to
    /// whichever discovery finds when that is gone.
    async fn start(&self, args: &Value) -> Result<Arc<Link>, String> {
        let mut last_failure = self.connecting.lock().await;
        let text = |name: &str| args[name].as_str().map(str::to_owned);
        let chosen = ConnectionOptions {
            host: text("host"),
            port: args["port"].as_u64().map(|port| port as u16),
            app_instance_id: text("appInstanceId"),
            ..self.options.clone()
        };
        let named =
            chosen.host.is_some() || chosen.port.is_some() || chosen.app_instance_id.is_some();
        let link = match self.selected().filter(|_| !named) {
            Some(app) => match self.find_again(&app).await {
                Ok(link) => link,
                // It still runs, so another app must be named.
                Err(error) if ConnectorError::parse(&error).code() == "connection_failed" => {
                    return Err(error);
                }
                Err(_) => connect(chosen).await?,
            },
            None => connect(chosen).await?,
        };
        *last_failure = None;
        Ok(self.adopt(link))
    }

    /// Connect to `app` where it was, or where it runs since a restart. Never
    /// connects to another app.
    fn find_again<'a>(
        &'a self,
        app: &'a ResolvedConnection,
    ) -> BoxFuture<'a, Result<Link, String>> {
        Box::pin(async move {
            // Where nobody said who it was, this may be another app. Only the
            // environment asks for whatever runs on a port.
            let same = |now: &AppIdentity| match &app.identity {
                Some(before) => same_app(before, now),
                None => app.source == ConnectionSource::Env,
            };
            let mut client = ConnectorClient::new();
            let mut silent = false;
            let gone = match client.open(&app.host, app.port).await {
                Ok(()) => match client.verify_app_identity(None).await {
                    Ok(now) if !same(&now) => {
                        let now = name(ProjectFacts::of(Some(&now), None));
                        format!("port {} now belongs to {now}", app.port)
                    }
                    Ok(now) => match pinned(&now) {
                        Ok(()) => return Ok(link(client, app, app.port, Some(now))),
                        Err(error) => error,
                    },
                    // It did not say so before either.
                    Err(_) if app.identity.is_none() => {
                        return Ok(link(client, app, app.port, None));
                    }
                    Err(error) => error,
                },
                Err(error) => {
                    silent = error.is_silence();
                    error.to_string()
                }
            };
            // An exact port leaves nothing to search, and only an app that
            // said who it is can be recognised elsewhere. While a silent one
            // may still run, a search would lead to another instance of it.
            let known = app.identity.as_ref().filter(|_| !silent || ended(app));
            if let (Some(before), None) = (known, env_value("TAURI_CONNECTOR_PORT")) {
                let near = before.project_root.as_deref().unwrap_or(&self.options.cwd);
                let before = ProjectFacts::of(Some(before), None);
                let newest = running_apps(near, &app.host)
                    .await
                    .into_iter()
                    .filter(|row| match &row.identity {
                        Some(now) => pinned(now).is_ok(),
                        None => row.state() == "unresponsive",
                    })
                    .filter(|row| {
                        let now = ProjectFacts::of(row.identity.as_ref(), Some(&row.instance));
                        before.same_app(&now)
                    })
                    .max_by_key(|row| row.instance.started_at);
                if let Some(row) = newest {
                    let port = row.instance.ws_port;
                    let Some(now) = row.identity else {
                        return Err(paused(app, port));
                    };
                    let mut client = ConnectorClient::new();
                    client.bind_instance(&now.app_instance_id)?;
                    client.connect(&app.host, port).await?;
                    return Ok(link(client, app, port, Some(now)));
                }
            }
            if silent {
                // It may have been restarted there.
                return Err(paused(app, app.port));
            }
            Err(format!(
                "app_not_found: found no running instance of {} ({gone})",
                describe(app)
            ))
        })
    }
}

fn link(
    client: ConnectorClient,
    app: &ResolvedConnection,
    port: u16,
    identity: Option<AppIdentity>,
) -> Link {
    Link {
        client,
        app: ResolvedConnection {
            port,
            identity,
            instance: None,
            ..app.clone()
        },
    }
}

/// Connect to the app that discovery selects.
fn connect(options: ConnectionOptions) -> BoxFuture<'static, Result<Link, String>> {
    Box::pin(async {
        let app = discovery::resolve_connection(options)
            .await
            .map_err(|error| format!("discovery failed: {error}"))?;
        let mut client = ConnectorClient::new();
        if let Some(identity) = &app.identity {
            client.bind_instance(&identity.app_instance_id)?;
        }
        client.connect(&app.host, app.port).await?;
        Ok(Link { client, app })
    })
}

/// Whether the environment allows this app.
fn pinned(app: &AppIdentity) -> Result<(), String> {
    discovery::validate_identity(
        app,
        env_value("TAURI_CONNECTOR_APP_ID").as_deref(),
        env_value("TAURI_CONNECTOR_APP_INSTANCE_ID").as_deref(),
        None,
    )
}

/// Every app on `host` that a record near `cwd`, its app data directory or
/// the port range leads to.
pub async fn running_apps(cwd: &Path, host: &str) -> Vec<InstanceStatus> {
    let options = ConnectionOptions {
        cwd: cwd.to_path_buf(),
        host: Some(host.into()),
        ..ConnectionOptions::from_current_dir()
    };
    discovery::survey(options).await.instances
}

/// Whether the process of `app` is known to have ended. Nobody can tell that
/// for one on another machine.
fn ended(app: &ResolvedConnection) -> bool {
    let local = matches!(app.host.as_str(), "127.0.0.1" | "localhost");
    let pid = app.identity.as_ref().map(|identity| identity.pid);
    local && pid.is_some_and(|pid| !discovery::pid_is_alive(pid))
}

/// The error for an app that takes connections on `port` but says nothing.
fn paused(app: &ResolvedConnection, port: u16) -> String {
    let app = describe(&ResolvedConnection {
        port,
        ..app.clone()
    });
    format!("connection_failed: {app} does not answer. It may be paused in a debugger, or the machine may be busy. Try again")
}

/// `R2 (com.example.r2) in /src/r2 at 127.0.0.1:9555`
fn describe(app: &ResolvedConnection) -> String {
    let facts = ProjectFacts::of(app.identity.as_ref(), app.instance.as_ref());
    format!("{} at {}:{}", name(facts), app.host, app.port)
}

/// `R2 (com.example.r2) in /src/r2`: two checkouts of an app differ only in
/// the folder.
fn name(facts: ProjectFacts) -> String {
    let app = match (facts.name.or(facts.app_name), facts.app_id) {
        (Some(name), Some(id)) => format!("{name} ({id})"),
        (Some(name), None) | (None, Some(name)) => name.into(),
        (None, None) => "the app".into(),
    };
    match facts.root {
        Some(root) => format!("{app} in {}", root.display()),
        None => app,
    }
}
