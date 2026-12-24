//! The Model Context Protocol without its transport. The server in the app
//! (HTTP) and the standalone one (stdio) both answer through this module.
//!
//! Versions up to 2025-11-25 begin with `initialize`, which settles the version
//! for the requests that follow. Since 2026-07-28 every request stands alone:
//! it says in `_meta` what `initialize` used to settle.

pub use futures_util::future::BoxFuture;
use serde_json::{json, Value};

use crate::inspection::shape_mcp_result;
use crate::tool_command::argument_names;

/// Versions that begin with `initialize`, newest first.
pub const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The version whose requests stand alone.
pub const STATELESS_VERSION: &str = "2026-07-28";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
/// A header does not say what the body says.
pub const HEADER_MISMATCH: i64 = -32020;
pub const UNSUPPORTED_VERSION: i64 = -32022;

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";

/// How long clients may keep the tool list. Not for long, because the app can
/// come back with another version of the plugin.
const LIST_TTL_MS: u64 = 5 * 60 * 1000;

/// What the two servers do differently. A tool's future is large, so it stays
/// on the heap: without optimization every function that passes a future on
/// keeps copies of it on its stack, and an overflow aborts the app.
pub trait McpServer: Sync {
    /// The `tools/list` result.
    fn tools(&self) -> Value;
    fn instructions(&self) -> String;
    /// `_meta` of the `initialize` and the `server/discover` result.
    fn meta(&self) -> BoxFuture<'_, Option<Value>>;
    fn call_tool<'a>(&'a self, name: &'a str, arguments: &'a Value) -> BoxFuture<'a, Value>;
}

/// `version` if clients can begin with it.
pub fn known_version(version: &str) -> Option<&'static str> {
    VERSIONS.iter().copied().find(|known| *known == version)
}

/// The version to speak after `initialize`: the one the client asked for, or
/// the newest when this server does not know it. The client then decides.
pub fn negotiate(params: &Value) -> &'static str {
    params["protocolVersion"]
        .as_str()
        .and_then(known_version)
        .unwrap_or(VERSIONS[0])
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request(Request),
    Notification {
        method: String,
        params: Value,
    },
    /// An answer to a request of this server, which never sends one.
    Response,
}

/// Read one JSON-RPC message. `Err` is the reply to something that is none.
pub fn read(message: &Value) -> Result<Message, Value> {
    let id = message.get("id").filter(|id| !id.is_null());
    let refuse = |reason: &str| {
        Err(error(
            id.cloned().unwrap_or_default(),
            INVALID_REQUEST,
            reason,
        ))
    };
    if !message.is_object() {
        return refuse("A JSON-RPC message must be an object");
    }
    if message
        .get("jsonrpc")
        .is_some_and(|version| version != "2.0")
    {
        return refuse("jsonrpc must be 2.0");
    }
    let Some(method) = message["method"].as_str().map(str::to_owned) else {
        return if message.get("result").is_some() || message.get("error").is_some() {
            Ok(Message::Response)
        } else {
            refuse("A JSON-RPC request needs a method")
        };
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    Ok(match id.cloned() {
        Some(id) => Message::Request(Request { id, method, params }),
        None => Message::Notification { method, params },
    })
}

/// Read a JSON-RPC batch, each message as [`read`] does. Batches came with
/// 2025-03-26 and left with 2025-06-18; `Err` is the reply in other versions.
pub fn read_batch(
    messages: &[Value],
    version: Option<&str>,
) -> Result<Vec<Result<Message, Value>>, Value> {
    if messages.is_empty() || version != Some("2025-03-26") {
        let reason = "Send a single JSON-RPC message, not a batch";
        return Err(error(Value::Null, INVALID_REQUEST, reason));
    }
    let read_member = |message| match read(message)? {
        Message::Request(Request { id, method, params })
            if method == "initialize" || stands_alone(&method, &params) =>
        {
            let reason = format!("{method} cannot be part of a batch");
            Err(error(id, INVALID_REQUEST, reason))
        }
        message => Ok(message),
    };
    Ok(messages.iter().map(read_member).collect())
}

/// Answer a request of a client on `version` (`None` before `initialize`).
pub async fn answer(server: &impl McpServer, version: Option<&str>, request: &Request) -> Value {
    let Request { id, method, params } = request;
    let result = match method.as_str() {
        "initialize" => initialize(server, negotiate(params)).await,
        "tools/list" => server.tools(),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            shape_mcp_result(server.call_tool(name, &params["arguments"]).await, version)
        }
        "ping" => json!({}),
        _ => return method_not_found(id, method),
    };
    success(id.clone(), result)
}

async fn initialize(server: &impl McpServer, version: &str) -> Value {
    let mut result = describe(server).await;
    result["protocolVersion"] = json!(version);
    result["serverInfo"] = server_info();
    result
}

async fn describe(server: &impl McpServer) -> Value {
    let mut result = json!({
        "capabilities": { "tools": { "listChanged": false } },
        "instructions": server.instructions()
    });
    if let Some(meta) = server.meta().await {
        result["_meta"] = meta;
    }
    result
}

fn server_info() -> Value {
    json!({
        "name": "tauri-connector",
        "title": "Tauri Connector",
        "version": env!("CARGO_PKG_VERSION")
    })
}

/// The version that a request or notification names in `_meta`.
pub fn named_version(params: &Value) -> Option<&Value> {
    params["_meta"].get(META_VERSION)
}

/// Whether a message follows 2026-07-28 or later, where nothing sent before
/// counts. This decides even for methods that only older versions have.
pub fn stands_alone(method: &str, params: &Value) -> bool {
    named_version(params).is_some() || method == "server/discover"
}

/// Check what a request that stands alone must bring. `Err` is the reply.
pub fn check_stateless(request: &Request) -> Result<(), Value> {
    let needs = |field: &str, kind: &str| {
        let message = format!("params._meta needs \"{field}\", {kind}");
        Err(error(request.id.clone(), INVALID_PARAMS, message))
    };
    match named_version(&request.params).and_then(Value::as_str) {
        None => needs(META_VERSION, "a string"),
        Some(version) if version != STATELESS_VERSION => {
            Err(unsupported_version(request.id.clone(), version))
        }
        Some(_) if !request.params["_meta"][META_CAPABILITIES].is_object() => {
            needs(META_CAPABILITIES, "an object")
        }
        Some(_) => Ok(()),
    }
}

/// Answer a request that stands alone.
pub async fn answer_stateless(server: &impl McpServer, request: &Request) -> Value {
    if let Err(reply) = check_stateless(request) {
        return reply;
    }
    let Request { id, method, params } = request;
    let refuse = |message: String| error(id.clone(), INVALID_PARAMS, message);
    let mut result = match method.as_str() {
        "server/discover" => {
            let mut result = describe(server).await;
            result["supportedVersions"] = json!(supported_versions());
            cacheable(result)
        }
        "tools/list" => match params.get("cursor") {
            None | Some(Value::Null) => cacheable(server.tools()),
            Some(cursor) => return refuse(format!("Unknown cursor: {cursor}")),
        },
        "tools/call" => match params["name"].as_str() {
            Some(name) if argument_names(name).is_some() => {
                server.call_tool(name, &params["arguments"]).await
            }
            Some(name) => return refuse(format!("Unknown tool: {name}")),
            None => return refuse("tools/call needs the name of a tool".into()),
        },
        _ => return method_not_found(id, method),
    };
    result["resultType"] = json!("complete");
    result["_meta"][META_SERVER] = server_info();
    success(id.clone(), result)
}

/// Say how long a client may keep `result`, and that it is only for the user
/// who asked: it can name a project folder.
fn cacheable(mut result: Value) -> Value {
    result["ttlMs"] = json!(LIST_TTL_MS);
    result["cacheScope"] = json!("private");
    result
}

fn supported_versions() -> Vec<&'static str> {
    let mut versions = vec![STATELESS_VERSION];
    versions.extend(VERSIONS);
    versions
}

/// The reply to a client that speaks `requested`, or speaks it without the
/// `initialize` that it begins with.
pub fn unsupported_version(id: Value, requested: &str) -> Value {
    let mut reply = error(id, UNSUPPORTED_VERSION, "Unsupported protocol version");
    reply["error"]["data"] = json!({
        "supported": supported_versions(),
        "requested": requested
    });
    reply
}

fn method_not_found(id: &Value, method: &str) -> Value {
    let message = format!("Method not found: {method}");
    error(id.clone(), METHOD_NOT_FOUND, message)
}

pub fn success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl McpServer for Echo {
        fn tools(&self) -> Value {
            json!({ "tools": [{ "name": "echo" }] })
        }

        fn instructions(&self) -> String {
            "Use echo.".into()
        }

        fn meta(&self) -> BoxFuture<'_, Option<Value>> {
            Box::pin(async { Some(json!({ "served": "nobody" })) })
        }

        fn call_tool<'a>(&'a self, name: &'a str, arguments: &'a Value) -> BoxFuture<'a, Value> {
            Box::pin(async move {
                json!({
                    "content": [{ "type": "text", "text": name }],
                    "structuredContent": arguments,
                    "outcome": { "execution": "completed" }
                })
            })
        }
    }

    fn request(method: &str, params: Value) -> Request {
        let message = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        match read(&message).unwrap() {
            Message::Request(request) => request,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn every_version_gets_its_own_handshake_and_result_fields() {
        for (version, structured) in [
            ("2025-11-25", true),
            ("2025-06-18", true),
            ("2025-03-26", false),
            ("2024-11-05", false),
        ] {
            let params = json!({ "protocolVersion": version, "capabilities": {} });
            assert_eq!(negotiate(&params), version);
            let reply = answer(&Echo, None, &request("initialize", params)).await;
            assert_eq!(
                reply,
                json!({"jsonrpc": "2.0", "id": 7, "result": {
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "tauri-connector", "title": "Tauri Connector",
                        "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Use echo.",
                    "_meta": {"served": "nobody"}
                }})
            );
            let call = request("tools/call", json!({"name": "echo", "arguments": {"a": 1}}));
            let result = &answer(&Echo, Some(version), &call).await["result"];
            assert_eq!(result["content"][0]["text"], "echo", "{version}");
            assert_eq!(result.get("structuredContent").is_some(), structured);
            assert_eq!(result["outcome"]["execution"], "completed");
        }
        assert_eq!(VERSIONS.len(), 4, "add the new version above");
    }

    #[test]
    fn an_unknown_version_is_answered_with_the_newest() {
        for params in [
            json!({ "protocolVersion": "1900-01-01" }),
            json!({ "protocolVersion": "2099-01-01" }),
            json!({ "protocolVersion": 7 }),
            json!({}),
            json!(null),
        ] {
            assert_eq!(negotiate(&params), VERSIONS[0], "{params}");
        }
    }

    #[tokio::test]
    async fn other_methods() {
        let ping = answer(&Echo, None, &request("ping", json!({}))).await;
        assert_eq!(ping, json!({"jsonrpc": "2.0", "id": 7, "result": {}}));
        let list = answer(&Echo, None, &request("tools/list", json!({}))).await;
        assert_eq!(list["result"]["tools"][0]["name"], "echo");
        let unknown = answer(&Echo, None, &request("resources/list", json!({}))).await;
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(unknown["id"], 7);
    }

    #[test]
    fn messages_are_told_apart() {
        let kind = |message: Value| read(&message).unwrap();
        assert_eq!(
            kind(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            Message::Notification {
                method: "notifications/initialized".into(),
                params: json!({})
            }
        );
        assert_eq!(
            kind(json!({"jsonrpc": "2.0", "id": "a", "result": {}})),
            Message::Response
        );
        for (message, id) in [
            (json!([]), json!(null)),
            (json!("ping"), json!(null)),
            (
                json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
                json!(1),
            ),
            (json!({"jsonrpc": "2.0", "id": 2}), json!(2)),
            (json!({"jsonrpc": "2.0", "id": 3, "method": 4}), json!(3)),
        ] {
            let reply = read(&message).unwrap_err();
            assert_eq!(reply["error"]["code"], INVALID_REQUEST, "{message}");
            assert_eq!(reply["id"], id, "{message}");
        }
    }

    #[test]
    fn only_one_version_has_batches() {
        let batch = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "initialize"}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!(7),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": alone(json!({}))}),
        ];
        for version in VERSIONS.iter().copied().map(Some).chain([None]) {
            let messages = read_batch(&batch, version);
            if version != Some("2025-03-26") {
                let reply = messages.unwrap_err();
                assert_eq!(reply["error"]["code"], INVALID_REQUEST, "{version:?}");
                continue;
            }
            let messages = messages.unwrap();
            assert_eq!(
                messages[0],
                Ok(request("ping", json!({}))).map(|ping| {
                    Message::Request(Request {
                        id: json!(1),
                        ..ping
                    })
                })
            );
            for (index, id) in [(1, json!(2)), (3, json!(null)), (4, json!(5))] {
                let reply = messages[index].as_ref().unwrap_err();
                assert_eq!(reply["error"]["code"], INVALID_REQUEST);
                assert_eq!(reply["id"], id);
            }
            assert!(matches!(messages[2], Ok(Message::Notification { .. })));
        }
        assert!(read_batch(&[], Some("2025-03-26")).is_err());
    }

    // What 2026-07-28 requires of a server with tools only, page by page of
    // modelcontextprotocol.io/specification/2026-07-28. The rules of the two
    // transports are tested with the servers.

    /// `params` with the metadata that each request must bring.
    fn alone(mut params: Value) -> Value {
        params["_meta"][META_VERSION] = json!(STATELESS_VERSION);
        params["_meta"][META_CAPABILITIES] = json!({});
        params
    }

    async fn ask(method: &str, params: Value) -> Value {
        let request = request(method, params);
        assert!(stands_alone(&request.method, &request.params), "{method}");
        let reply = answer_stateless(&Echo, &request).await;
        // basic#responses: a reply has the id of its request.
        assert_eq!(
            (&reply["jsonrpc"], &reply["id"]),
            (&json!("2.0"), &json!(7))
        );
        reply
    }

    /// basic#_meta: "A request missing any required field is malformed; the
    /// server MUST reject it with JSON-RPC error code -32602".
    #[tokio::test]
    async fn every_request_brings_its_version_and_capabilities() {
        let missing = |field: &str, value: Option<Value>| {
            let mut params = alone(json!({}));
            let meta = params["_meta"].as_object_mut().unwrap();
            meta.remove(field);
            meta.extend(value.map(|value| (field.to_owned(), value)));
            params
        };
        for (field, params) in [
            (META_VERSION, json!({})),
            (META_VERSION, json!({"_meta": 7})),
            (META_VERSION, missing(META_VERSION, None)),
            (META_VERSION, missing(META_VERSION, Some(json!(20260728)))),
            (META_CAPABILITIES, missing(META_CAPABILITIES, None)),
            (
                META_CAPABILITIES,
                missing(META_CAPABILITIES, Some(json!([]))),
            ),
        ] {
            let error = &ask("server/discover", params.clone()).await["error"];
            assert_eq!(error["code"], INVALID_PARAMS, "{params}");
            assert!(
                error["message"].as_str().unwrap().contains(field),
                "{error}"
            );
        }
        // clientInfo is optional; `alone` leaves it out.
        let reply = ask("server/discover", alone(json!({}))).await;
        assert!(reply.get("error").is_none(), "{reply}");
    }

    /// basic/versioning#protocol-version-negotiation: "it MUST respond with an
    /// UnsupportedProtocolVersionError listing the versions it does support".
    /// schema#unsupportedprotocolversionerror: `data` has `supported` and
    /// `requested`.
    #[tokio::test]
    async fn other_versions_are_refused_with_the_ones_to_choose_from() {
        let discovered = ask("server/discover", alone(json!({}))).await;
        for version in ["1900-01-01", "2099-01-01", "2025-11-25"] {
            // Another version may ask for other metadata.
            let params = json!({"_meta": {META_VERSION: version}});
            let error = &ask("tools/list", params).await["error"];
            assert_eq!(error["code"], -32022, "{version}");
            assert_eq!(error["data"]["requested"], version);
            assert_eq!(
                error["data"]["supported"],
                json!([
                    "2026-07-28",
                    "2025-11-25",
                    "2025-06-18",
                    "2025-03-26",
                    "2024-11-05"
                ])
            );
            assert_eq!(
                error["data"]["supported"],
                discovered["result"]["supportedVersions"]
            );
        }
    }

    /// server/discover: "Servers MUST implement it".
    /// server/tools#capabilities: "Servers that support tools MUST declare the
    /// tools capability". Without listChanged there is nothing to subscribe to.
    #[tokio::test]
    async fn discover_tells_what_initialize_told() {
        let result = &ask("server/discover", alone(json!({}))).await["result"];
        assert_eq!(
            result,
            &json!({
                "resultType": "complete",
                "supportedVersions": supported_versions(),
                "capabilities": {"tools": {"listChanged": false}},
                "instructions": "Use echo.",
                "ttlMs": 300_000,
                "cacheScope": "private",
                "_meta": {
                    "served": "nobody",
                    META_SERVER: {"name": "tauri-connector", "title": "Tauri Connector",
                        "version": env!("CARGO_PKG_VERSION")}
                }
            })
        );
    }

    /// basic#resulttype: "The result MUST include a resultType field".
    /// server/utilities/caching: "Servers MUST include caching hints" on
    /// server/discover and tools/list, with a ttlMs of at least 0 and a
    /// cacheScope of "public" or "private".
    /// basic#_meta: servers SHOULD name themselves in every result.
    #[tokio::test]
    async fn results_are_marked_and_lists_can_be_cached() {
        let call = alone(json!({"name": "read_logs", "arguments": {"a": 1}}));
        for (method, params, cached) in [
            ("server/discover", alone(json!({})), true),
            ("tools/list", alone(json!({"cursor": null})), true),
            ("tools/call", call, false),
        ] {
            let result = &ask(method, params).await["result"];
            assert_eq!(result["resultType"], "complete", "{method}");
            assert_eq!(result["_meta"][META_SERVER]["name"], "tauri-connector");
            assert_eq!(result["ttlMs"].is_u64(), cached, "{method}");
            assert_eq!(result["cacheScope"] == "private", cached, "{method}");
            match method {
                "tools/list" => assert_eq!(result["tools"][0]["name"], "echo"),
                "tools/call" => {
                    assert_eq!(result["content"][0]["text"], "read_logs");
                    assert_eq!(result["structuredContent"], json!({"a": 1}));
                    assert_eq!(result["outcome"]["execution"], "completed");
                }
                _ => {}
            }
        }
    }

    /// changelog: `initialize`, `ping` and `logging/setLevel` are gone, whatever
    /// this server does for older versions. The others belong to capabilities
    /// that it does not declare.
    #[tokio::test]
    async fn methods_of_other_versions_and_capabilities_do_not_exist() {
        for method in [
            "initialize",
            "ping",
            "logging/setLevel",
            "resources/subscribe",
            "subscriptions/listen",
            "resources/list",
            "prompts/list",
            "unknown/method",
        ] {
            let params = alone(json!({"protocolVersion": "2025-11-25"}));
            let reply = ask(method, params).await;
            assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND, "{method}");
        }
    }

    /// server/tools#error-handling: unknown tools and malformed requests are
    /// protocol errors. server/utilities/pagination#error-handling: so are
    /// unknown cursors.
    #[tokio::test]
    async fn wrong_params_are_protocol_errors() {
        for (method, params) in [
            ("tools/call", json!({"name": "no_such_tool"})),
            ("tools/call", json!({"arguments": {}})),
            ("tools/list", json!({"cursor": "2"})),
        ] {
            let reply = ask(method, alone(params.clone())).await;
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{params}");
        }
    }

    /// basic/versioning#backward-compatibility-with-initialization-based-versions:
    /// `_meta` selects the new behaviour, `initialize` the old one.
    #[test]
    fn only_the_metadata_makes_a_request_stand_alone() {
        for method in ["initialize", "tools/list", "tools/call", "ping"] {
            assert!(stands_alone(method, &alone(json!({}))), "{method}");
            for params in [
                json!(null),
                json!({}),
                json!({"_meta": {"progressToken": 1}}),
                json!({"protocolVersion": STATELESS_VERSION}),
            ] {
                assert!(!stands_alone(method, &params), "{method} {params}");
            }
        }
        // Nor does `initialize` ever settle on that version.
        let params = json!({"protocolVersion": STATELESS_VERSION});
        assert_eq!(negotiate(&params), "2025-11-25");
    }
}
