//! Begins an MCP session over HTTP, as a client would.

use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::{redirect, Client, StatusCode};
use serde_json::{json, Value};

use connector_client::mcp_protocol;
use connector_client::project::ProjectFacts;

use super::CURRENT_VERSION;

pub(super) struct McpProbe {
    pub(super) protocol_version: String,
    pub(super) app: Option<ServedApp>,
}

/// The app an MCP endpoint reports in its initialize `_meta` (plugin 0.17.5+,
/// omitted when the host set a workflow token).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ServedApp {
    pub(super) app_id: String,
    pub(super) app_name: Option<String>,
    pub(super) pid: Option<u64>,
    /// Project name and root (plugin 0.17.5+).
    pub(super) project_name: Option<String>,
    pub(super) project_root: Option<PathBuf>,
}

impl ServedApp {
    pub(super) fn facts(&self) -> ProjectFacts<'_> {
        ProjectFacts {
            name: self.project_name.as_deref(),
            root: self.project_root.as_deref(),
            app_name: self.app_name.as_deref(),
            app_id: Some(&self.app_id),
            ..ProjectFacts::default()
        }
    }
}

const APP_META_KEY: &str = "dev.tauri-connector/app";

fn served_app(initialize: &Value) -> Option<ServedApp> {
    let meta = initialize.get("result")?.get("_meta")?.get(APP_META_KEY)?;
    let text = |key: &str| meta[key].as_str().map(str::to_string);
    Some(ServedApp {
        app_id: text("appId")?,
        app_name: text("appName"),
        pid: meta["pid"].as_u64(),
        project_name: text("projectName"),
        project_root: text("projectRoot").map(PathBuf::from),
    })
}

pub(super) async fn probe_mcp_streamable(host: &str, port: u16) -> Result<McpProbe, String> {
    // Without the root certificates that https would need: a system that has
    // none refuses to build a client.
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .tls_certs_only([])
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(reason)?;
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": mcp_protocol::VERSIONS[0],
            "capabilities": {},
            "clientInfo": {
                "name": "tauri-connector-doctor",
                "version": CURRENT_VERSION
            }
        }
    });
    let response = client
        .post(format!("http://{host}:{port}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&initialize)
        .send()
        .await
        .map_err(reason)?;
    let status = response.status();
    if status != StatusCode::OK {
        return Err(format!("`initialize` was answered with HTTP {status}"));
    }
    let answer = response.json().await;
    let answer: Value = answer.map_err(|error| {
        let reason = reason(error);
        format!("`initialize` was not answered with JSON: {reason}")
    })?;
    let version = answer.pointer("/result/protocolVersion");
    let version = version.and_then(Value::as_str);
    Ok(McpProbe {
        protocol_version: version
            .ok_or("the answer to `initialize` has no `protocolVersion`")?
            .to_string(),
        app: served_app(&answer),
    })
}

/// Why a request failed. `reqwest` itself only says that it did; its last
/// source is what the system reported.
fn reason(error: reqwest::Error) -> String {
    let mut reason: &dyn Error = &error;
    while let Some(source) = reason.source() {
        reason = source;
    }
    reason.to_string()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::path::Path;

    use super::*;

    #[test]
    fn the_app_is_named_in_the_answer_to_initialize() {
        let answer = json!({ "result": { "_meta": { "dev.tauri-connector/app": {
            "appId": "com.x",
            "appName": "X",
            "pid": 3,
            "projectName": "x",
            "projectRoot": "/src/x",
        } } } });
        let app = served_app(&answer).unwrap();
        assert_eq!((&*app.app_id, app.pid), ("com.x", Some(3)));
        assert_eq!(
            app.facts(),
            ProjectFacts {
                name: Some("x"),
                root: Some(Path::new("/src/x")),
                cargo_package: None,
                app_name: Some("X"),
                app_id: Some("com.x"),
            }
        );
        assert_eq!(served_app(&json!({ "result": {} })), None);
    }

    /// Answer one request, and return the port and what will have been asked.
    fn serve(status: &str, body: &str) -> (u16, std::thread::JoinHandle<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nlocation: /elsewhere\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let asked = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut stream = BufReader::new(stream);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut head).unwrap(), 0, "{head}");
            }
            let head = head.to_ascii_lowercase();
            let (_, length) = head.split_once("content-length: ").unwrap();
            let length = length.lines().next().unwrap().parse().unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            stream.get_mut().write_all(answer.as_bytes()).unwrap();
            (head, serde_json::from_slice(&body).unwrap())
        });
        (port, asked)
    }

    #[tokio::test]
    async fn a_session_begins_as_an_mcp_client_begins_it() {
        let answer = json!({ "jsonrpc": "2.0", "id": 1, "result": {
            "protocolVersion": "2025-06-18",
            "_meta": { "dev.tauri-connector/app": { "appId": "com.x" } },
        } });
        let (port, asked) = serve("200 OK", &answer.to_string());
        let probe = probe_mcp_streamable("127.0.0.1", port).await.unwrap();
        assert_eq!(probe.protocol_version, "2025-06-18");
        assert_eq!(probe.app.unwrap().app_id, "com.x");
        let (head, body) = asked.join().unwrap();
        assert!(head.starts_with("post /mcp http/1.1\r\n"), "{head}");
        // The specification asks for both.
        let accept = "\r\naccept: application/json, text/event-stream\r\n";
        assert!(head.contains(accept), "{head}");
        assert_eq!(body["method"], "initialize");
        assert_eq!(body["params"]["protocolVersion"], "2025-11-25");
    }

    #[tokio::test]
    async fn an_endpoint_that_is_no_mcp_server_says_why() {
        for (status, body, reason) in [
            ("404 Not Found", "{}", "HTTP 404 Not Found"),
            ("307 Temporary Redirect", "", "HTTP 307 Temporary Redirect"),
            ("200 OK", "<html>", "not answered with JSON: expected value"),
            ("200 OK", "{}", "has no `protocolVersion`"),
        ] {
            let (port, asked) = serve(status, body);
            let error = probe_mcp_streamable("127.0.0.1", port).await.err().unwrap();
            assert!(error.contains(reason), "{status}: {error}");
            asked.join().unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // It accepts the connection but does not answer.
        let error = probe_mcp_streamable("127.0.0.1", port).await.err().unwrap();
        assert!(error.contains("timed out"), "{error}");
        drop(listener);
        let error = probe_mcp_streamable("127.0.0.1", port).await.err().unwrap();
        // Windows drops the connection attempt to a closed local port instead of
        // refusing it, so the probe reports its timeout there.
        let error = error.to_lowercase();
        assert!(
            error.contains("refused") || (cfg!(windows) && error.contains("timed out")),
            "{error}"
        );
    }
}
