//! Runs one parsed command: `local` commands need no app, every other one gets
//! a [`Session`] with the app that was asked for.

use connector_client::discovery::ResolvedConnection;
use connector_client::ConnectorClient;

use crate::args::{Cli, Commands};
use crate::snapshot::{self, RefMap, SnapshotRefs};

mod app;
mod connect;
mod local;
mod page;
mod status;

/// The app a command was pointed at.
struct Session {
    client: ConnectorClient,
    resolved: ResolvedConnection,
    window_id: String,
    /// `--window-id`, for commands that otherwise mean the whole app.
    asked_window: Option<String>,
}

impl Session {
    /// The stored `@eN` refs of this window, also those of earlier snapshots.
    /// Read only by commands that take a ref.
    fn refs(&self) -> RefMap {
        snapshot::stored_refs(&self.resolved, &self.window_id)
    }

    fn save_refs(&self, refs: SnapshotRefs) -> Result<(), String> {
        snapshot::save_ref_cache(&self.resolved, &self.window_id, refs)
    }
}

#[tokio::main]
pub async fn run(cli: Cli) {
    let code = execute(cli).await.unwrap_or_else(|error| {
        eprintln!("Error: {error}");
        1
    });
    if code != 0 {
        std::process::exit(code);
    }
}

/// The exit code of the command; an error is printed and exits 1.
async fn execute(cli: Cli) -> Result<i32, String> {
    let target = connect::target(&cli)?;
    let asked_window = cli.window_id;
    let window_id = asked_window.clone().unwrap_or_else(|| "main".into());
    crate::commands::set_window_id(window_id.clone());
    let session = |(client, resolved)| Session {
        client,
        resolved,
        window_id,
        asked_window,
    };
    match cli.command {
        Commands::Local(command) => local::run(command, target.options).await,
        Commands::Page(command) => {
            let session = session(connect::open(target).await?);
            page::run(&session, command).await.map(|()| 0)
        }
        Commands::App(command) => {
            let session = session(connect::open(target).await?);
            app::run(&session, command).await
        }
    }
}
