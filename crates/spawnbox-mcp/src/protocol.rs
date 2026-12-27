use serde::Deserialize;
use serde_json::{Value, json};
use spawnbox::SpawnboxClient;

use crate::tools;

pub const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Deserialize)]
struct RpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

pub async fn handle_line(line: &str, client: &SpawnboxClient) -> Option<Value> {
    let req: RpcRequest = match serde_json::from_str(line) {
        Ok(req) => req,
        Err(err) => {
            return Some(rpc_error(
                Value::Null,
                -32700,
                format!("parse error: {err}"),
            ));
        }
    };
    let id = req.id.clone()?;
    let response = match req.method.as_str() {
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "spawnbox-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tools::definitions() })),
        "tools/call" => {
            let Some(name) = req.params.get("name").and_then(Value::as_str) else {
                return Some(rpc_error(
                    id,
                    -32602,
                    "missing tools/call param: name".into(),
                ));
            };
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools::dispatch(client, name, args).await {
                Ok(result) => rpc_ok(id, tool_result_ok(result)),
                Err(err) => rpc_ok(id, tool_result_err(err.to_string())),
            }
        }
        other => rpc_error(id, -32601, format!("method not found: {other}")),
    };
    Some(response)
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn rpc_error(id: Value, code: i32, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_result_ok(value: Value) -> Value {
    let text = match value {
        Value::String(s) => s,
        other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_result_err(message: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_client() -> SpawnboxClient {
        SpawnboxClient::new("http://127.0.0.1:9", "test-key").unwrap()
    }

    #[tokio::test]
    async fn initialize_returns_protocol_and_tools_capability() {
        let client = dummy_client();
        let resp = handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &client,
        )
        .await
        .unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(resp["result"]["serverInfo"]["name"], "spawnbox-mcp");
        assert!(resp["result"]["capabilities"]["tools"].is_object());
    }

    #[tokio::test]
    async fn notifications_produce_no_response() {
        let client = dummy_client();
        let resp = handle_line(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &client,
        )
        .await;
        assert!(resp.is_none());
    }

    #[tokio::test]
    async fn tools_list_exposes_all_expected_tools() {
        let client = dummy_client();
        let resp = handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, &client)
            .await
            .unwrap();
        let list = resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = list
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        for expected in [
            "sandbox_create",
            "sandbox_list",
            "sandbox_get",
            "sandbox_delete",
            "sandbox_exec",
            "sandbox_job_start",
            "sandbox_job_list",
            "sandbox_job_get",
            "sandbox_job_cancel",
            "sandbox_job_output",
            "sandbox_file_read",
            "sandbox_file_write",
            "sandbox_file_list",
            "sandbox_file_delete",
            "sandbox_archive_upload",
            "sandbox_archive_download",
            "sandbox_fork",
            "sandbox_snapshot",
            "sandbox_pause",
            "sandbox_resume",
            "sandbox_port_publish",
            "sandbox_port_list",
            "sandbox_port_unpublish",
            "sandbox_services_list",
            "sandbox_service_restart",
            "sandbox_service_logs",
            "sandbox_git_clone",
            "volume_create",
            "volume_list",
            "volume_delete",
            "volume_backup",
            "volume_backup_list",
            "volume_backup_delete",
            "volume_restore",
            "template_list",
            "template_get",
            "template_create",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
    }

    #[tokio::test]
    async fn unknown_method_returns_jsonrpc_method_not_found() {
        let client = dummy_client();
        let resp = handle_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"does/not/exist"}"#,
            &client,
        )
        .await
        .unwrap();
        assert_eq!(resp["error"]["code"], -32601);
    }
}
