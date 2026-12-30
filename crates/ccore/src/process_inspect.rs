//! Read-only foreground process inspection for PTYs.
//!
//! What this module does:
//! - Calls `tcgetpgrp` to identify the foreground process group of a PTY master.
//! - Reads process name, current working directory, and argv from the local OS:
//!   - Linux: `/proc/<pid>/{comm,cwd,cmdline,stat}`
//!   - macOS: `proc_pidinfo`, `proc_listpgrppids`, and `sysctl(KERN_PROCARGS2)`
//!
//! What this module refuses to do:
//! - Read-only: never signals, modifies, attaches to, or reads memory of any process.
//! - Never parses SSH arguments (that pure string parsing stays in `termul-core`).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;

/// Target descriptor for batched foreground process inspection.
pub struct InspectTarget {
    pub split_id: String,
    pub pty_id: u64,
    pub master_fd: Arc<OwnedFd>,
    pub child_pid: i32,
    pub shell_pgid: i32,
}

/// Raw OS metadata collected for a single process.
#[derive(Debug, Clone)]
pub struct RawProcessInfo {
    pub process_name: String,
    pub cwd: Option<PathBuf>,
    pub argv: Vec<String>,
}

/// Raw inspection outcome for one PTY split.
/// `candidates` are ordered newest-first (highest PID first) when a foreground
/// process group is active, or contain just the shell process otherwise.
#[derive(Debug, Clone)]
pub struct ProcessInspectResult {
    pub split_id: String,
    pub pty_id: u64,
    pub is_foreground_active: bool,
    pub candidates: Vec<RawProcessInfo>,
}

/// Inspects a batch of PTYs, sharing a single `/proc` scan across all targets on Linux.
pub fn inspect_pty_batch(targets: &[InspectTarget]) -> Vec<ProcessInspectResult> {
    if targets.is_empty() {
        return Vec::new();
    }

    let mut fg_pgids = Vec::with_capacity(targets.len());
    let mut needs_pgid_map = false;
    for target in targets {
        // OS CALL: POSIX `tcgetpgrp(3)` returns the foreground process group ID for the PTY.
        // SAFETY: `target.master_fd` is an open owned descriptor.
        let fg = unsafe { libc::tcgetpgrp(target.master_fd.as_raw_fd()) };
        if fg > 0 && fg != target.shell_pgid {
            needs_pgid_map = true;
        }
        fg_pgids.push(fg);
    }

    let pgid_snapshot = if needs_pgid_map {
        build_pgid_snapshot()
    } else {
        None
    };

    let mut results = Vec::with_capacity(targets.len());
    for (target, fg_pgid) in targets.iter().zip(fg_pgids) {
        let (is_foreground_active, candidates) = inspect_with_fg_pgid(
            fg_pgid,
            target.child_pid,
            target.shell_pgid,
            pgid_snapshot.as_ref(),
        );
        results.push(ProcessInspectResult {
            split_id: target.split_id.clone(),
            pty_id: target.pty_id,
            is_foreground_active,
            candidates,
        });
    }
    results
}

/// Inspects the foreground process group of a single PTY master file descriptor.
pub fn inspect_pty_foreground(
    master_fd: i32,
    shell_pid: i32,
    shell_pgid: i32,
) -> (bool, Vec<RawProcessInfo>) {
    // OS CALL: POSIX `tcgetpgrp(3)` returns the foreground process group ID for `master_fd`.
    // SAFETY: Caller passes an open PTY master file descriptor.
    let fg_pgid = unsafe { libc::tcgetpgrp(master_fd) };
    inspect_with_fg_pgid(fg_pgid, shell_pid, shell_pgid, None)
}

fn inspect_with_fg_pgid(
    fg_pgid: i32,
    shell_pid: i32,
    shell_pgid: i32,
    pgid_snapshot: Option<&HashMap<i32, Vec<i32>>>,
) -> (bool, Vec<RawProcessInfo>) {
    if fg_pgid <= 0 || fg_pgid == shell_pgid {
        let info = inspect_single_pid(shell_pid);
        return (false, vec![info]);
    }

    let owned_candidates;
    let candidate_pids: &[i32] = match pgid_snapshot {
        Some(map) => match map.get(&fg_pgid) {
            Some(list) => list.as_slice(),
            None => &[],
        },
        None => {
            owned_candidates = find_pids_in_pgid(fg_pgid);
            &owned_candidates
        }
    };

    if candidate_pids.is_empty() {
        return (true, vec![inspect_single_pid(fg_pgid)]);
    }

    let mut candidates = Vec::with_capacity(candidate_pids.len());
    for pid in candidate_pids.iter().rev() {
        candidates.push(inspect_single_pid(*pid));
    }
    (true, candidates)
}

fn inspect_single_pid(pid: i32) -> RawProcessInfo {
    let (name, cwd, argv) = inspect_pid_full(pid);
    let process_name = if !name.is_empty() {
        name
    } else if let Some(first) = argv.first() {
        match std::path::Path::new(first).file_name() {
            Some(file_name) => file_name.to_string_lossy().into_owned(),
            None => String::new(),
        }
    } else {
        String::new()
    };

    RawProcessInfo {
        process_name,
        cwd,
        argv,
    }
}

#[allow(dead_code)]
fn decode_bounded_c_bytes(raw: &[u8]) -> String {
    let mut end = raw.len();
    for (idx, byte) in raw.iter().enumerate() {
        if *byte == 0 {
            end = idx;
            break;
        }
    }
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// Safely parses a macOS `KERN_PROCARGS2` buffer into `argv`, guarding negative/huge `argc`.
#[allow(dead_code)]
fn parse_procargs2_buf(buf: &[u8]) -> Option<Vec<String>> {
    if buf.len() < 4 {
        return None;
    }
    let argc_bytes: [u8; 4] = buf[0..4].try_into().ok()?;
    let argc_i32 = i32::from_ne_bytes(argc_bytes);
    if argc_i32 < 0 {
        return None;
    }
    let max_argc = 65_536usize;
    let argc = (argc_i32 as usize).min(max_argc);

    let mut idx = 4;
    while idx < buf.len() && buf[idx] != 0 {
        idx += 1;
    }
    while idx < buf.len() && buf[idx] == 0 {
        idx += 1;
    }

    let mut argv = Vec::with_capacity(argc.min(64));
    while argv.len() < argc && idx < buf.len() {
        let start = idx;
        while idx < buf.len() && buf[idx] != 0 {
            idx += 1;
        }
        argv.push(String::from_utf8_lossy(&buf[start..idx]).into_owned());
        idx = idx.saturating_add(1);
    }
    Some(argv)
}

#[cfg(target_os = "linux")]
fn build_pgid_snapshot() -> Option<HashMap<i32, Vec<i32>>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut map: HashMap<i32, Vec<i32>> = HashMap::new();
    let mut stat_buf = [0u8; 512];
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let name_str = match name.to_str() {
            Some(s) => s,
            None => continue,
        };
        let pid = match name_str.parse::<i32>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if let Some(pgid) = read_proc_pgid(pid, &mut stat_buf) {
            map.entry(pgid).or_default().push(pid);
        }
    }
    for pids in map.values_mut() {
        pids.sort_unstable();
    }
    Some(map)
}

#[cfg(not(target_os = "linux"))]
fn build_pgid_snapshot() -> Option<HashMap<i32, Vec<i32>>> {
    // On macOS, `proc_listpgrppids` queries a single process group directly.
    None
}

#[cfg(target_os = "linux")]
fn inspect_pid_full(pid: i32) -> (String, Option<PathBuf>, Vec<String>) {
    let comm = match std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        Ok(s) => s.trim().to_string(),
        Err(_) => String::new(),
    };
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    let mut argv = Vec::new();
    if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        for part in bytes.split(|b| *b == 0) {
            if !part.is_empty() {
                argv.push(String::from_utf8_lossy(part).into_owned());
            }
        }
    }
    (comm, cwd, argv)
}

#[cfg(target_os = "linux")]
fn find_pids_in_pgid(target_pgid: i32) -> Vec<i32> {
    let mut pids = Vec::new();
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return pids,
    };
    let mut stat_buf = [0u8; 512];
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let name_str = match name.to_str() {
            Some(s) => s,
            None => continue,
        };
        let pid = match name_str.parse::<i32>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if let Some(pgid) = read_proc_pgid(pid, &mut stat_buf) {
            if pgid == target_pgid {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids
}

#[cfg(target_os = "linux")]
fn read_proc_pgid(pid: i32, buf: &mut [u8; 512]) -> Option<i32> {
    use std::io::Read as _;
    let path = format!("/proc/{pid}/stat");
    let mut file = std::fs::File::open(path).ok()?;
    let n = file.read(buf).ok()?;
    let stat = std::str::from_utf8(&buf[..n]).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 1..)?.trim_start();
    // Fields after ") ": state (0), ppid (1), pgrp (2)
    let mut fields = after.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?;
    pgrp.parse::<i32>().ok()
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{decode_bounded_c_bytes, parse_procargs2_buf};
    use std::path::PathBuf;

    fn c_char_slice_to_string(slice: &[libc::c_char]) -> String {
        // OS CALL / SAFETY: Reinterpreting a initialized C char slice as a byte slice of identical length.
        let bytes =
            unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), slice.len()) };
        decode_bounded_c_bytes(bytes)
    }

    fn inspect_pid_basic(pid: i32) -> (String, Option<PathBuf>) {
        // OS CALL: macOS `proc_pidinfo(PROC_PIDTBSDINFO)` reads process name and comm.
        // SAFETY: `bsd` is zero-initialized POD memory and `bsd_size` matches its size.
        let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let bsd_size = std::mem::size_of::<libc::proc_bsdinfo>();
        let rc = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut bsd as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
                bsd_size as libc::c_int,
            )
        };
        let name = if rc > 0 && (rc as usize) >= bsd_size {
            let s = c_char_slice_to_string(&bsd.pbi_name);
            if s.is_empty() {
                c_char_slice_to_string(&bsd.pbi_comm)
            } else {
                s
            }
        } else {
            String::new()
        };

        // OS CALL: macOS `proc_pidinfo(PROC_PIDVNODEPATHINFO)` reads the process's cwd path.
        // SAFETY: `vpi` is zero-initialized POD memory and `vpi_size` matches its size.
        let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let vpi_size = std::mem::size_of::<libc::proc_vnodepathinfo>();
        let rc2 = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut vpi as *mut libc::proc_vnodepathinfo).cast::<libc::c_void>(),
                vpi_size as libc::c_int,
            )
        };
        let cwd = if rc2 > 0 && (rc2 as usize) >= vpi_size {
            // SAFETY: `vip_path` is a fixed-size C char array initialized by the kernel call above.
            let path_bytes = unsafe {
                std::slice::from_raw_parts(
                    vpi.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(&vpi.pvi_cdir.vip_path),
                )
            };
            let decoded = decode_bounded_c_bytes(path_bytes);
            if decoded.is_empty() {
                None
            } else {
                Some(PathBuf::from(decoded))
            }
        } else {
            None
        };

        (name, cwd)
    }

    pub fn inspect_pid_full(pid: i32) -> (String, Option<PathBuf>, Vec<String>) {
        let (name, cwd) = inspect_pid_basic(pid);
        let argv = read_procargs2(pid).unwrap_or_default();
        (name, cwd, argv)
    }

    fn read_procargs2(pid: i32) -> Option<Vec<String>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        // OS CALL: macOS `sysctl(KERN_PROCARGS2)` first queries required buffer size.
        // SAFETY: `mib` has length 3 and output buffer pointer is null for size query.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return None;
        }
        let mut buf = vec![0u8; size];
        // OS CALL: macOS `sysctl(KERN_PROCARGS2)` copies process argv into `buf`.
        // SAFETY: `buf` is allocated with `size` writable bytes matching the `&mut size` argument.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return None;
        }
        buf.truncate(size);
        parse_procargs2_buf(&buf)
    }

    pub fn find_pids_in_pgid(target_pgid: i32) -> Vec<i32> {
        let mut pids = vec![0i32; 4096];
        // OS CALL: macOS `proc_listpgrppids` lists PIDs belonging to `target_pgid`.
        // SAFETY: `pids` is writable for `pids.len() * size_of::<i32>()` bytes.
        let bytes = unsafe {
            libc::proc_listpgrppids(
                target_pgid,
                pids.as_mut_ptr().cast::<libc::c_void>(),
                (pids.len() * std::mem::size_of::<i32>()) as libc::c_int,
            )
        };
        if bytes <= 0 {
            return Vec::new();
        }
        let count = (bytes as usize / std::mem::size_of::<i32>()).min(pids.len());
        pids.truncate(count);
        pids.retain(|p| *p > 0);
        pids.sort_unstable();
        pids
    }
}

#[cfg(target_os = "macos")]
use macos::{find_pids_in_pgid, inspect_pid_full};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn inspect_pid_full(_pid: i32) -> (String, Option<PathBuf>, Vec<String>) {
    (String::new(), None, Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn find_pids_in_pgid(_target_pgid: i32) -> Vec<i32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_c_bytes_handles_non_nul_terminated_arrays() {
        let full = [b'a'; 16];
        assert_eq!(decode_bounded_c_bytes(&full), "a".repeat(16));

        let mut with_nul = [b'x'; 16];
        with_nul[5] = 0;
        assert_eq!(decode_bounded_c_bytes(&with_nul), "xxxxx");
    }

    #[test]
    fn parse_procargs2_rejects_negative_and_handles_huge_argc() {
        let neg = (-1i32).to_ne_bytes();
        assert_eq!(parse_procargs2_buf(&neg), None);

        let mut huge = Vec::new();
        huge.extend_from_slice(&i32::MAX.to_ne_bytes());
        huge.extend_from_slice(b"/usr/bin/ssh\0\0\0ssh\0prod-db\0");
        let parsed = parse_procargs2_buf(&huge).unwrap();
        assert_eq!(parsed, vec!["ssh".to_string(), "prod-db".to_string()]);
    }
}
