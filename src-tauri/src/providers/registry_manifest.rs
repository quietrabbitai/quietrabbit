// src-tauri/src/providers/registry_manifest.rs
//
// Reads a model's manifest from Ollama's official library registry, for the
// preview a user sees before adding a library model (items.id=1062 B3,
// decisions.id=1001 D7). NOTHING CALLS THIS YET: B4 (the preview command) is
// the first caller, and it runs only when the user clicks Add model, never in
// the background. `nothing_calls_the_registry_yet` below pins that until B4.
//
// THE REQUEST. One HTTPS GET to
//   https://registry.ollama.ai/v2/library/<name>/manifests/<tag>
// built from a `LibraryModelName` (providers/library_model_name.rs), so the
// path can only hold what that parser accepted: a name of [a-z0-9._-], a tag of
// [A-Za-z0-9._-], no '/', no '@', no host. The host is fixed. A redirect is
// followed only to the same scheme, host and port (at most MAX_REDIRECTS hops);
// anything else fails. No query string, no token, no User-Agent, no cookie.
// The request shows the registry the model name and the user's address; the
// preview has to say so (Jason's ruling D7, 2026-12-19).
//
// THE BODY. At most MANIFEST_MAX_BYTES (64 KiB), counted as it arrives, so a
// missing or false Content-Length does not lift the cap. The whole fetch has a
// time limit, so a body that trickles in fails. The pin is the SHA-256 of the
// body exactly as received: Ollama 0.40.19 (the bundled sidecar) writes the
// registry's bytes as the stored manifest (server/images.go PullModel,
// manifest.WriteManifestData), and /api/tags reports the SHA-256 of that file,
// which is what B5 compares after the pull.
//
// THE FORMAT, read from Ollama's source at v0.40.19 (manifest/manifest.go,
// manifest/layer.go; no registry was contacted): {"schemaVersion": 2,
// "mediaType": "application/vnd.docker.distribution.manifest.v2+json",
// "config": LAYER, "layers": [LAYER, ...]}, LAYER = {"mediaType", "digest":
// "sha256:<64 hex>", "size": <int64>}. Other fields (runner, format, from,
// name) are allowed and ignored. Ollama's size of a model is the sum of the
// layer sizes and the config size (Manifest.Size), so `size_bytes` is the same.
// Every size must be a whole number from 0 to i64::MAX (Go's int64) and the sum
// must not overflow; anything else is refused, never clamped or wrapped.
//
// MANIFEST LISTS. Ollama 0.40.19 also knows "application/vnd.ollama.manifest.
// list.v2+json", a list of per-runner manifests, and its pull asks for both
// kinds. This module asks only for a plain manifest and refuses a list
// (ManifestError::ManifestList): choosing a child means choosing a runner, and
// that is more than one request (task 167 decision D1, built on recommendation).
// UNVERIFIED LIVE: whether the registry ever sends a list for a library model,
// and whether it can send the sidecar a list while it sends this module a plain
// manifest (B5's digest check would then fail safe and delete the copy).
//
// THE LICENCE. A model's licence is one or more layers of mediaType
// "application/vnd.ollama.image.license" (server/images.go, the license case).
// `fetch_licences` reads each as a blob from the same host, refusing before any
// request a layer whose declared size is over LICENCE_MAX_BYTES, and checks the
// bytes against the layer's size and digest, then that they are UTF-8. The
// text is returned exactly as received, for B4 to show verbatim. Ollama's own
// blob download is redirected to a storage host on another domain
// (server/download.go); this module follows no redirect off the registry, so a
// licence that is only served that way comes back as LicenceError::Redirected
// (task 167 decision D2, built on recommendation; following it would add a host
// the preview does not name).
//
// LOGGING. Errors name a kind and numbers, never a body. A model name is not a
// secret, but it is the user's choice and is not logged either.

use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{header, redirect, Client, StatusCode, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::providers::library_model_name::LibraryModelName;

/// The registry of Ollama's official library. The only host this module talks to.
pub const REGISTRY_BASE: &str = "https://registry.ollama.ai";

/// The plain image manifest Ollama pulls (manifest.MediaTypeManifest).
pub const MANIFEST_MEDIA_TYPE: &str = "application/vnd.docker.distribution.manifest.v2+json";

/// Ollama's manifest list (manifest.MediaTypeManifestList). Refused.
pub const MANIFEST_LIST_MEDIA_TYPE: &str = "application/vnd.ollama.manifest.list.v2+json";

/// The media type of a model weights layer.
pub const MODEL_LAYER_MEDIA_TYPE: &str = "application/vnd.ollama.image.model";

/// The media type of a licence layer.
pub const LICENCE_LAYER_MEDIA_TYPE: &str = "application/vnd.ollama.image.license";

/// The largest manifest body read (items.id=1062).
pub const MANIFEST_MAX_BYTES: u64 = 64 * 1024;

/// The largest licence layer read. Licences in the library run to tens of KiB
/// (UNVERIFIED for all of them); a larger one is refused, not cut.
pub const LICENCE_MAX_BYTES: u64 = 256 * 1024;

/// The most licence layers read for one model.
pub const MAX_LICENCE_LAYERS: usize = 8;

/// Most same-host redirects one request follows.
pub const MAX_REDIRECTS: usize = 3;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// The whole of one request, body included.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// One layer, or the config, as the manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestLayer {
    pub media_type: String,
    /// Lower-case hex, without the "sha256:" prefix.
    pub sha256: String,
    pub size: u64,
}

/// A checked manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryManifest {
    /// SHA-256 of the body as received, lower-case hex. Ollama's digest of the
    /// stored manifest, as /api/tags shows it.
    pub pin: String,
    /// The sum of the layer sizes and the config size, in bytes.
    pub size_bytes: u64,
    pub config: ManifestLayer,
    pub layers: Vec<ManifestLayer>,
}

impl RegistryManifest {
    /// The licence layers, in manifest order.
    pub fn licence_layers(&self) -> impl Iterator<Item = &ManifestLayer> {
        self.layers
            .iter()
            .filter(|l| l.media_type == LICENCE_LAYER_MEDIA_TYPE)
    }
}

/// Why the manifest was not read. Holds no part of the body.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ManifestError {
    #[error("network: {0}")]
    Network(String),
    #[error("the registry did not answer in time")]
    Timeout,
    #[error("the registry has no such model or tag")]
    NotFound,
    #[error("http status {0}")]
    Status(u16),
    /// A redirect off the registry, or more than MAX_REDIRECTS.
    #[error("redirect refused")]
    Redirected,
    #[error("manifest larger than {MANIFEST_MAX_BYTES} bytes")]
    TooLarge,
    #[error("the manifest is not JSON")]
    NotJson,
    #[error("the manifest is a list of manifests, which is not read")]
    ManifestList,
    #[error("unexpected manifest media type")]
    MediaType,
    #[error("unexpected schema version")]
    SchemaVersion,
    /// A field is missing or of the wrong type. Names the field, not its value.
    #[error("field {0} is missing or of the wrong type")]
    Field(&'static str),
    #[error("a digest is not sha256:<64 lower-case hex>")]
    Digest,
    #[error("a size is out of range")]
    SizeRange,
    #[error("the sizes add up past the largest number")]
    SizeOverflow,
    #[error("the manifest has no model layer")]
    NoModelLayer,
}

/// Why a licence was not read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LicenceError {
    #[error("network: {0}")]
    Network(String),
    #[error("the registry did not answer in time")]
    Timeout,
    #[error("http status {0}")]
    Status(u16),
    #[error("redirect refused")]
    Redirected,
    #[error("the manifest lists more than {MAX_LICENCE_LAYERS} licence layers")]
    TooManyLayers,
    #[error("licence larger than {LICENCE_MAX_BYTES} bytes")]
    TooLarge,
    #[error("licence size does not match the manifest")]
    SizeMismatch,
    #[error("licence digest does not match the manifest")]
    DigestMismatch,
    #[error("the licence is not UTF-8 text")]
    NotText,
}

/// The registry client. Holds no state but its connection pool.
pub struct RegistryClient {
    http: Client,
    base: Url,
}

impl RegistryClient {
    /// The production client: HTTPS only, the fixed host, the system proxy if
    /// any (as providers/hosted_client.rs), same-host redirects only.
    pub fn new() -> Self {
        let base = Url::parse(REGISTRY_BASE).expect("registry_manifest: base parses");
        let http = Client::builder()
            .https_only(true)
            .redirect(same_origin_redirects(base.clone()))
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .timeout(TOTAL_TIMEOUT)
            .build()
            .expect("registry_manifest: reqwest client must build");
        Self { http, base }
    }

    /// Test-only: a plain-HTTP loopback base, proxies off, short time limits.
    #[cfg(test)]
    pub(crate) fn for_loopback_tests(base: &str, total: Duration) -> Self {
        let base = Url::parse(base).expect("test base parses");
        let http = Client::builder()
            .no_proxy()
            .redirect(same_origin_redirects(base.clone()))
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(total)
            .timeout(total)
            .build()
            .expect("loopback client");
        Self { http, base }
    }

    fn manifest_url(&self, name: &LibraryModelName) -> Url {
        let (model, tag) = split(name);
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("base can hold a path")
            .clear()
            .extend(["v2", "library", model, "manifests", tag]);
        url
    }

    fn blob_url(&self, name: &LibraryModelName, sha256: &str) -> Url {
        let (model, _) = split(name);
        let digest = format!("sha256:{sha256}");
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("base can hold a path")
            .clear()
            .extend(["v2", "library", model, "blobs", &digest]);
        url
    }

    /// Fetch and check the manifest of `name`.
    pub async fn fetch_manifest(
        &self,
        name: &LibraryModelName,
    ) -> Result<RegistryManifest, ManifestError> {
        let resp = self
            .http
            .get(self.manifest_url(name))
            .header(header::ACCEPT, MANIFEST_MEDIA_TYPE)
            .send()
            .await
            .map_err(|e| net(&e))?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Err(ManifestError::NotFound);
        }
        if status.is_redirection() {
            return Err(ManifestError::Redirected);
        }
        if status != StatusCode::OK {
            return Err(ManifestError::Status(status.as_u16()));
        }
        let body = read_capped(resp, MANIFEST_MAX_BYTES)
            .await
            .map_err(|e| match e {
                Capped::TooLarge => ManifestError::TooLarge,
                Capped::Net(n) => n.into(),
            })?;
        parse_manifest(&body).inspect_err(|e| {
            log::warn!("registry_manifest: manifest refused: {e} (items.id=1062)");
        })
    }

    /// Fetch every licence layer of `manifest`, in order, as text exactly as
    /// received. No licence layer gives an empty list.
    pub async fn fetch_licences(
        &self,
        name: &LibraryModelName,
        manifest: &RegistryManifest,
    ) -> Result<Vec<String>, LicenceError> {
        let layers: Vec<&ManifestLayer> = manifest.licence_layers().collect();
        if layers.len() > MAX_LICENCE_LAYERS {
            return Err(LicenceError::TooManyLayers);
        }
        // Every size is checked before the first request.
        if layers.iter().any(|l| l.size > LICENCE_MAX_BYTES) {
            return Err(LicenceError::TooLarge);
        }
        let mut out = Vec::with_capacity(layers.len());
        for layer in layers {
            out.push(self.fetch_licence(name, layer).await?);
        }
        Ok(out)
    }

    async fn fetch_licence(
        &self,
        name: &LibraryModelName,
        layer: &ManifestLayer,
    ) -> Result<String, LicenceError> {
        let resp = self
            .http
            .get(self.blob_url(name, &layer.sha256))
            .send()
            .await
            .map_err(|e| net(&e))?;
        let status = resp.status();
        if status.is_redirection() {
            return Err(LicenceError::Redirected);
        }
        if status != StatusCode::OK {
            return Err(LicenceError::Status(status.as_u16()));
        }
        // One byte past the declared size is enough to tell it is too long.
        let body = read_capped(resp, layer.size).await.map_err(|e| match e {
            Capped::TooLarge => LicenceError::SizeMismatch,
            Capped::Net(n) => n.into(),
        })?;
        if body.len() as u64 != layer.size {
            return Err(LicenceError::SizeMismatch);
        }
        if hex(&Sha256::digest(&body)) != layer.sha256 {
            return Err(LicenceError::DigestMismatch);
        }
        String::from_utf8(body).map_err(|_| LicenceError::NotText)
    }
}

impl Default for RegistryClient {
    fn default() -> Self {
        Self::new()
    }
}

/// `name:tag` into its two parts. The parser guarantees exactly one ':'.
fn split(name: &LibraryModelName) -> (&str, &str) {
    name.as_str()
        .split_once(':')
        .expect("a LibraryModelName is always name:tag")
}

/// Follow a redirect only to the base's scheme, host and port.
fn same_origin_redirects(base: Url) -> redirect::Policy {
    redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let url = attempt.url();
        let same = url.scheme() == base.scheme()
            && url.host_str() == base.host_str()
            && url.port_or_known_default() == base.port_or_known_default();
        if same {
            attempt.follow()
        } else {
            attempt.error("redirect off the registry")
        }
    })
}

/// A network failure, sorted into the kinds the two error types share.
enum Net {
    Timeout,
    Redirected,
    Other(String),
}

impl From<Net> for ManifestError {
    fn from(n: Net) -> Self {
        match n {
            Net::Timeout => Self::Timeout,
            Net::Redirected => Self::Redirected,
            Net::Other(s) => Self::Network(s),
        }
    }
}

impl From<Net> for LicenceError {
    fn from(n: Net) -> Self {
        match n {
            Net::Timeout => Self::Timeout,
            Net::Redirected => Self::Redirected,
            Net::Other(s) => Self::Network(s),
        }
    }
}

fn net(e: &reqwest::Error) -> Net {
    if e.is_timeout() {
        Net::Timeout
    } else if e.is_redirect() {
        Net::Redirected
    } else {
        // A kind only: reqwest's Display holds the URL, which holds the
        // model name.
        let kind = if e.is_connect() {
            "could not connect"
        } else if e.is_body() {
            "the body was cut"
        } else if e.is_request() {
            "the request failed"
        } else {
            "failed"
        };
        Net::Other(kind.to_owned())
    }
}

enum Capped {
    TooLarge,
    Net(Net),
}

/// Read the body, failing as soon as it passes `max` bytes.
async fn read_capped(resp: reqwest::Response, max: u64) -> Result<Vec<u8>, Capped> {
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(Capped::TooLarge);
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| Capped::Net(net(&e)))?;
        if out.len() as u64 + chunk.len() as u64 > max {
            return Err(Capped::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Check a manifest body. Pure: the tests reach every refusal through it.
pub fn parse_manifest(body: &[u8]) -> Result<RegistryManifest, ManifestError> {
    let value: Value = serde_json::from_slice(body).map_err(|_| ManifestError::NotJson)?;
    let obj = value.as_object().ok_or(ManifestError::Field("manifest"))?;
    // The media type first, so a list gets its own refusal.
    let media_type = obj
        .get("mediaType")
        .and_then(Value::as_str)
        .ok_or(ManifestError::Field("mediaType"))?;
    if media_type == MANIFEST_LIST_MEDIA_TYPE {
        return Err(ManifestError::ManifestList);
    }
    if media_type != MANIFEST_MEDIA_TYPE {
        return Err(ManifestError::MediaType);
    }
    match obj.get("schemaVersion") {
        Some(v) if v.as_u64() == Some(2) => {}
        Some(v) if v.is_number() => return Err(ManifestError::SchemaVersion),
        _ => return Err(ManifestError::Field("schemaVersion")),
    }
    let config = layer(obj.get("config"), "config")?;
    let layers = obj
        .get("layers")
        .and_then(Value::as_array)
        .ok_or(ManifestError::Field("layers"))?
        .iter()
        .map(|l| layer(Some(l), "layers[]"))
        .collect::<Result<Vec<_>, _>>()?;
    if !layers
        .iter()
        .any(|l| l.media_type == MODEL_LAYER_MEDIA_TYPE)
    {
        return Err(ManifestError::NoModelLayer);
    }
    let size_bytes = layers
        .iter()
        .chain(std::iter::once(&config))
        .try_fold(0u64, |sum, l| sum.checked_add(l.size))
        .filter(|sum| *sum <= i64::MAX as u64)
        .ok_or(ManifestError::SizeOverflow)?;
    Ok(RegistryManifest {
        pin: hex(&Sha256::digest(body)),
        size_bytes,
        config,
        layers,
    })
}

fn layer(value: Option<&Value>, field: &'static str) -> Result<ManifestLayer, ManifestError> {
    let obj = value
        .and_then(Value::as_object)
        .ok_or(ManifestError::Field(field))?;
    let media_type = obj
        .get("mediaType")
        .and_then(Value::as_str)
        .ok_or(ManifestError::Field("mediaType"))?;
    let digest = obj
        .get("digest")
        .and_then(Value::as_str)
        .ok_or(ManifestError::Field("digest"))?;
    let sha256 = digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or(ManifestError::Digest)?;
    let size = match obj.get("size") {
        // A whole number from 0 to Go's int64 maximum; a float, a negative
        // number, a string or a bigger number is refused.
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|s| *s <= i64::MAX as u64)
            .ok_or(ManifestError::SizeRange)?,
        _ => return Err(ManifestError::Field("size")),
    };
    Ok(ManifestLayer {
        media_type: media_type.to_owned(),
        sha256: sha256.to_owned(),
        size,
    })
}

#[cfg(test)]
#[path = "registry_manifest_tests.rs"]
mod tests;
