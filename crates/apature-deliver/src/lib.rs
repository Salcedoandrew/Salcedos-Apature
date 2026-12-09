//! Delivery: push finished JPEGs to a desk over FTP, FTPS (explicit TLS) or
//! SFTP. One `Target` describes where; the password or key passphrase is
//! handed in at send time and never stored here (the app keeps it in the
//! macOS Keychain). Every file is written to a temporary name and renamed
//! when complete, so a desk's watch folder never picks up a half file.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// A folder on this Mac or a mounted share: a NAS, a desk's SMB share,
    /// or the Google Drive / OneDrive / Dropbox desktop sync folder. `dir`
    /// is the folder path; host, port and user are unused.
    Folder,
    Ftp,
    /// FTP with explicit TLS (AUTH TLS) on the usual port 21.
    Ftps,
    Sftp,
}

/// Where photos go. `dir` is the remote folder, absolute or relative to the
/// login folder; empty means the login folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub dir: String,
    /// SFTP only: a private key file; empty = password login.
    #[serde(default)]
    pub key_file: Option<PathBuf>,
}

impl Target {
    pub fn default_port(kind: Kind) -> u16 {
        match kind {
            Kind::Ftp | Kind::Ftps => 21,
            Kind::Sftp => 22,
            Kind::Folder => 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DeliverError {
    #[error("connect to {0}: {1}")]
    Connect(String, String),
    #[error("login as {0} failed: {1}")]
    Login(String, String),
    #[error("remote folder {0}: {1}")]
    Folder(String, String),
    #[error("{0}: {1}")]
    File(PathBuf, String),
    #[error("SFTP server {0}: {1}")]
    HostKey(String, String),
}

#[derive(Clone, Debug)]
pub enum Event {
    Started { index: usize },
    Sent { index: usize, bytes: u64 },
    Failed { index: usize, error: String },
    Finished,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub sent: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub bytes: u64,
    pub elapsed_secs: f64,
    /// The send was cancelled: unsent files are in `failed` with reason
    /// "cancelled", which the UI shows distinctly from real failures.
    pub cancelled: bool,
}

/// Network timeouts for a delivery. Production defaults: 10 s to connect,
/// 30 s for any single read or write, so a hung server produces an error
/// instead of stalling a delivery (or the Settings test button) forever.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    pub io: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect: Duration::from_secs(10),
            io: Duration::from_secs(30),
        }
    }
}

/// A cancellation flag shared between the UI and a running send. Cheap to
/// clone; [`CancelToken::cancel`] from any thread stops the send at the
/// next file, retry, or chunk boundary.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        CancelToken(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

pub const CANCELLED: &str = "cancelled";

/// The remote path for a local file: `dir` + the file name, with `/` joins.
pub fn remote_path(dir: &str, local: &Path) -> String {
    let name = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = dir.trim().trim_end_matches('/');
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

trait Remote {
    fn put(&mut self, local: &Path, remote: &str, cancel: &CancelToken) -> Result<u64, String>;
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String>;
}

struct Ftp(suppaftp::NativeTlsFtpStream);

impl Remote for Ftp {
    fn put(&mut self, local: &Path, remote: &str, cancel: &CancelToken) -> Result<u64, String> {
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        // suppaftp streams the file itself, so there is no chunk boundary
        // to check mid-file; the io timeout bounds a stalled transfer,
        // and the send loop checks the token before the next file.
        let mut f = std::fs::File::open(local).map_err(|e| e.to_string())?;
        let n = self.0.put_file(remote, &mut f).map_err(|e| e.to_string())?;
        Ok(n)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.0.rename(from, to).map_err(|e| e.to_string())
    }
}

struct Sftp {
    _session: ssh2::Session,
    sftp: ssh2::Sftp,
}

impl Remote for Sftp {
    fn put(&mut self, local: &Path, remote: &str, cancel: &CancelToken) -> Result<u64, String> {
        let mut src = std::fs::File::open(local).map_err(|e| e.to_string())?;
        let mut dst = self
            .sftp
            .create(Path::new(remote))
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 1 << 16];
        let mut total = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(CANCELLED.into());
            }
            let n = src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            total += n as u64;
        }
        Ok(total)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.sftp
            .rename(
                Path::new(from),
                Path::new(to),
                Some(ssh2::RenameFlags::OVERWRITE),
            )
            .map_err(|e| e.to_string())
    }
}

struct LocalFolder;

impl Remote for LocalFolder {
    fn put(&mut self, local: &Path, remote: &str, cancel: &CancelToken) -> Result<u64, String> {
        let dst = Path::new(remote);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        // `fs::copy` opens the destination with truncate and follows a
        // symlink there, so a `.<name>.part…` name someone else created
        // would redirect this copy over their target. Open exclusively
        // instead: the part name is ours alone, and if it exists we fail
        // rather than overwrite whatever is behind it.
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)
            .map_err(|e| e.to_string())?;
        let mut src = std::fs::File::open(local).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 1 << 16];
        let mut total = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(CANCELLED.into());
            }
            let n = src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            total += n as u64;
        }
        out.sync_all().map_err(|e| e.to_string())?;
        Ok(total)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        std::fs::rename(from, to).map_err(|e| e.to_string())
    }
}

/// Base64 without padding, the way ssh prints SHA256 fingerprints.
fn base64_nopad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let byte = |i: usize| chunk.get(i).copied().unwrap_or(0) as u32;
        let n = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

/// Host-key algorithms for the key types `known_hosts` lists for this
/// host and port (hashed entries too), in OpenSSH's order; empty if none.
fn host_key_algorithms(sess: &ssh2::Session, known_hosts: &str, host: &str, port: u16) -> String {
    let mut types = Vec::new();
    for line in known_hosts.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with('@') {
            continue;
        }
        let Some(ty) = line.split_whitespace().nth(1) else {
            continue;
        };
        let Ok(mut one) = sess.known_hosts() else {
            continue;
        };
        // With a dummy key, a listed host reads as a mismatch, not unknown.
        if one.read_str(line, ssh2::KnownHostFileKind::OpenSSH).is_ok()
            && !matches!(
                one.check_port(host, port, &[0]),
                ssh2::CheckResult::NotFound
            )
        {
            types.push(ty.to_string());
        }
    }
    const ORDER: [(&str, &str); 6] = [
        ("ssh-ed25519", "ssh-ed25519"),
        ("ecdsa-sha2-nistp256", "ecdsa-sha2-nistp256"),
        ("ecdsa-sha2-nistp384", "ecdsa-sha2-nistp384"),
        ("ecdsa-sha2-nistp521", "ecdsa-sha2-nistp521"),
        ("ssh-rsa", "rsa-sha2-512,rsa-sha2-256,ssh-rsa"),
        ("ssh-dss", "ssh-dss"),
    ];
    ORDER
        .iter()
        .filter(|(t, _)| types.iter().any(|x| x == t))
        .map(|(_, a)| *a)
        .collect::<Vec<_>>()
        .join(",")
}

/// Check an SFTP server's host key against `known_hosts` text (the user's
/// `~/.ssh/known_hosts`, the file `ssh` itself uses). Fails closed: a
/// server that isn't listed, or whose key changed, is refused. Hashed
/// entries work: each line is fed to libssh2 on its own, markers and
/// unreadable lines are skipped rather than failing the whole file.
fn check_host_key(
    sess: &ssh2::Session,
    known_hosts: &str,
    host: &str,
    port: u16,
    key: &[u8],
    user: &str,
    fingerprint: &str,
) -> Result<(), DeliverError> {
    let addr = format!("{host}:{port}");
    let err = |m: String| DeliverError::Connect(addr.clone(), m);
    let mut kh = sess.known_hosts().map_err(|e| err(e.to_string()))?;
    for line in known_hosts.lines().map(str::trim) {
        // Markers (@cert-authority, @revoked) and lines libssh2 can't read
        // are skipped rather than failing the whole file.
        if !line.is_empty() && !line.starts_with('#') && !line.starts_with('@') {
            let _ = kh.read_str(line, ssh2::KnownHostFileKind::OpenSSH);
        }
    }
    let ssh_cmd = if port == 22 {
        format!("ssh {user}@{host}")
    } else {
        format!("ssh -p {port} {user}@{host}")
    };
    match kh.check_port(host, port, key) {
        ssh2::CheckResult::Match => Ok(()),
        ssh2::CheckResult::NotFound => Err(err(format!(
            "{host} is not in ~/.ssh/known_hosts (server key {fingerprint}); \
             connect to it once with `{ssh_cmd}` to record the key, then retry"
        ))),
        ssh2::CheckResult::Mismatch => Err(err(format!(
            "host key for {host} does NOT match ~/.ssh/known_hosts (server key {fingerprint}); \
             refusing to connect — if the server was replaced on purpose, update known_hosts first"
        ))),
        ssh2::CheckResult::Failure => Err(err(format!(
            "could not check the host key for {host} against ~/.ssh/known_hosts"
        ))),
    }
}

/// Check the SFTP server's host key against ~/.ssh/known_hosts before any
/// login. A mismatch fails, and so does an unknown host: the first trust has
/// to come from a real ssh client recording the key, not from us accepting
/// whatever a first connection presents.
fn verify_host_key(
    sess: &ssh2::Session,
    target: &Target,
    known_hosts: &str,
) -> Result<(), DeliverError> {
    let (key, _) = sess.host_key().ok_or_else(|| {
        DeliverError::Connect(
            format!("{}:{}", target.host, target.port),
            "server presented no host key".into(),
        )
    })?;
    let fingerprint = sess
        .host_key_hash(ssh2::HashType::Sha256)
        .map(|h| format!("SHA256:{}", base64_nopad(h)))
        .unwrap_or_else(|| "SHA256:unknown".into());
    check_host_key(
        sess,
        known_hosts,
        &target.host,
        target.port,
        key,
        &target.user,
        &fingerprint,
    )
}

/// Counter so two probes in one process never share a name even if the
/// clock has not moved between calls.
static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A probe name unique to this call: process id, wall-clock time, and a
/// per-process counter. The folder test must never touch a file that was
/// already there, so the name cannot be fixed.
fn unique_probe_path(dir: &Path) -> PathBuf {
    let n = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".apature-write-test-{}-{}-{}",
        std::process::id(),
        nanos,
        n
    ))
}

/// Counter so two deliveries from this process never share a part name.
static PART_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A part name unique to this delivery: two app instances delivering the
/// same file must not share one `.part` file, or the SFTP rename with
/// OVERWRITE would publish a byte-interleaved file with no error.
///
/// The process id and counter alone are guessable, and a part name that can
/// be guessed is one a local attacker can pre-create (as a symlink, say)
/// before the copy opens it. Wall-clock nanoseconds make it unpredictable,
/// the same way [`unique_probe_path`] does for the write probe.
fn unique_part_name(base: &str, name: &str) -> String {
    let n = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    remote_path(
        base,
        Path::new(&format!(".{name}.part{}-{nanos}-{n}", std::process::id())),
    )
}

/// Turn the server's answer to `TYPE I` into a delivery error: silently
/// continuing in ASCII mode corrupts binary files.
fn set_binary_type(result: Result<(), suppaftp::FtpError>, addr: &str) -> Result<(), DeliverError> {
    result.map_err(|e| {
        DeliverError::Connect(addr.to_string(), format!("set binary transfer type: {e}"))
    })
}

/// Resolve `addr` and open a TCP connection bounded by `timeout`, with
/// read/write timeouts set for everything after.
fn tcp_connect(addr: &str, timeouts: Timeouts) -> Result<TcpStream, DeliverError> {
    let err = |e: std::io::Error| DeliverError::Connect(addr.to_string(), e.to_string());
    let mut last: Option<std::io::Error> = None;
    let addrs = addr.to_socket_addrs().map_err(err)?;
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeouts.connect) {
            Ok(s) => {
                s.set_read_timeout(Some(timeouts.io)).map_err(err)?;
                s.set_write_timeout(Some(timeouts.io)).map_err(err)?;
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no address for host")
    })))
}

fn connect(target: &Target, secret: &str) -> Result<Box<dyn Remote>, DeliverError> {
    connect_timed(target, secret, Timeouts::default())
}

fn connect_timed(
    target: &Target,
    secret: &str,
    timeouts: Timeouts,
) -> Result<Box<dyn Remote>, DeliverError> {
    let addr = format!("{}:{}", target.host, target.port);
    match target.kind {
        Kind::Folder => {
            let dir = Path::new(target.dir.trim());
            if target.dir.trim().is_empty() {
                return Err(DeliverError::Folder(
                    target.dir.clone(),
                    "no folder set".into(),
                ));
            }
            std::fs::create_dir_all(dir)
                .map_err(|e| DeliverError::Folder(target.dir.clone(), e.to_string()))?;
            // Writable? A read-only share fails here, not mid-send. The
            // probe is created exclusively under a unique name, so a file
            // that was already there (or a symlink to one) is never
            // truncated or removed; only this call's probe is deleted.
            // A collision on the unique name is retried with a fresh one.
            let mut probe = None;
            let mut last_err = None;
            for _ in 0..8 {
                let candidate = unique_probe_path(dir);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(_) => {
                        probe = Some(candidate);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        last_err = Some(e);
                    }
                    Err(e) => {
                        return Err(DeliverError::Folder(target.dir.clone(), e.to_string()));
                    }
                }
            }
            let Some(probe) = probe else {
                return Err(DeliverError::Folder(
                    target.dir.clone(),
                    last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "could not create probe file".into()),
                ));
            };
            let _ = std::fs::remove_file(&probe);
            Ok(Box::new(LocalFolder))
        }
        Kind::Ftp | Kind::Ftps => {
            // suppaftp 10 supports connect_timeout plus get_ref() timeouts
            // and a passive-stream builder, so control and data
            // connections are both bounded.
            let stream = tcp_connect(&addr, timeouts)?;
            let mut s = suppaftp::NativeTlsFtpStream::connect_with_stream(stream)
                .map_err(|e| DeliverError::Connect(addr.clone(), e.to_string()))?
                .passive_stream_builder(move |a| {
                    let s = TcpStream::connect_timeout(&a, timeouts.connect)
                        .map_err(suppaftp::FtpError::ConnectionError)?;
                    s.set_read_timeout(Some(timeouts.io))
                        .map_err(suppaftp::FtpError::ConnectionError)?;
                    s.set_write_timeout(Some(timeouts.io))
                        .map_err(suppaftp::FtpError::ConnectionError)?;
                    Ok(s)
                });
            if target.kind == Kind::Ftps {
                let tls = suppaftp::native_tls::TlsConnector::new()
                    .map_err(|e| DeliverError::Connect(addr.clone(), e.to_string()))?;
                s = s
                    .into_secure(suppaftp::NativeTlsConnector::from(tls), &target.host)
                    .map_err(|e| DeliverError::Connect(addr.clone(), e.to_string()))?;
            }
            s.login(&target.user, &secret.to_string())
                .map_err(|e| DeliverError::Login(target.user.clone(), e.to_string()))?;
            // A hello that leaves the control connection in ASCII mode
            // would let the server rewrite line endings and corrupt every
            // file, so a refused TYPE I is a failed delivery, not a shrug.
            set_binary_type(s.transfer_type(suppaftp::types::FileType::Binary), &addr)?;
            if !target.dir.trim().is_empty() {
                // Create the folder if the desk lets us; then it must exist.
                let _ = s.mkdir(target.dir.trim());
                s.cwd(target.dir.trim())
                    .map_err(|e| DeliverError::Folder(target.dir.clone(), e.to_string()))?;
            }
            Ok(Box::new(Ftp(s)))
        }
        Kind::Sftp => {
            let tcp = tcp_connect(&addr, timeouts)?;
            let mut sess = ssh2::Session::new()
                .map_err(|e| DeliverError::Connect(addr.clone(), e.to_string()))?;
            sess.set_timeout(timeouts.io.as_millis().min(u32::MAX as u128) as u32);
            sess.set_tcp_stream(tcp);
            let known = std::env::var_os("HOME")
                .map(|h| Path::new(&h).join(".ssh/known_hosts"))
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default();
            // Ask the server for the kind of key known_hosts has for it, so
            // the key `ssh` saved is the one we get to compare.
            let algos = host_key_algorithms(&sess, &known, &target.host, target.port);
            if !algos.is_empty() {
                let _ = sess.method_pref(ssh2::MethodType::HostKey, &algos);
            }
            sess.handshake()
                .map_err(|e| DeliverError::Connect(addr.clone(), e.to_string()))?;
            verify_host_key(&sess, target, &known)?;
            match &target.key_file {
                Some(key) => sess
                    .userauth_pubkey_file(
                        &target.user,
                        None,
                        key,
                        Some(secret).filter(|s| !s.is_empty()),
                    )
                    .map_err(|e| DeliverError::Login(target.user.clone(), e.to_string()))?,
                None => sess
                    .userauth_password(&target.user, secret)
                    .map_err(|e| DeliverError::Login(target.user.clone(), e.to_string()))?,
            }
            let sftp = sess
                .sftp()
                .map_err(|e| DeliverError::Connect(addr.clone(), e.to_string()))?;
            if !target.dir.trim().is_empty() {
                let d = Path::new(target.dir.trim());
                if sftp.stat(d).is_err() {
                    sftp.mkdir(d, 0o755)
                        .map_err(|e| DeliverError::Folder(target.dir.clone(), e.to_string()))?;
                }
            }
            Ok(Box::new(Sftp {
                _session: sess,
                sftp,
            }))
        }
    }
}

/// Connect, log in and open the folder; nothing is sent.
pub fn test_connection(target: &Target, secret: &str) -> Result<(), DeliverError> {
    connect(target, secret).map(|_| ())
}

/// [`test_connection`] with explicit timeouts (tests use short ones).
pub fn test_connection_timed(
    target: &Target,
    secret: &str,
    timeouts: Timeouts,
) -> Result<(), DeliverError> {
    connect_timed(target, secret, timeouts).map(|_| ())
}

/// Send every file; each lands under a per-process-unique `.name.part…`
/// name and is renamed on completion.
pub fn send(
    target: &Target,
    secret: &str,
    files: &[PathBuf],
    on_event: impl FnMut(Event),
) -> Result<Report, DeliverError> {
    send_cancellable(target, secret, files, &CancelToken::new(), on_event)
}

/// [`send`] with a cancellation token. The token is checked before
/// connecting, before each file, before each retry (the retry sleep is
/// interruptible), and between chunks inside SFTP/folder puts. On
/// cancel, unsent files are reported failed with reason
/// [`CANCELLED`], `Report.cancelled` is set, and `Finished` still
/// fires. Non-cancel failures keep the existing three-try behaviour.
pub fn send_cancellable(
    target: &Target,
    secret: &str,
    files: &[PathBuf],
    cancel: &CancelToken,
    mut on_event: impl FnMut(Event),
) -> Result<Report, DeliverError> {
    let t0 = Instant::now();
    let mut report = Report::default();
    if cancel.is_cancelled() {
        for (index, f) in files.iter().enumerate() {
            report.failed.push((f.clone(), CANCELLED.into()));
            on_event(Event::Failed {
                index,
                error: CANCELLED.into(),
            });
        }
        report.cancelled = true;
        report.elapsed_secs = t0.elapsed().as_secs_f64();
        on_event(Event::Finished);
        return Ok(report);
    }
    let mut remote = connect(target, secret)?;
    // After cwd on FTP the folder is current, so names are relative there;
    // SFTP has no cwd, so names carry the folder.
    let base = match target.kind {
        Kind::Sftp | Kind::Folder => target.dir.clone(),
        _ => String::new(),
    };
    for (index, f) in files.iter().enumerate() {
        if cancel.is_cancelled() {
            report.cancelled = true;
            for (i, rest) in files.iter().enumerate().skip(index) {
                report.failed.push((rest.clone(), CANCELLED.into()));
                on_event(Event::Failed {
                    index: i,
                    error: CANCELLED.into(),
                });
            }
            break;
        }
        on_event(Event::Started { index });
        let final_name = remote_path(&base, f);
        // One part name per file for this process: the retry loop reuses
        // it (put truncates), and the rename on success removes it, so
        // cleanup is exactly as before — just no longer shared between
        // processes.
        let part = {
            let name = f
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            unique_part_name(&base, &name)
        };
        // Three tries per file; a failed try reconnects first, since a
        // dropped FTP data connection usually takes the control one with it.
        let mut result: Result<u64, String> = Err(String::new());
        for attempt in 1..=3u32 {
            if cancel.is_cancelled() {
                result = Err(CANCELLED.into());
                break;
            }
            if attempt > 1 {
                // Interruptible backoff: a cancel during the sleep stops
                // the retry instead of waiting it out.
                let until = Instant::now() + Duration::from_secs(attempt as u64);
                while Instant::now() < until && !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if cancel.is_cancelled() {
                    result = Err(CANCELLED.into());
                    break;
                }
                match connect(target, secret) {
                    Ok(r) => remote = r,
                    Err(e) => {
                        result = Err(format!("reconnect: {e}"));
                        continue;
                    }
                }
            }
            result = remote
                .put(f, &part, cancel)
                .and_then(|n| remote.rename(&part, &final_name).map(|_| n));
            match &result {
                Ok(_) => break,
                Err(e) if e == CANCELLED => break,
                Err(e) => log::warn!(
                    "delivery try {attempt}/3 failed {} → {}: {e}",
                    f.display(),
                    target.host
                ),
            }
        }
        if matches!(&result, Err(e) if e == CANCELLED) {
            report.cancelled = true;
        }
        match result {
            Ok(n) => {
                report.sent += 1;
                report.bytes += n;
                log::info!("delivered {} → {}:{}", f.display(), target.host, final_name);
                on_event(Event::Sent { index, bytes: n });
            }
            Err(e) => {
                log::warn!("delivery failed {} → {}: {e}", f.display(), target.host);
                report.failed.push((f.clone(), e.clone()));
                on_event(Event::Failed { index, error: e });
            }
        }
    }
    report.elapsed_secs = t0.elapsed().as_secs_f64();
    on_event(Event::Finished);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_delivery_sends_every_file_whole_and_leaves_no_parts() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("A.JPG");
        let b = t.path().join("B.JPG");
        std::fs::write(&a, b"first photo").unwrap();
        std::fs::write(&b, vec![7u8; 100_000]).unwrap();
        let desk = t.path().join("desk");
        std::fs::create_dir(&desk).unwrap();
        let target = Target {
            name: "Desk".into(),
            kind: Kind::Folder,
            host: String::new(),
            port: 0,
            user: String::new(),
            dir: desk.to_string_lossy().into_owned(),
            key_file: None,
        };
        let mut events = Vec::new();
        let r = send(&target, "", &[a.clone(), b.clone()], |e| events.push(e)).unwrap();
        assert_eq!((r.sent, r.failed.len(), r.bytes), (2, 0, 100_011));
        assert_eq!(std::fs::read(desk.join("A.JPG")).unwrap(), b"first photo");
        assert_eq!(
            std::fs::read(desk.join("B.JPG")).unwrap(),
            vec![7u8; 100_000]
        );
        let mut names: Vec<String> = std::fs::read_dir(&desk)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["A.JPG", "B.JPG"], "no .part or probe files left");
        assert!(a.exists() && b.exists(), "originals stay");
        assert!(matches!(events.last(), Some(Event::Finished)));
    }

    #[test]
    fn a_pre_cancelled_send_sends_nothing_and_reports_cancelled() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("A.JPG");
        let b = t.path().join("B.JPG");
        std::fs::write(&a, b"first").unwrap();
        std::fs::write(&b, b"second").unwrap();
        let desk = t.path().join("desk");
        let target = folder_target(&desk);
        let token = CancelToken::new();
        token.cancel();
        let mut events = Vec::new();
        let r = send_cancellable(&target, "", &[a, b], &token, |e| events.push(e)).unwrap();
        assert_eq!(r.sent, 0);
        assert!(r.cancelled);
        assert_eq!(r.failed.len(), 2);
        assert!(r.failed.iter().all(|(_, e)| e == CANCELLED));
        assert!(matches!(events.last(), Some(Event::Finished)));
        assert!(!desk.join("A.JPG").exists(), "nothing was sent");
    }

    #[test]
    fn cancelling_mid_send_stops_before_the_next_file() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("A.JPG");
        let b = t.path().join("B.JPG");
        std::fs::write(&a, b"first").unwrap();
        std::fs::write(&b, b"second").unwrap();
        let desk = t.path().join("desk");
        let target = folder_target(&desk);
        let token = CancelToken::new();
        let stop = token.clone();
        let r = send_cancellable(&target, "", &[a, b], &token, |e| {
            if matches!(e, Event::Sent { index: 0, .. }) {
                stop.cancel();
            }
        })
        .unwrap();
        assert_eq!(r.sent, 1);
        assert!(r.cancelled);
        assert_eq!(r.failed.len(), 1);
        assert_eq!(r.failed[0].1, CANCELLED);
        assert!(desk.join("A.JPG").exists());
        assert!(
            !desk.join("B.JPG").exists(),
            "the second file never started"
        );
    }

    #[test]
    fn a_hung_server_times_out_instead_of_stalling() {
        // 10.255.255.1 is non-routable: the connect either times out at
        // our budget or fails fast as unreachable — either way it must
        // come back as a Connect error well inside the budget.
        let target = Target {
            name: "hung".into(),
            kind: Kind::Sftp,
            host: "10.255.255.1".into(),
            port: 22,
            user: "me".into(),
            dir: String::new(),
            key_file: None,
        };
        let t0 = Instant::now();
        let got = test_connection_timed(
            &target,
            "",
            Timeouts {
                connect: Duration::from_millis(300),
                io: Duration::from_millis(300),
            },
        );
        assert!(matches!(got, Err(DeliverError::Connect(..))), "{got:?}");
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "connect returned in {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn sftp_host_keys_must_be_known_and_match() {
        // ssh-ed25519 blobs with 32 bytes of 0x01 and of 0x02.
        let blob = |b: u8| {
            let mut v = vec![0, 0, 0, 11];
            v.extend_from_slice(b"ssh-ed25519");
            v.extend_from_slice(&[0, 0, 0, 32]);
            v.extend_from_slice(&[b; 32]);
            v
        };
        let known = "# comment\n\
            @cert-authority *.example ssh-ed25519 AAAA\n\
            desk.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB\n\
            [alt.example]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB\n\
            garbage line\n";
        let sess = ssh2::Session::new().unwrap();
        let check = |host: &str, port: u16, key: &[u8]| {
            check_host_key(&sess, known, host, port, key, "me", "SHA256:test")
        };
        assert!(check("desk.example", 22, &blob(1)).is_ok());
        assert!(check("alt.example", 2222, &blob(1)).is_ok());
        let changed = check("desk.example", 22, &blob(2)).unwrap_err().to_string();
        assert!(changed.contains("does NOT match"), "{changed}");
        let unknown = check("other.example", 22, &blob(1))
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("ssh me@other.example"), "{unknown}");
        // The port matters: alt.example on 22 isn't the listed server.
        assert!(check("alt.example", 22, &blob(1)).is_err());
        // The algorithms asked for follow what is listed for that host.
        assert_eq!(
            host_key_algorithms(&sess, known, "desk.example", 22),
            "ssh-ed25519"
        );
        assert_eq!(host_key_algorithms(&sess, known, "other.example", 22), "");
        let rsa = "desk.example ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC7\n";
        let both = format!("{known}{rsa}");
        let a = host_key_algorithms(&sess, &both, "desk.example", 22);
        assert!(
            a == "ssh-ed25519" || a.starts_with("ssh-ed25519,rsa-sha2-512"),
            "{a}"
        );
        // No known_hosts at all: refused.
        assert!(
            check_host_key(&sess, "", "desk.example", 22, &blob(1), "me", "SHA256:test").is_err()
        );
    }

    #[test]
    fn remote_paths_join_with_slashes() {
        assert_eq!(remote_path("", Path::new("/a/b/X.JPG")), "X.JPG");
        assert_eq!(
            remote_path("/incoming/", Path::new("/a/X.JPG")),
            "/incoming/X.JPG"
        );
        assert_eq!(remote_path("photos", Path::new("X.JPG")), "photos/X.JPG");
    }

    #[test]
    fn folder_send_lands_files_under_final_names() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let a = src.path().join("IMG_0001.JPG");
        let b = src.path().join("IMG_0002.JPG");
        std::fs::write(&a, vec![3u8; 10_000]).unwrap();
        std::fs::write(&b, vec![9u8; 2_500]).unwrap();
        let target = Target {
            name: "folder test".into(),
            kind: Kind::Folder,
            host: String::new(),
            port: Target::default_port(Kind::Folder),
            user: String::new(),
            dir: out.path().to_string_lossy().into_owned(),
            key_file: None,
        };
        let rep = send(&target, "", &[a, b], |_| {}).unwrap();
        assert_eq!(rep.sent, 2);
        assert!(rep.failed.is_empty(), "failures: {:?}", rep.failed);
        assert_eq!(rep.bytes, 12_500);
        assert_eq!(
            std::fs::read(out.path().join("IMG_0001.JPG")).unwrap(),
            vec![3u8; 10_000]
        );
        assert_eq!(
            std::fs::read(out.path().join("IMG_0002.JPG")).unwrap(),
            vec![9u8; 2_500]
        );
        // Only the two final names: no `.part` file is left behind.
        let mut names: Vec<String> = std::fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["IMG_0001.JPG", "IMG_0002.JPG"]);
    }

    fn folder_target(dir: &std::path::Path) -> Target {
        Target {
            name: "folder test".into(),
            kind: Kind::Folder,
            host: String::new(),
            port: Target::default_port(Kind::Folder),
            user: String::new(),
            dir: dir.to_string_lossy().into_owned(),
            key_file: None,
        }
    }

    #[test]
    fn folder_probe_leaves_an_existing_probe_file_alone() {
        let out = tempfile::tempdir().unwrap();
        let probe = out.path().join(".apature-write-test");
        std::fs::write(&probe, b"someone else's file").unwrap();
        let target = folder_target(out.path());
        assert!(test_connection(&target, "").is_ok());
        assert_eq!(
            std::fs::read(&probe).unwrap(),
            b"someone else's file",
            "the preexisting probe file must survive the connection test"
        );
        // And no probe of ours is left behind either.
        let names: Vec<String> = std::fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![".apature-write-test"]);
    }

    #[test]
    #[cfg(unix)]
    fn folder_probe_does_not_follow_a_symlink() {
        let out = tempfile::tempdir().unwrap();
        let victim = out.path().join("victim.txt");
        std::fs::write(&victim, b"do not truncate me").unwrap();
        std::os::unix::fs::symlink(&victim, out.path().join(".apature-write-test")).unwrap();
        let target = folder_target(out.path());
        assert!(test_connection(&target, "").is_ok());
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not truncate me",
            "the symlink target must survive the connection test"
        );
        assert!(
            std::fs::symlink_metadata(out.path().join(".apature-write-test"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    #[cfg(unix)]
    fn folder_part_name_is_unpredictable_and_never_follows_a_symlink() {
        // The part name carries pid + clock + counter, so two deliveries in
        // the same process differ (the old name only used pid + counter).
        let a = unique_part_name("", "IMG_0001.JPG");
        let b = unique_part_name("", "IMG_0001.JPG");
        assert_ne!(a, b, "part names must not repeat: {a} {b}");

        // A symlink sitting at the part name must not be followed: the copy
        // opens its destination exclusively, so the victim keeps its bytes.
        let out = tempfile::tempdir().unwrap();
        let src = out.path().join("IMG_0001.JPG");
        std::fs::write(&src, b"new pixels").unwrap();
        let victim = out.path().join("victim.txt");
        std::fs::write(&victim, b"do not overwrite me").unwrap();
        let part = out.path().join("part");
        std::os::unix::fs::symlink(&victim, &part).unwrap();
        let err = LocalFolder
            .put(&src, part.to_str().unwrap(), &CancelToken::new())
            .expect_err("an existing part name must not be followed");
        assert!(!err.is_empty());
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not overwrite me",
            "the symlink target must keep its bytes"
        );
    }

    #[test]
    fn a_refused_binary_transfer_type_fails_the_connection() {
        // Finding P1-4: `TYPE I` used to be discarded with `let _ =`, which
        // let an ASCII-mode connection corrupt every file silently.
        let ok: Result<(), suppaftp::FtpError> = Ok(());
        assert!(set_binary_type(ok, "desk.local:21").is_ok());
        let refused = Err(suppaftp::FtpError::UnexpectedResponse(
            suppaftp::types::Response::new(
                suppaftp::Status::BadCommand,
                b"TYPE I not understood".to_vec(),
            ),
        ));
        let err = set_binary_type(refused, "desk.local:21").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("binary transfer type"), "{msg}");
        assert!(msg.contains("500"), "{msg}");
    }

    #[test]
    fn folder_probe_leaves_nothing_behind() {
        let out = tempfile::tempdir().unwrap();
        let target = folder_target(out.path());
        assert!(test_connection(&target, "").is_ok());
        assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);
    }

    /// Runs only with a local FTP server: `APATURE_FTP_TEST=host:port:user:pass:dir`.
    #[test]
    fn ftp_round_trip_when_a_server_is_given() {
        let Ok(spec) = std::env::var("APATURE_FTP_TEST") else {
            return;
        };
        let p: Vec<&str> = spec.splitn(5, ':').collect();
        let target = Target {
            name: "test".into(),
            kind: Kind::Ftp,
            host: p[0].into(),
            port: p[1].parse().unwrap(),
            user: p[2].into(),
            dir: p[4].into(),
            key_file: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("TEST-001.JPG");
        std::fs::write(&f, vec![7u8; 100_000]).unwrap();
        let mut events = 0;
        let rep = send(&target, p[3], &[f], |_| events += 1).unwrap();
        assert_eq!(rep.sent, 1);
        assert_eq!(rep.bytes, 100_000);
        assert!(events >= 3);
    }
}
