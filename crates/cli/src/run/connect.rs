//! From flags, environment and remembered handles to one connected app.

use std::path::PathBuf;

use connector_client::discovery::{self, ConnectionOptions, ResolvedConnection};
use connector_client::ConnectorClient;

use crate::args::{AppCommand, ArtifactCommands, Cli, Commands, IpcCommands, WorkflowCommand};
use crate::identity_binding;
use crate::inspection::CaptureCommand;

/// Which app the command wants.
pub struct Target {
    pub options: ConnectionOptions,
    /// Where to look before `options`: the process that ran the workflow.
    first: Option<ConnectionOptions>,
    /// The command changes a workflow run whose app instance is not known here.
    binding_unavailable: bool,
}

pub fn target(cli: &Cli) -> Result<Target, String> {
    let run = workflow_run(&cli.command);
    let explicit = cli
        .app_instance_id
        .clone()
        .or_else(|| discovery::env_value("TAURI_CONNECTOR_APP_INSTANCE_ID"));
    let remembered = run.and_then(|run| {
        identity_binding::load(run.id()).unwrap_or_else(|error| {
            // An instance the caller names is used instead of the binding, so
            // there is nothing to warn about.
            if matches!(run, WorkflowRun::Change(_)) && explicit.is_none() {
                eprintln!("Handle binding unavailable: {error}");
            }
            None
        })
    });
    let options = ConnectionOptions {
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        host: cli.host.clone(),
        port: cli.port,
        app_id: cli.app_id.clone(),
        app_instance_id: explicit.clone().or_else(|| {
            handle(&cli.command)
                .and_then(connector_client::identity::instance_from_handle)
                .map(str::to_owned)
        }),
        pid_file: cli.pid_file.clone(),
        allow_unrelated_app: cli.any_app,
        project: cli.project.clone(),
    };
    let bound = remembered.as_ref().map(|binding| ConnectionOptions {
        host: Some(cli.host.clone().unwrap_or_else(|| binding.host.clone())),
        port: Some(cli.port.unwrap_or(binding.port)),
        app_instance_id: Some(binding.app_instance_id.clone()),
        ..options.clone()
    });
    // A later process of the app still has the run in its journal, so reading
    // it is not tied to the process that ran it. Changing it is.
    if let Some(WorkflowRun::Change(_)) = run {
        let instance = remembered.as_ref().map(|b| b.app_instance_id.as_str());
        if instance.is_some_and(|bound| explicit.as_deref().is_some_and(|asked| asked != bound)) {
            return Err("app_identity_mismatch: run belongs to another app instance".into());
        }
        return Ok(Target {
            binding_unavailable: remembered.is_none() && explicit.is_none(),
            options: bound.unwrap_or(options),
            first: None,
        });
    }
    let endpoint_given = cli.host.is_some() || cli.port.is_some() || explicit.is_some();
    Ok(Target {
        options,
        first: bound.filter(|_| !endpoint_given),
        binding_unavailable: false,
    })
}

/// The earlier run a workflow command names.
#[derive(Clone, Copy)]
enum WorkflowRun<'a> {
    Read(&'a str),
    Change(&'a str),
}

impl<'a> WorkflowRun<'a> {
    fn id(self) -> &'a str {
        match self {
            Self::Read(id) | Self::Change(id) => id,
        }
    }
}

fn workflow_run(command: &Commands) -> Option<WorkflowRun<'_>> {
    let Commands::App(AppCommand::Workflow { command }) = command else {
        return None;
    };
    match command {
        WorkflowCommand::Get { run_id, .. } => Some(WorkflowRun::Read(run_id)),
        WorkflowCommand::Cancel { run_id } | WorkflowCommand::Resume { run_id, .. } => {
            Some(WorkflowRun::Change(run_id))
        }
        WorkflowCommand::Run { .. } | WorkflowCommand::Capabilities => None,
    }
}

/// The picker, capture or artifact handle the command names. Such a handle
/// carries the app instance it belongs to.
fn handle(command: &Commands) -> Option<&str> {
    let Commands::App(command) = command else {
        return None;
    };
    match command {
        AppCommand::Picker { command } => command.handle(),
        AppCommand::Ipc { action } => match action {
            IpcCommands::Capture {
                command:
                    CaptureCommand::Status { capture_session_id }
                    | CaptureCommand::Stop { capture_session_id },
            } => Some(capture_session_id),
            IpcCommands::Query(query) => Some(&query.capture_session_id),
            _ => None,
        },
        AppCommand::Artifacts { action } => match action {
            ArtifactCommands::Show { artifact, .. } => Some(artifact),
            ArtifactCommands::Compare { before, .. } => Some(before),
            _ => None,
        },
        _ => None,
    }
}

/// Connect to exactly the app that strict discovery selects.
pub async fn open(target: Target) -> Result<(ConnectorClient, ResolvedConnection), String> {
    let found = match target.first {
        Some(first) => discovery::resolve_connection(first).await.ok(),
        None => None,
    };
    let resolved = match found {
        Some(resolved) => resolved,
        None => discovery::resolve_connection(target.options).await?,
    };
    let client = crate::commands::connect(&resolved).await?;
    if target.binding_unavailable {
        let status = client
            .send(serde_json::json!({"type":"bridge_status"}))
            .await;
        if status.is_ok_and(|status| status["inspectionProtocolVersion"] == 1) {
            return Err("app_identity_required: no retained binding for this run; supply --app-instance-id from the original report".into());
        }
    }
    Ok((client, resolved))
}
