//! A scripted MCP client run by the fake vendor (`mcp_client` step), and
//! the `--chain` mode between it and the server it starts: the process
//! shapes the standalone guard's tests need (spec `docs/specs/mcp.md`
//! §2.4). A chain is `wrappers` levels of this binary, each waiting for
//! the next; its last level optionally makes itself non-dumpable (without
//! exec-ing, so it stays non-dumpable) and optionally exits right after
//! starting the command, which is then reparented away from its ancestors.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Host's marker name (C2 §4.2).
const MARKER: &str = "VIA_PROCESS_MARKER";

/// Bound on one client run: the replies, then the server's exit.
const CLIENT_BOUND: Duration = Duration::from_secs(20);

/// The shape between the client and its command.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Chain {
    /// Levels of this binary above the last one.
    pub(crate) wrappers: u32,
    /// The last level sets `PR_SET_DUMPABLE` 0 before it starts the command.
    pub(crate) nondumpable: bool,
    /// The last level exits as soon as the command started, after writing
    /// the command's pid to `pid_file`.
    pub(crate) orphan: bool,
    /// Set by the client for an orphaning chain.
    pub(crate) pid_file: Option<String>,
    /// The command line; set by the client.
    pub(crate) argv: Vec<String>,
}

/// The `mcp_client` step (its `action` tag is the step enum's).
#[derive(Deserialize)]
pub(crate) struct Client {
    /// Names `<sync>/<name>.replies`, `.stderr` and `.exit`.
    pub(crate) name: String,
    pub(crate) argv: Vec<String>,
    /// Set in the command's environment.
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
    /// Keep Host's marker in the command's environment (removed otherwise,
    /// so that only the ancestry rule can match).
    #[serde(default)]
    pub(crate) keep_marker: bool,
    #[serde(default)]
    pub(crate) chain: Chain,
    /// Lines written to the command's stdin.
    pub(crate) lines: Vec<Value>,
    /// Reply lines read before stdin is closed.
    pub(crate) replies: usize,
}

/// `--chain <spec>`: one level of the chain; exits with the command's code.
pub(crate) fn run_if_selected() {
    let mut args = env::args().skip(1);
    if args.next().as_deref() != Some("--chain") {
        return;
    }
    let code = match args.next().map(|spec| chain(&spec)) {
        Some(Ok(code)) => code,
        Some(Err(error)) => {
            let _ = writeln!(io::stderr().lock(), "fake chain: {error}");
            2
        }
        None => 2,
    };
    process::exit(code);
}

fn chain(spec: &str) -> Result<i32, Box<dyn std::error::Error>> {
    let chain: Chain = serde_json::from_str(spec)?;
    if chain.wrappers > 0 {
        let next = Chain {
            wrappers: chain.wrappers - 1,
            ..chain
        };
        let status = Command::new(env::current_exe()?)
            .arg("--chain")
            .arg(serde_json::to_string(&next)?)
            .status()?;
        return Ok(status.code().unwrap_or(2));
    }
    if chain.nondumpable {
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    }
    let (program, args) = chain.argv.split_first().ok_or("empty argv")?;
    let mut child = Command::new(program).args(args).spawn()?;
    if chain.orphan {
        if let Some(file) = &chain.pid_file {
            fs::write(file, child.id().to_string())?;
        }
        return Ok(0);
    }
    Ok(child.wait()?.code().unwrap_or(2))
}

/// Runs the step: writes the lines, collects the replies, closes stdin,
/// then waits for the command's stdout to end (the server exited, also
/// when reparented) and records the chain's exit. An orphaning chain is
/// waited for first, and the command's reparenting confirmed, before any
/// line is written.
pub(crate) fn run(sync_dir: &Path, client: Client) -> Result<(), Box<dyn std::error::Error>> {
    super::validate_name(&client.name)?;
    let pid_file = sync_dir.join(format!("{}.pid", client.name));
    let chain = Chain {
        argv: client.argv,
        pid_file: client.chain.orphan.then(|| pid_file.display().to_string()),
        ..client.chain
    };
    let orphan = chain.orphan;
    let stderr = fs::File::create(sync_dir.join(format!("{}.stderr", client.name)))?;
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("--chain")
        .arg(serde_json::to_string(&chain)?)
        .envs(&client.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    if !client.keep_marker {
        command.env_remove(MARKER);
    }
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut status = None;
    if orphan {
        // The chain's exit reparents the command (the kernel moves its
        // children before the exit is reaped); confirm it from `/proc`.
        let chain_pid = child.id();
        status = Some(child.wait()?);
        let server: u32 = fs::read_to_string(&pid_file)?.trim().parse()?;
        if parent(server)? == chain_pid {
            return Err("the orphaned command was not reparented".into());
        }
    }
    let (lines_tx, lines_rx) = mpsc::sync_channel(64);
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            if lines_tx.send(line).is_err() {
                return;
            }
        }
    });
    for line in &client.lines {
        writeln!(stdin, "{line}")?;
    }
    let deadline = Instant::now() + CLIENT_BOUND;
    let mut replies = String::new();
    for _ in 0..client.replies {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(line) = lines_rx.recv_timeout(left) else {
            break;
        };
        replies.push_str(&line);
        replies.push('\n');
    }
    fs::write(sync_dir.join(format!("{}.replies", client.name)), replies)?;
    drop(stdin);
    let status = match status {
        Some(status) => status,
        None => child.wait()?,
    };
    // The server's stdout ends when it exits, wherever it was reparented.
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    fs::write(
        sync_dir.join(format!("{}.exit", client.name)),
        status.code().unwrap_or(-1).to_string(),
    )?;
    Ok(())
}

/// `pid`'s parent (`/proc/<pid>/stat` field 4, after the name's last `)`).
fn parent(pid: u32) -> Result<u32, Box<dyn std::error::Error>> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, rest) = stat.rsplit_once(')').ok_or("malformed stat")?;
    Ok(rest
        .split_whitespace()
        .nth(1)
        .ok_or("malformed stat")?
        .parse()?)
}
