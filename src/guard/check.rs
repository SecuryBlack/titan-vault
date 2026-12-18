//! Revisión del inventario (cada 6 h por defecto y con `guard_status {refresh: true}`):
//!
//! - `snapshot_disappeared:<destino>`: copias que estaban y ya no están, sin que las haya
//!   podado el agente. Crítico si desaparecen todas o la mitad o más.
//! - `snapshot_modified:<destino>`: misma ruta, otro tamaño.
//! - `backup_missed:<tipo>:<origen>:<nivel>`: la última ejecución programada no dejó copia.
//! - `retention_reduced`: se ha bajado algún `keep_*`.
//! - `immutability_disabled:<destino>`: se ha quitado o rebajado el bloqueo configurado.
//! - `immutability_lost:<destino>`: el destino era inmutable (o de solo añadir) y ya no.
//! - `immutability_not_effective:<destino>`: la configuración pide bloqueo pero el destino
//!   deja borrar (bucket sin Object Lock, carpeta sin `chattr +a`…).
//! - `target_unreachable:<destino>`: no se puede listar.
//!
//! Los de copias borradas o cambiadas y los cambios de configuración son «fijos»: no se
//! resuelven solos (los cierra el usuario en SecuryBlack); los demás se resuelven cuando
//! la condición desaparece.
use super::posture::{self, TargetPosture};
use super::{is_managed_snapshot, parse_snapshot_name, rule_id, GuardState, KnownSnapshot};
use crate::config::{Config, RetentionConfig};
use crate::engine::scheduler::CronExpression;
use crate::storage::{SnapshotMeta, StorageManager};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

/// Margen tras la hora programada antes de dar una copia por no hecha (como los heartbeats
/// de SecuryBlack).
fn grace(level: &str) -> Duration {
    Duration::seconds(match level {
        "hourly" => 900,
        "daily" => 7200,
        "weekly" => 28800,
        _ => 86400,
    })
}

fn keep_for(r: &RetentionConfig, level: &str) -> usize {
    match level {
        "hourly" => r.keep_hourly,
        "daily" => r.keep_daily,
        "weekly" => r.keep_weekly,
        "monthly" => r.keep_monthly,
        "yearly" => r.keep_yearly,
        _ => 1,
    }
}

fn retention_reduced(prev: &RetentionConfig, cur: &RetentionConfig) -> Vec<String> {
    ["hourly", "daily", "weekly", "monthly", "yearly"]
        .iter()
        .filter(|l| keep_for(cur, l) < keep_for(prev, l))
        .map(|l| l.to_string())
        .collect()
}

/// ¿`cur` protege menos que `prev`? (`object_lock:<modo>:<días>` > `append_only` > `none`).
fn protection_weakened(prev: &str, cur: &str) -> bool {
    fn rank(p: &str) -> (u8, u8, u32) {
        if let Some(rest) = p.strip_prefix("object_lock:") {
            let mut it = rest.split(':');
            let mode = if it.next() == Some("compliance") {
                1
            } else {
                0
            };
            let days = it.next().and_then(|d| d.parse().ok()).unwrap_or(0);
            (2, mode, days)
        } else if p == "append_only" {
            (1, 0, 0)
        } else {
            (0, 0, 0)
        }
    }
    let (a, b) = (rank(prev), rank(cur));
    b.0 < a.0 || (b.0 == a.0 && (b.1 < a.1 || b.2 < a.2))
}

pub struct Listing {
    pub target_id: String,
    pub started_at: DateTime<Utc>,
    pub result: Result<Vec<SnapshotMeta>, String>,
}

/// Aplica una pasada al estado (sin red: se puede probar con listados inventados).
pub fn apply(
    state: &mut GuardState,
    cfg: &Config,
    listings: &[Listing],
    postures: &[TargetPosture],
    configured: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) {
    let configured_ids: HashSet<&String> = listings.iter().map(|l| &l.target_id).collect();
    state.targets.retain(|id, _| configured_ids.contains(id));

    // 1. Inventario por destino.
    let mut any_listing_ok = false;
    let mut seen_unreachable = HashSet::new();
    for l in listings {
        let ledger = state.targets.entry(l.target_id.clone()).or_default();
        let list = match &l.result {
            Ok(list) => list,
            Err(e) => {
                ledger.last_error = Some(e.clone());
                let key = rule_id(&format!("target_unreachable:{}", l.target_id));
                seen_unreachable.insert(key.clone());
                state.raise(
                    &key,
                    "medium",
                    "No se puede leer el destino de las copias",
                    json!({"target": l.target_id, "error": e}),
                    false,
                    now,
                );
                continue;
            }
        };
        any_listing_ok = true;
        let managed: BTreeMap<&str, &SnapshotMeta> = list
            .iter()
            .filter(|s| is_managed_snapshot(&s.name))
            .map(|s| (s.path.as_str(), s))
            .collect();
        let baseline = ledger.baseline_at.is_none();
        let before = ledger.snapshots.len();
        let mut missing = Vec::new();
        let mut modified = Vec::new();
        ledger.snapshots.retain(|path, known| {
            match managed.get(path.as_str()) {
                Some(meta) => {
                    if meta.size_bytes != known.size {
                        modified.push(json!({"path": path, "old_size": known.size, "new_size": meta.size_bytes}));
                        known.size = meta.size_bytes;
                        known.sha256 = None;
                    }
                    true
                }
                // Subida apuntada mientras se listaba: aún no sale en el listado.
                None if known.first_seen > l.started_at - Duration::minutes(1) => true,
                None => {
                    missing.push(path.clone());
                    false
                }
            }
        });
        for (path, meta) in &managed {
            ledger
                .snapshots
                .entry(path.to_string())
                .or_insert_with(|| KnownSnapshot {
                    size: meta.size_bytes,
                    created_at: meta.created_at,
                    first_seen: now,
                    sha256: None,
                });
        }
        ledger.last_listed_at = Some(now);
        ledger.last_error = None;
        let remaining = ledger.snapshots.len();
        if baseline {
            ledger.baseline_at = Some(now);
            continue;
        }
        if !missing.is_empty() {
            let key = rule_id(&format!("snapshot_disappeared:{}", l.target_id));
            let previous: Vec<String> = state
                .findings
                .get(&key)
                .filter(|f| f.resolved_at.is_none())
                .and_then(|f| f.details.get("missing"))
                .and_then(|m| serde_json::from_value(m.clone()).ok())
                .unwrap_or_default();
            let prev_count = state
                .findings
                .get(&key)
                .filter(|f| f.resolved_at.is_none())
                .and_then(|f| f.details.get("missing_count"))
                .and_then(|c| c.as_u64())
                .unwrap_or(0);
            let count = prev_count + missing.len() as u64;
            let severity = if remaining == 0 || missing.len() * 2 >= before {
                "critical"
            } else {
                "high"
            };
            let mut names = previous;
            names.extend(missing.iter().cloned());
            let skip = names.len().saturating_sub(50);
            let names: Vec<String> = names.into_iter().skip(skip).collect();
            state.raise(
                &key,
                severity,
                "Han desaparecido copias del destino",
                json!({
                    "target": l.target_id,
                    "missing_count": count,
                    "missing": names,
                    "remaining": remaining,
                    "known_before": before,
                }),
                true,
                now,
            );
        }
        if !modified.is_empty() {
            let key = rule_id(&format!("snapshot_modified:{}", l.target_id));
            state.raise(
                &key,
                "high",
                "Han cambiado copias ya guardadas",
                json!({"target": l.target_id, "modified": modified.into_iter().take(50).collect::<Vec<_>>()}),
                true,
                now,
            );
        }
    }
    state.resolve_missing("target_unreachable:", &seen_unreachable, now);

    // 2. Retención recortada.
    if let Some(prev) = &state.retention {
        let reduced = retention_reduced(prev, &cfg.retention);
        if !reduced.is_empty() {
            let before = prev.clone();
            state.raise(
                "retention_reduced",
                "medium",
                "Se ha reducido la retención de las copias",
                json!({"levels": reduced, "before": before, "after": cfg.retention}),
                true,
                now,
            );
        }
    }
    state.retention = Some(cfg.retention.clone());

    // 3. Bloqueo configurado quitado o rebajado.
    for (id, cur) in configured {
        if let Some(prev) = state.protection.get(id) {
            if protection_weakened(prev, cur) {
                let key = rule_id(&format!("immutability_disabled:{id}"));
                state.raise(
                    &key,
                    "medium",
                    "Se ha quitado la protección contra borrado de un destino",
                    json!({"target": id, "before": prev, "after": cur}),
                    true,
                    now,
                );
            }
        }
    }
    state.protection = configured.clone();

    // 4. Postura real del destino.
    let protected = |s: &str| s == "immutable" || s == "append_only";
    let mut seen_posture = HashSet::new();
    for p in postures {
        let prev = state
            .posture
            .iter()
            .find(|x| x.target_id == p.target_id)
            .map(|x| x.status.clone());
        let lost_key = rule_id(&format!("immutability_lost:{}", p.target_id));
        let weak_key = rule_id(&format!("immutability_not_effective:{}", p.target_id));
        if p.status == "unknown" {
            // Sin datos no se abre ni se cierra nada.
            for k in [&lost_key, &weak_key] {
                if state
                    .findings
                    .get(k)
                    .is_some_and(|f| f.resolved_at.is_none())
                {
                    seen_posture.insert(k.clone());
                }
            }
            continue;
        }
        let was_protected = prev.as_deref().is_some_and(protected)
            || state
                .findings
                .get(&lost_key)
                .is_some_and(|f| f.resolved_at.is_none());
        if was_protected && p.status == "mutable" {
            seen_posture.insert(lost_key.clone());
            state.raise(
                &lost_key,
                "high",
                "El destino de las copias ya no está protegido contra borrado",
                json!({"target": p.target_id, "before": prev, "status": p.status, "notes": p.notes}),
                false,
                now,
            );
        }
        if p.configured != "none" && p.status == "mutable" {
            seen_posture.insert(weak_key.clone());
            state.raise(
                &weak_key,
                "medium",
                "La protección contra borrado configurada no funciona en el destino",
                json!({"target": p.target_id, "configured": p.configured, "notes": p.notes}),
                false,
                now,
            );
        }
    }
    state.resolve_missing("immutability_lost:", &seen_posture, now);
    state.resolve_missing("immutability_not_effective:", &seen_posture, now);
    if !postures.is_empty() {
        state.posture = postures.to_vec();
    }

    // 5. Copias programadas que no se hicieron.
    let mut seen_missed = HashSet::new();
    let sources: Vec<(String, String)> = cfg
        .sources
        .databases
        .iter()
        .filter(|d| d.enabled)
        .map(|d| ("database".to_string(), d.name.clone()))
        .chain(
            cfg.sources
                .filesystems
                .iter()
                .filter(|f| f.enabled)
                .map(|f| ("filesystem".to_string(), f.name.clone())),
        )
        .collect();
    let source_keys: HashSet<String> = sources.iter().map(|(k, n)| format!("{k}:{n}")).collect();
    state
        .sources_first_seen
        .retain(|k, _| source_keys.contains(k));
    for k in &source_keys {
        state.sources_first_seen.entry(k.clone()).or_insert(now);
    }
    if cfg.schedule.enabled && any_listing_ok {
        // Copia más reciente por (tipo, origen, nivel) en cualquier destino.
        let mut newest: BTreeMap<(String, String, String), DateTime<Utc>> = BTreeMap::new();
        for ledger in state.targets.values() {
            for (path, snap) in &ledger.snapshots {
                if let Some((kind, source, level)) = parse_snapshot_name(path) {
                    let e = newest
                        .entry((kind.to_string(), source, level))
                        .or_insert(snap.created_at);
                    if snap.created_at > *e {
                        *e = snap.created_at;
                    }
                }
            }
        }
        let local_now = now.with_timezone(&chrono::Local);
        for (level, expression) in cfg.schedule.levels() {
            if keep_for(&cfg.retention, level) == 0 {
                continue;
            }
            let Ok(cron) = CronExpression::parse(expression) else {
                continue;
            };
            let Some(expected) = cron
                .previous_fire(&(local_now - grace(level)), 400)
                .map(|t| t.with_timezone(&Utc))
            else {
                continue;
            };
            for (kind, name) in &sources {
                let first_seen = state.sources_first_seen[&format!("{kind}:{name}")];
                if first_seen > expected {
                    continue;
                }
                let last = newest
                    .get(&(kind.clone(), name.clone(), level.to_string()))
                    .copied();
                // 15 min de margen por relojes desfasados entre el servidor y el proveedor.
                if last.is_some_and(|t| t >= expected - Duration::minutes(15)) {
                    continue;
                }
                let key = rule_id(&format!("backup_missed:{kind}:{name}:{level}"));
                seen_missed.insert(key.clone());
                state.raise(
                    &key,
                    if level == "hourly" { "medium" } else { "high" },
                    "Una copia programada no se ha hecho",
                    json!({
                        "source": name,
                        "source_type": kind,
                        "level": level,
                        "expected_at": expected,
                        "last_snapshot_at": last,
                    }),
                    false,
                    now,
                );
            }
        }
    }
    if any_listing_ok || !cfg.schedule.enabled {
        state.resolve_missing("backup_missed:", &seen_missed, now);
    }

    // 6. Los fijos caducan en local a los 14 días (en SecuryBlack siguen hasta que se cierran).
    for f in state.findings.values_mut() {
        if f.sticky && f.resolved_at.is_none() && now - f.last_detected_at > Duration::days(14) {
            f.resolved_at = Some(now);
            f.reported = true;
        }
    }
    state.last_check_at = Some(now);
    state.gc(now);
}

/// Pasada completa: lista los destinos, mira la postura, actualiza el estado y manda los
/// hallazgos al Nexus.
pub async fn run(cfg: &Config, storage: &StorageManager) -> Result<GuardState> {
    let mut targets = storage.get_targets();
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    let mut listings = Vec::new();
    let mut postures = Vec::new();
    let mut configured = BTreeMap::new();
    for t in &targets {
        let started_at = Utc::now();
        let result = storage
            .list_snapshots(&t.id)
            .await
            .map_err(|e| format!("{e:#}"));
        let latest = result
            .as_ref()
            .map(|l| posture::latest_managed(l))
            .map_err(|e| e.clone());
        postures.push(posture::check_target(storage, t, latest).await);
        configured.insert(t.id.clone(), posture::configured_protection(t));
        listings.push(Listing {
            target_id: t.id.clone(),
            started_at,
            result,
        });
    }
    let now = Utc::now();
    let state = GuardState::update(&cfg.guard.state_file(), |s| {
        apply(s, cfg, &listings, &postures, &configured, now);
        s.clone()
    })?;
    if let Err(e) = super::nexus::flush(cfg).await {
        tracing::debug!("guard: could not report findings: {e:#}");
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn snap(path: &str, size: u64, at: DateTime<Utc>) -> SnapshotMeta {
        SnapshotMeta {
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            size_bytes: size,
            created_at: at,
            target_id: "s3".into(),
        }
    }
    fn listing(list: Vec<SnapshotMeta>, at: DateTime<Utc>) -> Vec<Listing> {
        vec![Listing {
            target_id: "s3".into(),
            started_at: at,
            result: Ok(list),
        }]
    }
    fn cfg() -> Config {
        let mut c = Config::default();
        c.schedule.enabled = false;
        c
    }
    fn none() -> BTreeMap<String, String> {
        BTreeMap::from([("s3".to_string(), "none".to_string())])
    }

    #[test]
    fn first_pass_is_baseline_then_disappearances_are_flagged() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let list: Vec<_> = (1..=4)
            .map(|d| {
                snap(
                    &format!("db/daily/db_app_daily_2026-11-0{d}_02-00-00.sql.zst"),
                    10,
                    t0,
                )
            })
            .collect();
        let mut s = GuardState::default();
        apply(&mut s, &cfg(), &listing(list.clone(), t0), &[], &none(), t0);
        assert!(s.findings.is_empty());
        assert_eq!(s.targets["s3"].snapshots.len(), 4);
        // Desaparece una y otra cambia de tamaño.
        let mut next = list[1..].to_vec();
        next[0].size_bytes = 99;
        let t1 = t0 + Duration::hours(6);
        apply(&mut s, &cfg(), &listing(next.clone(), t1), &[], &none(), t1);
        let f = &s.findings["snapshot_disappeared:s3"];
        assert_eq!(f.severity, "high");
        assert_eq!(f.details["missing_count"], 1);
        assert!(f.sticky);
        assert!(s.findings.contains_key("snapshot_modified:s3"));
        // Desaparecen todas: crítico y acumulado.
        let t2 = t1 + Duration::hours(6);
        apply(&mut s, &cfg(), &listing(vec![], t2), &[], &none(), t2);
        let f = &s.findings["snapshot_disappeared:s3"];
        assert_eq!(f.severity, "critical");
        assert_eq!(f.details["missing_count"], 4);
        assert_eq!(f.details["remaining"], 0);
    }

    #[test]
    fn agent_prunes_and_fresh_uploads_are_not_disappearances() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let a = snap("db/daily/db_app_daily_2026-11-01_02-00-00.sql.zst", 10, t0);
        let mut s = GuardState::default();
        apply(
            &mut s,
            &cfg(),
            &listing(vec![a.clone()], t0),
            &[],
            &none(),
            t0,
        );
        // La poda del agente quita la entrada del inventario antes de la pasada.
        s.targets.get_mut("s3").unwrap().snapshots.clear();
        // Subida apuntada durante el listado.
        let t1 = t0 + Duration::hours(1);
        s.targets.get_mut("s3").unwrap().snapshots.insert(
            "db/daily/db_app_daily_2026-12-01_01-00-00.sql.zst".into(),
            KnownSnapshot {
                size: 5,
                created_at: t1,
                first_seen: t1,
                sha256: Some("x".into()),
            },
        );
        apply(&mut s, &cfg(), &listing(vec![], t1), &[], &none(), t1);
        assert!(s.findings.is_empty(), "{:?}", s.findings);
    }

    #[test]
    fn missed_backups_open_and_resolve() {
        let mut c = cfg();
        c.schedule.enabled = true;
        c.sources.databases.push(crate::config::DatabaseSource {
            name: "app".into(),
            driver: "postgres".into(),
            enabled: true,
            container_name: None,
            host: None,
            port: None,
            database: "app".into(),
            user: None,
            password: None,
        });
        let now = Utc::now();
        let mut s = GuardState::default();
        // El origen ya existía hace 3 días y solo hay una copia diaria de hace 3 días.
        s.sources_first_seen
            .insert("database:app".into(), now - Duration::days(3));
        let old = snap(
            "db/daily/db_app_daily_old.sql.zst",
            10,
            now - Duration::days(3),
        );
        apply(
            &mut s,
            &c,
            &listing(vec![old.clone()], now),
            &[],
            &none(),
            now,
        );
        assert!(s.findings.contains_key("backup_missed:database:app:daily"));
        assert_eq!(
            s.findings["backup_missed:database:app:hourly"].severity,
            "medium"
        );
        // Llegan copias de todos los niveles: se resuelven.
        let fresh: Vec<_> = ["hourly", "daily", "weekly", "monthly", "yearly"]
            .iter()
            .map(|l| snap(&format!("db/{l}/db_app_{l}_new.sql.zst"), 10, now))
            .collect();
        let mut all = vec![old];
        all.extend(fresh);
        apply(&mut s, &c, &listing(all, now), &[], &none(), now);
        assert!(s.open_findings().is_empty(), "{:?}", s.open_findings());
    }

    #[test]
    fn new_sources_get_a_grace_period() {
        let mut c = cfg();
        c.schedule.enabled = true;
        c.sources.filesystems.push(crate::config::FilesystemSource {
            name: "www".into(),
            enabled: true,
            paths: vec![],
            excludes: vec![],
        });
        let now = Utc::now();
        let mut s = GuardState::default();
        apply(&mut s, &c, &listing(vec![], now), &[], &none(), now);
        assert!(s.findings.is_empty());
    }

    #[test]
    fn retention_and_protection_downgrades() {
        let now = Utc::now();
        let mut s = GuardState::default();
        let mut c = cfg();
        let locked = BTreeMap::from([("s3".to_string(), "object_lock:compliance:30".to_string())]);
        apply(&mut s, &c, &listing(vec![], now), &[], &locked, now);
        c.retention.keep_daily = 2;
        let weaker = BTreeMap::from([("s3".to_string(), "object_lock:governance:30".to_string())]);
        apply(&mut s, &c, &listing(vec![], now), &[], &weaker, now);
        assert_eq!(
            s.findings["retention_reduced"].details["levels"],
            json!(["daily"])
        );
        assert!(s.findings.contains_key("immutability_disabled:s3"));
        assert!(protection_weakened("append_only", "none"));
        assert!(!protection_weakened("none", "append_only"));
        assert!(protection_weakened(
            "object_lock:governance:30",
            "object_lock:governance:7"
        ));
    }

    #[test]
    fn posture_loss_opens_and_recovers() {
        let now = Utc::now();
        let p = |status: &str| TargetPosture {
            target_id: "s3".into(),
            kind: "s3".into(),
            status: status.into(),
            configured: "object_lock:governance:30".into(),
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
        let conf = BTreeMap::from([("s3".to_string(), "object_lock:governance:30".to_string())]);
        let mut s = GuardState::default();
        apply(
            &mut s,
            &cfg(),
            &listing(vec![], now),
            &[p("immutable")],
            &conf,
            now,
        );
        assert!(s.findings.is_empty());
        apply(
            &mut s,
            &cfg(),
            &listing(vec![], now),
            &[p("mutable")],
            &conf,
            now,
        );
        assert!(s.findings["immutability_lost:s3"].resolved_at.is_none());
        assert!(s.findings["immutability_not_effective:s3"]
            .resolved_at
            .is_none());
        apply(
            &mut s,
            &cfg(),
            &listing(vec![], now),
            &[p("unknown")],
            &conf,
            now,
        );
        assert!(s.findings["immutability_lost:s3"].resolved_at.is_none());
        apply(
            &mut s,
            &cfg(),
            &listing(vec![], now),
            &[p("immutable")],
            &conf,
            now,
        );
        assert!(s.open_findings().is_empty());
    }

    #[test]
    fn unreachable_target_is_reported_and_cleared() {
        let now = Utc::now();
        let mut s = GuardState::default();
        let bad = vec![Listing {
            target_id: "s3".into(),
            started_at: now,
            result: Err("timeout".into()),
        }];
        apply(&mut s, &cfg(), &bad, &[], &none(), now);
        assert!(s.findings["target_unreachable:s3"].resolved_at.is_none());
        apply(&mut s, &cfg(), &listing(vec![], now), &[], &none(), now);
        assert!(s.findings["target_unreachable:s3"].resolved_at.is_some());
    }
}
