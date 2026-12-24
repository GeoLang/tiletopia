use std::path::Path;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, Uri, header};
use futures::StreamExt;
use percent_encoding::percent_encode;
use platform_webhook::{PrivateHosts, WebhookUrl, WebhookUrlError, pinned_client};
use quick_xml::escape::unescape;
use reqwest::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::asset_files::refuse_full_disk;
use crate::ion_s3_endpoint::{SIGV4_ESCAPED, SigningScope, element_text, request_signature};
use crate::users::to_hex;

const PRIVATE_HOSTS_VAR: &str = "TILETOPIA_S3_ALLOW_PRIVATE_HOSTS";

const EMPTY_BODY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

// s3 lists 1,000 keys at most per answer, about 500 bytes each beside the key of up to 1,024
const MOST_ANSWER_BYTES: usize = 8 * 1024 * 1024;

// s3 may put fewer than 1,000 keys on a page, and 10,000 keys at ten a page still fit
const MOST_LISTED_PAGES: usize = 1_000;

const ATTEMPTS: u32 = 4;
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);

const FIXED_REQUEST_SECONDS: u64 = 60;
const SLOWEST_BYTES_PER_SECOND: u64 = 256 * 1024;

const BYTES_BETWEEN_DISK_CHECKS: u64 = 64 * 1024 * 1024;

pub fn private_hosts_from_env() -> PrivateHosts {
    if std::env::var(PRIVATE_HOSTS_VAR).as_deref() == Ok("true") {
        PrivateHosts::AllowedForTestReceiver
    } else {
        PrivateHosts::Refused
    }
}

// no Debug, so a credential cannot be formatted into a log line
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AwsCredentials {
    // ion's export example names it accessKeyId and its schema accessKey
    #[serde(alias = "accessKeyId")]
    access_key: String,
    secret_access_key: String,
    session_token: Option<String>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct BucketAddress {
    pub(crate) bucket: String,
    pub(crate) region: Option<String>,
    pub(crate) endpoint: Option<String>,
}

pub(crate) struct S3Object {
    pub(crate) key: String,
    pub(crate) bytes: u64,
}

#[derive(Debug)]
enum S3Failure {
    Retryable(String),
    Final(String),
}

struct Retries {
    left: u32,
    delay: Duration,
}

impl Retries {
    fn new() -> Self {
        Retries {
            left: ATTEMPTS - 1,
            delay: FIRST_RETRY_DELAY,
        }
    }

    async fn wait_after(&mut self, failure: S3Failure) -> Result<(), String> {
        let message = match failure {
            S3Failure::Final(message) => return Err(message),
            S3Failure::Retryable(message) if self.left == 0 => return Err(message),
            S3Failure::Retryable(message) => message,
        };
        tracing::warn!("retrying an S3 request: {message}");
        tokio::time::sleep(self.delay).await;
        self.left -= 1;
        self.delay *= 2;
        Ok(())
    }
}

pub(crate) struct S3Bucket {
    origin: String,
    host: String,
    region: String,
    bucket: String,
    credentials: AwsCredentials,
    client: reqwest::Client,
}

fn checked_bucket_name(bucket: &str) -> Result<(), String> {
    let has_bucket_characters = bucket
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !(3..=255).contains(&bucket.len()) || !has_bucket_characters || bucket.contains("..") {
        return Err(format!("bucket {bucket:?} is not an S3 bucket name"));
    }
    Ok(())
}

fn checked_region(region: &str) -> Result<(), String> {
    let has_region_characters = region
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if region.is_empty() || region.len() > 64 || !has_region_characters {
        return Err(format!("region {region:?} is not an S3 region name"));
    }
    Ok(())
}

fn checked_origin(endpoint: &str, private_hosts: PrivateHosts) -> Result<WebhookUrl, String> {
    let expected = "expected an https origin such as https://s3.example.com";
    let url = WebhookUrl::parse(endpoint)
        .map_err(|_| format!("endpoint {endpoint:?} is not a url, {expected}"))?;
    let parsed = url.as_url();
    let is_origin = parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    if !is_origin {
        return Err(format!("endpoint has more than an origin, {expected}"));
    }
    // sigv4 sends the session token in a plain header
    if parsed.scheme() != "https" && private_hosts == PrivateHosts::Refused {
        return Err(format!("endpoint {endpoint:?} is not https, {expected}"));
    }
    Ok(url)
}

fn endpoint_failure(host: &str, error: WebhookUrlError) -> String {
    match error {
        WebhookUrlError::NotAUrl | WebhookUrlError::UnsupportedScheme => {
            format!("{host} is not an http or https host")
        }
        WebhookUrlError::DoesNotResolve => format!("{host} does not resolve"),
        WebhookUrlError::InsidePlatformNetwork => format!(
            "{host} is a private address, which this server refuses unless its operator sets {PRIVATE_HOSTS_VAR}=true"
        ),
        WebhookUrlError::ClientBuildFailed => "the S3 client could not be built".to_string(),
    }
}

async fn client_for(
    url: &WebhookUrl,
    private_hosts: PrivateHosts,
) -> Result<reqwest::Client, String> {
    let host = url.as_url().host_str().unwrap_or_default();
    pinned_client(url, private_hosts)
        .await
        .map_err(|error| endpoint_failure(host, error))
}

async fn region_of_aws_bucket(bucket: &str, private_hosts: PrivateHosts) -> Result<String, String> {
    let url = format!("https://s3.us-east-1.amazonaws.com/{bucket}");
    let parsed = WebhookUrl::parse(&url).map_err(|error| error.to_string())?;
    let response = client_for(&parsed, private_hosts)
        .await?
        .head(&url)
        .send()
        .await
        .map_err(|error| format!("finding the region of bucket {bucket} failed: {error}"))?;
    // s3 names the region on 301, 400 and 403 answers too
    let region = response
        .headers()
        .get("x-amz-bucket-region")
        .and_then(|region| region.to_str().ok())
        .ok_or_else(|| {
            format!(
                "S3 answered {} for bucket {bucket} without its region: check the name, or send region",
                response.status()
            )
        })?;
    checked_region(region)?;
    Ok(region.to_string())
}

fn escaped_key(key: &str) -> String {
    key.split('/')
        .map(|step| percent_encode(step.as_bytes(), SIGV4_ESCAPED).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn has_relative_step(key: &str) -> bool {
    // url parsers resolve . and .. steps, which changes the signed path
    key.split('/').any(|step| matches!(step, "." | ".."))
}

fn request_timeout(bytes: u64) -> Duration {
    Duration::from_secs(FIXED_REQUEST_SECONDS + bytes / SLOWEST_BYTES_PER_SECOND)
}

async fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Ok(to_hex(&digest.finalize()));
        }
        digest.update(&buffer[..read]);
    }
}

async fn answer_text(mut response: reqwest::Response) -> Result<String, S3Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| S3Failure::Retryable(format!("reading the S3 answer failed: {error}")))?
    {
        if body.len() + chunk.len() > MOST_ANSWER_BYTES {
            return Err(S3Failure::Final(format!(
                "the S3 answer is over {MOST_ANSWER_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| S3Failure::Final("the S3 answer is not UTF-8".to_string()))
}

fn unescaped(text: &str) -> Result<String, S3Failure> {
    unescape(text)
        .map(|text| text.into_owned())
        .map_err(|error| S3Failure::Final(format!("the S3 key list is not XML: {error}")))
}

struct KeyPage {
    objects: Vec<S3Object>,
    continuation_token: Option<String>,
}

fn key_page(xml: &str) -> Result<KeyPage, S3Failure> {
    let missing = |name: &str| S3Failure::Final(format!("the S3 key list has no {name}"));
    let objects = xml
        .split("<Contents>")
        .skip(1)
        .map(|entry| {
            Ok(S3Object {
                key: unescaped(element_text(entry, "Key").ok_or_else(|| missing("Key"))?)?,
                bytes: element_text(entry, "Size")
                    .and_then(|size| size.parse().ok())
                    .ok_or_else(|| missing("Size"))?,
            })
        })
        .collect::<Result<_, S3Failure>>()?;
    let continuation_token = match element_text(xml, "IsTruncated") {
        Some("true") => Some(unescaped(
            element_text(xml, "NextContinuationToken")
                .ok_or_else(|| missing("NextContinuationToken"))?,
        )?),
        _ => None,
    };
    Ok(KeyPage {
        objects,
        continuation_token,
    })
}

enum RequestBody<'a> {
    Empty,
    File {
        path: &'a Path,
        bytes: u64,
        sha256: &'a str,
        headers: HeaderMap,
    },
}

impl S3Bucket {
    pub(crate) async fn open(
        address: &BucketAddress,
        credentials: AwsCredentials,
        private_hosts: PrivateHosts,
    ) -> Result<Self, String> {
        checked_bucket_name(&address.bucket)?;
        if let Some(region) = &address.region {
            checked_region(region)?;
        }
        let (origin, region) = match (&address.endpoint, &address.region) {
            (Some(endpoint), region) => {
                let url = checked_origin(endpoint, private_hosts)?;
                (
                    url,
                    // minio, seaweedfs and cloudflare r2 take us-east-1 when no region is configured
                    region.clone().unwrap_or_else(|| "us-east-1".to_string()),
                )
            }
            (None, region) => {
                let region = match region {
                    Some(region) => region.clone(),
                    None => region_of_aws_bucket(&address.bucket, private_hosts).await?,
                };
                let endpoint = format!("https://s3.{region}.amazonaws.com");
                (checked_origin(&endpoint, private_hosts)?, region)
            }
        };
        let client = client_for(&origin, private_hosts).await?;
        let url = origin.as_url();
        let host = url.host_str().unwrap_or_default();
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            host: match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            },
            region,
            bucket: address.bucket.clone(),
            credentials,
            client,
        })
    }

    fn signed_headers(
        &self,
        method: &Method,
        path_and_query: &str,
        payload_hash: &str,
    ) -> Result<HeaderMap, String> {
        let uri: Uri = path_and_query
            .parse()
            .map_err(|error| format!("{path_and_query}: {error}"))?;
        let amz_date = jiff::Timestamp::now()
            .strftime("%Y%m%dT%H%M%SZ")
            .to_string();
        let mut signed = vec![
            ("host", self.host.as_str()),
            ("x-amz-content-sha256", payload_hash),
            ("x-amz-date", amz_date.as_str()),
        ];
        if let Some(session_token) = &self.credentials.session_token {
            signed.push(("x-amz-security-token", session_token.as_str()));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in &signed {
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| format!("the {name} value is not a header value"))?;
            value.set_sensitive(*name == "x-amz-security-token");
            headers.insert(*name, value);
        }
        let scope = SigningScope {
            date: amz_date[..8].to_string(),
            region: self.region.clone(),
            service: "s3".to_string(),
            signed_headers: signed.iter().map(|(name, _)| name.to_string()).collect(),
        };
        let signature = request_signature(
            &self.credentials.secret_access_key,
            method,
            &uri,
            &headers,
            &scope,
        )?;
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={signature}",
            self.credentials.access_key,
            scope.credential_scope(),
            scope.signed_headers.join(";")
        );
        let mut authorization = HeaderValue::from_str(&authorization)
            .map_err(|_| "accessKey is not a header value".to_string())?;
        authorization.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, authorization);
        Ok(headers)
    }

    async fn send_once(
        &self,
        method: &Method,
        path_and_query: &str,
        body: &RequestBody<'_>,
        timeout: Duration,
    ) -> Result<reqwest::Response, S3Failure> {
        let payload_hash = match body {
            RequestBody::Empty => EMPTY_BODY_SHA256,
            RequestBody::File { sha256, .. } => sha256,
        };
        let headers = self
            .signed_headers(method, path_and_query, payload_hash)
            .map_err(S3Failure::Final)?;
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path_and_query}", self.origin))
            .headers(headers)
            .timeout(timeout);
        if let RequestBody::File {
            path,
            bytes,
            headers,
            ..
        } = body
        {
            let file = tokio::fs::File::open(path)
                .await
                .map_err(|error| S3Failure::Final(format!("{}: {error}", path.display())))?;
            request = request
                .headers(headers.clone())
                .header(header::CONTENT_LENGTH, *bytes)
                .body(reqwest::Body::wrap_stream(
                    tokio_util::io::ReaderStream::new(file),
                ));
        }
        let response = request.send().await.map_err(|error| {
            S3Failure::Retryable(format!(
                "{} could not be reached: {}",
                self.host,
                error.without_url()
            ))
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let is_retryable = status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT;
        let answer = answer_text(response).await.unwrap_or_default();
        let code: String = element_text(&answer, "Code")
            .unwrap_or("no S3 error code")
            .chars()
            .take(100)
            .collect();
        let message = format!("{} answered {status}, {code}", self.host);
        Err(if is_retryable {
            S3Failure::Retryable(message)
        } else {
            S3Failure::Final(message)
        })
    }

    async fn send(
        &self,
        method: Method,
        path_and_query: &str,
        body: RequestBody<'_>,
        timeout: Duration,
    ) -> Result<reqwest::Response, String> {
        let mut retries = Retries::new();
        loop {
            match self
                .send_once(&method, path_and_query, &body, timeout)
                .await
            {
                Ok(response) => return Ok(response),
                Err(failure) => retries.wait_after(failure).await?,
            }
        }
    }

    async fn page_at(&self, path: &str) -> Result<KeyPage, S3Failure> {
        let timeout = request_timeout(MOST_ANSWER_BYTES as u64);
        let response = self
            .send_once(&Method::GET, path, &RequestBody::Empty, timeout)
            .await?;
        key_page(&answer_text(response).await?)
    }

    async fn page_with_retries(&self, path: &str) -> Result<KeyPage, String> {
        let mut retries = Retries::new();
        loop {
            match self.page_at(path).await {
                Ok(page) => return Ok(page),
                Err(failure) => retries.wait_after(failure).await?,
            }
        }
    }

    async fn download_once(
        &self,
        path: &str,
        bytes: u64,
        destination: &Path,
    ) -> Result<(), S3Failure> {
        let response = self
            .send_once(
                &Method::GET,
                path,
                &RequestBody::Empty,
                request_timeout(bytes),
            )
            .await?;
        store_object(response, bytes, destination).await
    }

    fn object_path(&self, key: &str) -> Result<String, String> {
        if key.is_empty() || key.len() > 1024 || has_relative_step(key) {
            return Err(format!("{key:?} is not an object key this server reads"));
        }
        Ok(format!("/{}/{}", self.bucket, escaped_key(key)))
    }

    pub(crate) async fn list(
        &self,
        prefix: &str,
        most_objects: usize,
    ) -> Result<Vec<S3Object>, String> {
        let mut objects = Vec::new();
        let mut continuation_token = None::<String>;
        for _ in 0..MOST_LISTED_PAGES {
            let escaped = |text: &str| percent_encode(text.as_bytes(), SIGV4_ESCAPED).to_string();
            let mut path = format!("/{}?list-type=2&prefix={}", self.bucket, escaped(prefix));
            if let Some(token) = &continuation_token {
                path.push_str(&format!("&continuation-token={}", escaped(token)));
            }
            let page = self
                .page_with_retries(&path)
                .await
                .map_err(|message| format!("listing {prefix:?}: {message}"))?;
            objects.extend(page.objects);
            if objects.len() > most_objects {
                return Err(format!(
                    "prefix {prefix:?} matches more than {most_objects} objects"
                ));
            }
            match page.continuation_token {
                Some(token) => continuation_token = Some(token),
                None => return Ok(objects),
            }
        }
        Err(format!(
            "listing {prefix:?}: the key list has over {MOST_LISTED_PAGES} pages"
        ))
    }

    pub(crate) async fn object_bytes(&self, key: &str) -> Result<u64, String> {
        let path = self.object_path(key)?;
        let response = self
            .send(Method::HEAD, &path, RequestBody::Empty, request_timeout(0))
            .await
            .map_err(|message| format!("{key}: {message}"))?;
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|length| length.to_str().ok()?.parse().ok())
            .ok_or_else(|| format!("{key}: the S3 answer has no Content-Length"))
    }

    pub(crate) async fn download(
        &self,
        object: &S3Object,
        destination: &Path,
    ) -> Result<(), String> {
        let path = self.object_path(&object.key)?;
        let mut retries = Retries::new();
        while let Err(failure) = self.download_once(&path, object.bytes, destination).await {
            retries
                .wait_after(failure)
                .await
                .map_err(|message| format!("{}: {message}", object.key))?;
        }
        Ok(())
    }

    pub(crate) async fn upload(
        &self,
        key: &str,
        path: &Path,
        bytes: u64,
        headers: HeaderMap,
    ) -> Result<(), String> {
        let object_path = self.object_path(key)?;
        let sha256 = file_sha256(path)
            .await
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let body = RequestBody::File {
            path,
            bytes,
            sha256: &sha256,
            headers,
        };
        self.send(Method::PUT, &object_path, body, request_timeout(bytes))
            .await
            .map(drop)
            .map_err(|message| format!("{key}: {message}"))
    }
}

async fn store_object(
    response: reqwest::Response,
    expected_bytes: u64,
    destination: &Path,
) -> Result<(), S3Failure> {
    let write_failed =
        |error: std::io::Error| S3Failure::Final(format!("storing the object failed: {error}"));
    let directory = destination
        .parent()
        .expect("a downloaded file has a directory");
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(write_failed)?;
    refuse_full_disk(directory).map_err(S3Failure::Final)?;
    let mut file = tokio::fs::File::create(destination)
        .await
        .map_err(write_failed)?;
    let mut chunks = response.bytes_stream();
    let mut stored = 0;
    let mut checked_at = 0;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| {
            S3Failure::Retryable(format!("the download broke off: {}", error.without_url()))
        })?;
        stored += chunk.len() as u64;
        if stored > expected_bytes {
            return Err(S3Failure::Final(format!(
                "the object is over the {expected_bytes} bytes it was listed with"
            )));
        }
        if stored - checked_at >= BYTES_BETWEEN_DISK_CHECKS {
            refuse_full_disk(directory).map_err(S3Failure::Final)?;
            checked_at = stored;
        }
        file.write_all(&chunk).await.map_err(write_failed)?;
    }
    file.flush().await.map_err(write_failed)?;
    if stored < expected_bytes {
        return Err(S3Failure::Retryable(format!(
            "the download ended at {stored} of {expected_bytes} bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn a_key_list_of_endless_empty_pages_is_given_up() {
        let answered = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&answered);
        let endless = axum::routing::get(move || {
            let page = counter.fetch_add(1, Ordering::Relaxed);
            std::future::ready(format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>{page}</NextContinuationToken></ListBucketResult>"
            ))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route("/bucket", endless);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bucket = S3Bucket::open(
            &BucketAddress {
                bucket: "bucket".to_string(),
                region: None,
                endpoint: Some(endpoint),
            },
            AwsCredentials {
                access_key: "key".to_string(),
                secret_access_key: "secret".to_string(),
                session_token: None,
            },
            PrivateHosts::AllowedForTestReceiver,
        )
        .await
        .unwrap();

        let listing = tokio::time::timeout(Duration::from_secs(120), bucket.list("a/", 10));
        let refusal = listing.await.expect("the listing ends").err().unwrap();

        assert!(refusal.contains("pages"), "{refusal}");
        assert_eq!(answered.load(Ordering::Relaxed), MOST_LISTED_PAGES);
    }
}
