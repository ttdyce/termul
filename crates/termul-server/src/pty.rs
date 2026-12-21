use crate::state::DaemonEvent;
use anyhow::{Context, Result};
use nix::pty::{openpty, Winsize};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use termul_core::{PtyId, SplitId};
use tokio::sync::mpsc;

/// Maximum buffered outbound PTY write bytes per split before rejecting with `WouldBlock`.
const MAX_WRITE_QUEUE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum reads per PTY per poll cycle so a noisy pane cannot starve other panes.
const MAX_READS_PER_TURN: usize = 4;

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
    wake_wr: Arc<OwnedFd>,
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

    /// Enqueues `bytes` for non-blocking delivery to the PTY master by the shared I/O mux thread.
    /// Never blocks on the PTY kernel buffer (preventing event-loop deadlocks).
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
        signal_wake(&self.wake_wr);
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
    /// and signals the mux thread to close the master FD and reap the child.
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

fn signal_wake(wake_wr: &OwnedFd) {
    let byte = 1u8;
    unsafe {
        let _ = libc::write(
            wake_wr.as_raw_fd(),
            (&byte as *const u8).cast::<libc::c_void>(),
            1,
        );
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

enum PtySink {
    Raw(mpsc::Sender<Vec<u8>>),
    Daemon {
        split_id: SplitId,
        pty_id: PtyId,
        event_tx: mpsc::Sender<DaemonEvent>,
    },
}

struct MuxEntry {
    master_fd: Arc<OwnedFd>,
    write_queue: Arc<Mutex<WriteQueue>>,
    shutdown_flag: Arc<AtomicBool>,
    reaped_flag: Arc<AtomicBool>,
    child: std::process::Child,
    child_pid: i32,
    shell_pgid: i32,
    sink: PtySink,
    pending_chunk: Option<Vec<u8>>,
}

struct ReapingChild {
    child: std::process::Child,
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
    let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    split_id: &SplitId,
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

    // Set FD_CLOEXEC immediately so child processes never inherit unrelated PTY FDs.
    set_cloexec(pty.master.as_raw_fd()).context("set FD_CLOEXEC on PTY master")?;
    set_cloexec(pty.slave.as_raw_fd()).context("set FD_CLOEXEC on PTY slave")?;
    set_nonblock(pty.master.as_raw_fd()).context("set O_NONBLOCK on PTY master")?;

    let master_fd = Arc::new(pty.master);
    let slave_fd =
        ensure_fd_above_stdio(pty.slave).context("relocate PTY slave FD above stdio")?;
    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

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

    let write_queue = Arc::new(Mutex::new(WriteQueue::new()));
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let reaped_flag = Arc::new(AtomicBool::new(false));

    {
        let mut guard = mux.incoming.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(MuxEntry {
            master_fd: Arc::clone(&master_fd),
            write_queue: Arc::clone(&write_queue),
            shutdown_flag: Arc::clone(&shutdown_flag),
            reaped_flag: Arc::clone(&reaped_flag),
            child,
            child_pid,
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

/// Spawns a POSIX PTY running `command` (or `default_shell` / `$SHELL`) in `cwd` and streams
/// its output over a dedicated receiver (used by unit tests).
#[allow(dead_code)]
pub fn spawn_pty(
    cwd: &Path,
    command: Option<&[String]>,
    default_shell: Option<&str>,
    cols: u16,
    rows: u16,
    split_id: &SplitId,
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

/// Spawns a POSIX PTY that delivers output and exit notifications directly into the daemon's
/// `DaemonEvent` channel on the single shared `pty-mux` thread (zero per-PTY threads or tasks).
#[allow(clippy::too_many_arguments)]
pub fn spawn_pty_for_daemon(
    cwd: &Path,
    command: Option<&[String]>,
    default_shell: Option<&str>,
    cols: u16,
    rows: u16,
    split_id: &SplitId,
    pty_id: PtyId,
    event_tx: mpsc::Sender<DaemonEvent>,
) -> Result<PtyHandle> {
    spawn_pty_common(
        cwd,
        command,
        default_shell,
        cols,
        rows,
        split_id,
        PtySink::Daemon {
            split_id: split_id.clone(),
            pty_id,
            event_tx,
        },
    )
}

enum SendOutcome {
    Sent,
    Full(Vec<u8>),
    Closed,
}

fn try_send_chunk(sink: &PtySink, chunk: Vec<u8>) -> SendOutcome {
    match sink {
        PtySink::Raw(tx) => match tx.try_send(chunk) {
            Ok(()) => SendOutcome::Sent,
            Err(mpsc::error::TrySendError::Full(b)) => SendOutcome::Full(b),
            Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
        },
        PtySink::Daemon {
            split_id,
            pty_id,
            event_tx,
        } => match event_tx.try_send(DaemonEvent::PtyOutput {
            split_id: split_id.clone(),
            pty_id: *pty_id,
            bytes: chunk,
        }) {
            Ok(()) => SendOutcome::Sent,
            Err(mpsc::error::TrySendError::Full(DaemonEvent::PtyOutput { bytes, .. })) => {
                SendOutcome::Full(bytes)
            }
            Err(mpsc::error::TrySendError::Full(_)) => unreachable!(),
            Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
        },
    }
}

fn finish_entry(
    mut entry: MuxEntry,
    pending_exits: &mut Vec<(SplitId, PtyId, mpsc::Sender<DaemonEvent>)>,
    reaping: &mut Vec<ReapingChild>,
) {
    let forced_shutdown = entry.shutdown_flag.load(Ordering::Acquire);
    let raw_master = entry.master_fd.as_raw_fd();
    let fg_pgid = unsafe { libc::tcgetpgrp(raw_master) };

    // Release our reference to the master FD BEFORE reaping so the kernel tears down
    // the PTY pair and delivers SIGHUP to the controlling terminal's foreground group.
    drop(entry.master_fd);

    if let PtySink::Daemon {
        split_id,
        pty_id,
        event_tx,
    } = entry.sink
    {
        match event_tx.try_send(DaemonEvent::PtyExited {
            split_id: split_id.clone(),
            pty_id,
        }) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                pending_exits.push((split_id, pty_id, event_tx));
            }
        }
    }

    if forced_shutdown {
        unsafe {
            if fg_pgid > 0 && fg_pgid != entry.shell_pgid {
                libc::kill(-fg_pgid, libc::SIGHUP);
            }
            if entry.shell_pgid > 0 {
                libc::kill(-entry.shell_pgid, libc::SIGHUP);
            }
            if entry.child_pid > 0 {
                libc::kill(entry.child_pid, libc::SIGHUP);
            }
        }
    }

    match entry.child.try_wait() {
        Ok(Some(_)) | Err(_) => {
            entry.reaped_flag.store(true, Ordering::Release);
        }
        Ok(None) => {
            let grace = if forced_shutdown {
                Duration::from_millis(300)
            } else {
                Duration::from_millis(500)
            };
            reaping.push(ReapingChild {
                child: entry.child,
                shell_pgid: entry.shell_pgid,
                fg_pgid,
                deadline: Instant::now() + grace,
                reaped_flag: entry.reaped_flag,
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
                // Escalate to SIGKILL so a SIGHUP-ignoring process never leaks a zombie.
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
    let mut pending_exits: Vec<(SplitId, PtyId, mpsc::Sender<DaemonEvent>)> = Vec::new();
    let mut reaping: Vec<ReapingChild> = Vec::new();
    let mut pollfds: Vec<libc::pollfd> = Vec::new();
    let mut to_remove: Vec<usize> = Vec::new();
    let mut buf = [0u8; 16 * 1024];

    loop {
        // 1. Register newly spawned PTYs.
        {
            let mut guard = incoming.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.is_empty() {
                entries.append(&mut *guard);
            }
        }

        // 2. Retry any deferred DaemonEvent::PtyExited notifications.
        let mut ex_i = 0;
        while ex_i < pending_exits.len() {
            let (split_id, pty_id, tx) = &pending_exits[ex_i];
            match tx.try_send(DaemonEvent::PtyExited {
                split_id: split_id.clone(),
                pty_id: *pty_id,
            }) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {
                    pending_exits.swap_remove(ex_i);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    ex_i += 1;
                }
            }
        }

        // 3. Reap exiting children.
        if !reaping.is_empty() {
            poll_reaping(&mut reaping);
        }

        // 4. Retry any backpressured chunks and drop shut-down entries.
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

        // 5. Build pollfd slice: [0] is shared wakeup pipe, [1..] are active PTY masters.
        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: raw_wake,
            events: libc::POLLIN,
            revents: 0,
        });
        let mut any_backpressure = false;
        for entry in &entries {
            let has_pending_write = !entry
                .write_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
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

        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            continue;
        }

        if (pollfds[0].revents & libc::POLLIN) != 0 {
            drain_pipe(raw_wake);
        }

        // 6. Service ready PTY masters.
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
                let mut q = entry
                    .write_queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                while let Some(slice) = q.front_slice() {
                    let n = unsafe {
                        libc::write(raw_master, slice.as_ptr().cast::<libc::c_void>(), slice.len())
                    };
                    if n > 0 {
                        q.consume(n as usize);
                    } else if n == 0 {
                        closed = true;
                        break;
                    } else {
                        let err = std::io::Error::last_os_error();
                        let raw = err.raw_os_error();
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
                        let err = std::io::Error::last_os_error();
                        let raw = err.raw_os_error();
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
        let sid = SplitId::from("test-pty-cloexec");
        let cmd = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "trap '' HUP; sleep 30".to_string(),
        ];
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
        assert!(
            reaped.load(Ordering::Acquire),
            "child should be reaped after shutdown"
        );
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

    #[test]
    fn shared_mux_runs_multiple_concurrent_ptys_and_reaps_cleanly() {
        let mut handles = Vec::new();
        let mut rxs = Vec::new();
        let mut reaped_flags = Vec::new();
        for i in 0..8 {
            let sid = SplitId::from(format!("mux-multi-{i}"));
            let marker = format!("MUX_OK_{i}");
            let cmd = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!("echo {marker}; sleep 0.05"),
            ];
            let (pty, rx) =
                spawn_pty(Path::new("/tmp"), Some(&cmd), None, 80, 24, &sid).unwrap();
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
