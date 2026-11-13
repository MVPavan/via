//! The ownership verbs of the CLI (ownership §3.2, §3.5, §3.6): `via root
//! open` and `via mailbox`, with its `ack`.

use std::io;

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::render::{self, Output, View, write_json};
use crate::{HandleArgs, client, events_read, exit_on_interrupt};

pub(crate) const MAILBOX_EXAMPLES: &str = "\
Examples:
  via root open --label run-1 --handle-file root.handle
  via spawn --harness <HARNESS> --model <MODEL> --prompt \"Fix the test\" \\
      --parent r_9c2kq7m1zt4a --parent-handle-file root.handle --background
  via mailbox r_9c2kq7m1zt4a --wait-ms 30000      notices not yet acknowledged
  via mailbox ack r_9c2kq7m1zt4a --through 7 --handle-file root.handle

Each notice says a child's turn ended; read it with `via result`. Notices
come back until acknowledged.";

#[derive(Subcommand)]
pub(crate) enum RootCommand {
    /// Open a new root; its handle authorizes every session under it
    Open(RootOpenArgs),
}

#[derive(Args)]
pub(crate) struct RootOpenArgs {
    /// Label for the root
    #[arg(long)]
    label: Option<String>,
    /// Most open children of each parent at once (1 to 32, default 32)
    #[arg(long, value_name = "N")]
    max_children: Option<u32>,
    /// Deepest level of child sessions (1 to 4, default 1)
    #[arg(long, value_name = "N")]
    max_depth: Option<u32>,
    #[arg(
        long,
        value_name = "MODE",
        help = "Widest bound any session in the tree may run with: read_only, workspace_write or full"
    )]
    ceiling_bound: Option<String>,
    /// Writable directory of the ceiling, absolute (repeatable)
    #[arg(
        long = "ceiling-allow-dir",
        requires = "ceiling_bound",
        value_name = "DIR"
    )]
    ceiling_allow_dirs: Vec<String>,
    /// Allow network access within the ceiling
    #[arg(long, requires = "ceiling_bound")]
    ceiling_network: bool,
    /// Aggregate deadline of the whole tree, in milliseconds from now
    #[arg(long, value_name = "N")]
    deadline_ms: Option<u64>,
    /// Key that makes a retried open return the original receipt
    #[arg(long, value_name = "KEY")]
    idempotency_key: Option<String>,
    #[command(flatten)]
    handle: HandleArgs,
    /// Print JSON even on a terminal
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub(crate) struct MailboxArgs {
    #[command(subcommand)]
    command: Option<MailboxCommand>,
    /// Root ID (r_...) or session ID (s_...) whose notices to read
    #[arg(required = true)]
    parent: Option<String>,
    /// Show notices after this sequence number (default: the acknowledged one)
    #[arg(long, value_name = "SEQ")]
    after: Option<u64>,
    /// Maximum notices to show (default 100, max 1000)
    #[arg(long, value_name = "N")]
    limit: Option<u32>,
    /// Wait up to this many milliseconds for a notice (max 30000)
    #[arg(long, value_name = "MS")]
    wait_ms: Option<u64>,
    /// Keep printing new notices until Ctrl-C
    #[arg(long)]
    follow: bool,
    /// Print JSON even on a terminal
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub(crate) enum MailboxCommand {
    /// Acknowledge notices up to a sequence number, so they are not shown again
    Ack(MailAckArgs),
}

#[derive(Args)]
pub(crate) struct MailAckArgs {
    /// Root ID (r_...) or session ID (s_...) whose notices to acknowledge
    parent: String,
    /// Acknowledge every notice up to this sequence number
    #[arg(long, value_name = "SEQ")]
    through: u64,
    #[command(flatten)]
    handle: HandleArgs,
    /// Print JSON even on a terminal
    #[arg(long)]
    json: bool,
}

impl RootCommand {
    /// Whether `--json` was given.
    pub(crate) fn json(&self) -> bool {
        match self {
            Self::Open(args) => args.json,
        }
    }
}

impl MailboxArgs {
    /// Whether `--json` was given, to the read or to `ack`.
    pub(crate) fn json(&self) -> bool {
        match &self.command {
            Some(MailboxCommand::Ack(ack)) => ack.json,
            None => self.json,
        }
    }
}

/// `via root open` (ownership §3.2): the receipt shows a generated handle
/// once, as a spawn's does.
pub(crate) fn root_open(args: RootOpenArgs) -> anyhow::Result<i32> {
    let handle = args.handle.read(true)?;
    let mut params = json!({"handle": handle});
    if let Some(label) = args.label {
        params["label"] = Value::String(label);
    }
    if args.max_children.is_some() || args.max_depth.is_some() {
        let mut limits = json!({});
        if let Some(max) = args.max_children {
            limits["max_children"] = Value::from(max);
        }
        if let Some(max) = args.max_depth {
            limits["max_depth"] = Value::from(max);
        }
        params["limits"] = limits;
    }
    if let Some(mode) = args.ceiling_bound {
        params["ceiling"] = json!({
            "mode": mode,
            "extra_write_dirs": args.ceiling_allow_dirs,
            "network": args.ceiling_network,
        });
    }
    if let Some(deadline) = args.deadline_ms {
        params["deadline_ms"] = Value::from(deadline);
    }
    if let Some(key) = args.idempotency_key {
        params["idempotency_key"] = Value::String(key);
    }
    let mut receipt = client::request("root/open", &params, true)?;
    if let Some(result) = receipt.get_mut("result").and_then(Value::as_object_mut) {
        result.insert("handle".to_owned(), Value::String(handle));
    }
    Ok(
        match client::emit_response(&receipt, Output::new(View::Other, args.json))? {
            Some(_) => 0,
            None => 2,
        },
    )
}

/// `via mailbox` (ownership §3.5, §3.6): a page of notices, `--follow`
/// long-polling from each page's `next_after`, or `ack`.
pub(crate) fn mailbox(args: MailboxArgs) -> anyhow::Result<i32> {
    if let Some(MailboxCommand::Ack(ack)) = args.command {
        let handle = ack.handle.read(false)?;
        let params = json!({"parent": ack.parent, "handle": handle, "through": ack.through});
        return client::call(
            "mailbox/ack",
            &params,
            true,
            Output::new(View::Other, ack.json),
        );
    }
    let parent = args.parent.ok_or_else(|| {
        client::RequestError::invalid_params("parent", "a root or session ID is required")
    })?;
    let mut params = json!({"parent": parent});
    if let Some(after) = args.after {
        params["after"] = Value::from(after);
    }
    if let Some(limit) = args.limit {
        params["limit"] = Value::from(limit);
    }
    if args.follow {
        return mailbox_follow(params, args.wait_ms, args.json);
    }
    if let Some(wait) = args.wait_ms {
        params["wait_ms"] = Value::from(wait);
    }
    client::call_within(
        "mailbox",
        &params,
        true,
        Output::new(View::Other, args.json),
        events_read(args.wait_ms),
    )
}

/// `via mailbox --follow`: long-polls from each reply's `next_after` and
/// writes each page that has notices, as `events --follow` writes events,
/// until Ctrl-C (exit 130) or a request error (exit 2).
fn mailbox_follow(mut params: Value, wait_ms: Option<u64>, json: bool) -> anyhow::Result<i32> {
    let wait = wait_ms
        .filter(|wait| *wait > 0)
        .unwrap_or(via_core::EVENTS_WAIT_MAX_MS);
    params["wait_ms"] = Value::from(wait);
    let read = events_read(Some(wait));
    let as_json = render::wants_json(json, io::IsTerminal::is_terminal(&io::stdout()));
    let _interrupt = exit_on_interrupt()?;
    loop {
        let response = client::request_within("mailbox", &params, true, read)?;
        if response.get("error").is_some() {
            client::emit_response(&response, Output::new(View::Other, json))?;
            return Ok(2);
        }
        let page = response
            .get("result")
            .ok_or_else(|| anyhow::anyhow!("daemon reply has no result"))?;
        if page["notices"]
            .as_array()
            .is_some_and(|notices| !notices.is_empty())
        {
            let mut stdout = io::stdout().lock();
            if as_json {
                write_json(&mut stdout, page)?;
            } else {
                io::Write::write_all(&mut stdout, render::render(View::Other, page).as_bytes())?;
            }
            io::Write::flush(&mut stdout)?;
        }
        // A page whose first read the bound cut has no cursor: read again
        // from the default.
        let next = &page["next_after"];
        if next.is_null() {
            if let Some(params) = params.as_object_mut() {
                params.remove("after");
            }
        } else {
            params["after"] = next.clone();
        }
    }
}
