//! What `opendal_fetch`, `opendal_list` and `opendal_put` share: checking the store a
//! step names, and opening it.
//!
//! Every store is reached through OpenDAL save SFTP, which goes through
//! [`crate::sftp`].

use crate::error::{Error, Result};
use crate::storage::{OpendalCredential, ParsedStorageUri, SERVER_SCHEMES, parse_store_url};

/// Check the store URL a step gives under `key`, and that `credential` fits it.
pub(super) fn parse_place(
    op: &str,
    key: &str,
    url: &str,
    credential: Option<&OpendalCredential>,
) -> Result<ParsedStorageUri> {
    // The URL is not quoted back: one refused for holding a password would print it.
    let place = parse_store_url(url)
        .map_err(|e| Error::ManifestValidation(format!("{op}: `{key}`: {}", e.message)))?;
    check_credential(op, &place.scheme, credential)?;
    Ok(place)
}

/// Check that `credential` is whole and is for `scheme`, or that `scheme` works without
/// one.
pub(super) fn check_credential(
    op: &str,
    scheme: &str,
    credential: Option<&OpendalCredential>,
) -> Result<()> {
    if let Some(cred) = credential {
        cred.validate(op)?;
        if !cred.scheme_matches(scheme) {
            return Err(Error::ManifestValidation(format!(
                "{op}: `credential.type: {}` does not match URL scheme '{scheme}://'",
                cred.kind.as_str()
            )));
        }
        return Ok(());
    }
    let kind = match scheme {
        "r2" => "r2",
        "azblob" | "az" | "azure" => "azure",
        "sftp" => "sftp",
        _ => return Ok(()),
    };
    Err(Error::ManifestValidation(format!(
        "{op}: `{scheme}://` URLs require a `credential:` block (type `{kind}`)"
    )))
}

/// Refuse a URL that names a folder, or nothing, where one file is meant.
pub(super) fn require_file(op: &str, key: &str, place: &ParsedStorageUri) -> Result<()> {
    if place.prefix.is_empty() || place.prefix.ends_with('/') {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{key}` must name a file, not a folder or a whole store"
        )));
    }
    Ok(())
}

/// Whether `scheme` names a server with folders, not a bucket of keys.
pub(super) fn has_folders(scheme: &str) -> bool {
    SERVER_SCHEMES.contains(&scheme)
}

/// A file a store holds.
#[cfg(feature = "opendal")]
pub(super) struct Stored {
    /// Its key, or its path from the server's root folder without the leading `/`.
    pub(super) path: String,
    pub(super) size: Option<u64>,
    /// Microseconds since 1970 in UTC.
    pub(super) modified: Option<i64>,
    pub(super) etag: Option<String>,
}

#[cfg(feature = "opendal")]
enum Client {
    Dal(opendal::Operator),
    // Boxed: a session is far larger than an OpenDAL handle.
    Sftp(Box<crate::sftp::Sftp>),
}

/// An open store, and the runtime its calls run on.
#[cfg(feature = "opendal")]
pub(super) struct Store {
    op: &'static str,
    /// `scheme://bucket` or `scheme://server`, for an error.
    at: String,
    folders: bool,
    // Declared before the runtime, so it is dropped while that still runs.
    client: Client,
    rt: tokio::runtime::Runtime,
}

/// How much of a file is sent at a time to a store that takes one in parts.
#[cfg(feature = "opendal")]
const PART: usize = 8 * 1024 * 1024;

#[cfg(feature = "opendal")]
impl Store {
    pub(super) fn open(
        op: &'static str,
        scheme: &str,
        authority: &str,
        credential: Option<&OpendalCredential>,
        http: Option<crate::storage::HttpOperatorOptions>,
        ctx: &super::OpContext,
    ) -> Result<Self> {
        let at = format!("{scheme}://{authority}");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| failed(op, format!("tokio runtime: {e}")))?;
        let secret = |var: &str| ctx.secret(var).map(str::to_string);
        let client = match credential {
            Some(credential) if scheme == "sftp" => {
                let address = crate::storage::sftp_address(authority, credential, secret)?;
                let session = rt
                    .block_on(crate::sftp::Sftp::connect(&address))
                    .map_err(|e| failed(op, format!("{at}: {e}")))?;
                Client::Sftp(Box::new(session))
            }
            _ => {
                let _guard = rt.enter();
                let dal = crate::storage::build_operator(
                    op,
                    scheme,
                    authority,
                    credential,
                    http,
                    None,
                    secret,
                    |var| ctx.optional_secret(var).map(str::to_string),
                    super::fetch_failed,
                )?;
                Client::Dal(dal.layer(opendal::layers::RetryLayer::new()))
            }
        };
        Ok(Store {
            op,
            at,
            folders: has_folders(scheme),
            client,
            rt,
        })
    }

    fn failed(&self, doing: &str, path: &str, e: impl std::fmt::Display) -> Error {
        failed(self.op, format!("{doing} {}/{path}: {e}", self.at))
    }

    /// Copy the file at `path` into `to`.
    pub(super) fn read(&self, path: &str, to: &mut std::fs::File) -> Result<()> {
        match &self.client {
            Client::Dal(dal) => {
                let bytes = self
                    .rt
                    .block_on(dal.read(path))
                    .map_err(|e| self.failed("read", path, e))?;
                for block in bytes {
                    std::io::Write::write_all(to, &block)
                        .map_err(|e| self.failed("read", path, e))?;
                }
                Ok(())
            }
            Client::Sftp(sftp) => self
                .rt
                .block_on(sftp.read(&format!("/{path}"), to))
                .map_err(|e| self.failed("read", path, e)),
        }
    }

    /// Store `from`, byte for byte, as `path`, over any file already there.
    pub(super) fn write(&self, from: &std::path::Path, path: &str) -> Result<()> {
        match &self.client {
            Client::Dal(dal) => self
                .rt
                .block_on(write_dal(dal, from, path))
                .map_err(|e| self.failed("write", path, e)),
            Client::Sftp(sftp) => self
                .rt
                .block_on(sftp.write(from, &format!("/{path}")))
                .map_err(|e| self.failed("write", path, e)),
        }
    }

    /// Every file whose path starts with `prefix`, in path order. Without `recursive`,
    /// those in a folder below it are left out. A folder the store does not have is an
    /// error; a bucket has no folders, so there the start of a key may match nothing.
    pub(super) fn list(&self, prefix: &str, recursive: bool) -> Result<Vec<Stored>> {
        let mut found: Vec<Stored> = match &self.client {
            Client::Dal(dal) => {
                let options = opendal::options::ListOptions {
                    recursive,
                    ..Default::default()
                };
                let entries = self
                    .rt
                    .block_on(dal.list_options(prefix, options))
                    .map_err(|e| self.failed("list", prefix, e))?;
                // HDFS, and some FTP servers, answer for a missing folder as for an empty
                // one.
                if self.folders && !prefix.is_empty() && entries.is_empty() {
                    self.rt
                        .block_on(dal.stat(prefix))
                        .map_err(|e| self.failed("list", prefix, e))?;
                }
                entries
                    .into_iter()
                    .filter(|entry| !entry.metadata().is_dir())
                    .map(|entry| {
                        let (path, about) = entry.into_parts();
                        Stored {
                            path: path.trim_start_matches('/').to_string(),
                            size: Some(about.content_length()),
                            modified: about
                                .last_modified()
                                .map(|t| t.into_inner().as_microsecond()),
                            etag: about.etag().map(str::to_string),
                        }
                    })
                    .collect()
            }
            Client::Sftp(sftp) => self
                .rt
                .block_on(sftp.list(&format!("/{prefix}"), recursive))
                .map_err(|e| self.failed("list", prefix, e))?
                .into_iter()
                .map(|file| Stored {
                    path: file.path,
                    size: file.size,
                    modified: file.modified.and_then(micros),
                    etag: None,
                })
                .collect(),
        };
        found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(found)
    }
}

#[cfg(feature = "opendal")]
fn failed(op: &str, message: String) -> Error {
    super::fetch_failed(format!("{op}: {message}"))
}

#[cfg(feature = "opendal")]
fn micros(at: std::time::SystemTime) -> Option<i64> {
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_micros()).ok()
}

/// Send `from` to `path`: in parts where the store takes them, so a large file is never
/// held whole in memory, and in one request otherwise.
#[cfg(feature = "opendal")]
async fn write_dal(
    dal: &opendal::Operator,
    from: &std::path::Path,
    path: &str,
) -> std::result::Result<(), String> {
    use std::io::Read;

    let mut file = std::fs::File::open(from).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size <= PART as u64 || !dal.info().capability().write_can_multi {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        return dal
            .write(path, bytes)
            .await
            .map(drop)
            .map_err(|e| e.to_string());
    }

    let options = opendal::options::WriteOptions {
        chunk: Some(PART),
        ..Default::default()
    };
    let mut writer = dal
        .writer_options(path, options)
        .await
        .map_err(|e| e.to_string())?;
    let sent = async {
        loop {
            let mut part = Vec::with_capacity(PART);
            let n = (&mut file)
                .take(PART as u64)
                .read_to_end(&mut part)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return writer.close().await.map(drop).map_err(|e| e.to_string());
            }
            writer.write(part).await.map_err(|e| e.to_string())?;
        }
    }
    .await;
    if sent.is_err() {
        // Frees the parts already sent, which a bucket would otherwise keep and charge for.
        let _ = writer.abort().await;
    }
    sent
}
