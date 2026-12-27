use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::Method;
use serde_json::{Value, json};
use spawnbox::{JobStream, SpawnboxClient};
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
                    "idle_pause_s": { "type": "integer", "description": "Idle seconds before auto-pausing." },
                    "persistent": { "type": "boolean", "description": "Keep sandbox across restarts and idle pauses." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "labels": { "type": "object", "additionalProperties": { "type": "string" } },
                    "secrets": { "type": "array", "items": { "type": "string" } },
                    "volumes": { "type": "array", "items": { "type": "object" } },
                    "services": { "type": "array", "items": { "type": "object" } },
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
                    "user": { "type": "string" },
                    "stdin": { "type": "string" },
                    "timeout_s": { "type": "integer" },
                    "no_new_privs": { "type": "boolean", "description": "Block privilege escalation (sudo/setuid) for this command." }
                },
                "required": ["sandbox_id", "cmd"]
            }
        },
        {
            "name": "sandbox_job_start",
            "description": "Start a command in the background and return at once. The command keeps running if this connection ends. Calling again with the same id returns the job that already exists.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "id": { "type": "string", "description": "Your own job ID, so a repeated call doesn't start the command twice." },
                    "cmd": { "type": "string", "description": "Shell command string to run inside the sandbox." },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "user": { "type": "string" },
                    "timeout_s": { "type": "integer", "description": "Seconds until the job is stopped (default 3600, at most 86400)." },
                    "no_new_privs": { "type": "boolean", "description": "Block privilege escalation (sudo/setuid) for this command." },
                    "tty": {
                        "type": "object",
                        "description": "Run the command on a terminal of this size, for programs that need one. All output is then in stdout, with terminal control codes.",
                        "properties": {
                            "cols": { "type": "integer", "description": "1 to 1000 (default 80)." },
                            "rows": { "type": "integer", "description": "1 to 1000 (default 24)." }
                        }
                    }
                },
                "required": ["sandbox_id", "cmd"]
            }
        },
        {
            "name": "sandbox_job_list",
            "description": "List the background jobs of a sandbox and their states.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_job_get",
            "description": "Get the state and exit code of a background job.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "job_id": { "type": "string" }
                },
                "required": ["sandbox_id", "job_id"]
            }
        },
        {
            "name": "sandbox_job_cancel",
            "description": "Stop a background job and the processes it started.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "job_id": { "type": "string" }
                },
                "required": ["sandbox_id", "job_id"]
            }
        },
        {
            "name": "sandbox_job_output",
            "description": "Read the output of a background job from an offset. Pass next_offset in the next call until end is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "job_id": { "type": "string" },
                    "stream": { "type": "string", "enum": ["stdout", "stderr"] },
                    "offset": { "type": "integer", "description": "Bytes to skip (default 0)." },
                    "wait_s": { "type": "integer", "description": "Seconds to wait for new output (0 to 60, default 0)." }
                },
                "required": ["sandbox_id", "job_id"]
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
            "name": "sandbox_port_list",
            "description": "List published preview ports for a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_port_unpublish",
            "description": "Unpublish a preview port on a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "port": { "type": "integer" }
                },
                "required": ["sandbox_id", "port"]
            }
        },
        {
            "name": "sandbox_file_delete",
            "description": "Delete a file or directory inside a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "path": { "type": "string" },
                    "recursive": { "type": "boolean" }
                },
                "required": ["sandbox_id", "path"]
            }
        },
        {
            "name": "sandbox_snapshot",
            "description": "Snapshot a running sandbox into a reusable template.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "name": { "type": "string", "description": "New template name." }
                },
                "required": ["sandbox_id", "name"]
            }
        },
        {
            "name": "sandbox_services_list",
            "description": "List managed services running inside a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" }
                },
                "required": ["sandbox_id"]
            }
        },
        {
            "name": "sandbox_service_restart",
            "description": "Restart a managed service inside a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["sandbox_id", "name"]
            }
        },
        {
            "name": "sandbox_service_logs",
            "description": "Fetch recent stdout/stderr logs for a managed service inside a sandbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["sandbox_id", "name"]
            }
        },
        {
            "name": "sandbox_git_clone",
            "description": "Clone a git repository inside a sandbox using attached git secrets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sandbox_id": { "type": "string" },
                    "url": { "type": "string" },
                    "path": { "type": "string" },
                    "branch": { "type": "string" },
                    "depth": { "type": "integer" }
                },
                "required": ["sandbox_id", "url"]
            }
        },
        {
            "name": "volume_create",
            "description": "Create a persistent named volume, empty or from a backup.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "size_gib": { "type": "integer" },
                    "from_backup": { "type": "string" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "volume_backup",
            "description": "Start a backup of a volume. Poll volume_backup_list until its state is ready.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "volume_backup_list",
            "description": "List the backups of a volume, newest first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "volume_backup_delete",
            "description": "Delete one backup of a volume.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "backup": { "type": "string" }
                },
                "required": ["name", "backup"]
            }
        },
        {
            "name": "volume_restore",
            "description": "Replace all files of a volume with those of a backup. Poll volume_list until its state is ready.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "backup": { "type": "string" }
                },
                "required": ["name", "backup"]
            }
        },
        {
            "name": "volume_list",
            "description": "List persistent volumes.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "volume_delete",
            "description": "Delete a persistent volume by name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "template_list",
            "description": "List available sandbox templates.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "template_get",
            "description": "Get details and build status for a template.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "template_create",
            "description": "Create or update a sandbox template and queue its build.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "base": { "type": "string" },
                    "setup": { "type": "array", "items": { "type": "string" } },
                    "warmup": { "type": "array", "items": { "type": "string" } },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "resources": { "type": "object" }
                },
                "required": ["name"]
            }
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
        "sandbox_job_start" => {
            let id = req_str(&args, "sandbox_id")?;
            let mut body = args.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.remove("sandbox_id");
            }
            Ok(client.start_job(id, &body).await?)
        }
        "sandbox_job_list" => {
            let id = req_str(&args, "sandbox_id")?;
            let jobs = client.list_jobs(id).await?;
            Ok(Value::Array(
                jobs.ok_or_else(|| anyhow!("sandbox {id} not found"))?,
            ))
        }
        "sandbox_job_get" => {
            let id = req_str(&args, "sandbox_id")?;
            let job = req_str(&args, "job_id")?;
            client
                .get_job(id, job)
                .await?
                .ok_or_else(|| anyhow!("job {job} not found in sandbox {id}"))
        }
        "sandbox_job_cancel" => {
            let id = req_str(&args, "sandbox_id")?;
            let job = req_str(&args, "job_id")?;
            client
                .cancel_job(id, job)
                .await?
                .ok_or_else(|| anyhow!("job {job} not found in sandbox {id}"))
        }
        "sandbox_job_output" => {
            let id = req_str(&args, "sandbox_id")?;
            let job = req_str(&args, "job_id")?;
            let stream = match args.get("stream").and_then(Value::as_str) {
                None | Some("stdout") => JobStream::Stdout,
                Some("stderr") => JobStream::Stderr,
                Some(other) => bail!("stream must be stdout or stderr, not {other}"),
            };
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
            let wait_s = args.get("wait_s").and_then(Value::as_u64).unwrap_or(0);
            let wait_s = u32::try_from(wait_s).context("wait_s is too large")?;
            let output = client
                .job_output(id, job, stream, offset, wait_s)
                .await?
                .ok_or_else(|| anyhow!("job {job} not found in sandbox {id}"))?;
            let (encoding, content) = match std::str::from_utf8(&output.data) {
                Ok(text) => ("utf-8", text.to_owned()),
                Err(_) => ("base64", BASE64.encode(&output.data)),
            };
            Ok(json!({
                "encoding": encoding,
                "content": content,
                "next_offset": output.next_offset,
                "end": output.end,
                "truncated": output.truncated
            }))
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
        "sandbox_port_list" => {
            let id = req_str(&args, "sandbox_id")?;
            client
                .get_json(&format!("/sandboxes/{}/ports", encode_segment(id)), None)
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_port_unpublish" => {
            let id = req_str(&args, "sandbox_id")?;
            let port = args
                .get("port")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("missing required integer argument: port"))?;
            let removed = client
                .delete(
                    &format!("/sandboxes/{}/ports/{port}", encode_segment(id)),
                    None,
                )
                .await?;
            Ok(json!({ "sandbox_id": id, "port": port, "unpublished": removed }))
        }
        "sandbox_file_delete" => {
            let id = req_str(&args, "sandbox_id")?;
            let path = req_str(&args, "path")?;
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut query = encode_path_query(path);
            if recursive {
                query.push_str("&recursive=true");
            }
            let url = format!("/sandboxes/{}/files?{query}", encode_segment(id));
            let deleted = client.delete(&url, None).await?;
            Ok(json!({ "path": path, "deleted": deleted }))
        }
        "sandbox_snapshot" => {
            let id = req_str(&args, "sandbox_id")?;
            let name = req_str(&args, "name")?;
            client
                .post_json(
                    &format!("/sandboxes/{}:snapshot", encode_segment(id)),
                    &json!({ "name": name }),
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_services_list" => {
            let id = req_str(&args, "sandbox_id")?;
            client
                .get_json(&format!("/sandboxes/{}/services", encode_segment(id)), None)
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "sandbox_service_restart" => {
            let id = req_str(&args, "sandbox_id")?;
            let name = req_str(&args, "name")?;
            let resp = client
                .call(
                    Method::POST,
                    &format!(
                        "/sandboxes/{}/services/{}:restart",
                        encode_segment(id),
                        encode_segment(name)
                    ),
                    None,
                    None,
                    None,
                )
                .await?;
            if resp.is_none() {
                bail!("sandbox {id} or service {name} not found");
            }
            Ok(json!({ "sandbox_id": id, "service": name, "restarted": true }))
        }
        "sandbox_service_logs" => {
            let id = req_str(&args, "sandbox_id")?;
            let name = req_str(&args, "name")?;
            let resp = client
                .call(
                    Method::GET,
                    &format!(
                        "/sandboxes/{}/services/{}/logs",
                        encode_segment(id),
                        encode_segment(name)
                    ),
                    None,
                    None,
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} or service {name} not found"))?;
            let logs = resp.text().await?;
            Ok(json!({ "sandbox_id": id, "service": name, "logs": logs }))
        }
        "sandbox_git_clone" => {
            let id = req_str(&args, "sandbox_id")?;
            let mut body = args.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.remove("sandbox_id");
            }
            client
                .post_json(
                    &format!("/sandboxes/{}/git:clone", encode_segment(id)),
                    &body,
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("sandbox {id} not found"))
        }
        "volume_create" => client
            .post_json("/volumes", &args, None)
            .await?
            .ok_or_else(|| anyhow!("volumes endpoint not found")),
        "volume_list" => client
            .get_json("/volumes", None)
            .await?
            .ok_or_else(|| anyhow!("volumes endpoint not found")),
        "volume_delete" => {
            let name = req_str(&args, "name")?;
            let deleted = client
                .delete(&format!("/volumes/{}", encode_segment(name)), None)
                .await?;
            Ok(json!({ "name": name, "deleted": deleted }))
        }
        "volume_backup" => {
            let name = req_str(&args, "name")?;
            client
                .post_json(
                    &format!("/volumes/{}/backups", encode_segment(name)),
                    &json!({}),
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("volume {name} not found"))
        }
        "volume_backup_list" => {
            let name = req_str(&args, "name")?;
            client
                .get_json(&format!("/volumes/{}/backups", encode_segment(name)), None)
                .await?
                .ok_or_else(|| anyhow!("volume {name} not found"))
        }
        "volume_backup_delete" => {
            let name = req_str(&args, "name")?;
            let backup = req_str(&args, "backup")?;
            let deleted = client
                .delete(
                    &format!(
                        "/volumes/{}/backups/{}",
                        encode_segment(name),
                        encode_segment(backup)
                    ),
                    None,
                )
                .await?;
            Ok(json!({ "backup": backup, "deleted": deleted }))
        }
        "volume_restore" => {
            let name = req_str(&args, "name")?;
            let backup = req_str(&args, "backup")?;
            client
                .post_json(
                    &format!("/volumes/{}:restore", encode_segment(name)),
                    &json!({ "backup": backup }),
                    None,
                )
                .await?
                .ok_or_else(|| anyhow!("volume {name} or backup {backup} not found"))
        }
        "template_list" => client
            .get_json("/templates", None)
            .await?
            .ok_or_else(|| anyhow!("templates endpoint not found")),
        "template_get" => {
            let name = req_str(&args, "name")?;
            client
                .get_json(&format!("/templates/{}", encode_segment(name)), None)
                .await?
                .ok_or_else(|| anyhow!("template {name} not found"))
        }
        "template_create" => client
            .post_json("/templates", &args, None)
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
