//! Manda los hallazgos al Nexus local como hace Ferro Sentry:
//! `securyblack.tunnel.v1.SecurityService/SendEvent` en `127.0.0.1:4317`. edge-gateway los
//! guarda en `agent_security_findings`. Es una llamada gRPC unaria con un solo campo de
//! texto, así que se codifica a mano sobre HTTP/2 (sin tonic ni prost).
use super::{Finding, GuardState, MODULE};
use crate::config::Config;
use anyhow::{anyhow, Result};
use chrono::Utc;

fn varint(mut n: usize, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push((n as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// `SecurityEventRequest { string event_json = 1; }` con el marco gRPC (sin compresión).
pub fn encode_request(event_json: &str) -> Vec<u8> {
    let mut msg = vec![0x0a];
    varint(event_json.len(), &mut msg);
    msg.extend_from_slice(event_json.as_bytes());
    let mut frame = Vec::with_capacity(msg.len() + 5);
    frame.push(0);
    frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    frame.extend_from_slice(&msg);
    frame
}

/// `SecurityEventResponse { bool success = 1; }`.
pub fn decode_success(body: &[u8]) -> bool {
    if body.len() < 5 {
        return false;
    }
    let msg = &body[5..];
    msg.windows(2).any(|w| w == [0x08, 0x01])
}

pub fn event_json(f: &Finding, host: &str) -> serde_json::Value {
    let resolved = f.resolved_at.is_some();
    let mut details = f.details.clone();
    if let Some(obj) = details.as_object_mut() {
        obj.insert("title".into(), f.title.clone().into());
        obj.insert(
            "first_detected_at".into(),
            serde_json::to_value(f.first_detected_at).unwrap_or_default(),
        );
    }
    serde_json::json!({
        "event_type": if resolved { "resolved" } else { "finding" },
        "category": "backup",
        "severity": if resolved { "info" } else { f.severity.as_str() },
        "timestamp": Utc::now(),
        "host": host,
        "agent": "titanvault",
        "module": MODULE,
        "details": if resolved { serde_json::json!({}) } else { details },
        "rule_triggered": f.rule,
    })
}

async fn send(endpoint: &str, event: &serde_json::Value) -> Result<()> {
    let client = reqwest::Client::builder()
        .http2_prior_knowledge()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let url = format!(
        "{}/securyblack.tunnel.v1.SecurityService/SendEvent",
        endpoint.trim_end_matches('/')
    );
    let resp = client
        .post(url)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(encode_request(&event.to_string()))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(anyhow!("nexus HTTP {}", resp.status()));
    }
    if let Some(code) = resp.headers().get("grpc-status") {
        if code != "0" {
            return Err(anyhow!("nexus grpc-status {:?}", code));
        }
    }
    let body = resp.bytes().await?;
    if !decode_success(&body) {
        return Err(anyhow!("nexus did not accept the event"));
    }
    Ok(())
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_default()
}

/// Manda lo pendiente; lo que falla se reintenta en la siguiente pasada.
pub async fn flush(cfg: &Config) -> Result<usize> {
    if !cfg.guard.report_findings {
        return Ok(0);
    }
    let path = cfg.guard.state_file();
    let pending: Vec<Finding> = GuardState::load(&path)?
        .findings
        .values()
        .filter(|f| !f.reported)
        .cloned()
        .collect();
    let host = hostname();
    let mut sent = Vec::new();
    for f in pending {
        match send(&cfg.guard.nexus_endpoint, &event_json(&f, &host)).await {
            Ok(()) => sent.push((f.rule.clone(), f.resolved_at, f.details.clone())),
            Err(e) => {
                tracing::debug!("guard: nexus unavailable ({e:#}); will retry");
                break;
            }
        }
    }
    let n = sent.len();
    if n > 0 {
        GuardState::update(&path, |s| {
            for (rule, resolved, details) in sent {
                if let Some(f) = s.findings.get_mut(&rule) {
                    // Solo si no ha cambiado mientras se mandaba.
                    if f.resolved_at == resolved && f.details == details {
                        f.reported = true;
                    }
                }
            }
        })?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_frame_layout() {
        let json = "x".repeat(200);
        let frame = encode_request(&json);
        assert_eq!(frame[0], 0);
        let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
        assert_eq!(len, frame.len() - 5);
        assert_eq!(&frame[5..8], &[0x0a, 0xc8, 0x01]);
        assert!(decode_success(&[0, 0, 0, 0, 2, 0x08, 0x01]));
        assert!(!decode_success(&[0, 0, 0, 0, 0]));
    }

    #[test]
    fn resolved_events_have_empty_details() {
        let now = Utc::now();
        let mut f = Finding {
            rule: "backup_missed:db:daily".into(),
            severity: "high".into(),
            title: "t".into(),
            details: serde_json::json!({"a": 1}),
            first_detected_at: now,
            last_detected_at: now,
            sticky: false,
            resolved_at: None,
            reported: false,
        };
        let e = event_json(&f, "h");
        assert_eq!(e["event_type"], "finding");
        assert_eq!(e["module"], MODULE);
        assert_eq!(e["details"]["title"], "t");
        f.resolved_at = Some(now);
        let e = event_json(&f, "h");
        assert_eq!(e["event_type"], "resolved");
        assert_eq!(e["details"], serde_json::json!({}));
    }

    #[tokio::test]
    async fn unreachable_nexus_keeps_findings_pending() {
        let dir = std::env::temp_dir().join(format!("tv-nexus-{}", uuid::Uuid::new_v4()));
        let mut cfg = Config::default();
        cfg.guard.state_path = Some(dir.join("s.json"));
        cfg.guard.nexus_endpoint = "http://127.0.0.1:9".into();
        GuardState::update(&cfg.guard.state_file(), |s| {
            s.raise("r", "high", "t", serde_json::json!({}), false, Utc::now())
        })
        .unwrap();
        assert_eq!(flush(&cfg).await.unwrap(), 0);
        let s = GuardState::load(&cfg.guard.state_file()).unwrap();
        assert!(!s.findings["r"].reported);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    /// Contra un servidor gRPC de verdad: `TV_TEST_NEXUS=http://127.0.0.1:14317 cargo test -- --ignored nexus_live`.
    #[tokio::test]
    #[ignore]
    async fn nexus_live_flush_marks_reported() {
        let Ok(endpoint) = std::env::var("TV_TEST_NEXUS") else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("tv-nexus-live-{}", uuid::Uuid::new_v4()));
        let mut cfg = Config::default();
        cfg.guard.state_path = Some(dir.join("s.json"));
        cfg.guard.nexus_endpoint = endpoint;
        GuardState::update(&cfg.guard.state_file(), |s| {
            s.raise(
                "backup_missed:database:app:daily",
                "high",
                "t",
                serde_json::json!({"x": 1}),
                false,
                Utc::now(),
            );
            s.raise(
                "restore_test_failed",
                "high",
                "t",
                serde_json::json!({}),
                false,
                Utc::now(),
            );
            s.resolve("restore_test_failed", Utc::now());
        })
        .unwrap();
        assert_eq!(flush(&cfg).await.unwrap(), 2);
        let s = GuardState::load(&cfg.guard.state_file()).unwrap();
        assert!(s.findings.values().all(|f| f.reported));
        assert_eq!(flush(&cfg).await.unwrap(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
