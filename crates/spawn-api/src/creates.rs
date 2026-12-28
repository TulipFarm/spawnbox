use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::Json;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::db::{self, CreateKey, state};
use crate::fleet::{Role, primary};
use crate::model::{ApiError, Code};
use crate::runtime::now_ms;
use crate::server::{App, AppState, finish, parse, view};

pub const HEADER: &str = "idempotency-key";
const MAX_KEY: usize = 255;
const KEEP_MS: i64 = 24 * 60 * 60 * 1000;

type Gate = tokio::sync::Mutex<()>;

#[derive(Default)]
pub struct Turns(Mutex<HashMap<(String, String), Weak<Gate>>>);

impl Turns {
    pub fn gate(&self, owner: &str, key: &str) -> Arc<Gate> {
        let mut gates = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        gates.retain(|_, gate| gate.strong_count() > 0);
        let slot = gates.entry((owner.to_owned(), key.to_owned())).or_default();
        slot.upgrade().unwrap_or_else(|| {
            let gate = Arc::default();
            *slot = Arc::downgrade(&gate);
            gate
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Lookup {
    pub tenant: String,
    pub key: String,
}

#[derive(Serialize, Deserialize)]
pub struct Found {
    pub sandbox: Option<db::Sandbox>,
}

pub fn key_of(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let mut values = headers.get_all(HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    value
        .to_str()
        .ok()
        .filter(|key| {
            (1..=MAX_KEY).contains(&key.len())
                && key.bytes().all(|b| b.is_ascii_graphic())
                && values.next().is_none()
        })
        .map(|key| Some(key.to_owned()))
        .ok_or_else(|| {
            ApiError::invalid(format!(
                "Idempotency-Key must be one value of 1 to {MAX_KEY} visible ASCII characters"
            ))
        })
}

pub async fn once(
    app: AppState,
    tenant: String,
    key: String,
    body: Bytes,
    create: impl Future<Output = Result<Response, ApiError>> + Send + 'static,
) -> Result<Response, ApiError> {
    let digest = digest(&body, &["tenant"])?;
    finish(async move {
        let gate = app.creates.gate(&tenant, &key);
        let _turn = gate.lock().await;
        let label = format!("create:v1:{tenant}:{key}");
        if let Some(held) = held(&app, &tenant, &key)? {
            let same = app.secrets.sbox().open(&label, &held.body);
            if same.as_deref() != Some(digest.as_slice()) {
                return Err(ApiError::new(
                    Code::IdempotencyMismatch,
                    "this Idempotency-Key was used with a different request body",
                ));
            }
            if let Some(sandbox) = earlier(&app, &tenant, &key, &held).await? {
                app.db.complete_create(&tenant, &key, now_ms())?;
                return Ok(Json(view(sandbox, None)).into_response());
            }
        }
        let sealed = app
            .secrets
            .sbox()
            .seal(&label, &digest)
            .map_err(ApiError::internal)?;
        app.db.begin_create(&tenant, &key, &sealed, now_ms())?;
        let created = create.await;
        let ok = matches!(&created, Ok(resp) if resp.status().is_success());
        if let Err(error) = settle(&app, &tenant, &key, ok) {
            eprintln!("settle the idempotency key of a create: {error}");
        }
        created
    })
    .await
}

pub async fn lookup(app: &AppState, wanted: &Lookup) -> Result<Found, ApiError> {
    let gate = app.creates.gate(&wanted.tenant, &wanted.key);
    let _turn = gate.lock().await;
    let sandbox = match held(app, &wanted.tenant, &wanted.key)? {
        Some(held) => earlier(app, &wanted.tenant, &wanted.key, &held).await?,
        None => None,
    };
    Ok(Found { sandbox })
}

pub fn prune(app: &App) -> db::Result<usize> {
    app.db.prune_create_keys(now_ms().saturating_sub(KEEP_MS))
}

fn held(app: &App, tenant: &str, key: &str) -> Result<Option<CreateKey>, ApiError> {
    let since = now_ms().saturating_sub(KEEP_MS);
    Ok(app
        .db
        .create_key(tenant, key)?
        .filter(|held| held.created_at >= since))
}

pub fn digest(body: &Bytes, except: &[&str]) -> Result<Vec<u8>, ApiError> {
    let mut body: Value = parse(body)?;
    if let Some(fields) = body.as_object_mut() {
        fields.retain(|name, _| !except.contains(&name.as_str()));
    }
    body.sort_all_objects();
    Ok(Sha256::digest(body.to_string()).to_vec())
}

fn ended(sandbox: &db::Sandbox) -> bool {
    matches!(sandbox.state.as_str(), state::DELETED | state::FAILED)
}

async fn earlier(
    app: &App,
    tenant: &str,
    key: &str,
    held: &CreateKey,
) -> Result<Option<db::Sandbox>, ApiError> {
    if let Some(id) = &held.sandbox
        && let Some(sandbox) = app.db.get_sandbox(id)?
    {
        if held.completed_at.is_some() {
            return Ok(Some(sandbox));
        }
        if ended(&sandbox) || app.db.delete_unstarted(id)? {
            return Ok(None);
        }
        return Ok(app.db.get_sandbox(id)?);
    }
    match (&held.node, &app.role) {
        (Some(node), Role::Primary(p)) => primary::created_on(app, p, node, tenant, key).await,
        _ => Ok(None),
    }
}

fn settle(app: &App, tenant: &str, key: &str, ok: bool) -> db::Result<()> {
    if ok {
        return app.db.complete_create(tenant, key, now_ms());
    }
    let Some(held) = app.db.create_key(tenant, key)? else {
        return Ok(());
    };
    let sandbox = match &held.sandbox {
        Some(id) => app.db.get_sandbox(id)?,
        None => None,
    };
    let unsure = sandbox.map_or(held.node.is_some(), |s| !ended(&s));
    if unsure {
        return Ok(());
    }
    app.db.release_create(tenant, key)
}
