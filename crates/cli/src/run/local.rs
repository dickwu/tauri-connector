//! Commands that work without a running app.

use connector_client::discovery::{self, ConnectionOptions};

use crate::args::{HookCommands, LocalCommand, SkillCommands, SnapshotActions};
use crate::{commands, doctor, help, hook, skills, update};

pub async fn run(command: LocalCommand, options: ConnectionOptions) -> Result<i32, String> {
    match command {
        LocalCommand::Examples => println!("{}", help::OVERVIEW),
        LocalCommand::Update { check } => update::run(check).await?,
        LocalCommand::Doctor { json, no_runtime } => {
            return Ok(doctor(json, no_runtime, options).await)
        }
        LocalCommand::Status { json } => return Ok(super::status::status(json, options).await),
        LocalCommand::Hook { action } => match action {
            HookCommands::Install => hook::install()?,
            HookCommands::Remove => hook::remove()?,
        },
        LocalCommand::Skills { action } => match action {
            SkillCommands::List => skills::list(),
            SkillCommands::Get { name } => skills::print(&name)?,
            SkillCommands::Path { name } => {
                println!("{}", skills::materialize(&name)?.display());
            }
        },
        LocalCommand::Snapshots { action } => {
            let resolved = discovery::resolve_connection(options).await?;
            let dir = commands::app_dir(&resolved)
                .ok_or("the app's snapshot directory is not known here: its plugin does not report it, or the app runs on another machine")?
                .join("snapshots");
            match action {
                SnapshotActions::List => commands::list_snapshots(&dir)?,
                SnapshotActions::Read { uuid, file } => {
                    commands::read_snapshot(&dir, &uuid, file.as_deref())?
                }
            }
        }
    }
    Ok(0)
}

async fn doctor(json: bool, no_runtime: bool, connection: ConnectionOptions) -> i32 {
    let options = doctor::Options {
        json,
        no_runtime,
        pid_file: connection.pid_file.clone(),
        connection,
    };
    match doctor::run(options).await {
        Ok(()) => 0,
        Err(error) => {
            // --json keeps every stream machine-readable: the verdict is in
            // `summary.passed` and the exit status.
            if !json {
                eprintln!("{error}");
            }
            1
        }
    }
}
