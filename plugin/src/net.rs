//! Port selection shared by the bridge, WebSocket and MCP listeners.

use std::net::TcpListener;

/// Bind the first free port in the inclusive range `start..=end` and keep the
/// listener, so no other process can take the port between selection and use.
///
/// The returned listener is non-blocking, ready for
/// `tokio::net::TcpListener::from_std`. Listeners bind through [`bind_plan`].
#[cfg(test)]
pub(crate) fn bind_in_range(
    addr: &str,
    start: u16,
    end: u16,
) -> Result<(TcpListener, u16), String> {
    bind_first(addr, start, end, start..=end)
}

fn bind_first(
    addr: &str,
    start: u16,
    end: u16,
    ports: impl Iterator<Item = u16>,
) -> Result<(TcpListener, u16), String> {
    if start > end {
        return Err(format!("Invalid port range {start}-{end}"));
    }
    let mut last_error = None;
    for port in ports {
        match TcpListener::bind((addr, port)) {
            Ok(listener) => {
                listener
                    .set_nonblocking(true)
                    .map_err(|e| format!("Failed to configure listener on {addr}:{port}: {e}"))?;
                let bound = listener.local_addr().map(|a| a.port()).unwrap_or(port);
                return Ok((listener, bound));
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(match last_error {
        Some(e) => format!("No available port on {addr} in range {start}-{end} (last error: {e})"),
        None => format!("No available port on {addr} in range {start}-{end}"),
    })
}

/// Bind a listener's [`PortPlan`]: its preferred (remembered) port, else the
/// first free port of a range, or exactly the configured port (a busy exact
/// port is an error, never a fallback).
pub(crate) fn bind_plan(
    addr: &str,
    plan: &connector_client::ports::PortPlan,
) -> Result<(TcpListener, u16), String> {
    bind_first(addr, plan.start, plan.end, plan.candidates())
        .map_err(|error| plan.bind_error(&error))
}

/// The WebSocket and MCP ports an app bound last time (0.17.8), kept in its
/// app data dir as `.tauri-connector/ports.json`. Before this, two apps on
/// the default ranges swapped 9555/9556 and 9557/9558 whenever they started
/// in the other order (gfit). Each app now tries its own last ports first,
/// so the pair settles after the first run with both apps, and a single app
/// keeps 9555/9556.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RememberedPorts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<u16>,
}

pub(crate) const REMEMBERED_PORTS_FILE: &str = "ports.json";

impl RememberedPorts {
    pub(crate) fn load(dir: &std::path::Path) -> Self {
        std::fs::read_to_string(dir.join(REMEMBERED_PORTS_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Record the ports bound from a range; exact ports are not remembered
    /// (they win anyway) and keep the earlier entry.
    pub(crate) fn update(
        self,
        ws: Option<u16>,
        ws_plan: &connector_client::ports::PortPlan,
        mcp: Option<u16>,
        mcp_plan: &connector_client::ports::PortPlan,
    ) -> Self {
        let pick =
            |bound: Option<u16>, plan: &connector_client::ports::PortPlan, old: Option<u16>| {
                if plan.exact.is_some() {
                    old
                } else {
                    bound.or(old)
                }
            };
        Self {
            ws: pick(ws, ws_plan, self.ws),
            mcp: pick(mcp, mcp_plan, self.mcp),
        }
    }

    pub(crate) fn save(self, dir: &std::path::Path) {
        if let Ok(text) = serde_json::to_string(&self) {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join(REMEMBERED_PORTS_FILE), text);
        }
    }
}

/// `TAURI_CONNECTOR_REMEMBER_PORTS=0` (or `false`/`off`) turns remembered
/// ports off: every start scans from the range start, as before 0.17.8.
pub(crate) fn remember_ports_enabled(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

#[cfg(test)]
mod tests {
    use super::{bind_in_range, bind_plan};

    /// Run `check` with a port that was free a moment ago. Another process,
    /// such as a second run of these tests, can take it first, so `check`
    /// only fails the test if it fails on every one of several ports.
    fn on_a_free_port(check: impl Fn(u16) -> Result<(), String>) {
        let failed = (0..20).map_while(|_| {
            let (probe, port) = bind_in_range("127.0.0.1", 0, 0).unwrap();
            drop(probe);
            check(port).err()
        });
        let failed: Vec<String> = failed.collect();
        assert!(failed.len() < 20, "{failed:#?}");
    }

    #[test]
    fn a_busy_exact_port_fails_without_falling_back() {
        use connector_client::ports::{self, WS_PORT_VAR};
        let plan = |port: u16| {
            let (plan, _) = ports::resolve_port(
                |name| (name == WS_PORT_VAR).then(|| port.to_string()),
                WS_PORT_VAR,
                ports::WS_RANGE_VAR,
                None,
                None,
                ports::DEFAULT_WS_RANGE,
            )
            .unwrap();
            plan
        };
        let (_held, port) = bind_in_range("127.0.0.1", 0, 0).unwrap();
        let error = bind_plan("127.0.0.1", &plan(port)).unwrap_err();
        assert!(
            error.contains(WS_PORT_VAR) && error.contains("never falls back"),
            "{error}"
        );
        // When it is free, exactly that port is bound.
        on_a_free_port(|port| {
            let (_listener, bound) = bind_plan("127.0.0.1", &plan(port))?;
            assert_eq!(bound, port);
            Ok(())
        });
    }

    #[test]
    fn range_end_is_inclusive_and_listener_is_held() {
        on_a_free_port(|port| {
            let (_held, chosen) = bind_in_range("127.0.0.1", port, port)?;
            assert_eq!(chosen, port);
            // While held, the same single-port range must report exhaustion.
            let err = bind_in_range("127.0.0.1", port, port).unwrap_err();
            assert!(err.contains(&format!("{port}-{port}")), "{err}");
            Ok(())
        });
    }

    #[test]
    fn two_apps_keep_their_ports_whichever_starts_first() {
        on_a_free_port(|port| two_apps_keep_their_ports(port.min(u16::MAX - 4)));
    }

    /// Two apps that both use the range `base..=base + 3`.
    fn two_apps_keep_their_ports(base: u16) -> Result<(), String> {
        // gfit: two apps on the default range swapped ports on restart.
        use super::{RememberedPorts, remember_ports_enabled};
        use connector_client::ports::{self, PortPlan};
        let range = |preferred: Option<u16>| {
            let (plan, _) = ports::resolve_port(
                |_| None,
                ports::WS_PORT_VAR,
                ports::WS_RANGE_VAR,
                None,
                Some((base, base + 3)),
                ports::DEFAULT_WS_RANGE,
            )
            .unwrap();
            plan.with_preferred(preferred)
        };
        let dir_a = std::env::temp_dir().join(format!("tc-ports-a-{}", std::process::id()));
        let dir_b = std::env::temp_dir().join(format!("tc-ports-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        // Start the app whose directory is `dir`, return its listener.
        let start = |dir: &std::path::Path| {
            let memory = RememberedPorts::load(dir);
            let plan = range(memory.ws);
            let (listener, port) = bind_plan("127.0.0.1", &plan)?;
            memory.update(Some(port), &plan, None, &plan).save(dir);
            Ok::<_, String>((listener, port))
        };
        // A single app keeps the range start, run after run.
        let (a, a_first) = start(&dir_a)?;
        drop(a);
        let (a, a_alone) = start(&dir_a)?;
        // B starts while A runs: next port, remembered.
        let (b, b_first) = start(&dir_b)?;
        drop((a, b));
        // Restart in the other order: each app gets its own port back.
        let (b, b_again) = start(&dir_b)?;
        let (a, a_again) = start(&dir_a)?;
        drop((a, b));
        let bound = [a_first, a_alone, b_first, b_again, a_again];
        if bound != [base, base, base + 1, base + 1, base] {
            return Err(format!("bound {bound:?} in the range from {base}"));
        }
        // An exact port wins and is not remembered.
        let exact = ports::resolve_port(
            |name| (name == ports::WS_PORT_VAR).then(|| (base + 2).to_string()),
            ports::WS_PORT_VAR,
            ports::WS_RANGE_VAR,
            None,
            None,
            ports::DEFAULT_WS_RANGE,
        )
        .unwrap()
        .0
        .with_preferred(Some(base));
        assert_eq!(exact.preferred, None);
        assert_eq!(exact.candidates().collect::<Vec<_>>(), vec![base + 2]);
        let kept = RememberedPorts::load(&dir_a).update(Some(base + 2), &exact, None, &exact);
        assert_eq!(kept.ws, Some(base));
        // A remembered port outside the range is ignored.
        let plan: PortPlan = range(Some(base + 4));
        assert_eq!(plan.preferred, None);
        assert!(remember_ports_enabled(None) && !remember_ports_enabled(Some("0")));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        Ok(())
    }

    #[test]
    fn reversed_range_is_rejected() {
        assert!(bind_in_range("127.0.0.1", 10, 9).is_err());
    }
}
