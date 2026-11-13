//! A replay fake's gate signal, sent by pid only to the launch that wrote
//! it; and the stop of an escapee a case left behind, by its recorded
//! identity. VIA's Host spawns and reaps the fake, so by the time a test signals
//! a launch read from the fake's launch log, that launch may have ended
//! and its pid gone to an unrelated process, whose default `SIGUSR1`
//! action would end it.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

/// Sends `SIGUSR1` to the fake launched as `argv0` with pid `pid`, while
/// it is still that launch. A pidfd is opened first, so the signal can
/// reach only the process it opened; that process is then checked to be
/// a launch of `argv0` (its command line's first argument, which the fake
/// resolves its fixture beside). One that ended since, its pid perhaps
/// reused, is never signalled: the send fails instead.
pub(crate) fn gate(pid: u32, argv0: &Path) -> Result<(), String> {
    let raw = i32::try_from(pid).map_err(|_| format!("pid {pid} out of range"))?;
    let process = Pid::from_raw(raw).ok_or_else(|| format!("pid {pid} is no process"))?;
    let pidfd = pidfd_open(process, PidfdFlags::empty())
        .map_err(|error| format!("fake {pid} ended before its signal: {error}"))?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map_err(|error| format!("fake {pid} ended before its signal: {error}"))?;
    let first = cmdline.split(|byte| *byte == 0).next().unwrap_or_default();
    if first != argv0.as_os_str().as_bytes() {
        return Err(format!(
            "pid {pid} is no longer a launch of {}: not signalled",
            argv0.display()
        ));
    }
    pidfd_send_signal(&pidfd, Signal::USR1)
        .map_err(|error| format!("fake {pid} ended before its signal: {error}"))
}

/// A process the fake left on purpose (`spawn_escapee`), identified as
/// the fake recorded it when it started the process: pid and start ticks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Escapee {
    pub(crate) pid: u32,
    pub(crate) ticks: u64,
}

/// The escapees the fake recorded on its progress log `log`
/// (`escapee <pid> <ticks> launch <n>`).
pub(crate) fn escapees(log: &Path) -> Vec<Escapee> {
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
pub(crate) fn start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(") ")?.1;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

impl Escapee {
    /// Whether the process now at `pid` is this escapee.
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
        let by = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.is_live() {
            if std::time::Instant::now() >= by {
                return Err(format!("escapee {} outlived its stop", self.pid));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(())
    }
}
