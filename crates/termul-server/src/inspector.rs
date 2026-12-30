//! Pure SSH-aware selection over raw process metadata from `ccore::process_inspect`.

use std::path::PathBuf;
use termul_core::{parse_ssh_argv, PtyId, SplitId, SshContext};

pub use ccore::process_inspect::InspectTarget;

#[derive(Debug, Clone)]
pub struct ProcessInspection {
    pub is_idle: bool,
    pub process_name: String,
    pub cwd: Option<PathBuf>,
    pub ssh: Option<SshContext>,
}

fn select_inspection(
    is_foreground_active: bool,
    candidates: Vec<ccore::process_inspect::RawProcessInfo>,
) -> ProcessInspection {
    if !is_foreground_active {
        let info = candidates.into_iter().next().unwrap_or(
            ccore::process_inspect::RawProcessInfo {
                process_name: String::new(),
                cwd: None,
                argv: Vec::new(),
            },
        );
        let ssh = parse_ssh_argv(&info.argv);
        return ProcessInspection {
            is_idle: ssh.is_none(),
            process_name: info.process_name,
            cwd: info.cwd,
            ssh,
        };
    }

    // Prefer a process in the foreground group that matches an SSH invocation,
    // otherwise pick the newest (first in `candidates`) with a non-empty name.
    let mut fallback: Option<ProcessInspection> = None;
    for info in candidates {
        let ssh = parse_ssh_argv(&info.argv);
        let insp = ProcessInspection {
            is_idle: false,
            process_name: info.process_name,
            cwd: info.cwd,
            ssh,
        };
        if insp.ssh.is_some() {
            return insp;
        }
        if fallback.is_none() && !insp.process_name.is_empty() {
            fallback = Some(insp);
        }
    }

    fallback.unwrap_or(ProcessInspection {
        is_idle: false,
        process_name: String::new(),
        cwd: None,
        ssh: None,
    })
}

/// Inspects a batch of PTYs via `ccore::process_inspect` and extracts SSH context.
pub fn inspect_pty_batch(targets: &[InspectTarget]) -> Vec<(SplitId, PtyId, ProcessInspection)> {
    ccore::process_inspect::inspect_pty_batch(targets)
        .into_iter()
        .map(|res| {
            let insp = select_inspection(res.is_foreground_active, res.candidates);
            (SplitId::from(res.split_id), PtyId(res.pty_id), insp)
        })
        .collect()
}

/// Inspects the foreground process group of a single PTY master file descriptor.
pub fn inspect_pty_foreground(
    master_fd: i32,
    shell_pid: i32,
    shell_pgid: i32,
) -> ProcessInspection {
    let (is_fg, candidates) =
        ccore::process_inspect::inspect_pty_foreground(master_fd, shell_pid, shell_pgid);
    select_inspection(is_fg, candidates)
}
