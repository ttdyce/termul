use anyhow::{Context, Result};
use nix::pty::{openpty, Winsize};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termul_core::SplitId;
use tokio::sync::mpsc;

/// Maximum buffered outbound PTY write bytes per split before rejecting with `WouldBlock`.
const MAX_WRITE_QUEUE_BYTES: usize = 2 * 1024 * 1024;

struct WriteQueue {
    chunks: VecDeque<Vec<u8>>,
    front_offset: usize,
    total_bytes: usize,
}

impl WriteQueue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            front_offset: 0,
            total_bytes: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn push(&mut self, data: &[u8]) -> std::io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.total_bytes.saturating_add(data.len()) > MAX_WRITE_QUEUE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "PTY write queue full",
            ));
        }
        self.total_bytes += data.len();
        self.chunks.push_back(data.to_vec());
        Ok(())
    }

    fn front_slice(&self) -> Option<&[u8]> {
        self.chunks.front().map(|c| &c[self.front_offset..])
    }

    fn consume(&mut self, n: usize) {
        self.front_offset += n;
        self.total_bytes = self.total_bytes.saturating_sub(n);
        if let Some(front) = self.chunks.front() {
            if self.front_offset >= front.len() {
                self.chunks.pop_front();
                self.front_offset = 0;
            }
        }
    }
}

pub struct PtyHandle {
    master_fd: Arc<OwnedFd>,
    wake_wr: OwnedFd,
    write_queue: Arc<Mutex<WriteQueue>>,
    shutdown_flag: Arc<AtomicBool>,
    reaped_flag: Arc<AtomicBool>,
    pub child_pid: i32,
    pub shell_pgid: i32,
}

impl PtyHandle {
    pub fn master_raw_fd(&self) -> i32 {
        self.master_fd.as_raw_fd()
    }

    pub fn master_fd_clone(&self) -> Arc<OwnedFd> {
        Arc::clone(&self.master_fd)
    }

    /// Enqueues `bytes` for non-blocking delivery to the PTY master by the I/O thread.
    /// Never blocks on the PTY kernel buffer (preventing Tokio event-loop deadlocks).
    pub fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.shutdown_flag.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "PTY is shutting down",
            ));
        }
        {
            let mut q = self
                .write_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            q.push(bytes)?;
        }
        self.signal_wake();
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master_fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Sends `SIGHUP` to the active foreground process group, shell process group, and child PID,
    /// and signals the I/O thread to shut down, close the master FD, and reap the child.
    pub fn send_sighup(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        if !self.reaped_flag.load(Ordering::Acquire) {
            signal_pty_processes(
                self.master_fd.as_raw_fd(),
                self.child_pid,
                self.shell_pgid,
                libc::SIGHUP,
            );
        }
        self.signal_wake();
    }

    fn signal_wake(&self) {
        let byte = 1u8;
        unsafe {
            let _ = libc::write(
                self.wake_wr.as_raw_fd(),
                (&byte as *const u8).cast::<libc::c_void>(),
                1,
            );
        }
    }
}

impl Drop for PtyHandle {
    fn drop(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        self.signal_wake();
    }
}

fn signal_pty_processes(master_fd: i32, child_pid: i32, shell_pgid: i32, sig: libc::c_int) {
    unsafe {
        let fg_pgid = libc::tcgetpgrp(master_fd);
        if fg_pgid > 0 && fg_pgid != shell_pgid {
            libc::kill(-fg_pgid, sig);
        }
        if shell_pgid > 0 {
            libc::kill(-shell_pgid, sig);
        }
        if child_pid > 0 {
            libc::kill(child_pid, sig);
        }
    }
}

fn set_cloexec(fd: i32) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: i32) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn create_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(rd.as_raw_fd())?;
    set_cloexec(wr.as_raw_fd())?;
    set_nonblock(rd.as_raw_fd())?;
    set_nonblock(wr.as_raw_fd())?;
    Ok((rd, wr))
}

fn drain_pipe(fd: i32) {
    let mut tmp = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, tmp.as_mut_ptr().cast::<libc::c_void>(), tmp.len()) };
        if n <= 0 {
            break;
        }
    }
}

/// Ensures `fd` has a numeric descriptor strictly greater than 2 so `Command`'s stdio setup
/// (which runs before `pre_exec` and overwrites fds 0..=2) cannot clobber it.
fn ensure_fd_above_stdio(fd: OwnedFd) -> std::io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd);
    }
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duped < 0 {
        return Err(std::io::Error::last_os_error());
    }
    drop(fd);
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

/// Spawns a POSIX PTY running `command` (or `default_shell` / `$SHELL`) in `cwd` and streams its output.
pub fn spawn_pty(
    cwd: &Path,
    command: Option<&[String]>,
    default_shell: Option<&str>,
    cols: u16,
    rows: u16,
    split_id: &SplitId,
) -> Result<(PtyHandle, mpsc::Receiver<Vec<u8>>)> {
    let ws = Winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&ws), None).context("openpty failed")?;

    // Set FD_CLOEXEC immediately so child processes never inherit unrelated PTY FDs.
    set_cloexec(pty.master.as_raw_fd()).context("set FD_CLOEXEC on PTY master")?;
    set_cloexec(pty.slave.as_raw_fd()).context("set FD_CLOEXEC on PTY slave")?;
    set_nonblock(pty.master.as_raw_fd()).context("set O_NONBLOCK on PTY master")?;

    let master_fd = Arc::new(pty.master);
    let slave_fd =
        ensure_fd_above_stdio(pty.slave).context("relocate PTY slave FD above stdio")?;
    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

    let (wake_rd, wake_wr) = create_wake_pipe().context("create PTY wakeup pipe")?;

    let effective_cwd = if cwd.is_dir() {
        cwd.to_path_buf()
    } else {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| std::path::PathBuf::from("/"))
    };

    let resolved_shell = default_shell
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("SHELL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "/bin/sh".to_string());
    let mut cmd = match command {
        Some(parts) if !parts.is_empty() => {
            let mut c = Command::new(&parts[0]);
            if parts.len() > 1 {
                c.args(&parts[1..]);
            }
            c
        }
        _ => Command::new(&resolved_shell),
    };

    cmd.current_dir(&effective_cwd)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("TERMUL", "1")
        .env("TERMUL_SPLIT_ID", split_id.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Safety: signal/close/setsid/ioctl(TIOCSCTTY)/dup2/fcntl are async-signal-safe syscalls.
    unsafe {
        cmd.pre_exec(move || {
            // Daemon ignores SIGHUP; restore default disposition for child shells.
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            if master_raw > 2 {
                libc::close(master_raw);
            }
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0 as libc::c_int) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            for fd in 0..=2 {
                if libc::dup2(slave_raw, fd) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Ensure stdio FDs never retain FD_CLOEXEC.
                let _ = libc::fcntl(fd, libc::F_SETFD, 0);
            }
            if slave_raw > 2 {
                libc::close(slave_raw);
            }
            Ok(())
        });
    }

    let child = cmd.spawn().context("failed to spawn PTY child")?;
    let child_pid = child.id() as i32;
    let shell_pgid = child_pid;
    drop(slave_fd);

    let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
    let write_queue = Arc::new(Mutex::new(WriteQueue::new()));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let reaped_flag = Arc::new(AtomicBool::new(false));

    let io_master = Arc::clone(&master_fd);
    let io_write_queue = Arc::clone(&write_queue);
    let io_shutdown = Arc::clone(&shutdown_flag);
    let io_reaped = Arc::clone(&reaped_flag);

    let spawn_res = std::thread::Builder::new()
        .name(format!("pty-io-{}", split_id.as_str()))
        .spawn(move || {
            run_pty_io_loop(
                io_master,
                wake_rd,
                io_write_queue,
                io_shutdown,
                io_reaped,
                child,
                child_pid,
                shell_pgid,
                tx,
            );
        });

    if let Err(err) = spawn_res {
        // Avoid leaking an orphan/zombie child if thread creation fails.
        signal_pty_processes(master_fd.as_raw_fd(), child_pid, shell_pgid, libc::SIGKILL);
        unsafe {
            let mut status: libc::c_int = 0;
            libc::waitpid(child_pid, &mut status, 0);
        }
        return Err(err).context("failed to spawn pty io thread");
    }

    Ok((
        PtyHandle {
            master_fd,
            wake_wr,
            write_queue,
            shutdown_flag,
            reaped_flag,
            child_pid,
            shell_pgid,
        },
        rx,
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_pty_io_loop(
    master_fd: Arc<OwnedFd>,
    wake_rd: OwnedFd,
    write_queue: Arc<Mutex<WriteQueue>>,
    shutdown_flag: Arc<AtomicBool>,
    reaped_flag: Arc<AtomicBool>,
    mut child: std::process::Child,
    child_pid: i32,
    shell_pgid: i32,
    tx: mpsc::Sender<Vec<u8>>,
) {
    let raw_master = master_fd.as_raw_fd();
    let raw_wake = wake_rd.as_raw_fd();
    let mut buf = [0u8; 16 * 1024];

    'io: loop {
        if shutdown_flag.load(Ordering::Acquire) {
            break 'io;
        }

        let has_pending_write = !write_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();

        let mut pollfds = [
            libc::pollfd {
                fd: raw_wake,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: raw_master,
                events: libc::POLLIN | if has_pending_write { libc::POLLOUT } else { 0 },
                revents: 0,
            },
        ];

        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break 'io;
        }

        if (pollfds[0].revents & libc::POLLIN) != 0 {
            drain_pipe(raw_wake);
            if shutdown_flag.load(Ordering::Acquire) {
                break 'io;
            }
        }

        if (pollfds[1].revents & libc::POLLOUT) != 0 {
            let mut q = write_queue.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(slice) = q.front_slice() {
                let n = unsafe {
                    libc::write(raw_master, slice.as_ptr().cast::<libc::c_void>(), slice.len())
                };
                if n > 0 {
                    q.consume(n as usize);
                } else if n == 0 {
                    // Guard against infinite spin on zero-byte write.
                    drop(q);
                    break 'io;
                } else {
                    let err = std::io::Error::last_os_error();
                    let raw = err.raw_os_error();
                    if raw == Some(libc::EINTR) {
                        continue;
                    }
                    if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) {
                        break;
                    }
                    drop(q);
                    break 'io;
                }
            }
        }

        if (pollfds[1].revents & libc::POLLIN) != 0 {
            loop {
                if shutdown_flag.load(Ordering::Acquire) {
                    break 'io;
                }
                let n = unsafe {
                    libc::read(raw_master, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                };
                if n > 0 {
                    let mut chunk = buf[..n as usize].to_vec();
                    // Deliver with backpressure while staying interruptible on shutdown.
                    loop {
                        match tx.try_send(chunk) {
                            Ok(()) => break,
                            Err(mpsc::error::TrySendError::Closed(_)) => break 'io,
                            Err(mpsc::error::TrySendError::Full(returned)) => {
                                chunk = returned;
                                if shutdown_flag.load(Ordering::Acquire) {
                                    break 'io;
                                }
                                let mut wfd = libc::pollfd {
                                    fd: raw_wake,
                                    events: libc::POLLIN,
                                    revents: 0,
                                };
                                let _ = unsafe { libc::poll(&mut wfd, 1, 5) };
                                if (wfd.revents & libc::POLLIN) != 0 {
                                    drain_pipe(raw_wake);
                                    if shutdown_flag.load(Ordering::Acquire) {
                                        break 'io;
                                    }
                                }
                            }
                        }
                    }
                } else if n == 0 {
                    break 'io;
                } else {
                    let err = std::io::Error::last_os_error();
                    let raw = err.raw_os_error();
                    if raw == Some(libc::EINTR) {
                        continue;
                    }
                    if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) {
                        break;
                    }
                    // EIO is normal on Linux when the slave PTY closes.
                    break 'io;
                }
            }
        } else if (pollfds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            break 'io;
        }
    }

    let forced_shutdown = shutdown_flag.load(Ordering::Acquire);
    let fg_pgid = unsafe { libc::tcgetpgrp(raw_master) };

    // Release our reference to the master FD BEFORE reaping so the kernel tears down
    // the PTY pair and delivers SIGHUP to the controlling terminal's foreground group.
    drop(master_fd);
    drop(wake_rd);
    drop(tx);

    reap_child(
        &mut child,
        child_pid,
        shell_pgid,
        fg_pgid,
        forced_shutdown,
        &reaped_flag,
    );
}

fn reap_child(
    child: &mut std::process::Child,
    child_pid: i32,
    shell_pgid: i32,
    fg_pgid: i32,
    forced_shutdown: bool,
    reaped_flag: &AtomicBool,
) {
    if forced_shutdown {
        unsafe {
            if fg_pgid > 0 && fg_pgid != shell_pgid {
                libc::kill(-fg_pgid, libc::SIGHUP);
            }
            if shell_pgid > 0 {
                libc::kill(-shell_pgid, libc::SIGHUP);
            }
            if child_pid > 0 {
                libc::kill(child_pid, libc::SIGHUP);
            }
        }
    }

    let grace = if forced_shutdown {
        Duration::from_millis(300)
    } else {
        Duration::from_millis(500)
    };
    let deadline = Instant::now() + grace;

    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                reaped_flag.store(true, Ordering::Release);
                return;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                reaped_flag.store(true, Ordering::Release);
                return;
            }
        }
    }

    // Escalate to SIGKILL so a SIGHUP-ignoring process never leaks a thread or zombie.
    unsafe {
        if fg_pgid > 0 && fg_pgid != shell_pgid {
            libc::kill(-fg_pgid, libc::SIGKILL);
        }
        if shell_pgid > 0 {
            libc::kill(-shell_pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    reaped_flag.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_master_has_cloexec_and_nonblock_and_clean_shutdown() {
        let sid = SplitId::from("test-pty-cloexec");
        let cmd = vec!["/bin/sh".to_string(), "-c".to_string(), "trap '' HUP; sleep 30".to_string()];
        let (pty, _rx) = spawn_pty(Path::new("/tmp"), Some(&cmd), None, 80, 24, &sid).unwrap();

        let fd_flags = unsafe { libc::fcntl(pty.master_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        let fl_flags = unsafe { libc::fcntl(pty.master_raw_fd(), libc::F_GETFL) };
        assert!(fl_flags >= 0 && (fl_flags & libc::O_NONBLOCK) != 0);

        // Non-blocking write returns immediately even with large payload to a sleeping child.
        let payload = vec![b'x'; 64 * 1024];
        pty.write(&payload).unwrap();

        // Explicit shutdown must terminate even a SIGHUP-ignoring child cleanly without hanging.
        let reaped = Arc::clone(&pty.reaped_flag);
        pty.send_sighup();
        drop(pty);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !reaped.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(reaped.load(Ordering::Acquire), "child should be reaped after shutdown");
    }

    #[test]
    fn write_queue_enforces_max_cap() {
        let mut q = WriteQueue::new();
        let big = vec![b'a'; MAX_WRITE_QUEUE_BYTES];
        assert!(q.push(&big).is_ok());
        let err = q.push(b"x").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn default_shell_override_spawns_configured_shell() {
        let sid = SplitId::from("test-default-shell");
        let (pty, mut rx) =
            spawn_pty(Path::new("/tmp"), None, Some("/bin/sh"), 80, 24, &sid).unwrap();
        pty.write(b"echo TERMUL_SHELL_OK\nexit\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut captured = Vec::new();
        while Instant::now() < deadline {
            if let Ok(chunk) = rx.try_recv() {
                captured.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&captured).contains("TERMUL_SHELL_OK") {
                    break;
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            String::from_utf8_lossy(&captured).contains("TERMUL_SHELL_OK"),
            "expected output from configured default_shell /bin/sh, got: {:?}",
            String::from_utf8_lossy(&captured)
        );
    }
}
