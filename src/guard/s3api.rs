//! Las pocas llamadas S3 que OpenDAL no ofrece: leer la configuración de Object Lock y de
//! versionado del bucket (solo lectura) y poner o leer la retención de un objeto. Firma
//! SigV4 propia (HMAC-SHA256 con `sha2`), con rutas de tipo `endpoint/bucket/clave` como
//! el operador S3 de OpenDAL que usa el agente.
use crate::config::S3TargetConfig;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(data)
        .finalize();
    Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Codificación URI de SigV4: todo menos `A-Za-z0-9-._~` (y `/` en rutas).
fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Petición firmada lista para mandar.
#[derive(Debug)]
pub struct SignedRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Firma SigV4 (servicio `s3`). `query` ya ordenada, como pares sin codificar.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &str,
    endpoint: &str,
    path: &str,
    query: &[(&str, &str)],
    extra_headers: &[(&str, String)],
    body: &[u8],
    region: &str,
    access_key: &str,
    secret_key: &str,
    now: DateTime<Utc>,
) -> Result<SignedRequest> {
    let base = reqwest::Url::parse(endpoint).context("invalid S3 endpoint")?;
    let host = match (base.host_str(), base.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => return Err(anyhow!("S3 endpoint without host")),
    };
    let base_path = base.path().trim_end_matches('/');
    let canonical_uri = format!("{}{}", uri_encode(base_path, true), uri_encode(path, true));
    let mut q: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
        .collect();
    q.sort();
    let canonical_query = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let payload_hash = if body.is_empty() {
        EMPTY_SHA256.to_string()
    } else {
        hex(&Sha256::digest(body))
    };
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), host),
        ("x-amz-content-sha256".into(), payload_hash.clone()),
        ("x-amz-date".into(), amz_date.clone()),
    ];
    for (k, v) in extra_headers {
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    headers.sort();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope},SignedHeaders={signed_headers},Signature={signature}"
    );
    let origin = format!(
        "{}://{}",
        base.scheme(),
        headers.iter().find(|(k, _)| k == "host").unwrap().1
    );
    let url = if canonical_query.is_empty() {
        format!("{origin}{canonical_uri}")
    } else {
        format!("{origin}{canonical_uri}?{canonical_query}")
    };
    headers.retain(|(k, _)| k != "host");
    headers.push(("authorization".into(), authorization));
    Ok(SignedRequest {
        method: method.into(),
        url,
        headers,
        body: body.to_vec(),
    })
}

pub struct S3Response {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub body: String,
}

pub struct S3Api<'a> {
    cfg: &'a S3TargetConfig,
    client: reqwest::Client,
}

/// Configuración de Object Lock del bucket tal como la devuelve el proveedor.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BucketLock {
    pub enabled: bool,
    pub default_mode: Option<String>,
    pub default_days: Option<u32>,
    pub default_years: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LockQuery {
    Configured(BucketLock),
    /// El bucket no se creó con Object Lock.
    NotEnabled,
    /// El proveedor no implementa esta llamada (p. ej. Cloudflare R2).
    Unsupported(String),
}

fn xml_tag<'b>(xml: &'b str, tag: &str) -> Option<&'b str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim())
}

impl<'a> S3Api<'a> {
    pub fn new(cfg: &'a S3TargetConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { cfg, client })
    }

    fn object_path(&self, key: &str) -> String {
        format!("/{}/{}", self.cfg.bucket, key.trim_start_matches('/'))
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        extra: &[(&str, String)],
        body: &[u8],
    ) -> Result<S3Response> {
        let req = sign(
            method,
            &self.cfg.endpoint,
            path,
            query,
            extra,
            body,
            &self.cfg.region,
            &self.cfg.access_key,
            &self.cfg.secret_key,
            Utc::now(),
        )?;
        let method = reqwest::Method::from_bytes(req.method.as_bytes())?;
        let mut builder = self.client.request(method, &req.url);
        for (k, v) in &req.headers {
            builder = builder.header(k, v);
        }
        let resp = builder.body(req.body).send().await?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let mut body = resp.text().await.unwrap_or_default();
        body.truncate(16 * 1024);
        Ok(S3Response {
            status,
            headers,
            body,
        })
    }

    fn error_code(body: &str) -> String {
        xml_tag(body, "Code").unwrap_or("").to_string()
    }

    /// `GET /bucket?object-lock`. Solo lectura: nunca se cambia la configuración del bucket.
    pub async fn bucket_lock(&self) -> Result<LockQuery> {
        let path = format!("/{}", self.cfg.bucket);
        let resp = self
            .send("GET", &path, &[("object-lock", "")], &[], &[])
            .await?;
        let code = Self::error_code(&resp.body);
        match resp.status {
            200 => Ok(LockQuery::Configured(parse_bucket_lock(&resp.body))),
            404 if code == "ObjectLockConfigurationNotFoundError" || code.is_empty() => {
                Ok(LockQuery::NotEnabled)
            }
            400 if code.contains("ObjectLock") || code == "InvalidRequest" => {
                Ok(LockQuery::NotEnabled)
            }
            501 => Ok(LockQuery::Unsupported(code)),
            _ if code == "NotImplemented" || code == "InvalidArgument" => {
                Ok(LockQuery::Unsupported(code))
            }
            s => Err(anyhow!("object-lock query failed: HTTP {s} {code}")),
        }
    }

    /// `GET /bucket?versioning` → `Enabled`, `Suspended` o `None` si nunca se activó.
    pub async fn bucket_versioning(&self) -> Result<Option<String>> {
        let path = format!("/{}", self.cfg.bucket);
        let resp = self
            .send("GET", &path, &[("versioning", "")], &[], &[])
            .await?;
        if resp.status != 200 {
            return Err(anyhow!(
                "versioning query failed: HTTP {} {}",
                resp.status,
                Self::error_code(&resp.body)
            ));
        }
        Ok(xml_tag(&resp.body, "Status").map(str::to_string))
    }

    /// Modo y fecha de retención de la versión actual de un objeto (`HEAD`).
    pub async fn object_lock(&self, key: &str) -> Result<(Option<String>, Option<DateTime<Utc>>)> {
        let resp = self
            .send("HEAD", &self.object_path(key), &[], &[], &[])
            .await?;
        if resp.status != 200 {
            return Err(anyhow!("HEAD {key}: HTTP {}", resp.status));
        }
        let mode = resp
            .headers
            .get("x-amz-object-lock-mode")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase());
        let until = resp
            .headers
            .get("x-amz-object-lock-retain-until-date")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        Ok((mode, until))
    }

    /// `PUT /bucket/clave?retention`: bloquea la versión actual hasta `until`.
    pub async fn put_retention(&self, key: &str, mode: &str, until: DateTime<Utc>) -> Result<()> {
        let body = format!(
            "<Retention xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Mode>{}</Mode><RetainUntilDate>{}</RetainUntilDate></Retention>",
            mode.to_ascii_uppercase(),
            until.format("%Y-%m-%dT%H:%M:%S%.3fZ")
        );
        let md5 = base64::engine::general_purpose::STANDARD
            .encode(<md5::Md5 as md5::Digest>::digest(body.as_bytes()));
        let resp = self
            .send(
                "PUT",
                &self.object_path(key),
                &[("retention", "")],
                &[
                    ("content-md5", md5),
                    ("content-type", "application/xml".to_string()),
                ],
                body.as_bytes(),
            )
            .await?;
        if resp.status / 100 != 2 {
            return Err(anyhow!(
                "put retention failed: HTTP {} {}",
                resp.status,
                Self::error_code(&resp.body)
            ));
        }
        Ok(())
    }
}

pub fn parse_bucket_lock(xml: &str) -> BucketLock {
    BucketLock {
        enabled: xml_tag(xml, "ObjectLockEnabled").is_some_and(|v| v == "Enabled"),
        default_mode: xml_tag(xml, "Mode").map(|m| m.to_ascii_lowercase()),
        default_days: xml_tag(xml, "Days").and_then(|d| d.parse().ok()),
        default_years: xml_tag(xml, "Years").and_then(|d| d.parse().ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Ejemplo «GET Object» de la documentación de SigV4 de AWS.
    #[test]
    fn sigv4_matches_aws_reference_vector() {
        let req = sign(
            "GET",
            "https://examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            &[("range", "bytes=0-9".into())],
            b"",
            "us-east-1",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap(),
        )
        .unwrap();
        let auth = &req
            .headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        assert!(auth.ends_with(
            "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        ));
        assert!(auth.contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"));
        assert_eq!(req.url, "https://examplebucket.s3.amazonaws.com/test.txt");
    }

    #[test]
    fn query_subresources_and_keys_are_encoded() {
        let req = sign(
            "GET",
            "http://127.0.0.1:9000",
            "/bucket/db/daily/a b+c.sql.zst",
            &[("object-lock", "")],
            &[],
            b"",
            "auto",
            "k",
            "s",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(
            req.url,
            "http://127.0.0.1:9000/bucket/db/daily/a%20b%2Bc.sql.zst?object-lock="
        );
    }

    #[test]
    fn parses_lock_configuration() {
        let xml = "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule><DefaultRetention><Mode>COMPLIANCE</Mode><Days>30</Days></DefaultRetention></Rule></ObjectLockConfiguration>";
        let lock = parse_bucket_lock(xml);
        assert!(lock.enabled);
        assert_eq!(lock.default_mode.as_deref(), Some("compliance"));
        assert_eq!(lock.default_days, Some(30));
        let bare =
            parse_bucket_lock("<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled></ObjectLockConfiguration>");
        assert!(bare.enabled && bare.default_mode.is_none());
    }
}
