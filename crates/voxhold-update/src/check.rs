//! Background check of the signed `latest-v2.json` / `latest.json` on the update channel.
//!
//! This is the network half of "check on start and on a timer": the caller
//! decides when to run it, the crate enforces HTTPS, a response limit,
//! cancellation, `Cache-Control: no-cache`, CDN-race retries and signature
//! verification before parsing.

use reqwest::header::{CACHE_CONTROL, PRAGMA};
use reqwest::StatusCode;
use std::time::Duration;

use crate::download::{build_client, CancelToken};
use crate::error::{redact_url, Result, UpdateError};
use crate::manifest::VerifiedManifest;
use crate::urls::validate_update_url;
use crate::verify::{verify_and_parse, UpdatePublicKey};

/// Maximum size of `latest.json` / `latest-v2.json`.
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Maximum size of `latest.json.sig` / `latest-v2.json.sig`.
pub const MAX_SIGNATURE_BYTES: u64 = 8 * 1024;
/// Bounded backoff for CDN publication races (`BadSignature` / `404`).
const CDN_RACE_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(6),
];

/// Input for [`check_signed_manifest`].
pub struct CheckRequest<'a> {
    pub manifest_url: &'a str,
    pub signature_url: &'a str,
    pub key: &'a UpdatePublicKey,
    pub cancel: CancelToken,
}

/// Fetch `latest-v2.json` (falling back to `latest.json` only when
/// `latest-v2.json` returns HTTP 404) and its detached signature, verify,
/// then parse.
///
/// Any signature or schema error on `latest-v2.json` fails closed and never
/// downgrades to `latest.json`.
pub async fn check_signed_manifest(request: CheckRequest<'_>) -> Result<VerifiedManifest> {
    let manifest_origin = validate_update_url(request.manifest_url)?.origin();
    let signature_origin = validate_update_url(request.signature_url)?.origin();
    if manifest_origin != signature_origin {
        return Err(UpdateError::InvalidArgument(
            "the manifest and signature URLs must share an origin".into(),
        ));
    }
    let client = build_client()?;

    if let Some((v2_manifest_url, v2_signature_url)) =
        derive_v2_urls(request.manifest_url, request.signature_url)
    {
        match fetch_limited(
            &client,
            &v2_manifest_url,
            MAX_MANIFEST_BYTES,
            &request.cancel,
        )
        .await
        {
            Err(UpdateError::HttpStatus { status: 404, .. }) => {
                // Server only publishes schema-1 `latest.json`; fall back seamlessly.
            }
            Err(error) => return Err(error),
            Ok(first_manifest_bytes) => {
                // `latest-v2.json` exists: fail closed on any signature or schema error.
                return fetch_v2_with_race_retries(
                    &client,
                    &v2_manifest_url,
                    &v2_signature_url,
                    request.key,
                    &request.cancel,
                    first_manifest_bytes,
                )
                .await;
            }
        }
    }

    fetch_with_race_retries(
        &client,
        request.manifest_url,
        request.signature_url,
        request.key,
        &request.cancel,
    )
    .await
}

fn derive_v2_urls(manifest_url: &str, signature_url: &str) -> Option<(String, String)> {
    let manifest_prefix = manifest_url.strip_suffix("/latest.json")?;
    let sig_prefix = signature_url.strip_suffix("/latest.json.sig")?;
    Some((
        format!("{manifest_prefix}/latest-v2.json"),
        format!("{sig_prefix}/latest-v2.json.sig"),
    ))
}

async fn fetch_v2_with_race_retries(
    client: &reqwest::Client,
    manifest_url: &str,
    signature_url: &str,
    key: &UpdatePublicKey,
    cancel: &CancelToken,
    first_manifest_bytes: Vec<u8>,
) -> Result<VerifiedManifest> {
    let first_sig = fetch_limited(client, signature_url, MAX_SIGNATURE_BYTES, cancel).await;
    let first = match first_sig {
        Ok(sig_bytes) => parse_signed_pair(key, &first_manifest_bytes, sig_bytes),
        Err(error) => Err(error),
    };
    if !is_cdn_race_error(&first) {
        return first;
    }
    let mut last = first;
    for delay in CDN_RACE_DELAYS {
        tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
        last = fetch_signed_manifest(client, manifest_url, signature_url, key, cancel).await;
        if !is_cdn_race_error(&last) {
            return last;
        }
    }
    last
}

async fn fetch_with_race_retries(
    client: &reqwest::Client,
    manifest_url: &str,
    signature_url: &str,
    key: &UpdatePublicKey,
    cancel: &CancelToken,
) -> Result<VerifiedManifest> {
    let mut last = fetch_signed_manifest(client, manifest_url, signature_url, key, cancel).await;
    if !is_cdn_race_error(&last) {
        return last;
    }
    for delay in CDN_RACE_DELAYS {
        tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
        last = fetch_signed_manifest(client, manifest_url, signature_url, key, cancel).await;
        if !is_cdn_race_error(&last) {
            return last;
        }
    }
    last
}

fn is_cdn_race_error(result: &Result<VerifiedManifest>) -> bool {
    matches!(
        result,
        Err(UpdateError::BadSignature | UpdateError::HttpStatus { status: 404, .. })
    )
}

async fn fetch_signed_manifest(
    client: &reqwest::Client,
    manifest_url: &str,
    signature_url: &str,
    key: &UpdatePublicKey,
    cancel: &CancelToken,
) -> Result<VerifiedManifest> {
    let manifest_bytes = fetch_limited(client, manifest_url, MAX_MANIFEST_BYTES, cancel).await?;
    let signature_bytes = fetch_limited(client, signature_url, MAX_SIGNATURE_BYTES, cancel).await?;
    parse_signed_pair(key, &manifest_bytes, signature_bytes)
}

fn parse_signed_pair(
    key: &UpdatePublicKey,
    manifest_bytes: &[u8],
    signature_bytes: Vec<u8>,
) -> Result<VerifiedManifest> {
    let signature =
        String::from_utf8(signature_bytes).map_err(|_| UpdateError::BadSignatureEncoding)?;
    verify_and_parse(key, manifest_bytes, &signature)
}

async fn fetch_limited(
    client: &reqwest::Client,
    url: &str,
    limit: u64,
    cancel: &CancelToken,
) -> Result<Vec<u8>> {
    let parsed = validate_update_url(url)?;
    let request = client
        .get(parsed)
        .header(CACHE_CONTROL, "no-cache")
        .header(PRAGMA, "no-cache");
    let mut response = tokio::select! {
        _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
        response = tokio::time::timeout(Duration::from_secs(30), request.send()) => {
            match response {
                Err(_) => return Err(UpdateError::Network("manifest request timed out".into())),
                Ok(response) => response.map_err(network_error)?,
            }
        }
    };
    if response.status() != StatusCode::OK {
        return Err(UpdateError::HttpStatus {
            url: redact_url(url),
            status: response.status().as_u16(),
        });
    }
    if let Some(length) = response.content_length() {
        if length > limit {
            return Err(UpdateError::TooLarge {
                path: "manifest response".into(),
                limit,
                actual: length,
            });
        }
    }
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(UpdateError::Cancelled),
            chunk = tokio::time::timeout(Duration::from_secs(30), response.chunk()) => {
                match chunk {
                    Err(_) => return Err(UpdateError::Network("manifest body timed out".into())),
                    Ok(chunk) => chunk.map_err(network_error)?,
                }
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        body.extend_from_slice(&chunk);
        if body.len() as u64 > limit {
            return Err(UpdateError::TooLarge {
                path: "manifest response".into(),
                limit,
                actual: body.len() as u64,
            });
        }
    }
    Ok(body)
}

fn network_error(error: reqwest::Error) -> UpdateError {
    UpdateError::Network(error.without_url().to_string())
}
