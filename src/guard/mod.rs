//! Vigilancia de las copias («ángel de la guarda», idea 6): inmutabilidad del destino,
//! restauración de prueba y aviso si las copias desaparecen, cambian o no se hacen.
//!
//! Todo el estado vive en un JSON local (`guard_state.json`): el inventario de copias
//! conocidas por destino (con el sha256 de las que ha subido este agente), los hallazgos
//! abiertos y la última prueba de restauración. Los hallazgos se mandan a SecuryBlack por
//! el Nexus local (`agent_security_findings`, módulo `backup_guard`) y también salen en la
//! orden `guard_status`.
pub mod check;
pub mod nexus;
pub mod posture;
pub mod restore_test;
pub mod s3api;

use crate::config::Config;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const MODULE: &str = "backup_guard";

pub fn data_dir() -> PathBuf {
    if cfg!(windows) {
        let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        PathBuf::from(pd).join("SecuryBlack").join("titanvault")
    } else {
        PathBuf::from("/var/lib/titanvault")
    }
}

/// Ficheros de copia que gestiona TitanVault (lo demás del bucket se ignora).
pub fn is_managed_snapshot(name: &str) -> bool {
    [".sql.zst", ".sql.zst.enc", ".tar.zst", ".tar.zst.enc"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

/// `db_<origen>_<nivel>_<fecha>.<ext>` → (tipo, origen, nivel).
pub fn parse_snapshot_name(name: &str) -> Option<(&'static str, String, String)> {
    let file = name.rsplit('/').next().unwrap_or(name);
    if !is_managed_snapshot(file) {
        return None;
    }
    let (kind, rest) = match file.strip_prefix("db_") {
        Some(rest) => ("database", rest),
        None => ("filesystem", file.strip_prefix("fs_")?),
    };
    // El nivel es el marcador que aparece más a la derecha (el origen puede contener otro).
    ["hourly", "daily", "weekly", "monthly", "yearly", "manual"]
        .iter()
        .filter_map(|level| {
            rest.rfind(&format!("_{level}_"))
                .map(|pos| (pos, rest[..pos].to_string(), level.to_string()))
        })
        .max_by_key(|(pos, _, _)| *pos)
        .map(|(_, source, level)| (kind, source, level))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KnownSnapshot {
    pub size: u64,
    pub created_at: DateTime<Utc>,
    pub first_seen: DateTime<Utc>,
    /// sha256 de lo subido (solo de las copias que ha subido este agente).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetLedger {
    #[serde(default)]
    pub snapshots: BTreeMap<String, KnownSnapshot>,
    /// Ya se ha listado al menos una vez: sin esto, la primera pasada es la línea base.
    #[serde(default)]
    pub baseline_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_listed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_lock_error: Option<String>,
    #[serde(default)]
    pub last_restore_test_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    pub rule: String,
    pub severity: String,
    pub title: String,
    pub details: serde_json::Value,
    pub first_detected_at: DateTime<Utc>,
    pub last_detected_at: DateTime<Utc>,
    /// Hallazgos que no se resuelven solos (copias borradas, retención recortada).
    #[serde(default)]
    pub sticky: bool,
    #[serde(default)]
    pub resolved_at: Option<DateTime<Utc>>,
    /// La última versión (abierta o resuelta) ya llegó al Nexus.
    #[serde(default)]
    pub reported: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuardState {
    #[serde(default = "state_version")]
    pub version: u32,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetLedger>,
    /// Última retención vista (para avisar si se recorta).
    #[serde(default)]
    pub retention: Option<crate::config::RetentionConfig>,
    /// Último modo de inmutabilidad configurado por destino (`object_lock:<modo>:<días>`,
    /// `append_only` o `none`).
    #[serde(default)]
    pub protection: BTreeMap<String, String>,
    /// Cuándo se vio por primera vez cada origen (`database:<n>`, `filesystem:<n>`).
    #[serde(default)]
    pub sources_first_seen: BTreeMap<String, DateTime<Utc>>,
    #[serde(default)]
    pub findings: BTreeMap<String, Finding>,
    #[serde(default)]
    pub posture: Vec<posture::TargetPosture>,
    #[serde(default)]
    pub last_restore_test: Option<restore_test::RestoreTestReport>,
    #[serde(default)]
    pub last_check_at: Option<DateTime<Utc>>,
}

fn state_version() -> u32 {
    1
}

static STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl GuardState {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("corrupt guard state {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                version: 1,
                ..Default::default()
            }),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        {
            use std::io::Write;
            let mut f = options.open(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(self)?)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Lee, modifica y guarda el estado de forma atómica dentro del proceso.
    pub fn update<T>(path: &Path, f: impl FnOnce(&mut GuardState) -> T) -> Result<T> {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = Self::load(path)?;
        let out = f(&mut state);
        state.save(path)?;
        Ok(out)
    }

    /// Abre o actualiza un hallazgo. Si cambia algo relevante, se vuelve a mandar.
    pub fn raise(
        &mut self,
        key: &str,
        severity: &str,
        title: &str,
        details: serde_json::Value,
        sticky: bool,
        now: DateTime<Utc>,
    ) {
        match self.findings.get_mut(key) {
            Some(f) if f.resolved_at.is_none() => {
                if f.details != details || f.severity != severity {
                    f.reported = false;
                }
                f.details = details;
                f.severity = severity.into();
                f.title = title.into();
                f.last_detected_at = now;
            }
            _ => {
                self.findings.insert(
                    key.into(),
                    Finding {
                        rule: key.into(),
                        severity: severity.into(),
                        title: title.into(),
                        details,
                        first_detected_at: now,
                        last_detected_at: now,
                        sticky,
                        resolved_at: None,
                        reported: false,
                    },
                );
            }
        }
    }

    pub fn resolve(&mut self, key: &str, now: DateTime<Utc>) {
        if let Some(f) = self.findings.get_mut(key) {
            if f.resolved_at.is_none() {
                f.resolved_at = Some(now);
                f.reported = false;
            }
        }
    }

    /// Resuelve los hallazgos no fijos de un prefijo que ya no se han visto en esta pasada.
    pub fn resolve_missing(
        &mut self,
        prefix: &str,
        seen: &std::collections::HashSet<String>,
        now: DateTime<Utc>,
    ) {
        let keys: Vec<String> = self
            .findings
            .iter()
            .filter(|(k, f)| {
                k.starts_with(prefix) && !f.sticky && f.resolved_at.is_none() && !seen.contains(*k)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            self.resolve(&k, now);
        }
    }

    /// Hallazgos resueltos y ya mandados hace más de 30 días: fuera.
    pub fn gc(&mut self, now: DateTime<Utc>) {
        self.findings.retain(|_, f| {
            !(f.reported
                && f.resolved_at
                    .is_some_and(|r| now - r > chrono::Duration::days(30)))
        });
    }

    pub fn open_findings(&self) -> Vec<&Finding> {
        self.findings
            .values()
            .filter(|f| f.resolved_at.is_none())
            .collect()
    }
}

/// `rule_triggered` cabe en 100 caracteres: si no, 90 + `~` + 9 hex de sha256.
pub fn rule_id(raw: &str) -> String {
    if raw.chars().count() <= 100 {
        return raw.to_string();
    }
    use sha2::Digest;
    let hash = sha2::Sha256::digest(raw.as_bytes());
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let head: String = raw.chars().take(90).collect();
    format!("{head}~{}", &hex[..9])
}

/// Apunta en el inventario lo que acaba de subir el agente (con su sha256).
pub fn record_upload(cfg: &Config, target_id: &str, rel_path: &str, bytes: &[u8]) {
    use sha2::Digest;
    if !is_managed_snapshot(rel_path) {
        return;
    }
    let sha = format!("{:x}", sha2::Sha256::digest(bytes));
    let now = Utc::now();
    let res = GuardState::update(&cfg.guard.state_file(), |s| {
        s.targets
            .entry(target_id.to_string())
            .or_default()
            .snapshots
            .insert(
                rel_path.to_string(),
                KnownSnapshot {
                    size: bytes.len() as u64,
                    created_at: now,
                    first_seen: now,
                    sha256: Some(sha),
                },
            );
    });
    if let Err(e) = res {
        tracing::warn!("guard: could not record upload of {rel_path}: {e:#}");
    }
}

/// La poda del propio agente no es una desaparición: se quita del inventario.
pub fn record_prune(cfg: &Config, target_id: &str, rel_path: &str) {
    let res = GuardState::update(&cfg.guard.state_file(), |s| {
        if let Some(t) = s.targets.get_mut(target_id) {
            t.snapshots.remove(rel_path);
        }
    });
    if let Err(e) = res {
        tracing::warn!("guard: could not record prune of {rel_path}: {e:#}");
    }
}

pub fn record_lock_error(cfg: &Config, target_id: &str, error: Option<String>) {
    let _ = GuardState::update(&cfg.guard.state_file(), |s| {
        s.targets
            .entry(target_id.to_string())
            .or_default()
            .last_lock_error = error;
    });
}

/// Resumen para la orden `guard_status`.
pub fn status_json(state: &GuardState) -> serde_json::Value {
    let targets: BTreeMap<_, _> = state
        .targets
        .iter()
        .map(|(id, t)| {
            (
                id.clone(),
                serde_json::json!({
                    "known_snapshots": t.snapshots.len(),
                    "with_checksum": t.snapshots.values().filter(|s| s.sha256.is_some()).count(),
                    "last_listed_at": t.last_listed_at,
                    "last_error": t.last_error,
                    "last_lock_error": t.last_lock_error,
                    "last_restore_test_at": t.last_restore_test_at,
                }),
            )
        })
        .collect();
    serde_json::json!({
        "checked_at": state.last_check_at,
        "immutability": state.posture,
        "last_restore_test": state.last_restore_test,
        "findings": state.open_findings(),
        "targets": targets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names() {
        assert_eq!(
            parse_snapshot_name("db/daily/db_app_x_daily_2026-01-01_02-00-00.sql.zst.enc"),
            Some(("database", "app_x".into(), "daily".into()))
        );
        assert_eq!(
            parse_snapshot_name("fs_www_hourly_2026-01-01_02-00-00.tar.zst"),
            Some(("filesystem", "www".into(), "hourly".into()))
        );
        assert_eq!(
            parse_snapshot_name("db_x_hourly_y_daily_2026-01-01_02-00-00.sql.zst"),
            Some(("database", "x_hourly_y".into(), "daily".into()))
        );
        assert_eq!(parse_snapshot_name("important.txt"), None);
    }

    #[test]
    fn rule_ids_fit_the_column() {
        let long = "backup_missed:".to_string() + &"x".repeat(200);
        let id = rule_id(&long);
        assert_eq!(id.chars().count(), 100);
        assert_eq!(rule_id("short"), "short");
    }

    #[test]
    fn findings_lifecycle() {
        let now = Utc::now();
        let mut s = GuardState::default();
        s.raise("a", "high", "t", serde_json::json!({"n": 1}), false, now);
        s.findings.get_mut("a").unwrap().reported = true;
        s.raise("a", "high", "t", serde_json::json!({"n": 1}), false, now);
        assert!(s.findings["a"].reported, "same details: not resent");
        s.raise("a", "high", "t", serde_json::json!({"n": 2}), false, now);
        assert!(!s.findings["a"].reported);
        s.resolve_missing("a", &Default::default(), now);
        assert!(s.findings["a"].resolved_at.is_some());
        s.findings.get_mut("a").unwrap().reported = true;
        s.gc(now + chrono::Duration::days(31));
        assert!(s.findings.is_empty());
    }
}
