use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use spawn_node::{Attach, Backend};

use crate::db::{self, Db, VolumeRef, VolumeState};
use crate::ids;
use crate::metering::{Meter, Rate};
use crate::model::{ApiError, Code, CreateVolume, VolumeMount};
use crate::tenancy::Tenant;

pub struct Volumes {
    db: Db,
    dir: PathBuf,
    backend: Backend,
    meter: Arc<Meter>,
    metering: bool,
    making: tokio::sync::Mutex<()>,
    metered_at: Mutex<i64>,
}

impl Volumes {
    pub fn new(
        db: Db,
        dir: PathBuf,
        backend: Backend,
        meter: Arc<Meter>,
        metering: bool,
    ) -> anyhow::Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        Ok(Self {
            db,
            dir,
            backend,
            meter,
            metering,
            making: tokio::sync::Mutex::default(),
            metered_at: Mutex::new(now_ms()),
        })
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.ext4"))
    }

    pub fn create(
        &self,
        tenant: &Tenant,
        req: &CreateVolume,
        from: Option<&db::VolumeBackup>,
    ) -> Result<db::Volume, ApiError> {
        let asked = req.check()?;
        let size_gib = from.map_or(asked, |backup| backup.size_gib);
        tenant
            .quotas
            .admit_volume(self.db.volume_gib(&tenant.id)?, u64::from(size_gib))?;
        let volume = db::Volume {
            id: ids::new_id("vol").map_err(ApiError::internal)?,
            tenant: tenant.id.clone(),
            name: req.name.clone(),
            size_gib,
            node: None,
            backend: None,
            created_at: now_ms(),
            state: match from {
                Some(_) => VolumeState::Restoring,
                None => VolumeState::Ready,
            },
            backup: from.map(|backup| backup.id.clone()),
            error: None,
        };
        if !self.db.insert_volume(&volume)? {
            return Err(ApiError::new(
                Code::Conflict,
                format!("volume {:?} already exists", req.name),
            ));
        }
        Ok(volume)
    }

    pub fn get(&self, tenant: &str, name: &str) -> Result<db::Volume, ApiError> {
        if !crate::model::is_volume_name(name) {
            return Err(ApiError::not_found());
        }
        self.db
            .get_volume(tenant, name)?
            .ok_or_else(|| ApiError::new(Code::NotFound, format!("volume {name:?} not found")))
    }

    pub fn list(&self, tenant: Option<&str>) -> Result<Vec<db::Volume>, ApiError> {
        Ok(self.db.list_volumes(tenant)?)
    }

    pub fn delete(&self, tenant: &str, name: &str) -> Result<db::Volume, ApiError> {
        let volume = self.get(tenant, name)?;
        self.db
            .delete_volume(&volume.id, now_ms())?
            .map_err(|why| blocked(name, why, "delete those sandboxes first"))?;
        if volume.node.is_none() {
            self.remove_file(&volume.id);
        }
        Ok(volume)
    }

    pub fn remove_file(&self, id: &str) {
        let file = self.file(id);
        if let Err(error) = std::fs::remove_file(&file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("warning: remove {}: {error}", file.display());
        }
    }

    pub fn resolve(
        &self,
        tenant: &str,
        mounts: &[VolumeMount],
    ) -> Result<Vec<VolumeRef>, ApiError> {
        mounts
            .iter()
            .map(|mount| {
                let volume = self.get(tenant, &mount.volume)?;
                Ok(VolumeRef {
                    volume: volume.id,
                    name: volume.name,
                    path: mount.path.clone(),
                    read_only: mount.read_only,
                    size_gib: volume.size_gib,
                    on_conflict: mount.on_conflict,
                })
            })
            .collect()
    }

    pub async fn prepare(&self, refs: &[VolumeRef]) -> Result<Vec<(Attach, String)>, ApiError> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let _making = self.making.lock().await;
        for volume in refs {
            let row = self.db.get_volume_by_id(&volume.volume)?.ok_or_else(|| {
                ApiError::new(
                    Code::NotFound,
                    format!("volume {:?} not found", volume.name),
                )
            })?;
            match row.state {
                VolumeState::Ready => {}
                VolumeState::Restoring => return Err(busy(&volume.name, db::Busy::Restoring)),
                VolumeState::Failed => return Err(busy(&volume.name, db::Busy::NotRestored)),
            }
            let file = self.file(&row.id);
            if let Some(backend) = &row.backend
                && backend != self.backend.name()
            {
                return Err(ApiError::invalid(format!(
                    "volume {:?} holds {backend} sandboxes, and this host runs {}",
                    volume.name,
                    self.backend.name()
                )));
            }
            if row.backend.is_some() {
                if !file.exists() {
                    return Err(volume_unavailable(&volume.name));
                }
                continue;
            }
            let partial = self.dir.join(format!(".new-{}.ext4", row.id));
            let _ = std::fs::remove_file(&partial);
            spawn_node::volume::create(&partial, row.size_gib)
                .await
                .map_err(|error| ApiError::internal(format!("create volume: {error:#}")))?;
            std::fs::rename(&partial, &file)
                .map_err(|error| ApiError::internal(format!("place volume: {error}")))?;
            self.db
                .set_volume_home(&row.id, None, self.backend.name())?;
        }
        Ok(self.attachments(refs))
    }

    pub fn attachments(&self, refs: &[VolumeRef]) -> Vec<(Attach, String)> {
        refs.iter()
            .zip(0..)
            .map(|(volume, slot)| {
                let attach = Attach {
                    slot,
                    file: self.file(&volume.volume),
                    read_only: volume.read_only,
                };
                (attach, volume.path.clone())
            })
            .collect()
    }

    pub fn meter(&self) {
        if !self.metering {
            return;
        }
        let now = now_ms();
        let from = *self.metered_at.lock().unwrap_or_else(|e| e.into_inner());
        let volumes = match self.db.volumes_since(from) {
            Ok(volumes) => volumes,
            Err(error) => {
                eprintln!("usage: read volumes: {error}");
                return;
            }
        };
        for (volume, deleted_at) in volumes {
            let start = from.max(volume.created_at);
            let end = deleted_at.unwrap_or(now).min(now);
            if end > start {
                let rate = Rate {
                    disk_bytes: u64::from(volume.size_gib) << 30,
                    ..Rate::default()
                };
                self.meter
                    .charge(&volume.tenant, &volume.id, start, end, rate);
            }
        }
        *self.metered_at.lock().unwrap_or_else(|e| e.into_inner()) = now;
    }
}

fn now_ms() -> i64 {
    crate::runtime::now_ms()
}

pub fn busy(name: &str, busy: db::Busy) -> ApiError {
    let why = match busy {
        db::Busy::BackingUp => "is being backed up; try again when that finishes",
        db::Busy::Restoring => "is being restored; try again when that finishes",
        db::Busy::NotRestored => "could not be restored; restore it again or delete it",
    };
    ApiError::new(Code::Conflict, format!("volume {name:?} {why}"))
}

pub fn blocked(name: &str, why: db::Blocked, advice: &str) -> ApiError {
    match why {
        db::Blocked::Gone => ApiError::new(Code::NotFound, format!("volume {name:?} not found")),
        db::Blocked::Busy(why) => busy(name, why),
        db::Blocked::Users(users) => {
            let ids: Vec<_> = users.iter().map(|u| u.sandbox.as_str()).collect();
            ApiError::new(
                Code::Conflict,
                format!("volume {name:?} is mounted in {}; {advice}", ids.join(", ")),
            )
        }
    }
}

pub fn volume_unavailable(name: &str) -> ApiError {
    ApiError::new(
        Code::VolumeUnavailable,
        format!("volume {name:?} is on a host that cannot be reached; try again when it returns"),
    )
}
