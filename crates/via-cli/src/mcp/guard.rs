//! The standalone guard (spec `docs/specs/mcp.md` §2.4): a heuristic that
//! stops a standalone server inherited by a VIA-launched agent, never a
//! security boundary. Rule 1 is the marker's presence in this process's
//! own environment; rule 2 walks the parent chain through `/proc`, reading
//! each ancestor's `stat` and `exe` link only, never an environment or a
//! command line.

use std::{fs, io, os::unix::fs::MetadataExt as _};

/// Host's marker name (C2 §4.2); only its presence is ever tested.
pub(super) const MARKER: &str = "VIA_PROCESS_MARKER";

/// The longest walk (§2.4).
const MAX_STEPS: usize = 4096;

/// A file's identity: device and inode.
pub(super) type FileId = (u64, u64);

/// The process table the walk reads: a seam so that unreadable `exe`
/// links and `stat` files can be injected.
pub(super) trait ProcTable: Send + Sync {
    /// `pid`'s parent (`/proc/<pid>/stat` field 4).
    fn parent(&self, pid: u32) -> io::Result<u32>;
    /// The identity of `pid`'s executable (`stat` of `/proc/<pid>/exe`).
    fn exe(&self, pid: u32) -> io::Result<FileId>;
}

/// The live `/proc`.
pub(super) struct Proc;

impl ProcTable for Proc {
    fn parent(&self, pid: u32) -> io::Result<u32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        // The command name may hold spaces and ')': the fields follow its last ')'.
        let rest = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest)
            .ok_or_else(|| io::Error::other("malformed stat"))?;
        rest.split_whitespace()
            .nth(1)
            .and_then(|ppid| ppid.parse().ok())
            .ok_or_else(|| io::Error::other("malformed stat"))
    }

    fn exe(&self, pid: u32) -> io::Result<FileId> {
        let metadata = fs::metadata(format!("/proc/{pid}/exe"))?;
        Ok((metadata.dev(), metadata.ino()))
    }
}

/// The guard of one standalone server.
pub(super) struct Guard {
    table: Box<dyn ProcTable>,
    /// This process's pid, where the walk starts.
    own_pid: u32,
    /// This process's executable; `None` when unreadable, which disables
    /// the executable rule.
    own_exe: Option<FileId>,
}

impl Guard {
    /// The guard over the live `/proc`.
    pub(super) fn live() -> Self {
        Self::with(Box::new(Proc), std::process::id())
    }

    /// The guard over `table`, for the process `own_pid`.
    pub(super) fn with(table: Box<dyn ProcTable>, own_pid: u32) -> Self {
        let own_exe = table.exe(own_pid).ok();
        Self {
            table,
            own_pid,
            own_exe,
        }
    }

    /// Rule 2: whether an ancestor is the connected daemon (`daemon_pid`
    /// from `hello`) or runs this same executable file. An unreadable
    /// `exe` is no match and the walk goes on; an unreadable or vanished
    /// `stat` ends it. A walk that ends without a match never refuses.
    pub(super) fn refuses(&self, daemon_pid: Option<u32>) -> bool {
        let Ok(mut pid) = self.table.parent(self.own_pid) else {
            return false;
        };
        for _ in 0..MAX_STEPS {
            if pid == 0 {
                return false;
            }
            if Some(pid) == daemon_pid {
                return true;
            }
            // `EACCES`/`EPERM` (another user's or a non-dumpable process)
            // and any other failure: not a match.
            if self
                .own_exe
                .is_some_and(|own| self.table.exe(pid).is_ok_and(|exe| exe == own))
            {
                return true;
            }
            if pid == 1 {
                return false;
            }
            pid = match self.table.parent(pid) {
                Ok(parent) => parent,
                Err(_) => return false,
            };
        }
        false
    }
}

/// Rule 1: whether this process's own environment names the marker. The
/// value is dropped unread.
pub(super) fn marked() -> bool {
    std::env::var_os(MARKER).is_some()
}
