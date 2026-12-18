//! ¿Es inmutable de verdad cada destino? Solo se lee la configuración del bucket y se
//! hace, si hace falta, una prueba de borrado sobre un fichero propio
//! (`.titanvault_immutability_probe`). El agente nunca cambia la configuración del bucket.
//!
//! `status`:
//! - `immutable`: Object Lock activo, con retención (por defecto del bucket o puesta por el
//!   agente) y la última copia bloqueada.
//! - `append_only`: la clave o la carpeta no deja borrar (protege del agente comprometido,
//!   no del dueño de la cuenta del proveedor).
//! - `mutable`: se puede borrar o sobrescribir.
//! - `unknown`: no se pudo comprobar (destino caído, proveedor sin esta API…).
use super::s3api::{BucketLock, LockQuery, S3Api};
use crate::storage::{StorageManager, StorageTarget};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const PROBE_NAME: &str = ".titanvault_immutability_probe";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TargetPosture {
    pub target_id: String,
    /// `s3` o `local`.
    pub kind: String,
    pub status: String,
    /// `object_lock:<modo>:<días>`, `append_only` o `none`: lo que pide la configuración.
    pub configured: String,
    #[serde(default)]
    pub object_lock_enabled: Option<bool>,
    #[serde(default)]
    pub versioning: Option<String>,
    #[serde(default)]
    pub default_retention: Option<BucketLock>,
    #[serde(default)]
    pub latest_snapshot: Option<String>,
    #[serde(default)]
    pub latest_locked_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub latest_lock_mode: Option<String>,
    /// La prueba de borrado falló (la clave o la carpeta no dejan borrar).
    #[serde(default)]
    pub delete_denied: Option<bool>,
    /// Códigos para el panel: `bucket_lock_not_enabled`, `object_lock_without_retention`,
    /// `latest_snapshot_not_locked`, `versioning_disabled`, `provider_check_unsupported`,
    /// `lock_failed`, `append_only_not_enforced`, `configured_lock_not_supported`.
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub checked_at: DateTime<Utc>,
}

pub fn configured_protection(t: &StorageTarget) -> String {
    if let Some(lock) = t.s3.as_ref().and_then(|s| s.object_lock.as_ref()) {
        format!("object_lock:{}:{}", lock.mode, lock.retain_days)
    } else if t.append_only {
        "append_only".into()
    } else {
        "none".into()
    }
}

/// Prueba de borrado: si el fichero de prueba ya existe, se intenta borrar; si no, se
/// crea y se borra. Devuelve `Some(true)` si el borrado se rechaza.
async fn delete_probe(t: &StorageTarget) -> Result<bool, String> {
    let path = t.full_path(PROBE_NAME);
    let exists = t.operator.exists(&path).await.map_err(|e| e.to_string())?;
    if !exists {
        t.operator
            .write(&path, format!("probe:{}", Utc::now()).into_bytes())
            .await
            .map_err(|e| format!("probe write failed: {e}"))?;
    }
    match t.operator.delete(&path).await {
        Ok(()) => {
            // Algunos destinos «aceptan» el borrado sin hacerlo.
            Ok(t.operator.exists(&path).await.unwrap_or(false))
        }
        Err(e) if e.kind() == opendal::ErrorKind::PermissionDenied => Ok(true),
        Err(e) => {
            // En disco, `chattr +a` da EPERM, que OpenDAL puede no clasificar.
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("permission") || msg.contains("not permitted") || msg.contains("denied")
            {
                Ok(true)
            } else {
                Err(format!("probe delete failed: {e}"))
            }
        }
    }
}

pub fn latest_managed(snapshots: &[crate::storage::SnapshotMeta]) -> Option<String> {
    snapshots
        .iter()
        .filter(|s| super::is_managed_snapshot(&s.name))
        .max_by_key(|s| s.created_at)
        .map(|s| s.path.clone())
}

/// `latest`: la copia más reciente ya listada (`Err` si el listado falló).
pub async fn check_target(
    storage: &StorageManager,
    t: &StorageTarget,
    latest: Result<Option<String>, String>,
) -> TargetPosture {
    let now = Utc::now();
    let mut p = TargetPosture {
        target_id: t.id.clone(),
        kind: if t.s3.is_some() { "s3" } else { "local" }.into(),
        status: "unknown".into(),
        configured: configured_protection(t),
        object_lock_enabled: None,
        versioning: None,
        default_retention: None,
        latest_snapshot: None,
        latest_locked_until: None,
        latest_lock_mode: None,
        delete_denied: None,
        notes: vec![],
        error: None,
        checked_at: now,
    };
    let latest = match latest {
        Ok(l) => l,
        Err(e) => {
            p.error = Some(format!("list failed: {e}"));
            return p;
        }
    };
    p.latest_snapshot = latest.clone();

    let Some(s3) = &t.s3 else {
        // Disco local / NAS / SFTP montado: solo la prueba de borrado.
        match delete_probe(t).await {
            Ok(denied) => {
                p.delete_denied = Some(denied);
                p.status = if denied { "append_only" } else { "mutable" }.into();
                if t.append_only && !denied {
                    p.notes.push("append_only_not_enforced".into());
                }
            }
            Err(e) => p.error = Some(e),
        }
        return p;
    };

    let api = match S3Api::new(s3) {
        Ok(a) => a,
        Err(e) => {
            p.error = Some(format!("{e:#}"));
            return p;
        }
    };
    let lock = match api.bucket_lock().await {
        Ok(l) => l,
        Err(e) => {
            p.error = Some(format!("{e:#}"));
            return p;
        }
    };
    match api.bucket_versioning().await {
        Ok(v) => p.versioning = v,
        Err(e) => tracing::debug!("guard: versioning query failed on {}: {e:#}", t.id),
    }
    let mut lock_enabled = false;
    match lock {
        LockQuery::Configured(cfg) => {
            lock_enabled = cfg.enabled;
            p.object_lock_enabled = Some(cfg.enabled);
            if cfg.default_mode.is_some() {
                p.default_retention = Some(cfg);
            }
        }
        LockQuery::NotEnabled => {
            p.object_lock_enabled = Some(false);
            p.notes.push("bucket_lock_not_enabled".into());
        }
        LockQuery::Unsupported(_) => p.notes.push("provider_check_unsupported".into()),
    }
    if s3.object_lock.is_some() && !lock_enabled {
        p.notes.push("configured_lock_not_supported".into());
    }
    if p.versioning.as_deref() != Some("Enabled") && lock_enabled {
        // Object Lock exige versionado; si no sale, lo apuntamos sin decidir por ello.
        p.notes.push("versioning_disabled".into());
    }
    if storage_last_lock_error(storage, &t.id).is_some() {
        p.notes.push("lock_failed".into());
    }

    if lock_enabled {
        let has_retention = p.default_retention.is_some() || s3.object_lock.is_some();
        if !has_retention {
            p.notes.push("object_lock_without_retention".into());
        }
        let mut latest_locked = latest.is_none();
        if let Some(key) = &latest {
            match api.object_lock(&t.full_path(key)).await {
                Ok((mode, until)) => {
                    p.latest_lock_mode = mode;
                    p.latest_locked_until = until;
                    latest_locked = until.is_some_and(|u| u > now);
                }
                Err(e) => p.error = Some(format!("{e:#}")),
            }
            if !latest_locked {
                p.notes.push("latest_snapshot_not_locked".into());
            }
        }
        if has_retention && latest_locked {
            p.status = "immutable".into();
            return p;
        }
    }
    // Sin bloqueo efectivo: ¿al menos la clave no deja borrar?
    match delete_probe(t).await {
        Ok(denied) => {
            p.delete_denied = Some(denied);
            p.status = if denied { "append_only" } else { "mutable" }.into();
            if t.append_only && !denied {
                p.notes.push("append_only_not_enforced".into());
            }
        }
        Err(e) => {
            if p.error.is_none() {
                p.error = Some(e);
            }
        }
    }
    p
}

fn storage_last_lock_error(storage: &StorageManager, target_id: &str) -> Option<String> {
    super::GuardState::load(&storage.config().guard.state_file())
        .ok()?
        .targets
        .get(target_id)?
        .last_lock_error
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_target_is_mutable_and_probe_cleans_up() {
        let root = std::env::temp_dir().join(format!("tv-posture-{}", uuid::Uuid::new_v4()));
        let mut cfg = crate::config::Config::default();
        cfg.guard.state_path = Some(root.join("guard.json"));
        cfg.targets.local = Some(crate::config::LocalTargetConfig {
            enabled: true,
            path: root.join("store"),
            append_only: true,
        });
        let storage = StorageManager::new(&cfg).unwrap();
        let t = storage.get_target("local").unwrap().clone();
        let p = &check_target(&storage, &t, Ok(None)).await;
        assert_eq!(p.kind, "local");
        assert_eq!(p.configured, "append_only");
        // Root en CI o un usuario normal: borrar en un directorio propio siempre se puede.
        assert_eq!(p.status, "mutable", "{p:?}");
        assert!(p.notes.contains(&"append_only_not_enforced".to_string()));
        assert!(!root.join("store").join(PROBE_NAME).exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Contra un S3 de verdad (MinIO en docker): `TV_TEST_S3_ENDPOINT=http://127.0.0.1:19000
/// TV_TEST_S3_KEY=… TV_TEST_S3_SECRET=… cargo test -- --ignored s3_object_lock`.
#[cfg(test)]
mod s3_live_tests {
    use super::*;
    use crate::config::{ObjectLockConfig, S3TargetConfig};
    use crate::guard::s3api::sign;

    fn env() -> Option<(String, String, String)> {
        Some((
            std::env::var("TV_TEST_S3_ENDPOINT").ok()?,
            std::env::var("TV_TEST_S3_KEY").ok()?,
            std::env::var("TV_TEST_S3_SECRET").ok()?,
        ))
    }

    async fn create_bucket(endpoint: &str, key: &str, secret: &str, bucket: &str, lock: bool) {
        let mut extra = vec![];
        if lock {
            extra.push(("x-amz-bucket-object-lock-enabled", "true".to_string()));
        }
        let req = sign(
            "PUT",
            endpoint,
            &format!("/{bucket}"),
            &[],
            &extra,
            b"",
            "us-east-1",
            key,
            secret,
            Utc::now(),
        )
        .unwrap();
        let mut b = reqwest::Client::new().put(&req.url);
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        let r = b.send().await.unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    }

    fn target(endpoint: &str, key: &str, secret: &str, bucket: &str) -> S3TargetConfig {
        S3TargetConfig {
            enabled: true,
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            region: "us-east-1".into(),
            access_key: key.into(),
            secret_key: secret.into(),
            prefix: "backups".into(),
            object_lock: None,
            append_only: false,
        }
    }

    #[tokio::test]
    #[ignore]
    async fn s3_object_lock_posture_against_real_bucket() {
        let Some((endpoint, key, secret)) = env() else {
            return;
        };
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (locked, plain) = (
            format!("lock-{}", &id[..12]),
            format!("plain-{}", &id[..12]),
        );
        create_bucket(&endpoint, &key, &secret, &locked, true).await;
        create_bucket(&endpoint, &key, &secret, &plain, false).await;
        let root = std::env::temp_dir().join(format!("tv-s3live-{id}"));
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();

        for (bucket, with_lock) in [(&locked, true), (&plain, false)] {
            let mut cfg = crate::config::Config::default();
            cfg.schedule.enabled = false;
            cfg.guard.state_path = Some(root.join(format!("{bucket}.json")));
            cfg.guard.report_findings = false;
            cfg.guard.restore_test_dir = Some(root.join("tmp"));
            cfg.guard.restore_test_min_free_bytes = 0;
            let mut t = target(&endpoint, &key, &secret, bucket);
            if with_lock {
                t.object_lock = Some(ObjectLockConfig {
                    mode: "governance".into(),
                    retain_days: 1,
                });
            }
            cfg.targets.generic_s3 = Some(t);
            cfg.sources
                .filesystems
                .push(crate::config::FilesystemSource {
                    name: "stack".into(),
                    enabled: true,
                    paths: vec![src.clone()],
                    excludes: vec![],
                });
            let p = crate::engine::pipeline::BackupPipeline::new(cfg.clone()).unwrap();
            let reports = p.run_all("daily").await;
            assert!(reports[0].success, "{reports:?}");
            let storage = p.storage();
            let state = crate::guard::check::run(&cfg, &storage).await.unwrap();
            let posture = &state.posture[0];
            eprintln!("{bucket}: {posture:?}");
            if with_lock {
                assert_eq!(posture.status, "immutable", "{posture:?}");
                assert_eq!(posture.object_lock_enabled, Some(true));
                assert_eq!(posture.versioning.as_deref(), Some("Enabled"));
                assert_eq!(posture.latest_lock_mode.as_deref(), Some("governance"));
                assert!(posture.latest_locked_until.is_some());
                assert!(state.targets["generic_s3"].last_lock_error.is_none());
            } else {
                assert_eq!(posture.status, "mutable", "{posture:?}");
                assert_eq!(posture.object_lock_enabled, Some(false));
                assert!(posture
                    .notes
                    .contains(&"bucket_lock_not_enabled".to_string()));
                assert_eq!(posture.delete_denied, Some(false));
            }
            let r = crate::guard::restore_test::run_and_record(
                &cfg,
                &storage,
                &Default::default(),
                "manual",
            )
            .await;
            assert!(r.ok, "{r:?}");
            assert_eq!(r.snapshots[0].checksum, "match");
        }
        // Con bloqueo configurado en un bucket sin Object Lock: aviso.
        let mut cfg = crate::config::Config::default();
        cfg.guard.state_path = Some(root.join("misconf.json"));
        cfg.guard.report_findings = false;
        cfg.schedule.enabled = false;
        let mut t = target(&endpoint, &key, &secret, &plain);
        t.object_lock = Some(ObjectLockConfig {
            mode: "compliance".into(),
            retain_days: 1,
        });
        cfg.targets.generic_s3 = Some(t);
        let storage = StorageManager::new(&cfg).unwrap();
        let ok = storage
            .upload_all(
                "config/daily/fs_x_daily_2026-01-01_00-00-00.tar.zst",
                std::sync::Arc::new(b"x".to_vec()),
            )
            .await;
        assert!(ok.values().all(|r| r.is_ok()));
        let state = crate::guard::check::run(&cfg, &storage).await.unwrap();
        assert!(state.targets["generic_s3"].last_lock_error.is_some());
        assert!(state
            .findings
            .contains_key("immutability_not_effective:generic_s3"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
