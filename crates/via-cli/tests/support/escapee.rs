//! A process a replaying fake left on purpose (`spawn_escapee`), known by
//! the identity the fake recorded when it started it: its pid and start
//! ticks, on the progress log as `escapee <pid> <ticks> launch <n>`. A
//! test asserts a leftover report against that identity and stops only
//! that process, never another one that reuses its pid.

use std::path::Path;
use std::time::{Duration, Instant};

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

/// One recorded escapee.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Escapee {
    pub(crate) pid: u32,
    pub(crate) ticks: u64,
}

/// The escapees recorded on the fake's progress log `log`.
pub(crate) fn recorded(log: &Path) -> Vec<Escapee> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut words = line.strip_prefix("escapee ")?.split(' ');
            Some(Escapee {
                pid: words.next()?.parse().ok()?,
                ticks: words.next()?.parse().ok()?,
            })
        })
        .collect()
}

/// Process `pid`'s start ticks now, if it is live (not a zombie).
fn start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(") ")?.1.split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

impl Escapee {
    /// Whether the process now at this pid is this escapee.
    pub(crate) fn is_live(self) -> bool {
        start_ticks(self.pid) == Some(self.ticks)
    }

    /// Kills this escapee, and only it: its pid is pinned by a pidfd
    /// first, then its start ticks are checked, so a reused pid is never
    /// signalled. Waits until it is gone.
    pub(crate) fn stop(self) -> Result<(), String> {
        let raw = i32::try_from(self.pid).map_err(|_| format!("pid {} out of range", self.pid))?;
        let process = Pid::from_raw(raw).ok_or_else(|| format!("pid {raw} is no process"))?;
        // Gone already (`ESRCH`): nothing of ours is left to stop. Any other
        // failure leaves the escapee unstopped, so it fails the test.
        let pidfd = match pidfd_open(process, PidfdFlags::empty()) {
            Ok(pidfd) => pidfd,
            Err(rustix::io::Errno::SRCH) => return Ok(()),
            Err(error) => return Err(format!("escapee {}: pidfd_open: {error}", self.pid)),
        };
        if !self.is_live() {
            return Ok(());
        }
        // An exit between the check and the send is the same end.
        let _ = pidfd_send_signal(&pidfd, Signal::KILL);
        let by = Instant::now() + Duration::from_secs(5);
        while self.is_live() {
            if Instant::now() >= by {
                return Err(format!("escapee {} outlived its stop", self.pid));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}
