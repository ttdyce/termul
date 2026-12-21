use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use termul_core::{parse_ssh_argv, PtyId, SplitId, SshContext};

#[derive(Debug, Clone)]
pub struct ProcessInspection {
    pub is_idle: bool,
    pub process_name: String,
    pub cwd: Option<PathBuf>,
    pub ssh: Option<SshContext>,
}

/// Target descriptor for batched foreground process inspection.
pub type InspectTarget = (SplitId, PtyId, Arc<OwnedFd>, i32, i32);

/// Inspects a batch of PTYs, sharing a single `/proc` scan across all targets on Linux.
pub fn inspect_pty_batch(targets: &[InspectTarget]) -> Vec<(SplitId, PtyId, ProcessInspection)> {
    if targets.is_empty() {
        return Vec::new();
    }

    // First read tcgetpgrp for each target so we only scan `/proc` if at least one split
    // has an active foreground process group distinct from its shell PGID.
    let fg_pgids: Vec<i32> = targets
        .iter()
        .map(|(_, _, fd, _, _)| unsafe { libc::tcgetpgrp(fd.as_raw_fd()) })
        .collect();

    let needs_pgid_map = targets
        .iter()
        .zip(fg_pgids.iter())
        .any(|((_, _, _, _, shell_pgid), &fg)| fg > 0 && fg != *shell_pgid);

    let pgid_snapshot = if needs_pgid_map {
        build_pgid_snapshot()
    } else {
        None
    };

    targets
        .iter()
        .zip(fg_pgids)
        .map(|((split_id, pty_id, _, child_pid, shell_pgid), fg_pgid)| {
            let insp = inspect_with_fg_pgid(
                fg_pgid,
                *child_pid,
                *shell_pgid,
                pgid_snapshot.as_ref(),
            );
            (split_id.clone(), *pty_id, insp)
        })
        .collect()
}

/// Inspects the foreground process group of a single PTY master file descriptor.
pub fn inspect_pty_foreground(
    master_fd: i32,
    shell_pid: i32,
    shell_pgid: i32,
) -> ProcessInspection {
    let fg_pgid = unsafe { libc::tcgetpgrp(master_fd) };
    inspect_with_fg_pgid(fg_pgid, shell_pid, shell_pgid, None)
}

fn inspect_with_fg_pgid(
    fg_pgid: i32,
    shell_pid: i32,
    shell_pgid: i32,
    pgid_snapshot: Option<&HashMap<i32, Vec<i32>>>,
) -> ProcessInspection {
    if fg_pgid <= 0 || fg_pgid == shell_pgid {
        // Inspect shell_pid argv as well so `exec ssh ...` or direct-command PTYs
        // (where fg_pgid == shell_pgid) are still detected as active SSH sessions.
        let (name, cwd, argv) = inspect_pid_full(shell_pid);
        let ssh = parse_ssh_argv(&argv);
        return ProcessInspection {
            is_idle: ssh.is_none(),
            process_name: name,
            cwd,
            ssh,
        };
    }

    let owned_candidates;
    let candidate_pids: &[i32] = if let Some(map) = pgid_snapshot {
        map.get(&fg_pgid).map(Vec::as_slice).unwrap_or(&[])
    } else {
        owned_candidates = find_pids_in_pgid(fg_pgid);
        &owned_candidates
    };

    if candidate_pids.is_empty() {
        return inspect_single_fg_pid(fg_pgid);
    }

    // Prefer a process in the foreground group that matches an SSH invocation,
    // otherwise pick the newest (highest PID) process in the foreground group.
    let mut fallback: Option<ProcessInspection> = None;
    for &pid in candidate_pids.iter().rev() {
        let insp = inspect_single_fg_pid(pid);
        if insp.ssh.is_some() {
            return insp;
        }
        if fallback.is_none() && !insp.process_name.is_empty() {
            fallback = Some(insp);
        }
    }

    fallback.unwrap_or_else(|| inspect_single_fg_pid(fg_pgid))
}

fn inspect_single_fg_pid(pid: i32) -> ProcessInspection {
    let (name, cwd, argv) = inspect_pid_full(pid);
    let ssh = parse_ssh_argv(&argv);
    let process_name = if !name.is_empty() {
        name
    } else if let Some(first) = argv.first() {
        std::path::Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };

    ProcessInspection {
        is_idle: false,
        process_name,
        cwd,
        ssh,
    }
}

/// Safely decodes a fixed-size C byte buffer up to the first NUL (or end of slice).
#[allow(dead_code)]
fn decode_bounded_c_bytes(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// Safely parses a macOS `KERN_PROCARGS2` buffer into `argv`, guarding negative/huge `argc`.
#[allow(dead_code)]
fn parse_procargs2_buf(buf: &[u8]) -> Option<Vec<String>> {
    if buf.len() < 4 {
        return None;
    }
    let argc_i32 = i32::from_ne_bytes(buf[0..4].try_into().ok()?);
    let argc = usize::try_from(argc_i32).ok()?;
    const MAX_ARGC: usize = 65_536;
    let argc = argc.min(MAX_ARGC);

    let mut idx = 4;
    // Skip exec_path NUL-terminated string
    while idx < buf.len() && buf[idx] != 0 {
        idx += 1;
    }
    // Skip trailing NUL padding after exec_path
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
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<i32>() else {
            continue;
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
    // On macOS, proc_listpgrppids queries a single PGID directly in O(|pgrp|).
    None
}

#[cfg(target_os = "linux")]
fn inspect_pid_basic(pid: i32) -> (String, Option<PathBuf>) {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    (comm, cwd)
}

#[cfg(target_os = "linux")]
fn inspect_pid_full(pid: i32) -> (String, Option<PathBuf>, Vec<String>) {
    let (comm, cwd) = inspect_pid_basic(pid);
    let argv = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            bytes
                .split(|&b| b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (comm, cwd, argv)
}

#[cfg(target_os = "linux")]
fn find_pids_in_pgid(target_pgid: i32) -> Vec<i32> {
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    let mut stat_buf = [0u8; 512];
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<i32>() else {
            continue;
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
    let mut path_buf = [0u8; 32];
    let path = {
        use std::io::Write as _;
        let mut cursor = std::io::Cursor::new(&mut path_buf[..]);
        write!(cursor, "/proc/{pid}/stat").ok()?;
        let len = cursor.position() as usize;
        std::str::from_utf8(&path_buf[..len]).ok()?
    };
    let mut file = std::fs::File::open(path).ok()?;
    let n = file.read(buf).ok()?;
    let stat = std::str::from_utf8(&buf[..n]).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 1..)?.trim_start();
    // After ") ": state (0), ppid (1), pgrp (2)
    let mut fields = after.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?;
    pgrp.parse::<i32>().ok()
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    fn c_char_slice_to_string(slice: &[libc::c_char]) -> String {
        let bytes =
            unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), slice.len()) };
        decode_bounded_c_bytes(bytes)
    }

    pub fn inspect_pid_basic(pid: i32) -> (String, Option<PathBuf>) {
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
            let path_bytes = unsafe {
                std::slice::from_raw_parts(
                    vpi.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(&vpi.pvi_cdir.vip_path),
                )
            };
            let p = decode_bounded_c_bytes(path_bytes);
            (!p.is_empty()).then(|| PathBuf::from(p))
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
        pids.retain(|&p| p > 0);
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
