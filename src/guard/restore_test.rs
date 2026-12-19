//! Restauración de prueba: baja la última copia de cada origen de un destino, comprueba el
//! sha256 contra el que se apuntó al subirla, la descifra y descomprime, la restaura en una
//! carpeta temporal (el volcado SQL entero y una muestra de ficheros, o todos en modo
//! `full`), relee lo escrito y lo compara, y borra la carpeta. Nunca toca la base de datos
//! ni las rutas de origen.
use super::{parse_snapshot_name, GuardState};
use crate::config::Config;
use crate::storage::{SnapshotMeta, StorageManager};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RestoreTestOptions {
    /// `sample` o `full`; por defecto, el de la configuración.
    #[serde(default)]
    pub mode: Option<String>,
    /// Destino a probar; por defecto, el que lleva más tiempo sin probarse.
    #[serde(default)]
    pub target: Option<String>,
    /// Solo estos orígenes (por nombre).
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub sample_files: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SnapshotCheck {
    pub path: String,
    pub source: String,
    /// `database` o `filesystem`.
    pub kind: String,
    pub created_at: DateTime<Utc>,
    /// Bytes descargados (comprimidos y cifrados).
    pub bytes: u64,
    /// Bytes en claro.
    pub raw_bytes: u64,
    /// Ficheros del archivo (o 1 para el volcado).
    pub files_total: u64,
    pub files_checked: u64,
    /// `match`, `mismatch` o `unknown` (copia subida antes de esta versión o por otro).
    pub checksum: String,
    /// Volcado de PostgreSQL con cabecera y cierre de `pg_dump` (`None` si no es un volcado).
    #[serde(default)]
    pub dump_complete: Option<bool>,
    pub duration_secs: f64,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RestoreTestReport {
    pub ok: bool,
    /// `scheduled` o `manual`.
    pub trigger: String,
    pub mode: String,
    pub target_id: Option<String>,
    /// La copia más reciente probada (ruta relativa).
    pub snapshot_id: Option<String>,
    pub started_at: DateTime<Utc>,
    pub duration_secs: f64,
    pub files_checked: u64,
    /// Bytes descargados.
    pub bytes: u64,
    /// Bytes escritos en la carpeta temporal (y borrados al acabar).
    pub restored_bytes: u64,
    pub snapshots: Vec<SnapshotCheck>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub free_bytes: Option<u64>,
    #[serde(default)]
    pub needed_bytes: Option<u64>,
}

/// Carpeta temporal que se borra siempre, también si la prueba falla a medias.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("guard: could not remove {}: {e}", self.0.display());
            }
        }
    }
}

/// Espacio libre del disco de `path` (sube hasta un directorio que exista).
pub fn free_space(path: &Path) -> Option<u64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` es una cadena C válida y `st` un búfer del tamaño correcto.
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        Some(st.f_bavail as u64 * st.f_frsize as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        None
    }
}

pub fn temp_root(cfg: &Config) -> PathBuf {
    cfg.guard
        .restore_test_dir
        .clone()
        .unwrap_or_else(|| super::data_dir().join("restore-tests"))
}

/// pg_dump en texto: empieza por «PostgreSQL database dump» y acaba con
/// «PostgreSQL database dump complete» (después puede venir `\unrestrict`).
pub fn dump_is_complete(raw: &[u8]) -> bool {
    let head = &raw[..raw.len().min(4096)];
    let tail = &raw[raw.len().saturating_sub(4096)..];
    let has = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    has(head, b"PostgreSQL database dump") && has(tail, b"PostgreSQL database dump complete")
}

fn sha_hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn write_and_verify(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    let path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&path)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    let mut back = Vec::with_capacity(data.len());
    std::fs::File::open(&path)?.read_to_end(&mut back)?;
    let same = sha_hex(&back) == sha_hex(data);
    std::fs::remove_file(&path)?;
    if !same {
        return Err(anyhow!("restored file differs from the archive ({name})"));
    }
    Ok(())
}

/// Elige `n` índices repartidos entre `total` (todos si `n >= total`).
pub fn sample_indices(total: usize, n: usize) -> Vec<usize> {
    if n >= total {
        return (0..total).collect();
    }
    if n == 0 {
        return vec![];
    }
    let mut v: Vec<usize> = (0..n).map(|i| i * total / n).collect();
    v.dedup();
    v
}

struct Space {
    root: PathBuf,
    reserve: u64,
}
impl Space {
    fn ensure(&self, needed: u64) -> Result<()> {
        if let Some(free) = free_space(&self.root) {
            if free < needed.saturating_add(self.reserve) {
                return Err(anyhow!(
                    "not enough free space in {}: need {} bytes plus {} reserved, {} free",
                    self.root.display(),
                    needed,
                    self.reserve,
                    free
                ));
            }
        }
        Ok(())
    }
}

/// Comprueba una copia ya descargada. Devuelve (ficheros totales, comprobados, bytes en
/// claro, bytes escritos, volcado completo).
fn verify_payload(
    cfg: &Config,
    name: &str,
    bytes: &[u8],
    dir: &Path,
    sample: Option<usize>,
    space: &Space,
) -> Result<(u64, u64, u64, u64, Option<bool>)> {
    let (plain, raw) = crate::engine::restore::decode_snapshot(cfg, name, bytes)?;
    if plain.ends_with(".sql.zst") {
        if raw.is_empty() {
            return Err(anyhow!("empty SQL dump"));
        }
        let complete = dump_is_complete(&raw);
        space.ensure(raw.len() as u64)?;
        write_and_verify(dir, "dump.sql", &raw)?;
        if !complete {
            return Err(anyhow!(
                "SQL dump is incomplete: missing pg_dump header or end marker"
            ));
        }
        return Ok((1, 1, raw.len() as u64, raw.len() as u64, Some(true)));
    }
    // Pasada 1: valida el archivo entero y apunta tamaño y hash de cada fichero.
    let mut files: Vec<(String, u64, String)> = Vec::new();
    for entry in tar::Archive::new(std::io::Cursor::new(&raw)).entries()? {
        let mut entry = entry.context("corrupt archive header")?;
        let path = entry.path()?.to_string_lossy().into_owned();
        crate::engine::restore::validate_relative_path(path.trim_end_matches('/'))
            .with_context(|| format!("unsafe archive path {path}"))?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(anyhow!("archive links and special entries are not allowed"));
        }
        let mut hasher = Sha256::new();
        let n = std::io::copy(&mut entry, &mut hasher).context("truncated archive entry")?;
        files.push((path, n, format!("{:x}", hasher.finalize())));
    }
    if files.is_empty() {
        return Err(anyhow!("archive contains no files"));
    }
    let picked = sample_indices(files.len(), sample.unwrap_or(usize::MAX));
    let needed: u64 = picked.iter().map(|&i| files[i].1).max().unwrap_or(0);
    // Se escribe y se borra fichero a fichero: basta con sitio para el mayor.
    space.ensure(needed)?;
    // Pasada 2: restaura la muestra (con nombres planos) y compara con la pasada 1.
    let wanted: std::collections::HashSet<usize> = picked.iter().copied().collect();
    let mut index = 0usize;
    let mut written = 0u64;
    let mut checked = 0u64;
    for entry in tar::Archive::new(std::io::Cursor::new(&raw)).entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_dir() {
            continue;
        }
        if wanted.contains(&index) {
            let mut data = Vec::with_capacity(files[index].1 as usize);
            entry.read_to_end(&mut data)?;
            if sha_hex(&data) != files[index].2 {
                return Err(anyhow!(
                    "archive changed between passes ({})",
                    files[index].0
                ));
            }
            write_and_verify(dir, &format!("file-{index}"), &data)?;
            written += data.len() as u64;
            checked += 1;
        }
        index += 1;
    }
    Ok((files.len() as u64, checked, raw.len() as u64, written, None))
}

/// Última copia de cada origen (de cualquier nivel) en la lista.
pub fn latest_per_source(
    snapshots: &[SnapshotMeta],
    cfg: &Config,
    only: &[String],
) -> BTreeMap<String, SnapshotMeta> {
    let enabled: Vec<String> = cfg
        .sources
        .databases
        .iter()
        .filter(|d| d.enabled)
        .map(|d| format!("database:{}", d.name))
        .chain(
            cfg.sources
                .filesystems
                .iter()
                .filter(|f| f.enabled)
                .map(|f| format!("filesystem:{}", f.name)),
        )
        .collect();
    let mut out: BTreeMap<String, SnapshotMeta> = BTreeMap::new();
    for s in snapshots {
        let Some((kind, source, _)) = parse_snapshot_name(&s.name) else {
            continue;
        };
        let key = format!("{kind}:{source}");
        if !enabled.is_empty() && !enabled.contains(&key) {
            continue;
        }
        if !only.is_empty() && !only.contains(&source) {
            continue;
        }
        if out
            .get(&key)
            .is_none_or(|cur| s.created_at > cur.created_at)
        {
            out.insert(key, s.clone());
        }
    }
    out
}

fn pick_target(
    storage: &StorageManager,
    state: &GuardState,
    wanted: Option<&str>,
) -> Result<String> {
    if let Some(t) = wanted {
        return storage
            .get_target(t)
            .map(|t| t.id.clone())
            .ok_or_else(|| anyhow!("storage target '{t}' not configured or disabled"));
    }
    let mut ids: Vec<String> = storage.get_targets().into_iter().map(|t| t.id).collect();
    ids.sort();
    ids.into_iter()
        .min_by_key(|id| {
            state
                .targets
                .get(id)
                .and_then(|t| t.last_restore_test_at)
                .map(|d| d.timestamp())
                .unwrap_or(i64::MIN)
        })
        .ok_or_else(|| anyhow!("no enabled storage targets"))
}

pub async fn run(
    cfg: &Config,
    storage: &StorageManager,
    opts: &RestoreTestOptions,
    trigger: &str,
) -> RestoreTestReport {
    let started_at = Utc::now();
    let start = Instant::now();
    let mode = opts
        .mode
        .clone()
        .unwrap_or_else(|| cfg.guard.restore_test_mode.clone());
    let mut report = RestoreTestReport {
        ok: false,
        trigger: trigger.into(),
        mode: mode.clone(),
        target_id: None,
        snapshot_id: None,
        started_at,
        duration_secs: 0.0,
        files_checked: 0,
        bytes: 0,
        restored_bytes: 0,
        snapshots: vec![],
        errors: vec![],
        warnings: vec![],
        free_bytes: None,
        needed_bytes: None,
    };
    if let Err(e) = run_inner(cfg, storage, opts, &mode, &mut report).await {
        report.errors.push(format!("{e:#}"));
    }
    report.ok = report.errors.is_empty()
        && !report.snapshots.is_empty()
        && report.snapshots.iter().all(|s| s.ok);
    report.duration_secs = start.elapsed().as_secs_f64();
    report
}

async fn run_inner(
    cfg: &Config,
    storage: &StorageManager,
    opts: &RestoreTestOptions,
    mode: &str,
    report: &mut RestoreTestReport,
) -> Result<()> {
    if !["sample", "full"].contains(&mode) {
        return Err(anyhow!("mode must be 'sample' or 'full'"));
    }
    let state_path = cfg.guard.state_file();
    let state = GuardState::load(&state_path)?;
    let target = pick_target(storage, &state, opts.target.as_deref())?;
    report.target_id = Some(target.clone());
    let snapshots = storage
        .list_snapshots(&target)
        .await
        .with_context(|| format!("list snapshots on {target}"))?;
    let latest = latest_per_source(&snapshots, cfg, &opts.sources);
    if latest.is_empty() {
        return Err(anyhow!("no snapshots to test on target '{target}'"));
    }
    let root = temp_root(cfg);
    std::fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
    let space = Space {
        root: root.clone(),
        reserve: cfg.guard.restore_test_min_free_bytes,
    };
    report.free_bytes = free_space(&root);
    if report.free_bytes.is_none() {
        report.warnings.push("free_space_unknown".into());
    }
    // Lo mínimo para empezar: la mayor copia comprimida (se descarga en memoria, pero el
    // volcado en claro ocupará al menos eso en disco).
    let needed = latest.values().map(|s| s.size_bytes).max().unwrap_or(0);
    report.needed_bytes = Some(needed);
    space.ensure(needed)?;

    let dir = root.join(format!("run-{}", uuid::Uuid::new_v4()));
    {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(&dir)?;
    }
    let _cleanup = TempDir(dir.clone());
    let sample = if mode == "full" {
        None
    } else {
        Some(
            opts.sample_files
                .unwrap_or(cfg.guard.restore_test_sample_files)
                .max(1),
        )
    };
    let known = state.targets.get(&target).cloned().unwrap_or_default();
    let newest = latest
        .values()
        .max_by_key(|s| s.created_at)
        .map(|s| s.path.clone());
    report.snapshot_id = newest;

    for (key, snap) in latest {
        let t0 = Instant::now();
        let (kind, source) = key.split_once(':').unwrap_or(("", &key));
        let mut check = SnapshotCheck {
            path: snap.path.clone(),
            source: source.into(),
            kind: kind.into(),
            created_at: snap.created_at,
            bytes: snap.size_bytes,
            raw_bytes: 0,
            files_total: 0,
            files_checked: 0,
            checksum: "unknown".into(),
            dump_complete: None,
            duration_secs: 0.0,
            ok: false,
            error: None,
        };
        if snap.size_bytes > cfg.guard.restore_test_max_snapshot_bytes {
            report.warnings.push(format!(
                "snapshot_too_large:{} ({} bytes)",
                snap.path, snap.size_bytes
            ));
            continue;
        }
        let result: Result<()> = async {
            let bytes = storage.download(&target, &snap.path).await?;
            check.bytes = bytes.len() as u64;
            report.bytes += bytes.len() as u64;
            if let Some(expected) = known
                .snapshots
                .get(&snap.path)
                .and_then(|k| k.sha256.as_ref())
            {
                if &sha_hex(&bytes) == expected {
                    check.checksum = "match".into();
                } else {
                    check.checksum = "mismatch".into();
                    return Err(anyhow!(
                        "checksum mismatch: the stored copy changed since upload"
                    ));
                }
            }
            let cfg2 = cfg.clone();
            let name = snap.path.clone();
            let dir2 = dir.clone();
            let space2 = Space {
                root: space.root.clone(),
                reserve: space.reserve,
            };
            let (total, checked, raw, written, dump) = tokio::task::spawn_blocking(move || {
                verify_payload(&cfg2, &name, &bytes, &dir2, sample, &space2)
            })
            .await??;
            check.files_total = total;
            check.files_checked = checked;
            check.raw_bytes = raw;
            check.dump_complete = dump;
            report.restored_bytes += written;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => check.ok = true,
            Err(e) => {
                if check.kind == "database" && format!("{e:#}").contains("incomplete") {
                    check.dump_complete = Some(false);
                }
                check.error = Some(format!("{e:#}"));
                report.errors.push(format!("{}: {e:#}", snap.path));
            }
        }
        check.duration_secs = t0.elapsed().as_secs_f64();
        report.files_checked += check.files_checked;
        report.snapshots.push(check);
    }
    Ok(())
}

/// Ejecuta la prueba, la guarda en el estado y abre o cierra `restore_test_failed`.
pub async fn run_and_record(
    cfg: &Config,
    storage: &StorageManager,
    opts: &RestoreTestOptions,
    trigger: &str,
) -> RestoreTestReport {
    let report = run(cfg, storage, opts, trigger).await;
    let now = Utc::now();
    let r = report.clone();
    let res = GuardState::update(&cfg.guard.state_file(), |s| {
        if let Some(t) = &r.target_id {
            s.targets.entry(t.clone()).or_default().last_restore_test_at = Some(now);
        }
        let key = "restore_test_failed";
        if r.ok {
            s.resolve(key, now);
        } else {
            s.raise(
                key,
                "high",
                "La restauración de prueba ha fallado",
                serde_json::json!({
                    "target": r.target_id,
                    "snapshot_id": r.snapshot_id,
                    "errors": r.errors.iter().take(10).collect::<Vec<_>>(),
                    "trigger": r.trigger,
                    "tested_at": r.started_at,
                }),
                false,
                now,
            );
        }
        s.last_restore_test = Some(r);
    });
    if let Err(e) = res {
        tracing::warn!("guard: could not save restore test: {e:#}");
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FilesystemSource, LocalTargetConfig};

    struct Env {
        root: PathBuf,
        cfg: Config,
    }
    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    fn env(encrypted: bool) -> Env {
        let root = std::env::temp_dir().join(format!("tv-rtest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        for i in 0..30 {
            std::fs::write(
                root.join("src").join(format!("f{i}.txt")),
                format!("file {i}"),
            )
            .unwrap();
        }
        let mut cfg = Config::default();
        cfg.schedule.enabled = false;
        cfg.guard.state_path = Some(root.join("guard.json"));
        cfg.guard.restore_test_dir = Some(root.join("tmp"));
        cfg.guard.restore_test_min_free_bytes = 0;
        cfg.guard.report_findings = false;
        cfg.targets.local = Some(LocalTargetConfig {
            enabled: true,
            path: root.join("store"),
            append_only: false,
        });
        cfg.sources.filesystems.push(FilesystemSource {
            name: "stack".into(),
            enabled: true,
            paths: vec![root.join("src")],
            excludes: vec![],
        });
        if encrypted {
            cfg.crypto.enabled = true;
            cfg.crypto.passphrase = Some("test key".into());
        }
        Env { root, cfg }
    }

    #[test]
    fn dump_markers() {
        let ok = b"--\n-- PostgreSQL database dump\n--\n\\restrict abc\nSELECT 1;\n--\n-- PostgreSQL database dump complete\n--\n\n\\unrestrict abc\n";
        assert!(dump_is_complete(ok));
        assert!(!dump_is_complete(
            b"--\n-- PostgreSQL database dump\n--\nSELECT 1;\n"
        ));
        assert!(!dump_is_complete(b"garbage"));
    }

    #[test]
    fn sample_spread() {
        assert_eq!(sample_indices(5, 10), vec![0, 1, 2, 3, 4]);
        assert_eq!(sample_indices(100, 4), vec![0, 25, 50, 75]);
        assert!(sample_indices(3, 0).is_empty());
    }

    #[tokio::test]
    async fn sample_and_full_restore_tests_pass_and_clean_up() {
        let e = env(true);
        let p = crate::engine::pipeline::BackupPipeline::new(e.cfg.clone()).unwrap();
        assert!(p.run_all("daily").await.iter().all(|r| r.success));
        let storage = p.storage();
        let r = run_and_record(&e.cfg, &storage, &RestoreTestOptions::default(), "manual").await;
        assert!(r.ok, "{r:?}");
        assert_eq!(r.mode, "sample");
        assert_eq!(r.files_checked, 20);
        assert_eq!(r.snapshots[0].checksum, "match");
        assert_eq!(r.snapshots[0].files_total, 30);
        let full = RestoreTestOptions {
            mode: Some("full".into()),
            ..Default::default()
        };
        let r = run(&e.cfg, &storage, &full, "manual").await;
        assert!(r.ok, "{r:?}");
        assert_eq!(r.files_checked, 30);
        // La carpeta temporal queda vacía.
        assert_eq!(std::fs::read_dir(e.root.join("tmp")).unwrap().count(), 0);
        let s = GuardState::load(&e.cfg.guard.state_file()).unwrap();
        assert!(s.last_restore_test.unwrap().ok);
        assert!(!s.findings.contains_key("restore_test_failed"));
    }

    #[tokio::test]
    async fn tampered_copy_fails_and_raises_finding() {
        let e = env(false);
        let p = crate::engine::pipeline::BackupPipeline::new(e.cfg.clone()).unwrap();
        let reports = p.run_all("daily").await;
        let path = format!("config/daily/{}", reports[0].file_name);
        // Alguien sustituye la copia por otra válida pero distinta.
        let other = zstd::encode_all(&b"not the same tar"[..], 3).unwrap();
        std::fs::write(e.root.join("store").join(&path), other).unwrap();
        let r = run_and_record(
            &e.cfg,
            &p.storage(),
            &RestoreTestOptions::default(),
            "scheduled",
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.snapshots[0].checksum, "mismatch");
        let s = GuardState::load(&e.cfg.guard.state_file()).unwrap();
        assert!(s.findings["restore_test_failed"].resolved_at.is_none());
    }

    #[tokio::test]
    async fn wrong_key_and_missing_space_are_reported() {
        let e = env(true);
        let p = crate::engine::pipeline::BackupPipeline::new(e.cfg.clone()).unwrap();
        p.run_all("daily").await;
        let mut wrong = e.cfg.clone();
        wrong.crypto.passphrase = Some("other".into());
        let r = run(
            &wrong,
            &p.storage(),
            &RestoreTestOptions::default(),
            "manual",
        )
        .await;
        assert!(!r.ok);
        assert!(r.errors[0].contains("decryption failed"), "{:?}", r.errors);
        // Sin statvfs (Windows) no se sabe el espacio libre y la prueba sigue con un aviso.
        if cfg!(unix) {
            let mut full_disk = e.cfg.clone();
            full_disk.guard.restore_test_min_free_bytes = u64::MAX / 2;
            let r = run(
                &full_disk,
                &p.storage(),
                &RestoreTestOptions::default(),
                "manual",
            )
            .await;
            assert!(!r.ok);
            assert!(
                r.errors[0].contains("not enough free space"),
                "{:?}",
                r.errors
            );
            assert!(r.snapshots.is_empty());
        }
    }

    #[test]
    fn sql_dump_is_written_checked_and_removed() {
        let root = std::env::temp_dir().join(format!("tv-dump-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let space = Space {
            root: root.clone(),
            reserve: 0,
        };
        let dump = b"--\n-- PostgreSQL database dump\n--\nCREATE TABLE t();\n--\n-- PostgreSQL database dump complete\n--\n";
        let z = zstd::encode_all(&dump[..], 3).unwrap();
        let out = verify_payload(
            &Config::default(),
            "db_x_daily_1.sql.zst",
            &z,
            &root,
            Some(5),
            &space,
        )
        .unwrap();
        assert_eq!(out.4, Some(true));
        let cut = zstd::encode_all(&dump[..40], 3).unwrap();
        assert!(verify_payload(
            &Config::default(),
            "db_x_daily_1.sql.zst",
            &cut,
            &root,
            Some(5),
            &space
        )
        .is_err());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
