//! Cloudflare R2 client: the few S3 calls turaes needs, signed with SigV4.
//!
//! Every upload signs the real SHA-256 of its body, so R2 itself rejects bytes
//! that were corrupted on the way. Object keys are
//! `{prefix}/artifacts/sha256/{hex}` and `{prefix}/backups/{file}`.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use reqwest::{Method, Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use turaes_core::config::R2Config;
use turaes_core::{Error, Result};

/// R2 has a single region, spelled `auto`.
const REGION: &str = "auto";
/// Largest body one PUT may carry.
const MAX_PUT_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// A bucket (plus key prefix) turaes stores files in.
#[derive(Clone)]
pub struct R2 {
    http: reqwest::Client,
    endpoint: String,
    host: String,
    bucket: String,
    prefix: String,
    access_key_id: String,
    secret_access_key: String,
}

impl R2 {
    /// Client for the configured bucket, or `None` when R2 is not set up.
    pub fn from_config(cfg: &R2Config) -> Option<Self> {
        if !cfg.enabled() {
            return None;
        }
        let endpoint = cfg.endpoint.trim_end_matches('/').to_string();
        let host = endpoint
            .split_once("://")
            .map_or(endpoint.as_str(), |(_, h)| h)
            .to_string();
        Some(Self {
            http: client(),
            endpoint,
            host,
            bucket: cfg.bucket.clone(),
            prefix: cfg.prefix.trim_matches('/').to_string(),
            access_key_id: cfg.access_key_id.clone(),
            secret_access_key: cfg.secret_access_key.clone(),
        })
    }

    /// The same bucket for use in [`crate::quiet::run`]. Connections belong to
    /// the runtime that opened them, so it must not share this client's.
    pub fn detached(&self) -> Self {
        Self {
            http: client(),
            ..self.clone()
        }
    }

    /// Identifies this bucket and prefix in the database.
    pub fn location(&self) -> String {
        format!("{}/{}/{}", self.endpoint, self.bucket, self.prefix)
    }

    /// Key of an artifact, from its bare hex hash.
    pub fn artifact_key(hex: &str) -> String {
        format!("artifacts/sha256/{hex}")
    }

    fn full_key(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}/{key}", self.prefix)
        }
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        payload_sha256: &str,
        timeout: Duration,
    ) -> reqwest::RequestBuilder {
        let query = canonical_query(query);
        let date = Utc::now();
        let amz_date = date.format("%Y%m%dT%H%M%SZ").to_string();
        let auth = authorization(
            &self.access_key_id,
            &self.secret_access_key,
            REGION,
            date,
            method.as_str(),
            path,
            &query,
            &[
                ("host", &self.host),
                ("x-amz-content-sha256", payload_sha256),
                ("x-amz-date", &amz_date),
            ],
            payload_sha256,
        );
        let mut url = format!("{}{path}", self.endpoint);
        if !query.is_empty() {
            url = format!("{url}?{query}");
        }
        self.http
            .request(method, url)
            .timeout(timeout)
            .header("x-amz-content-sha256", payload_sha256)
            .header("x-amz-date", amz_date)
            .header("authorization", auth)
    }

    async fn object(&self, method: Method, key: &str, timeout: Duration) -> Result<Response> {
        let path = format!("/{}/{}", self.bucket, self.full_key(key));
        self.request(method, &path, &[], &sha256_hex(b""), timeout)
            .send()
            .await
            .map_err(transport_error)
    }

    /// Upload the file at `src`, whose content hashes to `sha256` (bare hex).
    pub async fn put_file(&self, key: &str, src: &Path, sha256: &str) -> Result<u64> {
        let r2 = self.detached();
        let (key, src, sha256) = (key.to_string(), src.to_path_buf(), sha256.to_string());
        crate::quiet::run(move || async move { r2.send_file(&key, &src, &sha256).await }).await
    }

    async fn send_file(&self, key: &str, src: &Path, sha256: &str) -> Result<u64> {
        let file = tokio::fs::File::open(src).await?;
        let size = file.metadata().await?.len();
        if size > MAX_PUT_BYTES {
            return Err(Error::Internal(format!(
                "{} is larger than the 5 GiB R2 accepts in one upload",
                src.display()
            )));
        }
        let path = format!("/{}/{}", self.bucket, self.full_key(key));
        let resp = self
            .request(Method::PUT, &path, &[], sha256, TRANSFER_TIMEOUT)
            .header("content-length", size)
            .body(reqwest::Body::from(file))
            .send()
            .await
            .map_err(transport_error)?;
        expect_success(resp).await?;
        Ok(size)
    }

    /// Start downloading an object; `None` when it does not exist.
    pub async fn get(&self, key: &str) -> Result<Option<Response>> {
        let resp = self.object(Method::GET, key, TRANSFER_TIMEOUT).await?;
        if resp.status() != StatusCode::NOT_FOUND {
            return expect_success(resp).await.map(Some);
        }
        // A missing bucket is also a 404, but that is a setup error.
        match error_code(resp).await.as_str() {
            "NoSuchKey" => Ok(None),
            code => Err(Error::Internal(format!("R2 answered 404 {code}"))),
        }
    }

    /// Size of a stored object; `None` when it does not exist.
    pub async fn size(&self, key: &str) -> Result<Option<u64>> {
        let resp = self.object(Method::HEAD, key, CALL_TIMEOUT).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = expect_success(resp).await?;
        // `Response::content_length` reports the empty HEAD body, not the header.
        Ok(resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok()))
    }

    /// Delete an object. Deleting a missing one succeeds.
    pub async fn delete(&self, key: &str) -> Result<()> {
        let resp = self.object(Method::DELETE, key, CALL_TIMEOUT).await?;
        expect_success(resp).await.map(|_| ())
    }

    /// Names of the objects directly under `dir` (such as `backups/`).
    pub async fn list(&self, dir: &str) -> Result<Vec<String>> {
        let prefix = self.full_key(dir);
        let mut names: Vec<String> = Vec::new();
        let mut after = String::new();
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", prefix.as_str())];
            if !after.is_empty() {
                query.push(("start-after", after.as_str()));
            }
            let path = format!("/{}", self.bucket);
            let resp = self
                .request(Method::GET, &path, &query, &sha256_hex(b""), CALL_TIMEOUT)
                .send()
                .await
                .map_err(transport_error)?;
            let body = expect_success(resp)
                .await?
                .text()
                .await
                .map_err(transport_error)?;
            let keys = xml_values(&body, "Key");
            names.extend(
                keys.iter()
                    .filter_map(|k| k.strip_prefix(&prefix))
                    .map(str::to_string),
            );
            let more = xml_values(&body, "IsTruncated")
                .first()
                .is_some_and(|v| *v == "true");
            match keys.last() {
                Some(last) if more => after = last.to_string(),
                _ => return Ok(names),
            }
        }
    }

    /// Prove the credentials can list, write and delete in the bucket.
    pub async fn check(&self) -> Result<()> {
        self.list("backups/").await?;
        let path = format!("/{}/{}", self.bucket, self.full_key(".turaes-check"));
        let body = b"ok";
        let resp = self
            .request(Method::PUT, &path, &[], &sha256_hex(body), CALL_TIMEOUT)
            .body(&body[..])
            .send()
            .await
            .map_err(transport_error)?;
        expect_success(resp).await?;
        self.delete(".turaes-check").await
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // A signed request must not follow a redirect to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// SHA-256 of a file as bare hex, without loading it into memory.
pub async fn hash_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

/// Write a download to `dest`, which appears only once it is complete.
pub async fn save(mut resp: Response, dest: &Path) -> Result<()> {
    let tmp = dest.with_extension("part");
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp).await?;
    while let Some(chunk) = resp.chunk().await.map_err(transport_error)? {
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    tokio::fs::rename(&tmp, dest).await?;
    Ok(())
}

pub fn transport_error(e: reqwest::Error) -> Error {
    // The URL names the account and bucket; callers' errors can reach tenants.
    let e = e.without_url();
    let detail = std::error::Error::source(&e).map_or(String::new(), |s| format!(": {s}"));
    Error::Internal(format!("R2 request failed: {e}{detail}"))
}

async fn error_code(resp: Response) -> String {
    let body = resp.text().await.unwrap_or_default();
    xml_values(&body, "Code")
        .first()
        .map(|c| c.to_string())
        .unwrap_or_default()
}

async fn expect_success(resp: Response) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let code = error_code(resp).await;
    Err(Error::Internal(format!("R2 answered {status} {code}")))
}

/// Text of every `<tag>` element. Enough for the flat listings and errors S3
/// returns, and turaes keys never contain characters XML would escape.
fn xml_values<'a>(body: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    body.split(open.as_str())
        .skip(1)
        .filter_map(|rest| rest.split_once(close.as_str()).map(|(v, _)| v))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Query string in the sorted, percent-encoded form SigV4 signs.
fn canonical_query(query: &[(&str, &str)]) -> String {
    let mut pairs: Vec<String> = query
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect();
    pairs.sort();
    pairs.join("&")
}

/// `Authorization` header value for one request. `headers` must be lowercase
/// and sorted by name.
#[allow(clippy::too_many_arguments)]
fn authorization(
    key_id: &str,
    secret: &str,
    region: &str,
    date: DateTime<Utc>,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload_sha256: &str,
) -> String {
    let signed = headers
        .iter()
        .map(|(k, _)| *k)
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let canonical =
        format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed}\n{payload_sha256}");
    let day = date.format("%Y%m%d").to_string();
    let scope = format!("{day}/{region}/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        date.format("%Y%m%dT%H%M%SZ"),
        sha256_hex(canonical.as_bytes())
    );
    let mut key = format!("AWS4{secret}").into_bytes();
    for part in [day.as_str(), region, "s3", "aws4_request"] {
        key = hmac(&key, part);
    }
    format!(
        "AWS4-HMAC-SHA256 Credential={key_id}/{scope},SignedHeaders={signed},Signature={}",
        hex(&hmac(&key, &to_sign))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// The worked examples from the AWS SigV4 documentation.
    #[test]
    fn signatures_match_aws_examples() {
        let empty = sha256_hex(b"");
        let sign = |path: &str, query: &str, headers: &[(&str, &str)]| {
            authorization(
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "us-east-1",
                Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap(),
                "GET",
                path,
                query,
                headers,
                &empty,
            )
        };
        let host = ("host", "examplebucket.s3.amazonaws.com");
        let payload = ("x-amz-content-sha256", empty.as_str());
        let date = ("x-amz-date", "20130524T000000Z");
        assert!(sign(
            "/test.txt",
            "",
            &[host, ("range", "bytes=0-9"), payload, date]
        )
        .ends_with("f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"));
        assert!(sign(
            "/",
            &canonical_query(&[("prefix", "J"), ("max-keys", "2")]),
            &[host, payload, date]
        )
        .ends_with("34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"));
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(
            canonical_query(&[("prefix", "a/b c"), ("list-type", "2")]),
            "list-type=2&prefix=a%2Fb%20c"
        );
    }
}
