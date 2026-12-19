use sb_agent_core::config::{default_config_path, load, ConfigError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const AGENT_NAME: &str = "titanvault";
pub const BIN_NAME: &str = "titanvault";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_agent_name")]
    pub agent_name: String,
    #[serde(default = "default_mode")]
    pub mode: String, // "standalone" or "securyblack"
    #[serde(default)]
    pub cloud: CloudConfig,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub crypto: CryptoConfig,
    #[serde(default)]
    pub retention: RetentionConfig,
    #[serde(default)]
    pub sources: SourcesConfig,
    #[serde(default)]
    pub targets: TargetsConfig,
    #[serde(default)]
    pub guard: GuardConfig,
}

/// Copias inmutables, restauración probada y aviso si las copias desaparecen.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardConfig {
    /// Restauración de prueba periódica (por defecto, una vez al mes).
    #[serde(default = "default_true")]
    pub restore_test_enabled: bool,
    #[serde(default = "default_restore_test_cron")]
    pub restore_test_cron: String,
    /// `sample` (por defecto): el volcado de BD entero y una muestra de ficheros de cada
    /// archivo; `full`: todos los ficheros.
    #[serde(default = "default_restore_test_mode")]
    pub restore_test_mode: String,
    #[serde(default = "default_restore_test_sample_files")]
    pub restore_test_sample_files: usize,
    /// Las copias más grandes que esto (comprimidas) no se prueban: se descargan en memoria.
    #[serde(default = "default_restore_test_max_snapshot_bytes")]
    pub restore_test_max_snapshot_bytes: u64,
    /// Espacio que la prueba deja siempre libre en el disco de la carpeta temporal.
    #[serde(default = "default_restore_test_min_free_bytes")]
    pub restore_test_min_free_bytes: u64,
    /// Carpeta temporal de la prueba (se crea y se borra en cada pasada).
    #[serde(default)]
    pub restore_test_dir: Option<PathBuf>,
    /// Revisión del inventario de copias (desaparecidas, cambiadas, que no se hicieron).
    #[serde(default = "default_true")]
    pub check_enabled: bool,
    #[serde(default = "default_check_cron")]
    pub check_cron: String,
    /// Mandar los hallazgos a SecuryBlack por el Nexus local.
    #[serde(default = "default_true")]
    pub report_findings: bool,
    #[serde(default = "default_nexus_endpoint")]
    pub nexus_endpoint: String,
    /// Estado de la vigilancia (inventario, hallazgos, última prueba).
    #[serde(default)]
    pub state_path: Option<PathBuf>,
}

fn default_restore_test_cron() -> String {
    "30 4 15 * *".into()
}
fn default_restore_test_mode() -> String {
    "sample".into()
}
fn default_restore_test_sample_files() -> usize {
    20
}
fn default_restore_test_max_snapshot_bytes() -> u64 {
    1 << 30
}
fn default_restore_test_min_free_bytes() -> u64 {
    1 << 30
}
fn default_check_cron() -> String {
    "40 */6 * * *".into()
}
fn default_nexus_endpoint() -> String {
    "http://127.0.0.1:4317".into()
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            restore_test_enabled: true,
            restore_test_cron: default_restore_test_cron(),
            restore_test_mode: default_restore_test_mode(),
            restore_test_sample_files: default_restore_test_sample_files(),
            restore_test_max_snapshot_bytes: default_restore_test_max_snapshot_bytes(),
            restore_test_min_free_bytes: default_restore_test_min_free_bytes(),
            restore_test_dir: None,
            check_enabled: true,
            check_cron: default_check_cron(),
            report_findings: true,
            nexus_endpoint: default_nexus_endpoint(),
            state_path: None,
        }
    }
}

impl GuardConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        crate::engine::scheduler::CronExpression::parse(&self.restore_test_cron)
            .map_err(|e| anyhow::anyhow!("Invalid restore_test_cron: {e}"))?;
        crate::engine::scheduler::CronExpression::parse(&self.check_cron)
            .map_err(|e| anyhow::anyhow!("Invalid check_cron: {e}"))?;
        if !["sample", "full"].contains(&self.restore_test_mode.as_str()) {
            anyhow::bail!("restore_test_mode must be 'sample' or 'full'");
        }
        Ok(())
    }

    pub fn state_file(&self) -> PathBuf {
        if let Some(p) = &self.state_path {
            return p.clone();
        }
        if cfg!(test) {
            // Las pruebas nunca escriben en /var/lib.
            return std::env::temp_dir()
                .join(format!("titanvault-test-guard-{}.json", std::process::id()));
        }
        crate::guard::data_dir().join("guard_state.json")
    }
}

/// Bloqueo de retención (S3 Object Lock) que el agente pone a cada copia que sube.
/// Necesita un bucket creado con Object Lock; el agente nunca cambia el bucket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObjectLockConfig {
    /// `governance` (se puede saltar con un permiso especial) o `compliance` (nadie puede
    /// borrarla antes de tiempo, ni la cuenta raíz).
    #[serde(default = "default_lock_mode")]
    pub mode: String,
    pub retain_days: u32,
}

fn default_lock_mode() -> String {
    "governance".into()
}

impl ObjectLockConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !["governance", "compliance"].contains(&self.mode.as_str()) {
            anyhow::bail!("object_lock.mode must be 'governance' or 'compliance'");
        }
        if self.retain_days == 0 || self.retain_days > 3650 {
            anyhow::bail!("object_lock.retain_days must be between 1 and 3650");
        }
        Ok(())
    }
}

fn default_version() -> String {
    VERSION.to_string()
}

fn default_agent_name() -> String {
    AGENT_NAME.to_string()
}

fn default_mode() -> String {
    "standalone".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CloudConfig {
    pub endpoint: Option<String>,
    pub token: Option<String>,
    #[serde(default)]
    pub heartbeat_url: Option<String>,
    #[serde(default)]
    pub heartbeat_urls: BTreeMap<String, String>,
}

impl CloudConfig {
    pub fn heartbeat_for_level(&self, level: &str) -> Option<&str> {
        self.heartbeat_urls
            .get(level)
            .map(String::as_str)
            .or(self.heartbeat_url.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_cron")]
    pub cron: String, // e.g. "0 2 * * *" (daily at 02:00)
    #[serde(default = "default_hourly_cron")]
    pub hourly_cron: String, // e.g. "0 * * * *"
    #[serde(default = "default_weekly_cron")]
    pub weekly_cron: String,
    #[serde(default = "default_monthly_cron")]
    pub monthly_cron: String,
    #[serde(default = "default_yearly_cron")]
    pub yearly_cron: String,
}

fn default_weekly_cron() -> String {
    "0 3 * * 0".into()
}
fn default_monthly_cron() -> String {
    "0 4 1 * *".into()
}
fn default_yearly_cron() -> String {
    "0 5 1 1 *".into()
}

impl ScheduleConfig {
    pub fn levels(&self) -> [(&str, &str); 5] {
        [
            ("hourly", &self.hourly_cron),
            ("daily", &self.cron),
            ("weekly", &self.weekly_cron),
            ("monthly", &self.monthly_cron),
            ("yearly", &self.yearly_cron),
        ]
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for (level, expression) in self.levels() {
            crate::engine::scheduler::CronExpression::parse(expression)
                .map_err(|e| anyhow::anyhow!("Invalid {level} cron: {e}"))?;
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

fn default_cron() -> String {
    "0 2 * * *".to_string()
}

fn default_hourly_cron() -> String {
    "0 * * * *".to_string()
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cron: default_cron(),
            hourly_cron: default_hourly_cron(),
            weekly_cron: default_weekly_cron(),
            monthly_cron: default_monthly_cron(),
            yearly_cron: default_yearly_cron(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CryptoConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_algo")]
    pub algorithm: String, // "chacha20-poly1305"
    pub passphrase: Option<String>,
    pub key_file: Option<PathBuf>,
}

fn default_algo() -> String {
    "chacha20-poly1305".to_string()
}

impl Default for CryptoConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            algorithm: default_algo(),
            passphrase: None,
            key_file: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionConfig {
    #[serde(default = "default_keep_hourly")]
    pub keep_hourly: usize,
    #[serde(default = "default_keep_daily")]
    pub keep_daily: usize,
    #[serde(default = "default_keep_weekly")]
    pub keep_weekly: usize,
    #[serde(default = "default_keep_monthly")]
    pub keep_monthly: usize,
    #[serde(default = "default_keep_yearly")]
    pub keep_yearly: usize,
}

fn default_keep_hourly() -> usize {
    24
}
fn default_keep_daily() -> usize {
    7
}
fn default_keep_weekly() -> usize {
    4
}
fn default_keep_monthly() -> usize {
    12
}
fn default_keep_yearly() -> usize {
    3
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            keep_hourly: default_keep_hourly(),
            keep_daily: default_keep_daily(),
            keep_weekly: default_keep_weekly(),
            keep_monthly: default_keep_monthly(),
            keep_yearly: default_keep_yearly(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourcesConfig {
    #[serde(default)]
    pub databases: Vec<DatabaseSource>,
    #[serde(default)]
    pub filesystems: Vec<FilesystemSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseSource {
    pub name: String,
    #[serde(default = "default_db_driver")]
    pub driver: String, // "postgres", "mysql", "sqlite", "mongodb"
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub container_name: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: String,
    pub user: Option<String>,
    pub password: Option<String>,
}

fn default_db_driver() -> String {
    "postgres".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilesystemSource {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub excludes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetsConfig {
    #[serde(default)]
    pub hetzner: Option<S3TargetConfig>,
    #[serde(default)]
    pub cloudflare_r2: Option<S3TargetConfig>,
    #[serde(default)]
    pub generic_s3: Option<S3TargetConfig>,
    #[serde(default)]
    pub google_drive: Option<GDriveTargetConfig>,
    #[serde(default)]
    pub local: Option<LocalTargetConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct S3TargetConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub endpoint: String,
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    /// Bloqueo de retención en cada copia subida (S3 Object Lock, también B2, Wasabi,
    /// MinIO o Hetzner con el bucket creado con bloqueo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_lock: Option<ObjectLockConfig>,
    /// La clave de este destino no puede borrar (solo subir): el agente no poda aquí y la
    /// retención la hace el proveedor (reglas de ciclo de vida) o una clave aparte.
    #[serde(default)]
    pub append_only: bool,
}

fn default_region() -> String {
    "auto".to_string()
}

fn default_prefix() -> String {
    "backups".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GDriveTargetConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub remote_path: String, // e.g. "backups/securyblack"
    pub service_account_path: Option<PathBuf>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTargetConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub path: PathBuf,
    /// Carpeta de solo añadir (`chattr +a`, NAS con instantáneas o SFTP con una clave sin
    /// permiso de borrado): el agente no poda aquí; la retención la hace otra máquina.
    #[serde(default)]
    pub append_only: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: default_version(),
            agent_name: default_agent_name(),
            mode: default_mode(),
            cloud: CloudConfig::default(),
            schedule: ScheduleConfig::default(),
            crypto: CryptoConfig::default(),
            retention: RetentionConfig::default(),
            sources: SourcesConfig::default(),
            targets: TargetsConfig::default(),
            guard: GuardConfig::default(),
        }
    }
}

impl Config {
    pub fn load_default() -> Result<Self, ConfigError> {
        let path = default_config_path(AGENT_NAME);
        load::<Self>(&path)
    }

    pub fn load_from<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        load::<Self>(path.as_ref())
    }

    pub fn save_to<P: AsRef<Path>>(&self, path: P) -> std::io::Result<()> {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let toml_str = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(p, toml_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_serialization() {
        let config = Config::default();
        let toml_str = toml::to_string_pretty(&config).expect("failed to serialize default config");
        assert!(toml_str.contains("titanvault"));
        assert!(toml_str.contains("standalone"));

        let deserialized: Config = toml::from_str(&toml_str).expect("failed to deserialize config");
        assert_eq!(deserialized.agent_name, "titanvault");
        assert_eq!(deserialized.retention.keep_daily, 7);
        assert_eq!(deserialized.retention.keep_hourly, 24);
    }
}
