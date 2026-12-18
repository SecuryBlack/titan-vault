# TitanVault

Open source Rust agent for encrypted backups of PostgreSQL and files to S3-compatible storage or a local folder. Restores are done from the CLI to a new destination; there is no automatic restore test yet, so a successful backup is not proof that it restores.

## Use with SecuryBlack

SecuryBlack is a hosted panel for server metrics, security findings and alerts. This repository contains the native agent; the hosted panel is a separate part of the product.

[Watch the 42-second product demo](https://securyblack.com/en?utm_source=github&utm_medium=referral&utm_campaign=agent_readme&utm_content=titan-vault#how-it-works) · [Open the hosted panel](https://app.securyblack.com) · [Installation documentation](https://securyblack.com/en/docs/installation)

Follow the agent-specific installation and configuration instructions below. Use the hosted panel to obtain connection settings for your server.

[![Official Site](https://img.shields.io/badge/Website-titanvault.dev-06B6D4?style=flat-square)](https://titanvault.dev)
[![Ecosystem](https://img.shields.io/badge/Ecosystem-SecuryBlack-33E1BF?style=flat-square)](https://securyblack.com)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.80+-orange.svg?style=flat-square&logo=rust)](https://www.rust-lang.org)

> **Part of the SecuryBlack ecosystem:**
> [OxiPulse (Metrics)](https://github.com/securyblack/oxi-pulse) · [FerroSentry (Security)](https://github.com/securyblack/ferro-sentry) · [CupraFlow (Networking/HA development)](https://github.com/securyblack/cupra-flow) · [CromoForge (Docker/PostgreSQL)](https://github.com/securyblack/cromo-forge) · **TitanVault (Backups)** · [SecuryBlack Cloud](https://securyblack.com)

---

## 🛡️ Philosophy & Key Features

- **No temporary files on disk:** the dump is compressed, encrypted and uploaded from memory. The whole dump is held in RAM, so memory use grows with the size of the database; bounded-memory streaming is on the roadmap.
- **Compression:** Zstandard (`zstd`).
- **Client-side encryption:** `ChaCha20-Poly1305` before data leaves the server (optional).
- **Storage targets (Apache OpenDAL):** Cloudflare R2, Hetzner Object Storage, any S3-compatible service (AWS S3, MinIO…) and a local folder. Google Drive is not supported natively.
- **Sources:** PostgreSQL (via `pg_dump`, also inside a Docker container) and filesystem paths with excludes.
- **Schedule and retention:** five cron levels (hourly, daily, weekly, monthly, yearly) in the host's local time, with per-source GFS pruning.
- **Restore from the CLI:** `titanvault restore` recovers files or exports SQL to a new path and never overwrites an existing destination. It does not import into your live database.
- **Terminal UI:** configure sources and targets, test them and browse snapshots without the cloud.
- **SecuryBlack Cloud:** registration via `sb-agent-core`, commands through the `nexus-agent` tunnel, and backup status in the panel.

---

## 📦 Quickstart & Installation

### Linux — One-line Install
```bash
curl -fsSL https://install.titanvault.dev | sudo bash
```

### Windows — PowerShell (Administrator)
```powershell
irm https://install.titanvault.dev | iex
```

---

## 🚀 CLI & TUI Usage

```bash
# Launch interactive terminal UI (Standalone)
titanvault tui

# Check status and version
titanvault --version
titanvault status

# Live status monitor (sb-agent-core top)
titanvault top

# Test connectivity to configured storage targets
titanvault test

# Trigger an immediate on-demand backup
titanvault backup daily

# List snapshots in a target and restore one to a new path
titanvault snapshots --target cloudflare_r2
titanvault restore --target cloudflare_r2 --snapshot <PATH> --destination /tmp/restore.sql

# Restore test: restore the latest copies into a temp dir, verify them and delete them
titanvault restore-test               # sample mode (full SQL dump + 20 files per archive)
titanvault restore-test --mode full --target hetzner

# Check immutability and the snapshot inventory (deleted, changed or missed copies)
titanvault guard
```

---

## ⚙️ Configuration (`/etc/titanvault/config.toml`)

```toml
version = "0.1.0"
agent_name = "titanvault"
mode = "standalone"

[schedule]
enabled = true
cron = "0 2 * * *" # Daily at 02:00 UTC
hourly_cron = "0 * * * *"

[retention]
keep_hourly = 24
keep_daily = 7
keep_weekly = 4
keep_monthly = 12
keep_yearly = 3

[crypto]
enabled = true
algorithm = "chacha20-poly1305"
passphrase = "your-secure-symmetric-passphrase"

# Backup Sources
[[sources.databases]]
name = "production-postgres"
driver = "postgres"
enabled = true
container_name = "postgres"
database = "securyblack"
user = "postgres"

[[sources.filesystems]]
name = "app-configs"
enabled = true
paths = ["/opt/stack"]
excludes = ["**/data/**", "**/backups/**", "**/*.sock"]

# Remote Targets (Apache OpenDAL)
[targets.hetzner]
enabled = true
endpoint = "https://nbg1.your-objectstorage.com"
bucket = "de-nur-sb-bkp-01"
region = "nbg1"
access_key = "YOUR_ACCESS_KEY"
secret_key = "YOUR_SECRET_KEY"
prefix = "backups/securyblack"
# Lock every uploaded copy (S3 Object Lock: AWS, MinIO, Backblaze B2, Wasabi, Hetzner).
# The bucket must have been created with Object Lock; TitanVault never changes bucket settings.
object_lock = { mode = "governance", retain_days = 30 }   # or "compliance"
# append_only = true   # this key cannot delete: pruning is done outside the agent

[targets.cloudflare_r2]
enabled = true
endpoint = "https://<account_id>.r2.cloudflarestorage.com"
bucket = "prod-backups"
access_key = "YOUR_R2_ACCESS_KEY"
secret_key = "YOUR_R2_SECRET_KEY"
prefix = "backups"

# Backup guard: immutability posture, restore tests and missing-copy alerts
[guard]
restore_test_enabled = true
restore_test_cron = "30 4 15 * *"   # monthly
restore_test_mode = "sample"         # or "full"
restore_test_sample_files = 20
restore_test_max_snapshot_bytes = 1073741824   # larger copies are skipped (downloaded in memory)
restore_test_min_free_bytes = 1073741824       # always leave this much disk free
check_enabled = true
check_cron = "40 */6 * * *"
report_findings = true               # send findings to SecuryBlack through the local Nexus
```

### Backup guard

- **Immutability.** With `object_lock`, each uploaded copy gets a retention lock until
  `now + retain_days`. Pruning a locked copy only hides it (delete marker) until the lock
  expires; add a lifecycle rule for non-current versions. `append_only = true` (S3 key
  without delete permission, or a local folder with `chattr +a`) makes the agent skip
  pruning on that target. The check reports a posture per target (`immutable`,
  `append_only`, `mutable` or `unknown`) by reading the bucket's Object Lock and
  versioning settings and the lock on the latest copy, or with a delete probe on its own
  `.titanvault_immutability_probe` file. It never changes bucket settings.
- **Restore test.** Monthly by default and on demand. Downloads the latest copy of each
  source from one target (the one tested least recently), compares its sha256 with the
  one recorded at upload, decrypts and decompresses it, writes the SQL dump (checking the
  `pg_dump` header and end marker) and a sample of files (all in `full` mode) to a temp
  dir under `/var/lib/titanvault/restore-tests`, reads them back, and deletes them. It
  refuses to run without enough free disk.
- **Alerts.** Copies that disappear or change without the agent pruning them, scheduled
  backups that left no copy, retention or lock settings lowered, and targets that stop
  being immutable. They go to SecuryBlack as findings (module `backup_guard`) and show in
  `titanvault guard` and the `guard_status` command. State lives in
  `/var/lib/titanvault/guard_state.json`.

---

## 🏗️ Architecture & Modules

```
titan-vault/
├── Cargo.toml               # Dependencies: sb-agent-core, opendal, zstd, chacha20poly1305, ratatui
├── TODO.md                  # Development checklist
├── src/
│   ├── main.rs              # Entry point, CLI (sb-agent-core) and daemon service wrapper
│   ├── config.rs            # Strongly-typed configuration (sb-agent-core::config)
│   ├── commands.rs          # Command socket handlers (backup_now, prune, test)
│   ├── storage/             # Multi-cloud drivers (Apache OpenDAL S3/Fs)
│   │   └── mod.rs           # StorageManager, upload_all, list_snapshots, test_connection
│   ├── engine/              # Backup pipeline
│   │   ├── pipeline.rs      # Source -> zstd -> ChaCha20 -> upload (in memory)
│   │   ├── crypto.rs        # Zero-Knowledge encryption (ChaCha20-Poly1305)
│   │   ├── retention.rs     # GFS lifecycle retention engine (Grandfather-Father-Son)
│   │   ├── scheduler.rs     # Autonomous Tokio scheduler (local cron)
│   │   ├── restore.rs       # CLI restore to a new destination
│   │   └── dumper/          # Dumpers (PostgreSQL, filesystem)
│   └── tui/                 # Terminal User Interface (Ratatui + Crossterm)
│       ├── mod.rs           # Event loop and raw mode handling
│       ├── app.rs           # State machine and form models
│       └── ui.rs            # Tabs, forms, tables, and progress modal
└── scripts/
    ├── install.sh           # Linux installer (sb-agent-core install-lib)
    └── install.ps1          # Windows PowerShell installer
```

---

## 🌐 SecuryBlack Open Source Ecosystem

TitanVault is a specialized storage and disaster recovery agent within the SecuryBlack modular suite:

| Agent | Core Focus | Official Website | Repository |
| :--- | :--- | :--- | :--- |
| **OxiPulse** | Server telemetry and OTLP metrics | [oxipulse.dev](https://oxipulse.dev) | [securyblack/oxi-pulse](https://github.com/securyblack/oxi-pulse) |
| **FerroSentry** | Security audits, firewall and fail2ban/CrowdSec management | [ferrosentry.dev](https://ferrosentry.dev) | [securyblack/ferro-sentry](https://github.com/securyblack/ferro-sentry) |
| **CupraFlow** | Networking/HA development (not operationally verified) | [cupraflow.dev](https://cupraflow.dev) | [securyblack/cupra-flow](https://github.com/securyblack/cupra-flow) |
| **CromoForge** | Docker containers, logs & PostgreSQL management | [cromoforge.dev](https://cromoforge.dev) | [securyblack/cromo-forge](https://github.com/securyblack/cromo-forge) |
| **TitanVault** | Encrypted backups to S3-compatible storage, CLI restore | [titanvault.dev](https://titanvault.dev) | [securyblack/titan-vault](https://github.com/securyblack/titan-vault) |

All agents can be centrally managed with unified observability by connecting them to [SecuryBlack Cloud](https://securyblack.com).

---

## License

TitanVault is licensed under the [Apache License, Version 2.0](LICENSE).
