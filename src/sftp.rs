//! A small SFTP client for the `opendal_*` operators, over an in-process SSH library.
//!
//! OpenDAL has an SFTP service, but it starts the system's `ssh` program, which cannot be
//! given a password. This client signs in with a password or a private key, and holds the
//! server to its host key before it sends either.
//!
//! Private to the crate; compiled only with the `opendal` feature.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use russh::Preferred;
use russh::client::{self, Handle};
use russh::keys::{
    Algorithm, EcdsaCurve, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What a failed call says. The caller adds the address and the operator's name.
type Said<T> = std::result::Result<T, String>;

/// How long a server has to accept a connection and a sign-in.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const BLOCK: usize = 256 * 1024;

/// How to sign in.
pub(crate) enum Login {
    Password(String),
    /// A private key's text, in any form OpenSSH or PuTTY writes, and its passphrase.
    Key {
        key: String,
        passphrase: Option<String>,
    },
}

/// Where the server is and how to trust and sign in to it.
pub(crate) struct Address {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) username: String,
    pub(crate) login: Login,
    /// The server's key as `ssh-keygen -l` prints it, `SHA256:…`. Without one the server
    /// must be in the user's `~/.ssh/known_hosts`.
    pub(crate) host_key: Option<String>,
}

/// A file found by [`Sftp::list`].
pub(crate) struct RemoteFile {
    /// Its absolute path without the leading `/`.
    pub(crate) path: String,
    pub(crate) size: Option<u64>,
    pub(crate) modified: Option<SystemTime>,
}

/// A signed-in session.
pub(crate) struct Sftp {
    session: SftpSession,
    // Dropping the handle closes the connection the session runs over.
    _connection: Handle<HostCheck>,
}

/// Decides whether the server is the one the step means.
struct HostCheck {
    host: String,
    port: u16,
    host_key: Option<String>,
    /// Why the server was refused, for the error: the library reports only that it was.
    refusal: Arc<Mutex<Option<String>>>,
}

impl HostCheck {
    fn check(&self, key: &PublicKey) -> Said<()> {
        let offered = key.fingerprint(HashAlg::Sha256).to_string();
        if let Some(pinned) = &self.host_key {
            return if *pinned == offered {
                Ok(())
            } else {
                Err(format!(
                    "the server's key is {offered}, not the `host_key` {pinned} the step gives"
                ))
            };
        }
        match russh::keys::known_hosts::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "the server is not in ~/.ssh/known_hosts. It offers the key {offered}; once you \
                 have checked that with whoever runs it, set `credential.host_key` to it"
            )),
            Err(russh::keys::Error::KeyChanged { line }) => Err(format!(
                "the server's key {offered} is not the one ~/.ssh/known_hosts line {line} holds \
                 for it, so this may be another machine"
            )),
            Err(e) => Err(format!("read ~/.ssh/known_hosts: {e}")),
        }
    }
}

impl client::Handler for HostCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        offered: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let checked = match offered {
            PublicKeyOrCertificate::PublicKey { key, .. } => self.check(key),
            // Never asked for: `host_key_certificates` is empty.
            PublicKeyOrCertificate::Certificate(_) => {
                Err("the server offers a host certificate, which arc does not check".to_string())
            }
        };
        let trusted = checked.is_ok();
        *self.refusal.lock().unwrap() = checked.err();
        Ok(trusted)
    }
}

/// The host key signatures accepted, those `known` holds for this server first, so a
/// server with several keys offers the one already trusted. No SHA-1.
fn host_key_algorithms(known: &[Algorithm]) -> Vec<Algorithm> {
    let ecdsa = |curve| Algorithm::Ecdsa { curve };
    let rsa = |hash| Algorithm::Rsa { hash: Some(hash) };
    let mut accepted = vec![
        Algorithm::Ed25519,
        ecdsa(EcdsaCurve::NistP256),
        ecdsa(EcdsaCurve::NistP384),
        ecdsa(EcdsaCurve::NistP521),
        rsa(HashAlg::Sha512),
        rsa(HashAlg::Sha256),
    ];
    // A stable sort, and `false` sorts first. A recorded RSA key names no hash.
    let is_rsa = |a: &Algorithm| matches!(a, Algorithm::Rsa { .. });
    accepted.sort_by_key(|a| !known.iter().any(|k| k == a || (is_rsa(k) && is_rsa(a))));
    accepted
}

fn sftp_said(e: SftpError) -> String {
    match e {
        SftpError::Status(s) if s.error_message.is_empty() => s.status_code.to_string(),
        other => other.to_string(),
    }
}

impl Sftp {
    pub(crate) async fn connect(address: &Address) -> Said<Self> {
        tokio::time::timeout(CONNECT_TIMEOUT, Self::sign_in(address))
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "no answer within {} seconds",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })
    }

    async fn sign_in(address: &Address) -> Said<Self> {
        let known: Vec<Algorithm> =
            russh::keys::known_hosts::known_host_keys(&address.host, address.port)
                .unwrap_or_default()
                .into_iter()
                .map(|(_, key)| key.algorithm())
                .collect();
        let config = client::Config {
            preferred: Preferred {
                key: host_key_algorithms(&known).into(),
                ..Preferred::DEFAULT
            },
            // A server that goes quiet mid-transfer fails the step rather than hanging it.
            keepalive_interval: Some(Duration::from_secs(20)),
            nodelay: true,
            ..Default::default()
        };
        let refusal = Arc::new(Mutex::new(None));
        let check = HostCheck {
            host: address.host.clone(),
            port: address.port,
            host_key: address.host_key.clone(),
            refusal: refusal.clone(),
        };
        let connected = client::connect(
            Arc::new(config),
            (address.host.as_str(), address.port),
            check,
        )
        .await;
        let mut connection = connected.map_err(|e| {
            refusal
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| format!("connect: {e}"))
        })?;

        let user = address.username.as_str();
        let signed_in = match &address.login {
            Login::Password(password) => connection.authenticate_password(user, password).await,
            Login::Key { key, passphrase } => {
                // The library's error could quote the key, so it is not passed on.
                let key = russh::keys::decode_secret_key(key, passphrase.as_deref())
                    .map_err(|_| "the private key cannot be read, or its passphrase is wrong")?;
                let hash = match connection.best_supported_rsa_hash().await {
                    Ok(Some(Some(hash))) => hash,
                    _ => HashAlg::Sha256,
                };
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), Some(hash));
                connection.authenticate_publickey(user, key).await
            }
        };
        if !signed_in.map_err(|e| format!("sign in: {e}"))?.success() {
            return Err("the server refused the username, password or key".to_string());
        }

        let channel = connection
            .channel_open_session()
            .await
            .map_err(|e| format!("open a session: {e}"))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| format!("start SFTP: {e}"))?;
        let session = SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| format!("start SFTP: {}", sftp_said(e)))?;
        Ok(Sftp {
            session,
            _connection: connection,
        })
    }

    /// Copy the file at `path` into `to`.
    pub(crate) async fn read(&self, path: &str, to: &mut std::fs::File) -> Said<()> {
        use std::io::Write;
        let mut from = self.session.open(path).await.map_err(sftp_said)?;
        let mut block = vec![0u8; BLOCK];
        loop {
            let n = from.read(&mut block).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(());
            }
            to.write_all(&block[..n]).map_err(|e| e.to_string())?;
        }
    }

    /// Copy `from` to `path`, making the folders above it. The bytes go to a name beside
    /// it that is then renamed, so nobody reading `path` finds half a file.
    pub(crate) async fn write(&self, from: &Path, path: &str) -> Said<()> {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        self.make_folders(folder).await;
        let part = format!("{folder}/.{name}.{}.part", std::process::id());
        let sent = match self.send(from, &part).await {
            Ok(()) => self.replace(&part, path).await,
            Err(e) => Err(e),
        };
        if sent.is_err() {
            let _ = self.session.remove_file(part.as_str()).await;
        }
        sent
    }

    async fn send(&self, from: &Path, part: &str) -> Said<()> {
        use std::io::Read;
        let mut from = std::fs::File::open(from).map_err(|e| e.to_string())?;
        let mut to = self.session.create(part).await.map_err(sftp_said)?;
        let mut block = vec![0u8; BLOCK];
        loop {
            let n = from.read(&mut block).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            to.write_all(&block[..n]).await.map_err(|e| e.to_string())?;
        }
        // Waits for the server to confirm every write.
        to.close().await.map_err(|e| e.to_string())
    }

    /// Rename `part` over `path`. A server without OpenSSH's replacing rename will not
    /// rename over a file, so there the old one is moved aside first, and put back if the
    /// new one cannot take its name.
    async fn replace(&self, part: &str, path: &str) -> Said<()> {
        if self
            .session
            .posix_rename(part, path)
            .await
            .map_err(sftp_said)?
        {
            return Ok(());
        }
        match self.session.metadata(path).await {
            Ok(there) if there.is_dir() => return Err(format!("{path} is a folder")),
            Ok(_) => {}
            Err(SftpError::Status(s)) if s.status_code == StatusCode::NoSuchFile => {
                return self.session.rename(part, path).await.map_err(sftp_said);
            }
            Err(e) => return Err(sftp_said(e)),
        }
        let aside = format!("{part}.old");
        if let Err(e) = self.session.rename(path, aside.as_str()).await {
            return Err(match e {
                SftpError::Status(_) => sftp_said(e),
                // No answer, so it may have been done.
                _ => format!(
                    "{}; the file that was there may now be {aside}",
                    sftp_said(e)
                ),
            });
        }
        if let Err(e) = self.session.rename(part, path).await {
            let e = sftp_said(e);
            return Err(match self.session.rename(aside.as_str(), path).await {
                Ok(()) => e,
                Err(_) => format!("{e}; the file that was there is now {aside}"),
            });
        }
        self.session.remove_file(aside.as_str()).await.map_err(|e| {
            format!(
                "the file was sent, but the one it replaces is left as {aside}: {}",
                sftp_said(e)
            )
        })
    }

    /// Make `folder` and those above it that are missing. A folder that cannot be made is
    /// left for the write to report: the server may hide one that is there.
    async fn make_folders(&self, folder: &str) {
        if folder.is_empty() || matches!(self.session.try_exists(folder).await, Ok(true)) {
            return;
        }
        for (end, _) in folder.match_indices('/').filter(|(i, _)| *i > 0) {
            let _ = self.session.create_dir(&folder[..end]).await;
        }
        let _ = self.session.create_dir(folder).await;
    }

    /// Every file in `folder`, and in the folders below it when `recursive`. A link to a
    /// file is listed as that file; a link to a folder is not followed, since it may lead
    /// back up.
    pub(crate) async fn list(&self, folder: &str, recursive: bool) -> Said<Vec<RemoteFile>> {
        let mut found = Vec::new();
        let mut folders = vec![folder.trim_end_matches('/').to_string()];
        while let Some(folder) = folders.pop() {
            let at: &str = if folder.is_empty() { "/" } else { &folder };
            for entry in self
                .session
                .read_dir(at)
                .await
                .map_err(|e| format!("{at}: {}", sftp_said(e)))?
            {
                let path = format!("{folder}/{}", entry.file_name());
                let mut attributes = entry.metadata();
                if attributes.is_symlink() {
                    match self.session.metadata(path.as_str()).await {
                        Ok(target) if !target.is_dir() => attributes = target,
                        Ok(_) => continue,
                        // A link to nothing holds nothing to fetch.
                        Err(SftpError::Status(s)) if s.status_code == StatusCode::NoSuchFile => {
                            continue;
                        }
                        Err(e) => return Err(format!("{path}: {}", sftp_said(e))),
                    }
                }
                if attributes.is_dir() {
                    if recursive {
                        folders.push(path);
                    }
                    continue;
                }
                found.push(RemoteFile {
                    path: path.trim_start_matches('/').to_string(),
                    size: attributes.size,
                    modified: attributes.modified().ok(),
                });
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_signatures_leave_out_sha1_and_put_known_ones_first() {
        let sha1 = Algorithm::Rsa { hash: None };
        let plain = host_key_algorithms(&[]);
        assert_eq!(plain[0], Algorithm::Ed25519);
        assert!(!plain.contains(&sha1));

        // `known_hosts` records an RSA key without the signature's hash.
        let known = host_key_algorithms(std::slice::from_ref(&sha1));
        assert!(matches!(
            known[..3],
            [
                Algorithm::Rsa { .. },
                Algorithm::Rsa { .. },
                Algorithm::Ed25519
            ]
        ));
        assert!(!known.contains(&sha1));
        assert_eq!(known.len(), plain.len());
    }

    #[test]
    fn a_pinned_host_key_admits_that_key_alone() {
        let key: PublicKey =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ"
                .parse()
                .unwrap();
        let check = |pin: &str| {
            HostCheck {
                host: "files.example".to_string(),
                port: 22,
                host_key: Some(pin.to_string()),
                refusal: Arc::default(),
            }
            .check(&key)
        };
        let offered = key.fingerprint(HashAlg::Sha256).to_string();
        assert!(offered.starts_with("SHA256:"));
        assert_eq!(check(&offered), Ok(()));
        let refused = check("SHA256:AAAA").unwrap_err();
        assert!(refused.contains(&offered), "{refused}");
    }
}
