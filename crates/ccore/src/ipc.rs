//! Local Unix domain socket IPC, daemon locking/lifecycle, and OS signals.
//!
//! What this module does:
//! - Binds and connects ONLY to the local Unix domain socket at `paths::socket_path()`.
//! - Uses an exclusive advisory `flock` (`O_CLOEXEC`, `0o600`) to prevent duplicate daemons.
//! - Sets `umask(0o077)` around socket bind and `0o600` permissions on socket and PID files.
//! - Auto-spawns ONLY the current `termul` executable with the single argument `"daemon"`.
//! - Sends `SIGTERM`/`SIGKILL` during `kill-server` ONLY after confirming the PID belongs to
//!   a `termul` process (preventing PID-reuse kills of unrelated processes).
//! - Receives POSIX termination signals (`SIGTERM`, `SIGINT`, `SIGHUP`, `SIGQUIT`).
//!
//! What this module refuses to do:
//! - Never opens TCP, UDP, or IP sockets.
//! - Never spawns any binary other than `std::env::current_exe()`.

use crate::paths;
use crate::policy;
use anyhow::{bail, Context, Result};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, Signal, SignalKind};

/// Connected local Unix domain socket stream.
pub struct IpcStream(UnixStream);

impl IpcStream {
    /// Splits the stream into independent async read and write halves.
    pub fn into_split(self) -> (IpcReader, IpcWriter) {
        let (reader, writer) = self.0.into_split();
        (IpcReader(reader), IpcWriter(writer))
    }
}

/// Async read half of an `IpcStream`.
pub struct IpcReader(OwnedReadHalf);

impl AsyncRead for IpcReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

/// Async write half of an `IpcStream`.
pub struct IpcWriter(OwnedWriteHalf);

impl AsyncWrite for IpcWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[derive(Debug)]
struct DaemonLock(OwnedFd);

impl Drop for DaemonLock {
    fn drop(&mut self) {
        // OS CALL: POSIX/BSD `flock(2)` releases our advisory lock before the fd closes.
        // SAFETY: `self.0` is an open file descriptor owned by this struct.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_daemon_lock(lock_path: &Path) -> Result<DaemonLock> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(policy::PRIVATE_FILE_MODE)
        .custom_flags(libc::O_CLOEXEC)
        .open(lock_path)
        .with_context(|| format!("failed to open daemon lock file {}", lock_path.display()))?;

    // OS CALL: `flock(fd, LOCK_EX | LOCK_NB)` acquires a non-blocking exclusive lock.
    // SAFETY: `file` is open and valid for the duration of this call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK)
            || err.raw_os_error() == Some(libc::EAGAIN)
        {
            bail!(
                "termul daemon is already running (lock held at {})",
                lock_path.display()
            );
        }
        return Err(err).context("flock failed on daemon lock file");
    }

    Ok(DaemonLock(OwnedFd::from(file)))
}

fn bind_socket_private(sock: &Path) -> Result<UnixListener> {
    // OS CALL: POSIX `umask(2)` restricts new socket file mode to owner-only while binding
    // so the socket is never momentarily accessible to other local users.
    // SAFETY: `umask` takes a single mode integer and cannot fail.
    let prev_umask = unsafe { libc::umask(0o077) };
    let bind_result = UnixListener::bind(sock);
    unsafe {
        libc::umask(prev_umask);
    }

    let listener =
        bind_result.with_context(|| format!("failed to bind unix socket {}", sock.display()))?;
    let perm = std::fs::Permissions::from_mode(policy::PRIVATE_FILE_MODE);
    let _ = std::fs::set_permissions(sock, perm);
    Ok(listener)
}

/// Bound daemon Unix socket together with its exclusive lock and PID file paths.
pub struct DaemonSocket {
    listener: UnixListener,
    sock_path: PathBuf,
    pid_path: PathBuf,
    lock_path: PathBuf,
    _lock: DaemonLock,
}

impl DaemonSocket {
    /// Ensures the socket directory is private (`0o700`), acquires the daemon lock,
    /// clears any stale socket, binds `paths::socket_path()`, and writes the PID file.
    pub fn bind() -> Result<Self> {
        let sock = paths::socket_path();
        if !paths::socket_path_within_limit(&sock) {
            bail!(
                "socket path is {} bytes, exceeding this platform's {}-byte Unix socket limit: {}",
                sock.as_os_str().as_encoded_bytes().len(),
                paths::MAX_SOCKET_PATH_BYTES,
                sock.display()
            );
        }

        let pid_file = paths::pid_path_for_socket(&sock);
        let lock_file = paths::lock_path_for_socket(&sock);

        if let Some(parent) = sock.parent() {
            paths::ensure_dir_mode(parent, policy::PRIVATE_DIR_MODE)?;
        }

        let lock = acquire_daemon_lock(&lock_file)?;

        if sock.symlink_metadata().is_ok() {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                bail!("termul daemon is already running at {}", sock.display());
            }
            let _ = std::fs::remove_file(&sock);
        }

        let listener = bind_socket_private(&sock)?;
        let _ = std::fs::write(&pid_file, std::process::id().to_string());
        let perm = std::fs::Permissions::from_mode(policy::PRIVATE_FILE_MODE);
        let _ = std::fs::set_permissions(&pid_file, perm);

        Ok(Self {
            listener,
            sock_path: sock,
            pid_path: pid_file,
            lock_path: lock_file,
            _lock: lock,
        })
    }

    /// Returns the bound Unix socket path (for logging).
    pub fn socket_path(&self) -> &Path {
        &self.sock_path
    }

    /// Accepts the next local client connection.
    pub async fn accept(&self) -> io::Result<IpcStream> {
        let (stream, _addr) = self.listener.accept().await?;
        Ok(IpcStream(stream))
    }

    /// Stops accepting new connections, waits briefly so queued replies can flush,
    /// runs `on_shutdown` (checkpointing state and signaling PTYs), and removes
    /// the socket, PID, and lock files.
    pub async fn shutdown_and_cleanup<F: FnOnce()>(self, on_shutdown: F) {
        let DaemonSocket {
            listener,
            sock_path,
            pid_path,
            lock_path,
            _lock,
        } = self;
        drop(listener);
        tokio::time::sleep(Duration::from_millis(15)).await;
        on_shutdown();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_file(&pid_path);
        let _ = std::fs::remove_file(&lock_path);
        drop(_lock);
    }
}

/// Signals delivered to the background daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonSignal {
    Terminate,
    Interrupt,
    Hangup,
}

/// Async listener for daemon POSIX signals (`SIGTERM`, `SIGINT`, `SIGHUP`).
pub struct DaemonSignals {
    sigterm: Signal,
    sigint: Signal,
    sighup: Signal,
}

impl DaemonSignals {
    pub fn register() -> Result<Self> {
        Ok(Self {
            sigterm: signal(SignalKind::terminate())?,
            sigint: signal(SignalKind::interrupt())?,
            sighup: signal(SignalKind::hangup())?,
        })
    }

    pub async fn next(&mut self) -> DaemonSignal {
        tokio::select! {
            _ = self.sigterm.recv() => DaemonSignal::Terminate,
            _ = self.sigint.recv() => DaemonSignal::Interrupt,
            _ = self.sighup.recv() => DaemonSignal::Hangup,
        }
    }
}

/// Async listener for interactive client POSIX signals (`SIGTERM`, `SIGHUP`, `SIGQUIT`).
pub struct ClientSignals {
    sigterm: Signal,
    sighup: Signal,
    sigquit: Signal,
}

impl ClientSignals {
    pub fn register() -> Result<Self> {
        Ok(Self {
            sigterm: signal(SignalKind::terminate())?,
            sighup: signal(SignalKind::hangup())?,
            sigquit: signal(SignalKind::quit())?,
        })
    }

    pub async fn next(&mut self) {
        tokio::select! {
            _ = self.sigterm.recv() => {}
            _ = self.sighup.recv() => {}
            _ = self.sigquit.recv() => {}
        }
    }
}

/// Connects to an already-running daemon at `paths::socket_path()`.
/// Does not spawn a daemon.
pub async fn connect_to_daemon() -> io::Result<IpcStream> {
    let sock = paths::socket_path();
    let stream = UnixStream::connect(&sock).await?;
    Ok(IpcStream(stream))
}

/// Connects to the running daemon, or spawns the current `termul` binary with
/// the single argument `"daemon"` detached in its own session (`setsid`).
pub async fn connect_or_spawn_daemon() -> Result<IpcStream> {
    let sock = paths::socket_path();
    if let Ok(stream) = UnixStream::connect(&sock).await {
        return Ok(IpcStream(stream));
    }

    let exe = std::env::current_exe().context("cannot locate current termul binary")?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // OS CALL: POSIX `setsid(2)` places the child daemon in its own session so
    // closing the user's terminal window does not kill it.
    // SAFETY: `setsid` is async-signal-safe and takes no pointers.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("failed to auto-spawn termul daemon")?;

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(stream) = UnixStream::connect(&sock).await {
            let _ = child.try_wait();
            return Ok(IpcStream(stream));
        }
        if let Ok(Some(status)) = child.try_wait() {
            if let Ok(stream) = UnixStream::connect(&sock).await {
                return Ok(IpcStream(stream));
            }
            bail!(
                "termul daemon exited prematurely ({status}) before creating socket at {}",
                sock.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.try_wait();
            bail!(
                "timed out waiting for termul daemon socket at {}",
                sock.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Reads the daemon PID from `paths::pid_path()`, ignoring invalid values or PID <= 1.
pub fn read_daemon_pid() -> Option<i32> {
    let pid_file = paths::pid_path();
    let content = std::fs::read_to_string(&pid_file).ok()?;
    let pid = content.trim().parse::<i32>().ok()?;
    if pid > 1 {
        Some(pid)
    } else {
        None
    }
}

/// Returns `true` if `pid` currently exists in the process table.
pub fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // OS CALL: `kill(pid, 0)` checks process existence without sending a signal.
    // SAFETY: Takes two integers and does not dereference any pointers.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Verifies that `pid` belongs to a `termul` binary so `kill-server` cannot
/// accidentally signal an unrelated process if a PID was reused.
pub fn is_termul_process(pid: i32) -> bool {
    if pid <= 1 || pid == std::process::id() as i32 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            let first_arg = match cmdline.split(|b| *b == 0).next() {
                Some(slice) => slice,
                None => &[],
            };
            let arg0 = String::from_utf8_lossy(first_arg);
            if let Some(base) = arg0.rsplit('/').next() {
                if base.contains("termul") {
                    return true;
                }
            }
        }
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            if comm.trim().contains("termul") {
                return true;
            }
        }
        false
    }

    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn proc_pidpath(
                pid: libc::c_int,
                buffer: *mut libc::c_void,
                buffersize: u32,
            ) -> libc::c_int;
        }
        let mut buf = [0u8; 4096];
        // OS CALL: macOS `proc_pidpath` retrieves the executable path for `pid`.
        // SAFETY: `buf` is a writable 4096-byte buffer and `buf.len() as u32` matches it.
        let rc = unsafe {
            proc_pidpath(
                pid as libc::c_int,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len() as u32,
            )
        };
        if rc > 0 && (rc as usize) <= buf.len() {
            let path = String::from_utf8_lossy(&buf[..rc as usize]);
            if let Some(base) = path.rsplit('/').next() {
                if base.contains("termul") {
                    return true;
                }
            }
        }
        false
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// Checks whether the daemon socket and PID have finished shutting down.
/// Removes leftover socket/PID files when confirmed stopped.
pub async fn check_and_cleanup_if_stopped(pid: Option<i32>) -> bool {
    let sock = paths::socket_path();
    let pid_file = paths::pid_path();

    let sock_exists = sock.exists();
    let pid_exists = pid_file.exists();
    let files_gone = !sock_exists && !pid_exists;

    let sock_closed = if !sock_exists {
        true
    } else {
        UnixStream::connect(&sock).await.is_err()
    };

    let pid_gone = match pid {
        Some(p) => !is_pid_alive(p),
        None => true,
    };

    if files_gone || (sock_closed && pid_gone) {
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&pid_file);
        return true;
    }
    false
}

/// Sends `SIGTERM` (and after 1.5s, `SIGKILL`) to `pid` ONLY if it is alive and
/// confirmed to be a `termul` process, then cleans up socket/PID files.
pub async fn force_stop_daemon_pid(pid: i32) -> bool {
    if !is_pid_alive(pid) || !is_termul_process(pid) {
        return false;
    }

    // OS CALL: POSIX `kill(pid, SIGTERM)` requests graceful daemon shutdown.
    // SAFETY: `pid` was verified alive and owned by a `termul` binary above.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }

    let term_deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < term_deadline && is_pid_alive(pid) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    if is_pid_alive(pid) && is_termul_process(pid) {
        // OS CALL: POSIX `kill(pid, SIGKILL)` terminates a hung daemon process.
        // SAFETY: `pid` was re-verified alive and owned by a `termul` binary above.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < kill_deadline && is_pid_alive(pid) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    let _ = std::fs::remove_file(paths::socket_path());
    let _ = std::fs::remove_file(paths::pid_path());
    true
}

/// Removes stale daemon socket/PID files if either exists.
/// Returns `true` if at least one file was present.
pub fn cleanup_stale_daemon_files() -> bool {
    let sock = paths::socket_path();
    let pid_file = paths::pid_path();
    if sock.exists() || pid_file.exists() {
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&pid_file);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn acquire_daemon_lock_rejects_second_holder_and_sets_cloexec() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ccore-lock-test-{}-{now}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("termul.lock");

        let fd1 = acquire_daemon_lock(&lock).expect("first lock should succeed");
        // OS CALL: `fcntl(fd, F_GETFD)` reads descriptor flags to verify `FD_CLOEXEC`.
        // SAFETY: `fd1.0` is an open owned descriptor.
        let flags = unsafe { libc::fcntl(fd1.0.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);

        let err = acquire_daemon_lock(&lock).expect_err("second lock must fail");
        assert!(err.to_string().contains("already running"));

        drop(fd1);
        let fd2 = acquire_daemon_lock(&lock).expect("lock should succeed after drop");
        drop(fd2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
