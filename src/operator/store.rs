//! What `opendal_fetch`, `opendal_list` and `opendal_put` share: checking the store a
//! step names, and opening it.
//!
//! Every store is reached through OpenDAL save SFTP, which goes through
//! [`crate::sftp`], and files sent to or fetched from FTP, which go through suppaftp (see
//! [`write_ftp`] and [`read_ftp`]).

#[cfg(feature = "opendal")]
use crate::error::Answer;
use crate::error::{Error, Result};
#[cfg(feature = "opendal")]
use crate::sftp::{FileNames, Undone, part_name, rename_over};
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
    ftp: Option<FtpLogin>,
    // Declared before the runtime, so it is dropped while that still runs.
    client: Client,
    rt: tokio::runtime::Runtime,
}

/// An FTP server, `host:port`, and who signs in to it.
#[cfg(feature = "opendal")]
struct FtpLogin {
    server: String,
    username: String,
    password: String,
    /// How long the server may go without answering or taking a byte.
    patience: std::time::Duration,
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
        let ftp = if scheme == "ftp" {
            let (username, password) = match credential {
                Some(c) => (secret(&c.env["username"])?, secret(&c.env["password"])?),
                None => ("anonymous".to_string(), "anonymous".to_string()),
            };
            Some(FtpLogin {
                server: crate::storage::with_port(authority, 21),
                username,
                password,
                patience: std::time::Duration::from_secs(120),
            })
        } else {
            None
        };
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
                    crate::storage::StoreAddress {
                        context: op,
                        scheme,
                        authority,
                        credential,
                    },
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
            ftp,
            client,
            rt,
        })
    }

    fn failed(&self, doing: &str, path: &str, e: impl std::fmt::Display) -> Error {
        failed(self.op, format!("{doing} {}/{path}: {e}", self.at))
    }

    /// The store's tag for the object at `path`, which changes when the object does. `None`
    /// from a file server, which has none, and when the store does not say: the read that
    /// follows then says what is wrong.
    pub(super) fn etag(&self, path: &str) -> Option<String> {
        match &self.client {
            Client::Dal(dal) if !self.folders => self
                .rt
                .block_on(dal.stat(path))
                .ok()
                .and_then(|about| about.etag().map(str::to_string)),
            _ => None,
        }
    }

    /// Copy the file at `path` into `to`. A store that says it holds no such object is
    /// reported as [`Answer::Missing`]; FTP and SFTP servers only fail, since what one says
    /// of a missing file it may also say of one it will not show.
    pub(super) fn read(&self, path: &str, to: &mut std::fs::File) -> Result<()> {
        if let Some(login) = &self.ftp {
            return read_ftp(login, path, to).map_err(|e| self.failed("read", path, e));
        }
        match &self.client {
            Client::Dal(dal) => {
                let bytes = self.rt.block_on(dal.read(path)).map_err(|e| {
                    match (e.kind(), self.failed("read", path, e)) {
                        (
                            opendal::ErrorKind::NotFound,
                            Error::StepFailed {
                                stderr: message, ..
                            },
                        ) => super::source_answered(Answer::Missing, message),
                        (_, failed) => failed,
                    }
                })?;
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
        if let Some(login) = &self.ftp {
            return write_ftp(&self.rt, login, from, path)
                .map_err(|e| self.failed("write", path, e));
        }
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
                let entries = if self.folders {
                    self.rt
                        .block_on(walk_folders(dal, prefix, recursive))
                        .map_err(|(folder, e)| self.failed("list", &folder, e))?
                } else {
                    let options = opendal::options::ListOptions {
                        recursive,
                        ..Default::default()
                    };
                    self.rt
                        .block_on(dal.list_options(prefix, options))
                        .map_err(|e| self.failed("list", prefix, e))?
                };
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

/// The files in `folder` of a server, and with `recursive` in every folder below it. On
/// failure, the folder that could not be listed.
///
/// arc asks for one folder at a time. OpenDAL's own recursive listing of an FTP server asks
/// without end for a folder the server refuses. A server that answers for a folder it may
/// not open as for an empty one is taken at its word: OpenDAL does not pass on what it said.
#[cfg(feature = "opendal")]
async fn walk_folders(
    dal: &opendal::Operator,
    folder: &str,
    recursive: bool,
) -> std::result::Result<Vec<opendal::Entry>, (String, String)> {
    if crate::storage::has_control_chars(folder) {
        return Err((
            String::new(),
            "folder path cannot contain control characters".to_string(),
        ));
    }
    let mut found = Vec::new();
    let mut folders = vec![folder.to_string()];
    while let Some(at) = folders.pop() {
        let entries = match dal.list(&at).await {
            // HDFS, and some FTP servers, answer for a missing folder as for an empty one.
            Ok(entries) if entries.is_empty() && !at.is_empty() && at == folder => {
                dal.stat(&at).await.map(|_| entries)
            }
            answer => answer,
        }
        .map_err(|e| (at.clone(), e.to_string()))?;
        for entry in entries {
            if crate::storage::has_control_chars(entry.path()) {
                return Err((
                    at.clone(),
                    "server listing contains a path with control characters".to_string(),
                ));
            }
            if !entry.metadata().is_dir() {
                found.push(entry);
                continue;
            }
            let path = entry.path().trim_matches('/');
            // A listing may hold the folder itself, and on some FTP servers `.` and `..`.
            let name = path.rsplit('/').next().unwrap_or_default();
            if recursive && path != at.trim_matches('/') && !matches!(name, "" | "." | "..") {
                folders.push(format!("{path}/"));
            }
        }
    }
    Ok(found)
}

/// Refuse any ASCII control character (CR, LF, NUL, ...) before it reaches an FTP command
/// line. The value is never echoed back, as it may be a password.
#[cfg(feature = "opendal")]
fn check_ftp_text(label: &str, value: &str) -> std::result::Result<(), String> {
    if crate::storage::has_control_chars(value) {
        return Err(format!("{label} cannot contain control characters"));
    }
    Ok(())
}

/// Sign in to an FTP server, to move files as they are.
#[cfg(feature = "opendal")]
fn sign_in_ftp(login: &FtpLogin) -> std::result::Result<suppaftp::FtpStream, String> {
    use std::net::ToSocketAddrs;
    use suppaftp::{FtpError, FtpStream, types::FileType};

    check_ftp_text("FTP server address", &login.server)?;
    check_ftp_text("FTP username", &login.username)?;
    check_ftp_text("FTP password", &login.password)?;

    let said = |e: FtpError| e.to_string();
    let patience = login.patience;
    let connect = move |at: std::net::SocketAddr| -> std::io::Result<std::net::TcpStream> {
        let socket = std::net::TcpStream::connect_timeout(&at, patience)?;
        socket.set_read_timeout(Some(patience))?;
        socket.set_write_timeout(Some(patience))?;
        Ok(socket)
    };
    let mut control = Err(std::io::Error::other("the server's name has no address"));
    for at in login.server.to_socket_addrs().map_err(|e| e.to_string())? {
        control = connect(at);
        if control.is_ok() {
            break;
        }
    }
    let mut server = FtpStream::connect_with_stream(control.map_err(|e| e.to_string())?)
        .map_err(said)?
        // Each transfer has a connection of its own.
        .passive_stream_builder(move |at| connect(at).map_err(FtpError::ConnectionError));
    server
        .login(&login.username, &login.password)
        .map_err(said)?;
    server.transfer_type(FileType::Binary).map_err(said)?;
    Ok(server)
}

/// Copy the file at `path` on an FTP server into `to`.
///
/// The end of the bytes is only the server closing a connection, as it also does when a
/// transfer breaks off, so the file is whole only once the server says it is. OpenDAL's
/// own FTP reader does not wait to hear.
#[cfg(feature = "opendal")]
fn read_ftp(
    login: &FtpLogin,
    path: &str,
    to: &mut std::fs::File,
) -> std::result::Result<(), String> {
    check_ftp_text("FTP path", path)?;
    let mut server = sign_in_ftp(login)?;
    let mut from = server
        .retr_as_stream(format!("/{path}"))
        .map_err(|e| e.to_string())?;
    std::io::copy(&mut from, to).map_err(|e| e.to_string())?;
    server
        .finalize_retr_stream(from)
        .map_err(|e| format!("the server did not send the whole file: {e}"))?;
    let _ = server.quit();
    Ok(())
}

/// Send `from` to `path` on an FTP server, making the folders above it. The bytes go to a
/// name beside it that is then renamed, so nobody reading `path` finds half a file.
///
/// OpenDAL's own FTP writer sends to the server's root folder before it renames, which few
/// users may write to, and reports success for an empty file without making one.
#[cfg(feature = "opendal")]
fn write_ftp(
    rt: &tokio::runtime::Runtime,
    login: &FtpLogin,
    from: &std::path::Path,
    path: &str,
) -> std::result::Result<(), String> {
    use suppaftp::FtpError;

    check_ftp_text("FTP path", path)?;
    let mut from = std::fs::File::open(from).map_err(|e| e.to_string())?;
    let said = |e: FtpError| e.to_string();
    let mut server = sign_in_ftp(login)?;

    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut above = String::new();
    for part in folder.split('/').filter(|part| !part.is_empty()) {
        above = format!("{above}/{part}");
        // Refused when the folder is there already. One that cannot be made is left for
        // the write to report.
        match server.mkdir(&above) {
            Ok(()) | Err(FtpError::UnexpectedResponse(_)) => {}
            Err(e) => return Err(said(e)),
        }
    }
    let part = part_name(&above, name);
    let path = format!("/{path}");
    let sent = match server.put_file(&part, &mut from) {
        Ok(_) => rt.block_on(rename_over(&mut server, &part, &path)),
        Err(e) => Err(said(e)),
    };
    if sent.is_err() {
        let _ = server.rm(&part);
    }
    let _ = server.quit();
    sent
}

#[cfg(feature = "opendal")]
impl FileNames for suppaftp::FtpStream {
    async fn rename(&mut self, from: &str, to: &str) -> std::result::Result<(), Undone> {
        suppaftp::FtpStream::rename(self, from, to).map_err(ftp_undone)
    }

    /// A folder is what can be moved into. Every path arc uses starts at the root, so
    /// being in another folder changes none.
    async fn is_folder(&mut self, path: &str) -> std::result::Result<bool, Undone> {
        match self.cwd(path).map_err(ftp_undone) {
            Ok(()) => Ok(true),
            Err(Undone::Refused(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn remove(&mut self, path: &str) -> std::result::Result<(), Undone> {
        self.rm(path).map_err(ftp_undone)
    }
}

#[cfg(feature = "opendal")]
fn ftp_undone(e: suppaftp::FtpError) -> Undone {
    match e {
        suppaftp::FtpError::UnexpectedResponse(_) => Undone::Refused(e.to_string()),
        _ => Undone::Unknown(e.to_string()),
    }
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

#[cfg(all(test, feature = "opendal"))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// What the scripted server does that a real one may.
    #[derive(Clone, Copy, PartialEq)]
    enum Manner {
        Obliging,
        /// Will not rename a file over another.
        RenamesOnlyToFreeNames,
        /// Will not rename the file just sent, but will rename others.
        KeepsPartsAsTheyAre,
        RenamesNothing,
        /// Takes a transfer's connection and never reads from it.
        ReadsNothing,
        /// Sends the first half of a file, then says the transfer broke off.
        SendsHalf,
    }

    type Files = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

    /// An FTP server that holds `files`, and lists the folder `raw`: a file, a folder it
    /// will not open and an empty one. It refuses to list any folder it does not hold.
    fn ftp_server(manner: Manner, files: &Files) -> String {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = server.local_addr().unwrap().to_string();
        let files = Arc::clone(files);
        std::thread::spawn(move || {
            for control in server.incoming().flatten() {
                let files = Arc::clone(&files);
                std::thread::spawn(move || serve(control, manner, &files));
            }
        });
        at
    }

    fn serve(control: TcpStream, manner: Manner, files: &Files) -> std::io::Result<()> {
        let mut say = control.try_clone()?;
        let mut data: Option<TcpListener> = None;
        let mut unread = Vec::new();
        let mut renamed = String::new();
        say.write_all(b"220 ready\r\n")?;
        for line in BufReader::new(control).lines() {
            let line = line?;
            let (command, about) = line.split_once(' ').unwrap_or((&line, ""));
            let answer = match command {
                "USER" => "331 password".to_string(),
                "PASS" => "230 in".to_string(),
                // It holds the folders its files are in.
                "CWD" => {
                    let within = format!("{}/", about.trim_end_matches('/'));
                    let files = files.lock().unwrap();
                    if within == "/" || files.keys().any(|path| path.starts_with(&within)) {
                        "250 there".to_string()
                    } else {
                        "550 no such folder".to_string()
                    }
                }
                "PASV" => {
                    let listener = TcpListener::bind("127.0.0.1:0")?;
                    let port = listener.local_addr()?.port();
                    data = Some(listener);
                    format!("227 ok (127,0,0,1,{},{})", port / 256, port % 256)
                }
                "LIST" => {
                    let (mut to, _) = data.take().expect("PASV comes first").accept()?;
                    let holds = match about.trim_end_matches('/') {
                        "" => "drwxr-xr-x 2 a a 0 Jan 01 2024 raw\r\n",
                        "raw" => {
                            "drwxr-xr-x 2 a a 0 Jan 01 2024 .\r\n\
                             drwxr-xr-x 2 a a 0 Jan 01 2024 ..\r\n\
                             -rw-r--r-- 1 a a 3 Jan 01 2024 a.csv\r\n\
                             drwxr-xr-x 2 a a 0 Jan 01 2024 empty\r\n\
                             d--------- 2 a a 0 Jan 01 2024 shut\r\n"
                        }
                        "raw/empty" => "",
                        "tainted_dir" => "drwxr-xr-x 2 a a 0 Jan 01 2024 sub\rDELE\r\n",
                        "tainted_file" => "-rw-r--r-- 1 a a 3 Jan 01 2024 bad\x07.csv\r\n",
                        _ => {
                            say.write_all(b"550 no such folder\r\n")?;
                            continue;
                        }
                    };
                    say.write_all(b"150 coming\r\n")?;
                    to.write_all(holds.as_bytes())?;
                    drop(to);
                    "226 done".to_string()
                }
                "RETR" => {
                    let (mut to, _) = data.take().expect("PASV comes first").accept()?;
                    let Some(bytes) = files.lock().unwrap().get(about).cloned() else {
                        say.write_all(b"550 no such file\r\n")?;
                        continue;
                    };
                    say.write_all(b"150 coming\r\n")?;
                    let (sent, answer) = match manner {
                        Manner::SendsHalf => (bytes.len() / 2, "426 broke off"),
                        _ => (bytes.len(), "226 done"),
                    };
                    to.write_all(&bytes[..sent])?;
                    drop(to);
                    answer.to_string()
                }
                "STOR" => {
                    let (mut sent, _) = data.take().expect("PASV comes first").accept()?;
                    say.write_all(b"150 send it\r\n")?;
                    if manner == Manner::ReadsNothing {
                        unread.push(sent);
                        continue;
                    }
                    let mut bytes = Vec::new();
                    sent.read_to_end(&mut bytes)?;
                    files.lock().unwrap().insert(about.to_string(), bytes);
                    "226 done".to_string()
                }
                "RNFR" => {
                    renamed = about.to_string();
                    "350 to what?".to_string()
                }
                "RNTO" => {
                    let mut files = files.lock().unwrap();
                    let refuses = match manner {
                        Manner::RenamesNothing => true,
                        Manner::RenamesOnlyToFreeNames => {
                            let within = format!("{about}/");
                            let taken = |path: &String| path == about || path.starts_with(&within);
                            files.keys().any(taken)
                        }
                        Manner::KeepsPartsAsTheyAre => renamed.ends_with(".part"),
                        Manner::Obliging | Manner::ReadsNothing | Manner::SendsHalf => false,
                    };
                    match files.remove(&renamed) {
                        Some(bytes) if !refuses => {
                            files.insert(about.to_string(), bytes);
                            "250 renamed".to_string()
                        }
                        Some(bytes) => {
                            files.insert(renamed.clone(), bytes);
                            "553 rename refused".to_string()
                        }
                        None => "550 no such file".to_string(),
                    }
                }
                "DELE" => match files.lock().unwrap().remove(about) {
                    Some(_) => "250 gone".to_string(),
                    None => "550 no such file".to_string(),
                },
                "MKD" => "550 there already".to_string(),
                _ => "200 ok".to_string(),
            };
            say.write_all(format!("{answer}\r\n").as_bytes())?;
        }
        Ok(())
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn login(server: String) -> FtpLogin {
        FtpLogin {
            server,
            username: "anonymous".to_string(),
            password: "anonymous".to_string(),
            patience: Duration::from_millis(500),
        }
    }

    /// Sends `new` to `/out/a.csv` on `server`.
    fn send(server: String, new: &[u8]) -> std::result::Result<(), String> {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("a.csv");
        std::fs::write(&from, new).unwrap();
        write_ftp(&runtime(), &login(server), &from, "out/a.csv")
    }

    #[test]
    fn opendal_ftp_fetch_refuses_a_file_that_breaks_off() {
        let fetch = |manner: Manner, held: &[u8], path: &str| {
            let files: Files = Arc::new(Mutex::new(BTreeMap::from([(
                "/out/a.csv".to_string(),
                held.to_vec(),
            )])));
            let dir = tempfile::tempdir().unwrap();
            let to = dir.path().join("a.csv");
            let mut file = std::fs::File::create(&to).unwrap();
            read_ftp(&login(ftp_server(manner, &files)), path, &mut file)
                .map(|()| std::fs::read(&to).unwrap())
        };
        for held in [&b"id\n1\n2\n"[..], b""] {
            assert_eq!(
                fetch(Manner::Obliging, held, "out/a.csv"),
                Ok(held.to_vec())
            );
        }
        let said = fetch(Manner::SendsHalf, b"id\n1\n2\n", "out/a.csv").unwrap_err();
        assert!(
            said.contains("whole file") && said.contains("broke off"),
            "{said}"
        );
        let said = fetch(Manner::Obliging, b"", "out/b.csv").unwrap_err();
        assert!(said.contains("no such file"), "{said}");
    }

    #[test]
    fn opendal_ftp_put_replaces_a_file_or_leaves_it_alone() {
        let held = |bytes: &[u8]| BTreeMap::from([("/out/a.csv".to_string(), bytes.to_vec())]);
        for (manner, replaces) in [
            (Manner::Obliging, true),
            (Manner::RenamesOnlyToFreeNames, true),
            (Manner::KeepsPartsAsTheyAre, false),
            (Manner::RenamesNothing, false),
        ] {
            let files: Files = Arc::new(Mutex::new(held(b"old")));
            let sent = send(ftp_server(manner, &files), b"new");
            assert_eq!(sent.is_ok(), replaces, "{sent:?}");
            // Nothing is left beside the file either way.
            let expected = held(if replaces { b"new" } else { b"old" });
            assert_eq!(*files.lock().unwrap(), expected);
            if let Err(said) = sent {
                assert!(said.contains("rename refused"), "{said}");
            }
        }

        // The destination is a folder: `/out/a.csv/`.
        let inside = BTreeMap::from([("/out/a.csv/b.csv".to_string(), b"old".to_vec())]);
        let files: Files = Arc::new(Mutex::new(inside.clone()));
        let said = send(ftp_server(Manner::RenamesOnlyToFreeNames, &files), b"new").unwrap_err();
        assert!(said.contains("is a folder"), "{said}");
        assert_eq!(*files.lock().unwrap(), inside);

        let files = Files::default();
        send(ftp_server(Manner::RenamesOnlyToFreeNames, &files), b"").unwrap();
        assert_eq!(*files.lock().unwrap(), held(b""));

        let files = Files::default();
        let said = send(ftp_server(Manner::RenamesNothing, &files), b"new").unwrap_err();
        assert!(said.contains("rename refused"), "{said}");
        assert!(files.lock().unwrap().is_empty());
    }

    #[test]
    fn opendal_ftp_put_gives_up_on_a_silent_server() {
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Connections to it succeed, and nothing ever answers.
            let silent = TcpListener::bind("127.0.0.1:0").unwrap();
            let at = silent.local_addr().unwrap().to_string();
            done.send(send(at, b"new").is_err()).unwrap();
            // More than the sockets between the two will hold.
            let server = ftp_server(Manner::ReadsNothing, &Files::default());
            done.send(send(server, &vec![0; 64 << 20]).is_err())
                .unwrap();
        });
        for _ in 0..2 {
            assert_eq!(wait.recv_timeout(Duration::from_secs(30)), Ok(true));
        }
    }

    #[test]
    fn opendal_walk_ends_at_a_folder_the_server_refuses() {
        let server = ftp_server(Manner::Obliging, &Files::default());
        let dal = opendal::Operator::new(
            opendal::services::Ftp::default()
                .endpoint(&format!("ftp://{server}"))
                .user("anonymous")
                .password("anonymous"),
        )
        .unwrap();
        let rt = runtime();
        let walk = |folder: &str, recursive: bool| {
            rt.block_on(async {
                let limit = Duration::from_secs(20);
                tokio::time::timeout(limit, walk_folders(&dal, folder, recursive))
                    .await
                    .expect("the listing never ended")
            })
            .map(|found| -> Vec<String> { found.iter().map(|e| e.path().to_string()).collect() })
            .map_err(|(folder, _)| folder)
        };
        assert_eq!(walk("raw/", false), Ok(vec!["raw/a.csv".to_string()]));
        assert_eq!(walk("raw/empty/", true), Ok(vec![]));
        assert_eq!(walk("nowhere/", true), Err("nowhere/".to_string()));
        assert_eq!(walk("raw/", true), Err("raw/shut/".to_string()));
    }

    #[test]
    fn opendal_ftp_refuses_control_characters_before_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.csv");
        std::fs::write(&src, b"id\n1\n").unwrap();
        let dst = dir.path().join("out.csv");
        let rt = runtime();

        for bad in [
            "val\r\nDELE secret.csv",
            "val\nDELE secret.csv",
            "val\rDELE secret.csv",
            "val\0rest",
            "val\x1brest",
            "val\x7frest",
        ] {
            let mut bad_user = login(addr.clone());
            bad_user.username = bad.to_string();
            let err = sign_in_ftp(&bad_user).err().expect("refused username");
            assert!(err.contains("FTP username"), "{bad:?}: {err}");
            assert!(!err.contains("DELE"), "{bad:?}: {err}");

            let mut bad_pass = login(addr.clone());
            bad_pass.password = bad.to_string();
            let err = sign_in_ftp(&bad_pass).err().expect("refused password");
            assert!(err.contains("FTP password"), "{bad:?}: {err}");
            assert!(!err.contains("DELE"), "{bad:?}: {err}");

            let mut bad_server = login(format!("{addr}{bad}"));
            bad_server.username = "alice".to_string();
            let err = sign_in_ftp(&bad_server).err().expect("refused server");
            assert!(err.contains("FTP server address"), "{bad:?}: {err}");

            let mut out = std::fs::File::create(&dst).unwrap();
            let err = read_ftp(&login(addr.clone()), bad, &mut out).unwrap_err();
            assert!(err.contains("FTP path"), "{bad:?}: {err}");
            assert!(!err.contains("DELE"), "{bad:?}: {err}");

            let err = write_ftp(&rt, &login(addr.clone()), &src, bad).unwrap_err();
            assert!(err.contains("FTP path"), "{bad:?}: {err}");
            assert!(!err.contains("DELE"), "{bad:?}: {err}");
        }

        // None of the refused calls should have opened a TCP connection.
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn opendal_walk_refuses_control_characters_in_folder_and_listing() {
        let server = ftp_server(Manner::Obliging, &Files::default());
        let dal = opendal::Operator::new(
            opendal::services::Ftp::default()
                .endpoint(&format!("ftp://{server}"))
                .user("anonymous")
                .password("anonymous"),
        )
        .unwrap();
        let rt = runtime();

        let (at, err) = rt
            .block_on(walk_folders(&dal, "raw\r\nDELE a.csv/", true))
            .unwrap_err();
        assert_eq!(at, "");
        assert!(err.contains("control characters"), "{err}");

        for (folder, recursive) in [("tainted_dir/", true), ("tainted_file/", false)] {
            let (at, err) = rt
                .block_on(walk_folders(&dal, folder, recursive))
                .unwrap_err();
            assert_eq!(at, folder);
            assert!(err.contains("control characters"), "{err}");
        }
    }
}
