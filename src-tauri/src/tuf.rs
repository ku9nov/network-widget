// Downloads the update artifact as a TUF target from faynoSync's public storage, the same layout
// faynoSync-cli reads: metadata under <storage>/tuf_metadata/<owner>/<app>/, targets at the storage
// root, and the target name is the artifact URL path.
use crate::update::{Failure, UpdateError};
use futures_util::{StreamExt, TryStreamExt};
use reqwest::{StatusCode, Url};
use std::error::Error as _;
use std::path::Path;
use tough::error::Error as TufError;
use tough::{async_trait, RepositoryLoader, TargetName, Transport, TransportError, TransportErrorKind, TransportStream};

#[derive(Debug, PartialEq)]
pub struct Target {
    pub metadata: Url,
    pub targets: Url,
    pub name: String,
}

pub fn locate(update_url: &str, owner: &str, app: &str) -> Result<Target, String> {
    let u = Url::parse(update_url).map_err(|e| format!("update url: {e}"))?;
    if !u.has_host() {
        return Err("update url has no host".into());
    }
    let name = percent_encoding::percent_decode_str(u.path().trim_matches('/')).decode_utf8().map_err(|e| e.to_string())?;
    if name.is_empty() {
        return Err("update url has no path".into());
    }
    let targets = Url::parse(&format!("{}/", u.origin().ascii_serialization())).map_err(|e| e.to_string())?;
    let mut metadata = targets.clone();
    metadata.path_segments_mut().map_err(|_| "update url cannot be a base")?.clear().extend(["tuf_metadata", owner, app, ""]);
    Ok(Target { metadata, targets, name: name.into_owned() })
}

// With consistent_snapshot tough asks for targets as `<sha256>.<name>`. faynoSync stores them
// under their plain name (go-tuf PrefixTargetsWithHash=false), so the prefix is dropped here.
// tough still checks length and every hash from the signed targets metadata on the bytes.
#[derive(Clone, Debug)]
struct Http {
    client: reqwest::Client,
    targets: String,
}

fn strip_hash_prefix(url: &Url, targets: &str) -> Url {
    let s = url.as_str();
    if let Some(rest) = s.strip_prefix(targets) {
        let b = rest.as_bytes();
        if b.len() > 65 && b[64] == b'.' && b[..64].iter().all(|c| c.is_ascii_hexdigit()) {
            return Url::parse(&format!("{targets}{}", &rest[65..])).unwrap_or_else(|_| url.clone());
        }
    }
    url.clone()
}

#[async_trait]
impl Transport for Http {
    async fn fetch(&self, url: Url) -> Result<TransportStream, TransportError> {
        let url = strip_hash_prefix(&url, &self.targets);
        let other = |e: reqwest::Error| TransportError::new_with_cause(TransportErrorKind::Other, url.clone(), e);
        let res = self.client.get(url.clone()).send().await.map_err(other)?;
        match res.status() {
            StatusCode::OK => {}
            // S3-compatible stores answer 403 for a missing key in a bucket that cannot be listed.
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => {
                return Err(TransportError::new(TransportErrorKind::FileNotFound, url));
            }
            s => return Err(TransportError::new_with_cause(TransportErrorKind::Other, url, format!("HTTP {s}"))),
        }
        let stream_url = url.clone();
        Ok(Box::pin(
            res.bytes_stream().map_err(move |e| TransportError::new_with_cause(TransportErrorKind::Other, stream_url.clone(), e)),
        ))
    }
}

// TOFU by design: the first root comes from the server and is pinned in `dir`; after that only
// the signed root rotation chain can change it.
async fn trusted_root(client: &reqwest::Client, dir: &Path, metadata: &Url) -> Result<Vec<u8>, UpdateError> {
    let path = dir.join("root.json");
    if let Ok(bytes) = std::fs::read(&path) {
        return Ok(bytes);
    }
    let url = metadata.join("1.root.json").map_err(|e| UpdateError::failed(Failure::TufMetadataInvalid, e))?;
    let res = client.get(url.clone()).send().await.map_err(|e| net_error(Failure::TufFetchFailed, e))?;
    if res.status() != StatusCode::OK {
        return Err(UpdateError::failed(Failure::TufFetchFailed, format!("{url}: HTTP {}", res.status())));
    }
    let bytes = res.bytes().await.map_err(|e| net_error(Failure::TufFetchFailed, e))?.to_vec();
    std::fs::write(&path, &bytes).map_err(|e| UpdateError::failed(Failure::TufMetadataInvalid, e))?;
    Ok(bytes)
}

fn net_error(f: Failure, e: reqwest::Error) -> UpdateError {
    if e.is_connect() || e.is_timeout() {
        UpdateError::Offline(e.to_string())
    } else {
        UpdateError::failed(f, e)
    }
}

pub async fn download(
    client: &reqwest::Client,
    dir: &Path,
    t: &Target,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, UpdateError> {
    std::fs::create_dir_all(dir).map_err(|e| UpdateError::failed(Failure::TufMetadataInvalid, e))?;
    let root = trusted_root(client, dir, &t.metadata).await?;
    let transport = Http { client: client.clone(), targets: t.targets.to_string() };
    let repo = RepositoryLoader::new(&root, t.metadata.clone(), t.targets.clone())
        .transport(transport)
        .datastore(dir)
        .load()
        .await
        .map_err(classify)?;
    let name = TargetName::new(t.name.as_str()).map_err(|e| UpdateError::failed(Failure::ArtifactMissing, e))?;
    let total = repo.targets().signed.find_target(&name, false).ok().map(|t| t.length);
    let Some(mut stream) = repo.read_target(&name).await.map_err(classify)? else {
        return Err(UpdateError::failed(Failure::ArtifactMissing, format!("no TUF target {}", t.name)));
    };
    let mut buf = Vec::with_capacity(total.unwrap_or(0) as usize);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(classify)?;
        buf.extend_from_slice(&chunk);
        progress(buf.len() as u64, total);
    }
    Ok(buf)
}

fn in_chain<T: std::error::Error + 'static>(e: &TufError) -> Option<&T> {
    let mut cur: Option<&dyn std::error::Error> = e.source();
    while let Some(err) = cur {
        if let Some(found) = err.downcast_ref::<T>() {
            return Some(found);
        }
        cur = err.source();
    }
    None
}

fn is_offline(e: &TufError) -> bool {
    in_chain::<reqwest::Error>(e).is_some_and(|r| r.is_connect() || r.is_timeout())
}

// tough reports a bad target from inside the download stream, wrapped in a transport error.
fn is_target_mismatch(e: &TufError) -> bool {
    matches!(in_chain::<TufError>(e), Some(TufError::HashMismatch { .. } | TufError::MaxSizeExceeded { .. }))
}

pub fn classify(e: TufError) -> UpdateError {
    let failure = match &e {
        TufError::ExpiredMetadata { .. } => Failure::TufExpired,
        TufError::OlderMetadata { .. }
        | TufError::OlderSnapshotInTimestamp { .. }
        | TufError::SnapshotRoleRollback { .. }
        | TufError::SystemTimeSteppedBackward { .. } => Failure::TufRollback,
        TufError::VerifyMetadata { .. } | TufError::VerifyRoleMetadata { .. } | TufError::VerifyTrustedMetadata { .. } => {
            Failure::TufSignatureInvalid
        }
        TufError::HashMismatch { .. } | TufError::MaxSizeExceeded { .. } => Failure::TufTargetMismatch,
        TufError::Transport { .. } if is_target_mismatch(&e) => Failure::TufTargetMismatch,
        TufError::Transport { .. } if is_offline(&e) => return UpdateError::Offline(e.to_string()),
        TufError::Transport { .. } => Failure::TufFetchFailed,
        _ => Failure::TufMetadataInvalid,
    };
    UpdateError::failed(failure, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_matches_cli_layout() {
        let t = locate(
            "http://cb-faynosync-s3-public.web.garage.localhost:3902/network-widget-admin/stable/darwin/aarch64/network-widget-0.1.1.app.tar.gz",
            "admin",
            "network-widget",
        )
        .unwrap();
        assert_eq!(t.metadata.as_str(), "http://cb-faynosync-s3-public.web.garage.localhost:3902/tuf_metadata/admin/network-widget/");
        assert_eq!(t.targets.as_str(), "http://cb-faynosync-s3-public.web.garage.localhost:3902/");
        assert_eq!(t.name, "network-widget-admin/stable/darwin/aarch64/network-widget-0.1.1.app.tar.gz");
        let spaced = locate("https://s3.example/My%20App-admin/x/My%20App-1.app.tar.gz", "admin", "My App").unwrap();
        assert_eq!(spaced.name, "My App-admin/x/My App-1.app.tar.gz");
        assert_eq!(spaced.metadata.as_str(), "https://s3.example/tuf_metadata/admin/My%20App/");
        assert!(locate("https://s3.example/", "admin", "a").is_err());
        assert!(locate("not a url", "admin", "a").is_err());
    }

    #[test]
    fn strips_only_target_hash_prefix() {
        let base = "https://s3.example/";
        let h = "a".repeat(64);
        let u = |s: &str| Url::parse(s).unwrap();
        assert_eq!(strip_hash_prefix(&u(&format!("{base}{h}.app-admin/x/app-1.tar.gz")), base).as_str(), "https://s3.example/app-admin/x/app-1.tar.gz");
        let meta = format!("{base}tuf_metadata/admin/app/3.snapshot.json");
        assert_eq!(strip_hash_prefix(&u(&meta), base).as_str(), meta);
        let short = format!("{base}{}.x", "a".repeat(63));
        assert_eq!(strip_hash_prefix(&u(&short), base).as_str(), short);
        let other = format!("https://other.example/{h}.x");
        assert_eq!(strip_hash_prefix(&u(&other), base).as_str(), other);
    }
}
