//! POSIX pseudo-terminal (PTY) spawning and non-blocking I/O multiplexer.
//!
//! What this module does:
//! - Spawns the user's shell inside a POSIX PTY (`openpty` + `setsid` + `TIOCSCTTY`).
//! - Runs ONE shared background `pty-mux` thread using `poll(2)` to read/write all
//!   PTYs without blocking the async event loop.
//! - Provides safe shell argument quoting (`write_shell_command`) that strips control
//!   characters (`\0`, `\r`, `\n`) before sending commands into a shell PTY.
//! - Sets `FD_CLOEXEC` and `O_NONBLOCK` on PTY master descriptors so child processes
//!   never inherit other splits' PTYs.
//!
//! What this module refuses to do:
//! - In production builds, `spawn_shell_pty` ONLY spawns a shell resolved from
//!   `default_shell` (validated to contain no whitespace/control chars), `$SHELL`,
//!   or `/bin/sh` — never arbitrary executable argv.
//! - `spawn_command_pty_for_test` is compiled ONLY for tests (`cfg(test)` or `testing`).

use crate::policy;
use anyhow::{Context, Result};
use nix::pty::{openpty, Winsize};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Maximum reads per PTY per poll cycle so a noisy pane cannot starve others.
const MAX_READS_PER_TURN: usize = 4;

/// Event emitted from the shared `pty-mux` thread to the daemon event loop.
#[derive(Debug)]
pub enum PtyEvent {
    Output {
        split_id: String,
        pty_id: u64,
        bytes: Vec<u8>,
    },
    Exited {
        split_id: String,
        pty_id: u64,
    },
}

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

    fn push(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.total_bytes.saturating_add(data.len()) > policy::MAX_PTY_WRITE_QUEUE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "PTY write queue full",
            ));
        }
        self.total_bytes += data.len();
        self.chunks.push_back(data.to_vec());
        Ok(())
    }

    fn front_slice(&self) -> Option<&[u8]> {
        let front = self.chunks.front()?;
        Some(&front[self.front_offset..])
    }

    fn consume(&mut self, count: usize) {
        self.front_offset += count;
        self.total_bytes = self.total_bytes.saturating_sub(count);
        if let Some(front) = self.chunks.front() {
            if self.front_offset >= front.len() {
                self.chunks.pop_front();
                self.front_offset = 0;
            }
        }
    }
}

/// Handle to a running PTY managed by the shared `pty-mux` thread.
pub struct PtyHandle {
    master_fd: Arc<OwnedFd>,
    wake_wr: Arc<OwnedFd>,
    write_queue: Arc<Mutex<WriteQueue>>,
    shutdown_flag: Arc<AtomicBool>,
    reaped_flag: Arc<AtomicBool>,
    pub child_pid: i32,
    pub shell_pgid: i32,
}

impl PtyHandle {
    /// Returns the raw master file descriptor number (for inspection/tests).
    pub fn master_raw_fd(&self) -> i32 {
        self.master_fd.as_raw_fd()
    }

    /// Clones a reference-counted handle to the master file descriptor.
    pub fn master_fd_clone(&self) -> Arc<OwnedFd> {
        Arc::clone(&self.master_fd)
    }

    /// Returns the active foreground process group ID attached to this PTY.
    pub fn foreground_pgid(&self) -> i32 {
        // OS CALL: POSIX `tcgetpgrp(3)` returns the foreground process group of a terminal fd.
        // SAFETY: `self.master_fd` is an open owned PTY master descriptor.
        unsafe { libc::tcgetpgrp(self.master_fd.as_raw_fd()) }
    }

    /// Enqueues raw user keystrokes/bytes for non-blocking delivery to the PTY master.
    pub fn write_user_input(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.shutdown_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "PTY is shutting down",
            ));
        }
        {
            let mut queue = match self.write_queue.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            queue.push(bytes)?;
        }
        signal_wake(&self.wake_wr);
        Ok(())
    }

    /// Formats `args` with strict POSIX single-quoting (after stripping `\0`, `\r`, `\n`)
    /// and enqueues the resulting command line plus `\n` to the running shell PTY.
    pub fn write_shell_command(&self, args: &[String]) -> io::Result<()> {
        if args.is_empty() {
            return Ok(());
        }
        let mut line = String::new();
        for (idx, arg) in args.iter().enumerate() {
            if idx > 0 {
                line.push(' ');
            }
            line.push_str(&shell_quote_arg(arg));
        }
        line.push('\n');
        self.write_user_input(line.as_bytes())
    }

    /// Updates the terminal window size (`TIOCSWINSZ`) on the PTY master.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // OS CALL: `ioctl(fd, TIOCSWINSZ, &ws)` notifies the kernel PTY driver of new dimensions.
        // SAFETY: `self.master_fd` is valid and `ws` is a properly initialized `libc::winsize`.
        let rc = unsafe { libc::ioctl(self.master_fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Sends `SIGHUP` to the foreground process group, shell process group, and child PID,
    /// then wakes the mux thread to close the PTY and reap the child process.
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
        signal_wake(&self.wake_wr);
    }
}

impl Drop for PtyHandle {
    fn drop(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        signal_wake(&self.wake_wr);
    }
}

/// Quotes a single shell argument safely using POSIX single quotes when needed,
/// stripping embedded NUL, CR, and LF bytes first so no extra command line can be injected.
pub fn shell_quote_arg(arg: &str) -> String {
    let mut clean = String::with_capacity(arg.len());
    for ch in arg.chars() {
        if ch != '\0' && ch != '\r' && ch != '\n' {
            clean.push(ch);
        }
    }

    let is_safe_bare = !clean.is_empty()
        && clean.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'@' | b':')
        });

    if is_safe_bare {
        clean
    } else {
        let escaped = clean.replace('\'', "'\"'\"'");
        format!("'{escaped}'")
    }
}

fn signal_wake(wake_wr: &OwnedFd) {
    let byte: u8 = 1;
    // OS CALL: POSIX `write(2)` writes 1 byte to our internal non-blocking wake pipe.
    // SAFETY: `wake_wr` is valid and `byte` is a 1-byte stack variable.
    unsafe {
        let _ = libc::write(
            wake_wr.as_raw_fd(),
            (&byte as *const u8).cast::<libc::c_void>(),
            1,
        );
    }
}

fn signal_pty_processes(master_fd: i32, child_pid: i32, shell_pgid: i32, sig: libc::c_int) {
    // OS CALL: `tcgetpgrp` and `kill` deliver `sig` to the PTY's foreground and shell groups.
    // SAFETY: Negative PIDs target process groups; only positive pgid/pid values are signaled.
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

fn set_cloexec(fd: i32) -> io::Result<()> {
    // OS CALL: `fcntl(F_GETFD / F_SETFD)` enables `FD_CLOEXEC`.
    // SAFETY: Caller passes a valid open file descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: i32) -> io::Result<()> {
    // OS CALL: `fcntl(F_GETFL / F_SETFL)` enables `O_NONBLOCK`.
    // SAFETY: Caller passes a valid open file descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // OS CALL: POSIX `pipe(2)` creates a unidirectional internal wakeup pipe.
    // SAFETY: `fds` has space for exactly 2 `c_int` values.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe(2)` succeeded and returned two fresh, uniquely owned descriptors.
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
        // OS CALL: POSIX `read(2)` drains pending wakeup bytes from the non-blocking pipe.
        // SAFETY: `tmp` is writable for `tmp.len()` bytes.
        let n = unsafe { libc::read(fd, tmp.as_mut_ptr().cast::<libc::c_void>(), tmp.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn ensure_fd_above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd);
    }
    // OS CALL: `fcntl(F_DUPFD_CLOEXEC, 3)` relocates the slave fd above stdin/stdout/stderr (0..=2).
    // SAFETY: `fd` is open; on success `duped` is a newly created descriptor we immediately wrap.
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    drop(fd);
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

fn resolve_shell_path(default_shell: Option<&str>) -> String {
    if let Some(raw) = default_shell {
        let trimmed = raw.trim();
        let valid = !trimmed.is_empty()
            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control());
        if valid {
            return trimmed.to_string();
        }
    }
    if let Ok(env_shell) = std::env::var("SHELL") {
        let trimmed = env_shell.trim();
        let valid = !trimmed.is_empty()
            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control());
        if valid {
            return trimmed.to_string();
        }
    }
    "/bin/sh".to_string()
}

fn resolve_effective_cwd(cwd: &Path) -> PathBuf {
    if cwd.is_dir() {
        return cwd.to_path_buf();
    }
    if let Some(home) = crate::host_info::home_dir() {
        if home.is_dir() {
            return home;
        }
    }
    PathBuf::from("/")
}

enum PtySink {
    #[cfg(any(test, feature = "testing"))]
    Raw(mpsc::Sender<Vec<u8>>),
    Daemon {
        split_id: String,
        pty_id: u64,
        event_tx: mpsc::Sender<PtyEvent>,
    },
}

struct MuxEntry {
    master_fd: Arc<OwnedFd>,
    write_queue: Arc<Mutex<WriteQueue>>,
    shutdown_flag: Arc<AtomicBool>,
    reaped_flag: Arc<AtomicBool>,
    child: Child,
    shell_pgid: i32,
    sink: PtySink,
    pending_chunk: Option<Vec<u8>>,
}

struct ReapingChild {
    child: Child,
    shell_pgid: i32,
    fg_pgid: i32,
    deadline: Instant,
    reaped_flag: Arc<AtomicBool>,
}

struct PtyMux {
    wake_wr: Arc<OwnedFd>,
    incoming: Arc<Mutex<Vec<MuxEntry>>>,
}

fn global_pty_mux() -> Result<&'static PtyMux> {
    static MUX: OnceLock<PtyMux> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());

    if let Some(m) = MUX.get() {
        return Ok(m);
    }
    let _guard = match INIT_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(m) = MUX.get() {
        return Ok(m);
    }

    let (wake_rd, wake_wr) = create_wake_pipe().context("create shared PTY mux wakeup pipe")?;
    let wake_wr = Arc::new(wake_wr);
    let incoming: Arc<Mutex<Vec<MuxEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let mux_incoming = Arc::clone(&incoming);

    std::thread::Builder::new()
        .name("pty-mux".to_string())
        .spawn(move || run_pty_mux_loop(wake_rd, mux_incoming))
        .context("failed to spawn shared pty-mux thread")?;

    let _ = MUX.set(PtyMux { wake_wr, incoming });
    Ok(MUX.get().expect("MUX just initialized"))
}

fn spawn_pty_common(
    cwd: &Path,
    command: Option<&[String]>,
    default_shell: Option<&str>,
    cols: u16,
    rows: u16,
    split_id: &str,
    sink: PtySink,
) -> Result<PtyHandle> {
    let mux = global_pty_mux()?;

    let ws = Winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&ws), None).context("openpty failed")?;

    set_cloexec(pty.master.as_raw_fd()).context("set FD_CLOEXEC on PTY master")?;
    set_cloexec(pty.slave.as_raw_fd()).context("set FD_CLOEXEC on PTY slave")?;
    set_nonblock(pty.master.as_raw_fd()).context("set O_NONBLOCK on PTY master")?;

    let master_fd = Arc::new(pty.master);
    let slave_fd =
        ensure_fd_above_stdio(pty.slave).context("relocate PTY slave FD above stdio")?;
    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

    let effective_cwd = resolve_effective_cwd(cwd);
    let mut cmd = match command {
        Some(parts) if !parts.is_empty() => {
            let mut c = Command::new(&parts[0]);
            if parts.len() > 1 {
                c.args(&parts[1..]);
            }
            c
        }
        _ => Command::new(resolve_shell_path(default_shell)),
    };

    cmd.current_dir(&effective_cwd)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("TERMUL", "1")
        .env("TERMUL_SPLIT_ID", split_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // OS CALL: Before execing the shell, restore default SIGHUP, create a new session,
    // make the PTY slave the controlling terminal, and wire stdin/stdout/stderr (0..=2) to it.
    // SAFETY: `signal`, `close`, `setsid`, `ioctl(TIOCSCTTY)`, `dup2`, and `fcntl` are
    // async-signal-safe POSIX calls using valid integer file descriptors.
    unsafe {
        cmd.pre_exec(move || {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            if master_raw > 2 {
                libc::close(master_raw);
            }
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0 as libc::c_int) == -1 {
                return Err(io::Error::last_os_error());
            }
            for fd in 0..=2 {
                if libc::dup2(slave_raw, fd) == -1 {
                    return Err(io::Error::last_os_error());
                }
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

    let write_queue = Arc::new(Mutex::new(WriteQueue::new()));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let reaped_flag = Arc::new(AtomicBool::new(false));

    {
        let mut guard = match mux.incoming.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.push(MuxEntry {
            master_fd: Arc::clone(&master_fd),
            write_queue: Arc::clone(&write_queue),
            shutdown_flag: Arc::clone(&shutdown_flag),
            reaped_flag: Arc::clone(&reaped_flag),
            child,
            shell_pgid,
            sink,
            pending_chunk: None,
        });
    }
    signal_wake(&mux.wake_wr);

    Ok(PtyHandle {
        master_fd,
        wake_wr: Arc::clone(&mux.wake_wr),
        write_queue,
        shutdown_flag,
        reaped_flag,
        child_pid,
        shell_pgid,
    })
}

/// Spawns a shell PTY that streams output and exit notifications over `event_tx`
/// on the shared `pty-mux` thread.
pub fn spawn_shell_pty(
    cwd: &Path,
    default_shell: Option<&str>,
    cols: u16,
    rows: u16,
    split_id: &str,
    pty_id: u64,
    event_tx: mpsc::Sender<PtyEvent>,
) -> Result<PtyHandle> {
    spawn_pty_common(
        cwd,
        None,
        default_shell,
        cols,
        rows,
        split_id,
        PtySink::Daemon {
            split_id: split_id.to_string(),
            pty_id,
            event_tx,
        },
    )
}

/// Spawns an arbitrary command PTY returning a raw byte receiver.
/// Compiled ONLY for tests (`cfg(test)` or `--features testing`).
#[cfg(any(test, feature = "testing"))]
pub fn spawn_command_pty_for_test(
    cwd: &Path,
    command: Option<&[String]>,
    default_shell: Option<&str>,
    cols: u16,
    rows: u16,
    split_id: &str,
) -> Result<(PtyHandle, mpsc::Receiver<Vec<u8>>)> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
    let handle = spawn_pty_common(
        cwd,
        command,
        default_shell,
        cols,
        rows,
        split_id,
        PtySink::Raw(tx),
    )?;
    Ok((handle, rx))
}

enum SendOutcome {
    Sent,
    Full(Vec<u8>),
    Closed,
}

fn try_send_chunk(sink: &PtySink, chunk: Vec<u8>) -> SendOutcome {
    match sink {
        #[cfg(any(test, feature = "testing"))]
        PtySink::Raw(tx) => match tx.try_send(chunk) {
            Ok(()) => SendOutcome::Sent,
            Err(mpsc::error::TrySendError::Full(bytes)) => SendOutcome::Full(bytes),
            Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
        },
        PtySink::Daemon {
            split_id,
            pty_id,
            event_tx,
        } => {
            let ev = PtyEvent::Output {
                split_id: split_id.clone(),
                pty_id: *pty_id,
                bytes: chunk,
            };
            match event_tx.try_send(ev) {
                Ok(()) => SendOutcome::Sent,
                Err(mpsc::error::TrySendError::Full(PtyEvent::Output { bytes, .. })) => {
                    SendOutcome::Full(bytes)
                }
                Err(mpsc::error::TrySendError::Full(_)) => unreachable!(),
                Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
            }
        }
    }
}

fn finish_entry(
    entry: MuxEntry,
    pending_exits: &mut Vec<(String, u64, mpsc::Sender<PtyEvent>)>,
    reaping: &mut Vec<ReapingChild>,
) {
    let forced_shutdown = entry.shutdown_flag.load(Ordering::Acquire);
    let raw_master = entry.master_fd.as_raw_fd();
    // OS CALL: `tcgetpgrp(3)` captures the foreground process group before closing master.
    // SAFETY: `entry.master_fd` is still open on this line.
    let fg_pgid = unsafe { libc::tcgetpgrp(raw_master) };

    // Close our master FD BEFORE reaping so the kernel delivers SIGHUP cleanly.
    drop(entry.master_fd);

    match entry.sink {
        #[cfg(any(test, feature = "testing"))]
        PtySink::Raw(_) => {}
        PtySink::Daemon {
            split_id,
            pty_id,
            event_tx,
        } => {
            let ev = PtyEvent::Exited {
                split_id: split_id.clone(),
                pty_id,
            };
            match event_tx.try_send(ev) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    pending_exits.push((split_id, pty_id, event_tx));
                }
            }
        }
    }

    finish_reaping(
        entry.child,
        entry.shell_pgid,
        fg_pgid,
        forced_shutdown,
        entry.reaped_flag,
        reaping,
    );
}

fn finish_reaping(
    mut child: Child,
    shell_pgid: i32,
    fg_pgid: i32,
    forced_shutdown: bool,
    reaped_flag: Arc<AtomicBool>,
    reaping: &mut Vec<ReapingChild>,
) {
    if forced_shutdown {
        // OS CALL: POSIX `kill(2)` sends SIGHUP to the process groups on forced shutdown.
        // SAFETY: Only positive group/process IDs are negated and signaled.
        unsafe {
            if fg_pgid > 0 && fg_pgid != shell_pgid {
                libc::kill(-fg_pgid, libc::SIGHUP);
            }
            if shell_pgid > 0 {
                libc::kill(-shell_pgid, libc::SIGHUP);
            }
            let child_pid = child.id() as i32;
            if child_pid > 0 {
                libc::kill(child_pid, libc::SIGHUP);
            }
        }
    }

    match child.try_wait() {
        Ok(Some(_)) | Err(_) => {
            reaped_flag.store(true, Ordering::Release);
        }
        Ok(None) => {
            let grace = if forced_shutdown {
                Duration::from_millis(300)
            } else {
                Duration::from_millis(500)
            };
            reaping.push(ReapingChild {
                child,
                shell_pgid,
                fg_pgid,
                deadline: Instant::now() + grace,
                reaped_flag,
            });
        }
    }
}

fn poll_reaping(reaping: &mut Vec<ReapingChild>) {
    let now = Instant::now();
    let mut i = 0;
    while i < reaping.len() {
        let rc = &mut reaping[i];
        match rc.child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                rc.reaped_flag.store(true, Ordering::Release);
                reaping.swap_remove(i);
            }
            Ok(None) if now >= rc.deadline => {
                // OS CALL: Escalate to `SIGKILL` so a SIGHUP-ignoring process never leaks a zombie.
                // SAFETY: Only positive group IDs are negated and signaled.
                unsafe {
                    if rc.fg_pgid > 0 && rc.fg_pgid != rc.shell_pgid {
                        libc::kill(-rc.fg_pgid, libc::SIGKILL);
                    }
                    if rc.shell_pgid > 0 {
                        libc::kill(-rc.shell_pgid, libc::SIGKILL);
                    }
                }
                let _ = rc.child.kill();
                let _ = rc.child.wait();
                rc.reaped_flag.store(true, Ordering::Release);
                reaping.swap_remove(i);
            }
            Ok(None) => {
                i += 1;
            }
        }
    }
}

fn run_pty_mux_loop(wake_rd: OwnedFd, incoming: Arc<Mutex<Vec<MuxEntry>>>) {
    let raw_wake = wake_rd.as_raw_fd();
    let mut entries: Vec<MuxEntry> = Vec::new();
    let mut pending_exits: Vec<(String, u64, mpsc::Sender<PtyEvent>)> = Vec::new();
    let mut reaping: Vec<ReapingChild> = Vec::new();
    let mut pollfds: Vec<libc::pollfd> = Vec::new();
    let mut to_remove: Vec<usize> = Vec::new();
    let mut buf = [0u8; 16 * 1024];

    loop {
        {
            let mut guard = match incoming.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if !guard.is_empty() {
                entries.append(&mut *guard);
            }
        }

        let mut ex_i = 0;
        while ex_i < pending_exits.len() {
            let (split_id, pty_id, tx) = &pending_exits[ex_i];
            let ev = PtyEvent::Exited {
                split_id: split_id.clone(),
                pty_id: *pty_id,
            };
            match tx.try_send(ev) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {
                    pending_exits.swap_remove(ex_i);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    ex_i += 1;
                }
            }
        }

        if !reaping.is_empty() {
            poll_reaping(&mut reaping);
        }

        to_remove.clear();
        for (idx, entry) in entries.iter_mut().enumerate() {
            if entry.shutdown_flag.load(Ordering::Acquire) {
                to_remove.push(idx);
                continue;
            }
            if let Some(chunk) = entry.pending_chunk.take() {
                match try_send_chunk(&entry.sink, chunk) {
                    SendOutcome::Sent => {}
                    SendOutcome::Full(returned) => entry.pending_chunk = Some(returned),
                    SendOutcome::Closed => to_remove.push(idx),
                }
            }
        }
        for idx in to_remove.drain(..).rev() {
            let entry = entries.swap_remove(idx);
            finish_entry(entry, &mut pending_exits, &mut reaping);
        }

        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: raw_wake,
            events: libc::POLLIN,
            revents: 0,
        });
        let mut any_backpressure = false;
        for entry in &entries {
            let has_pending_write = {
                let q = match entry.write_queue.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                !q.is_empty()
            };
            let can_read = entry.pending_chunk.is_none();
            if !can_read {
                any_backpressure = true;
            }
            let mut events = 0;
            if can_read {
                events |= libc::POLLIN;
            }
            if has_pending_write {
                events |= libc::POLLOUT;
            }
            pollfds.push(libc::pollfd {
                fd: entry.master_fd.as_raw_fd(),
                events,
                revents: 0,
            });
        }

        let timeout_ms = if any_backpressure || !pending_exits.is_empty() {
            5
        } else if !reaping.is_empty() {
            10
        } else {
            -1
        };

        // OS CALL: POSIX `poll(2)` waits until the wake pipe or any PTY master is ready.
        // SAFETY: `pollfds` is a valid contiguous slice of `pollfds.len()` `libc::pollfd` items.
        let rc = unsafe {
            libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms)
        };
        if rc < 0 {
            continue;
        }

        if (pollfds[0].revents & libc::POLLIN) != 0 {
            drain_pipe(raw_wake);
        }

        to_remove.clear();
        for (idx, entry) in entries.iter_mut().enumerate() {
            let pfd = &pollfds[idx + 1];
            if entry.shutdown_flag.load(Ordering::Acquire) {
                to_remove.push(idx);
                continue;
            }

            let raw_master = entry.master_fd.as_raw_fd();
            let mut closed = false;

            if (pfd.revents & libc::POLLOUT) != 0 {
                let mut q = match entry.write_queue.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                while let Some(slice) = q.front_slice() {
                    // OS CALL: POSIX `write(2)` writes queued bytes to the non-blocking PTY master.
                    // SAFETY: `raw_master` is open and `slice` is a valid readable byte slice.
                    let n = unsafe {
                        libc::write(raw_master, slice.as_ptr().cast::<libc::c_void>(), slice.len())
                    };
                    if n > 0 {
                        q.consume(n as usize);
                    } else if n == 0 {
                        closed = true;
                        break;
                    } else {
                        let raw = io::Error::last_os_error().raw_os_error();
                        if raw == Some(libc::EINTR) {
                            continue;
                        }
                        if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) {
                            break;
                        }
                        closed = true;
                        break;
                    }
                }
            }

            if !closed && (pfd.revents & libc::POLLIN) != 0 {
                for _ in 0..MAX_READS_PER_TURN {
                    if entry.shutdown_flag.load(Ordering::Acquire) {
                        closed = true;
                        break;
                    }
                    // OS CALL: POSIX `read(2)` reads child output from the non-blocking PTY master.
                    // SAFETY: `raw_master` is open and `buf` is writable for `buf.len()` bytes.
                    let n = unsafe {
                        libc::read(raw_master, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                    };
                    if n > 0 {
                        let chunk = buf[..n as usize].to_vec();
                        match try_send_chunk(&entry.sink, chunk) {
                            SendOutcome::Sent => {}
                            SendOutcome::Full(returned) => {
                                entry.pending_chunk = Some(returned);
                                break;
                            }
                            SendOutcome::Closed => {
                                closed = true;
                                break;
                            }
                        }
                    } else if n == 0 {
                        closed = true;
                        break;
                    } else {
                        let raw = io::Error::last_os_error().raw_os_error();
                        if raw == Some(libc::EINTR) {
                            continue;
                        }
                        if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) {
                            break;
                        }
                        // EIO is normal on Linux when the slave PTY closes.
                        closed = true;
                        break;
                    }
                }
            } else if !closed
                && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
            {
                closed = true;
            }

            if closed {
                to_remove.push(idx);
            }
        }

        for idx in to_remove.drain(..).rev() {
            let entry = entries.swap_remove(idx);
            finish_entry(entry, &mut pending_exits, &mut reaping);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_master_has_cloexec_and_nonblock_and_clean_shutdown() {
        let cmd = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "trap '' HUP; sleep 30".to_string(),
        ];
        let (pty, _rx) = spawn_command_pty_for_test(
            Path::new("/tmp"),
            Some(&cmd),
            None,
            80,
            24,
            "test-pty-cloexec",
        )
        .unwrap();

        let fd_flags = unsafe { libc::fcntl(pty.master_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);

        let fl_flags = unsafe { libc::fcntl(pty.master_raw_fd(), libc::F_GETFL) };
        assert!(fl_flags >= 0 && (fl_flags & libc::O_NONBLOCK) != 0);

        let payload = vec![b'x'; 64 * 1024];
        pty.write_user_input(&payload).unwrap();

        let reaped = Arc::clone(&pty.reaped_flag);
        pty.send_sighup();
        drop(pty);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !reaped.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            reaped.load(Ordering::Acquire),
            "child should be reaped after shutdown"
        );
    }

    #[test]
    fn write_queue_enforces_max_cap() {
        let mut q = WriteQueue::new();
        let big = vec![b'a'; policy::MAX_PTY_WRITE_QUEUE_BYTES];
        assert!(q.push(&big).is_ok());
        let err = q.push(b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn shell_quote_arg_strips_control_breaks_and_quotes_safely() {
        assert_eq!(shell_quote_arg("prod-db"), "prod-db");
        assert_eq!(shell_quote_arg("/tmp/a.txt"), "/tmp/a.txt");
        assert_eq!(shell_quote_arg("a b"), "'a b'");
        assert_eq!(shell_quote_arg("it's"), "'it'\"'\"'s'");
        assert_eq!(shell_quote_arg("host\nrm -rf /"), "'hostrm -rf /'");
        assert_eq!(shell_quote_arg("a\0b\rc"), "abc");
    }

    #[test]
    fn default_shell_override_spawns_configured_shell() {
        let (pty, mut rx) = spawn_command_pty_for_test(
            Path::new("/tmp"),
            None,
            Some("/bin/sh"),
            80,
            24,
            "test-default-shell",
        )
        .unwrap();
        pty.write_user_input(b"echo TERMUL_SHELL_OK\nexit\n").unwrap();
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

    #[test]
    fn shared_mux_runs_multiple_concurrent_ptys_and_reaps_cleanly() {
        let mut handles = Vec::new();
        let mut rxs = Vec::new();
        let mut reaped_flags = Vec::new();
        for i in 0..8 {
            let sid = format!("mux-multi-{i}");
            let marker = format!("MUX_OK_{i}");
            let cmd = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!("echo {marker}; sleep 0.05"),
            ];
            let (pty, rx) = spawn_command_pty_for_test(
                Path::new("/tmp"),
                Some(&cmd),
                None,
                80,
                24,
                &sid,
            )
            .unwrap();
            reaped_flags.push(Arc::clone(&pty.reaped_flag));
            handles.push((marker, pty));
            rxs.push(rx);
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut outputs = vec![Vec::new(); handles.len()];
        while Instant::now() < deadline {
            let mut all_done = true;
            for (i, rx) in rxs.iter_mut().enumerate() {
                while let Ok(chunk) = rx.try_recv() {
                    outputs[i].extend_from_slice(&chunk);
                }
                if !String::from_utf8_lossy(&outputs[i]).contains(&handles[i].0) {
                    all_done = false;
                }
            }
            if all_done && reaped_flags.iter().all(|f| f.load(Ordering::Acquire)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        for (i, (marker, _)) in handles.iter().enumerate() {
            assert!(
                String::from_utf8_lossy(&outputs[i]).contains(marker),
                "PTY {i} missing {marker}"
            );
            assert!(
                reaped_flags[i].load(Ordering::Acquire),
                "PTY {i} was not reaped"
            );
        }
    }
}
