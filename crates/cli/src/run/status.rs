//! `status`: every connector instance that can be found, and which one the
//! other commands would use.

use connector_client::discovery::{self, ConnectionOptions, InstanceStatus, ResolvedConnection};
use connector_client::project::ProjectFacts;

use crate::versions;

/// Prints the report and returns the exit code.
pub async fn status(json: bool, options: ConnectionOptions) -> i32 {
    let cwd = options.cwd.clone();
    let discovery::Survey {
        host,
        resolved,
        mut instances,
    } = discovery::survey(options).await;
    // Prune only the listing. Discovery still needs the nearby record to
    // avoid silently selecting an unrelated app after this one exits.
    instances.retain(|row| row.still_running(&host));
    let resolve_error = resolved.as_ref().err().cloned();
    let resolved = resolved.ok();
    let identity = resolved.as_ref().and_then(|r| r.identity.as_ref());
    let version_warnings = versions::current_warnings(
        identity.and_then(|identity| identity.plugin_version.as_deref()),
        identity
            .and_then(|identity| {
                identity
                    .project_root
                    .as_deref()
                    .or(identity.workspace_path.as_deref())
            })
            .or(Some(cwd.as_path())),
    );
    let exit_code = exit_code(resolve_error.as_deref());
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "resolved": resolved,
                "resolveError": resolve_error,
                "instances": instances,
                "versionWarnings": version_warnings,
                "screenLocked": connector_client::screen::screen_locked(),
            }))
            .unwrap_or_default()
        );
        return exit_code;
    }
    match (&resolved, &resolve_error) {
        (Some(resolved), _) => println!("{}", connected_line(resolved)),
        (None, Some(error)) => println!("connected: none\n  {error}"),
        (None, None) => println!("connected: none"),
    }
    if instances.is_empty() {
        println!("instances: none");
    } else {
        println!("instances:");
        for status in &instances {
            print_instance(&host, status);
        }
    }
    for warning in &version_warnings {
        println!("warning: {}\n  fix: {}", warning.message, warning.fix);
    }
    if let Some(note) = connector_client::screen::locked_note() {
        println!("warning: {note}");
    }
    exit_code
}

fn connected_line(resolved: &ResolvedConnection) -> String {
    let mut line = format!(
        "connected: {}:{} ({:?})",
        resolved.host, resolved.port, resolved.source
    );
    if let Some(identity) = &resolved.identity {
        let instance = resolved.instance.as_ref();
        line.push_str(&format!(
            " project={:?} app={} id={} plugin={}",
            ProjectFacts::of(Some(identity), instance).label(),
            identity
                .app_name
                .as_deref()
                .or_else(|| instance.and_then(|i| i.app_name.as_deref()))
                .unwrap_or("?"),
            identity.app_id,
            discovery::plugin_version_label(Some(identity)),
        ));
    }
    line
}

fn print_instance(host: &str, status: &InstanceStatus) {
    let instance = &status.instance;
    println!(
        "  {} {host}:{} pid={} project={:?} app={} id={} plugin={} file={}",
        status.state(),
        instance.ws_port,
        if instance.pid == 0 {
            "?".to_string()
        } else {
            instance.pid.to_string()
        },
        status.project,
        instance.app_name.as_deref().unwrap_or("?"),
        instance.app_id.as_deref().unwrap_or("?"),
        discovery::plugin_version_label(status.identity.as_ref()),
        if instance.pid_file.as_os_str().is_empty() {
            "(port scan)".to_string()
        } else {
            instance.pid_file.display().to_string()
        },
    );
    if let Some(error) = &status.error {
        println!("    {error}");
    }
}

/// `status` exits like every other command (`windows`, `eval`, ...): `0`
/// when it selected an app, `1` when it could not (`connected: none`, a
/// refusal such as `ambiguous_app` or `project_mismatch`). The report,
/// including every instance, is printed either way.
fn exit_code(resolve_error: Option<&str>) -> i32 {
    i32::from(resolve_error.is_some())
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_exits_one_when_no_app_is_selected_like_windows() {
        assert_eq!(super::exit_code(None), 0);
        assert_eq!(super::exit_code(Some("ambiguous_app: 2 apps running")), 1);
        assert_eq!(super::exit_code(Some("no running app found")), 1);
    }
}
