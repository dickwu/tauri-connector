//! Commands that need a running app but not the page: sessions, IPC, logs,
//! artifacts, windows, batches and workflows.

use serde_json::json;

use super::Session;
use crate::args::{
    ActArgs, AppCommand, ArtifactCommands, DebugCommands, EventCommands, IpcCommands,
    ResourcesAction, WindowsAction,
};
use crate::snapshot::save_ref_cache;
use crate::{commands, inspection};

pub async fn run(session: &Session, command: AppCommand) -> Result<i32, String> {
    let Session {
        client,
        resolved,
        window_id,
        asked_window,
    } = session;
    match command {
        AppCommand::Picker { command } => {
            return inspection::lifecycle(client, command, window_id).await
        }
        AppCommand::SelectElement(start) => {
            return inspection::picker(client, start.args(window_id, true)).await
        }
        AppCommand::Identity => inspection::identity(client).await?,
        AppCommand::RuntimeHealth { depth, timeout_ms } => {
            let args = json!({"windowId":window_id,"depth":depth,"timeoutMs":timeout_ms});
            inspection::call(client, "runtime_health", &args).await?
        }
        AppCommand::Act(args) => act(session, args).await?,
        AppCommand::Batch(args) => {
            commands::batch(
                client,
                &resolved.host,
                resolved.port,
                &args.spec,
                args.save.as_deref(),
                args.mode.as_deref(),
                args.continue_on_error,
                args.max_parallel,
                window_id,
                &session.refs(),
                |window, refs| save_ref_cache(resolved, window, refs),
            )
            .await?
        }
        AppCommand::Workflow { command } => {
            let instance = resolved.identity.as_ref();
            return commands::workflow(
                client,
                &resolved.host,
                resolved.port,
                command,
                window_id,
                instance.map(|identity| identity.app_instance_id.as_str()),
            )
            .await;
        }
        AppCommand::Ipc { action } => ipc(session, action).await?,
        AppCommand::Emit { event, payload } => {
            commands::ipc_emit(client, &event, payload.as_deref()).await?
        }
        AppCommand::Events { action } => match action {
            EventCommands::Listen { events } => {
                let events = events.concat();
                commands::event_listen(client, "start", &events, asked_window.as_deref()).await?
            }
            EventCommands::Captured {
                pattern,
                since,
                limit,
                run,
            } => commands::event_captured(client, pattern.as_deref(), since, limit, &run).await?,
            EventCommands::Stop => {
                commands::event_listen(client, "stop", &[], asked_window.as_deref()).await?
            }
        },
        AppCommand::Logs(args) => commands::logs(client, &args).await?,
        AppCommand::Runtime(args) => commands::runtime(client, &args).await?,
        AppCommand::Clear { target } => commands::clear_logs(client, &target).await?,
        AppCommand::Debug { action } => debug(session, action).await?,
        AppCommand::Artifacts { action } => artifacts(session, action).await?,
        AppCommand::Windows { action } => match action.unwrap_or(WindowsAction::List) {
            WindowsAction::List => commands::windows(client).await?,
            WindowsAction::Focus => commands::window_focus(client).await?,
        },
        AppCommand::Resize { width, height } => {
            commands::resize(client, window_id, width, height).await?
        }
        AppCommand::Resources { action } => resources(session, action).await?,
        AppCommand::State => commands::state(client).await?,
        AppCommand::Bridge => commands::bridge_status(client).await?,
    }
    Ok(0)
}

async fn act(session: &Session, args: ActArgs) -> Result<(), String> {
    // `act press Enter` names the key, `act press @e5 --key Enter` the target.
    let (target, key) = match (args.target, args.key) {
        (key, None) if args.action == "press" => (None, key),
        given => given,
    };
    let text = (!args.text.is_empty()).then(|| args.text.join(" "));
    commands::act_and_verify(
        &session.client,
        &session.refs(),
        &args.action,
        target.as_deref(),
        text.as_deref(),
        key.as_deref(),
        args.target_selector.as_deref(),
        args.wait_selector.as_deref(),
        args.wait_text.as_deref(),
        args.timeout,
        args.dom,
        args.screenshot,
        args.logs,
        args.ipc,
        args.runtime,
        &session.window_id,
        |refs| session.save_refs(refs),
    )
    .await
}

async fn ipc(session: &Session, action: IpcCommands) -> Result<(), String> {
    let client = &session.client;
    match action {
        IpcCommands::Capture { command } => {
            inspection::capture(client, command, &session.window_id).await
        }
        IpcCommands::Query(query) => inspection::query(client, query).await,
        IpcCommands::Exec {
            command,
            args,
            timeout,
        } => commands::ipc_exec(client, &command, args.as_deref(), timeout).await,
        IpcCommands::Monitor => commands::ipc_monitor(client, "start").await,
        IpcCommands::Unmonitor => commands::ipc_monitor(client, "stop").await,
        IpcCommands::Captured {
            filter,
            pattern,
            since,
            limit,
            run,
        } => commands::ipc_captured(client, filter.as_deref(), pattern, since, limit, &run).await,
    }
}

async fn artifacts(session: &Session, action: ArtifactCommands) -> Result<(), String> {
    let client = &session.client;
    match action {
        ArtifactCommands::List { kind, limit } => {
            commands::artifacts_list(client, kind.as_deref(), limit).await
        }
        ArtifactCommands::Show { artifact, save } => {
            commands::artifact_show(client, &session.resolved, &artifact, save).await
        }
        ArtifactCommands::Prune {
            keep,
            kind,
            manifest_only,
        } => commands::artifact_prune(client, keep, kind.as_deref(), !manifest_only).await,
        ArtifactCommands::Compare {
            before,
            after,
            threshold,
        } => commands::artifact_compare(client, &before, &after, threshold).await,
    }
}

async fn debug(session: &Session, action: DebugCommands) -> Result<(), String> {
    match action {
        DebugCommands::Mark { label } => {
            commands::debug_mark(&session.client, label.as_deref()).await
        }
        DebugCommands::Snapshot {
            dom,
            screenshot,
            logs,
            ipc,
            events,
            runtime,
            since,
            since_mark,
            max_tokens,
            screenshot_name_hint,
        } => {
            commands::debug_snapshot(
                &session.client,
                &session.window_id,
                dom,
                screenshot,
                logs,
                ipc,
                events,
                runtime,
                since,
                since_mark.as_deref(),
                max_tokens,
                screenshot_name_hint.as_deref(),
                |refs| session.save_refs(refs),
            )
            .await
        }
    }
}

async fn resources(session: &Session, action: Option<ResourcesAction>) -> Result<(), String> {
    let client = &session.client;
    match action.unwrap_or(ResourcesAction::List) {
        ResourcesAction::List => commands::resources(client, "list", None, false).await,
        ResourcesAction::Release { request_id, all } => {
            if request_id.is_some() == all {
                return Err("resources release needs a requestId or --all".into());
            }
            commands::resources(client, "release", request_id.as_deref(), all).await
        }
    }
}
