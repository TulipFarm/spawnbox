use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::Method;
use serde_json::{Value, json};
use spawnbox::SpawnboxClient;
use url::form_urlencoded;

pub fn definitions() -> Value {
    json!([
        {
            "name": "sandbox_create",
            "description": "Create and boot a new microVM sandbox from a template.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "template": { "type": "string", "description": "Template name to boot from." },
                    "timeout_s": { "type": "integer", "description": "Optional sandbox timeout in seconds." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "secrets": { "type": "array", "items": { "type": "string" } },
                    "egress": { "type": "object" }
                },
                "required": ["template"]
            }
        },
        {
            "name": "sandbox_list",
            "description": "List active and paused sandboxes.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "sandbox_get",
            "description": "Get metadata and state for a single sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_delete",
            "description": "Destroy a sandbox and release its resources.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_exec",
            "description": "Execute a command inside a running sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "cmd": { "type": "string", "description": "Shell command string to execute inside the sandbox." },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "timeout_s": { "type": "integer" }
                },
                "required": ["sandbox_id", "cmd"]
            }
        },
        {
            "name": "sandbox_file_read",
            "description": "Read a UTF-8 file from a sandbox (or base64 if binary).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["sandbox_id", "path"]
            }
        },
        {
            "name": "sandbox_file_write",
            "description": "Write UTF-8 text or base64-encoded bytes to a file in a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "base64": { "type": "boolean" }
                },
                "required": ["sandbox_id", "path", "content"]
            }
        },
        {
            "name": "sandbox_file_list",
            "description": "List files and directories at a path inside a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["sandbox_id", "path"]
            }
        },
        {
            "name": "sandbox_archive_upload",
            "description": "Upload and extract a base64-encoded tar.zst archive into a sandbox directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "path": { "type": "string" },
                    "tar_zst_base64": { "type": "string" }
                },
                "required": ["sandbox_id", "path", "tar_zst_base64"]
            }
        },
        {
            "name": "sandbox_archive_download",
            "description": "Download a sandbox directory as a base64-encoded tar.zst archive.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["sandbox_id", "path"]
            }
        },
        {
            "name": "sandbox_fork",
            "description": "Fork a running or paused sandbox into a new independent copy-on-write sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "count": { "type": "integer", "description": "Number of forks to create (default 1)." }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_pause",
            "description": "Pause a running sandbox to disk snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_resume",
            "description": "Resume a paused sandbox from its snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_port_publish",
            "description": "Publish a sandbox TCP port to a preview URL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "port": { "type": "integer" },
                    "access": { "type": "string", "enum": ["public", "token", "private"] }
                },
                "required": ["sandbox_id", "port"]
            }
        },
        {
            "name": "template_list",
            "description": "List available sandbox templates.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

pub async fn dispatch(client: &SpawnboxClient, name: &str, args: Value) -> Result<Value> {
    match name {
        "sandbox_create" => Ok(client.create_sandbox(&args).await?),
        "sandbox_list" => Ok(Value::Array(client.list_sandboxes().await?)),
        "sandbox_get" => {
            let id = req_str(&args, "sandbox_id")?;
            client
                .get_sandbox(id)
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_delete" => {
            let id = req_str(&args, "sandbox_id")?;
            let deleted = client.delete_sandbox(id).await?;
            Ok(json!({ "sandbox_id": id, "deleted": deleted }))
        }
        "sandbox_exec" => {
            let id = req_str(&args, "sandbox_id")?;
            let mut body = args.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.remove("sandbox_id");
            }
            Ok(client.exec(id, &body).await?)
        }
        "sandbox_file_read" => {
            let id = req_str(&args, "sandbox_id")?;
            let path = req_str(&args, "path")?;
            let encoded = encode_path_query(path);
            let url = format!("/sandboxes/{}/files?{encoded}", encode_segment(id));
            let response = client
                .call(Method::GET, &url, None, None, None)
                .await?
                .ok_or_else(|| anyhow!("path {path} not found in sandbox {id}"))?;
            let bytes = response.bytes().await?.to_vec();
            match String::from_utf8(bytes.clone()) {
                Ok(text) => Ok(json!({ "path": path, "encoding": "utf-8", "content": text })),
                Err(_) => Ok(json!({
                    "path": path,
                    "encoding": "base64",
                    "content": BASE64.encode(&bytes)
                })),
            }
        }
        "sandbox_file_write" => {
            let id = req_str(&args, "sandbox_id")?;
            let path = req_str(&args, "path")?;
            let content = req_str(&args, "content")?;
            let is_base64 = args.get("base64").and_then(Value::as_bool).unwrap_or(false);
            let raw = if is_base64 {
                BASE64.decode(content).context("decode base64 content")?
            } else {
                content.as_bytes().to_vec()
            };
            let encoded = encode_path_query(path);
            let url = format!("/sandboxes/{}/files?{encoded}", encode_segment(id));
            let response = client
                .call(
                    Method::PUT,
                    &url,
                    Some(raw.into()),
                    Some("application/octet-stream"),
                    None,
                )
                .await?;
            if response.is_none() {
                bail!("sandbox {id} or path {path} not found");
            }
            Ok(json!({ "path": path, "written": true }))
        }
        "sandbox_file_list" => {
            let id = req_str(&args, "sandbox_id")?;
            let path = req_str(&args, "path")?;
            let encoded = encode_path_query(path);
            let url = format!("/sandboxes/{}/files?{encoded}", encode_segment(id));
            client
                .get_json(&url, None)
                .await?
                .ok_or_else(|| anyhow!("path {path} not found in sandbox {id}"))
        }
        "sandbox_archive_upload" => {
            let id = req_str(&args, "sandbox_id")?;
            let path = req_str(&args, "path")?;
            let b64 = req_str(&args, "tar_zst_base64")?;
            let bytes = BASE64.decode(b64).context("decode tar_zst_base64")?;
            Ok(client
                .upload_archive(id, path, bytes.into(), None, None)
                .await?)
        }
        "sandbox_archive_download" => {
            let id = req_str(&args, "sandbox_id")?;
            let path = req_str(&args, "path")?;
            let bytes = client
                .download_archive(id, path, None, None)
                .await?
                .ok_or_else(|| anyhow!("path {path} not found in sandbox {id}"))?;
            Ok(json!({
                "path": path,
                "size_bytes": bytes.len(),
                "tar_zst_base64": BASE64.encode(&bytes)
            }))
        }
        "sandbox_fork" => {
            let id = req_str(&args, "sandbox_id")?;
            let mut body = args.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.remove("sandbox_id");
            }
            client
                .post_json(
                    &format!("/sandboxes/{}:fork", encode_segment(id)),
                    &body,
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_pause" => {
            let id = req_str(&args, "sandbox_id")?;
            client
                .post_json(
                    &format!("/sandboxes/{}:pause", encode_segment(id)),
                    &json!({}),
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_resume" => {
            let id = req_str(&args, "sandbox_id")?;
            client
                .post_json(
                    &format!("/sandboxes/{}:resume", encode_segment(id)),
                    &json!({}),
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_port_publish" => {
            let id = req_str(&args, "sandbox_id")?;
            let mut body = args.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.remove("sandbox_id");
            }
            client
                .post_json(
                    &format!("/sandboxes/{}/ports", encode_segment(id)),
                    &body,
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "template_list" => client
            .get_json("/templates", None)
            .await?
            .ok_or_else(|| anyhow!("templates endpoint not found")),
        other => bail!("unknown tool: {other}"),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required string argument: {key}"))
}

fn encode_segment(segment: &str) -> String {
    form_urlencoded::byte_serialize(segment.as_bytes()).collect()
}

fn encode_path_query(path: &str) -> String {
    form_urlencoded::Serializer::new(String::new())
        .append_pair("path", path)
        .finish()
}
