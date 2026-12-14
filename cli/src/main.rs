mod eval;
mod up;

use clap::{Parser, Subcommand};
use jarvis_common::ipc::{Choice, ConfirmationRequest, Message, Request, Response};
use jarvis_core::{
    confirm::{choice_prompt, confirmation_prompt},
    init_tracing,
    orchestrator::{ConfirmationHandler, Orchestrator},
    permissions::{PermissionAction, PermissionManager},
};
use serde_json::json;
use std::io::IsTerminal as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{error, info};

/// Asks the user, on the terminal, before a tool call runs.
///
/// Used in direct mode, where there is no daemon to relay the prompt. The
/// prompt goes to stderr so `jarvis ask ... > file` still captures only the
/// answer.
struct TerminalConfirmer;

#[async_trait::async_trait]
impl ConfirmationHandler for TerminalConfirmer {
    async fn confirm(&self, tool: &str, args: &serde_json::Value) -> bool {
        ask_yn(&confirmation_prompt(tool, args))
    }

    async fn choose(
        &self,
        tool: &str,
        args: &serde_json::Value,
        choices: &[Choice],
    ) -> Option<char> {
        ask_choice(&choice_prompt(tool, args, choices), choices)
    }
}

/// Show a prompt with several answers and read one key. `y` is the first
/// choice; anything not offered is no.
fn ask_choice(prompt: &str, choices: &[Choice]) -> Option<char> {
    eprintln!();
    eprintln!("{}", prompt);
    let keys: String = choices.iter().map(|c| format!("{}/", c.key)).collect();
    eprint!("Choose [{}N] ", keys);
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).ok()?;
    let key = answer.trim().to_ascii_lowercase().chars().next()?;
    if key == 'y' {
        return choices.first().map(|c| c.key);
    }
    choices.iter().find(|c| c.key == key).map(|c| c.key)
}

/// `~/x` or a relative path as an absolute folder, so the allow list does
/// not depend on where the command was run.
fn absolute_folder(folder: &str) -> anyhow::Result<PathBuf> {
    let expanded = PathBuf::from(jarvis_core::router::expand_tilde(folder));
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };
    if !absolute.is_dir() {
        anyhow::bail!("{} is not a folder", absolute.display());
    }
    Ok(absolute.canonicalize()?)
}

/// The line under an answer, dimmed on a terminal. When stdout is piped it
/// goes to stderr: it describes the answer and is not part of it, so
/// `jarvis ask ... | grep` sees only the answer.
fn print_footer(footer: &str, terminal: bool) {
    if terminal {
        println!("\x1b[2m{}\x1b[0m", footer);
    } else {
        eprintln!("{}", footer);
    }
}

/// Show a prompt and read a yes/no answer. Anything but an explicit yes is no.
fn ask_yn(prompt: &str) -> bool {
    eprintln!();
    eprintln!("{}", prompt);
    eprint!("Allow? [y/N] ");
    let _ = std::io::stderr().flush();

    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Answer a confirmation prompt that arrived over the daemon socket:
/// whether it was approved, and which choice if it offered several.
fn answer_confirmation(request: &ConfirmationRequest) -> (bool, Option<char>) {
    if request.choices.is_empty() {
        return (ask_yn(&request.prompt), None);
    }
    let choice = ask_choice(&request.prompt, &request.choices);
    (choice.is_some(), choice)
}

/// The short name of a permission action.
fn action_name(action: &PermissionAction) -> &'static str {
    match action {
        PermissionAction::Allow => "allow",
        PermissionAction::Ask => "ask",
        PermissionAction::Deny => "deny",
    }
}

/// Set a permission rule, rejecting tool names that do not exist.
///
/// A rule for a misspelled tool name would never match anything, so it
/// would look like it took effect while silently doing nothing.
fn set_permission(
    manager: &PermissionManager,
    tool: &str,
    action: PermissionAction,
) -> anyhow::Result<()> {
    // MCP tools are discovered at runtime, so they cannot be validated
    // against the static list. They are named `mcp.<server>.<tool>`; accept
    // that shape so a rule can be written before the server is running.
    if !tool.starts_with("mcp.") {
        let known = jarvis_core::tools::known_tool_names();
        if !known.contains(&tool) {
            anyhow::bail!("unknown tool '{}'. Known tools: {}", tool, known.join(", "));
        }
    }
    manager.set_rule(tool, action)?;
    println!("{} will {}.", tool, action.label());
    Ok(())
}

/// Print the tool catalogue, marking which tools come from an MCP server.
///
/// Telling the two apart matters: a native tool is part of Jarvis, while an
/// MCP tool is an external process with its own trust story. The caller
/// needs to see which is which without reading the source.
fn print_tools(tools: &[serde_json::Value]) {
    let names: Vec<&str> = tools.iter().filter_map(|t| t.as_str()).collect();
    if names.is_empty() {
        println!("No tools available.");
        return;
    }

    let native: Vec<&&str> = names.iter().filter(|n| !n.starts_with("mcp.")).collect();
    let mcp: Vec<&&str> = names.iter().filter(|n| n.starts_with("mcp.")).collect();

    if !native.is_empty() {
        println!("Built-in tools:");
        for name in &native {
            println!("  {}", name);
        }
    }
    if !mcp.is_empty() {
        if !native.is_empty() {
            println!();
        }
        println!("MCP tools:");
        for name in &mcp {
            // `mcp.<server>.<tool...>`
            let server = name.split('.').nth(1).unwrap_or("?");
            let rest = name.splitn(3, '.').nth(2).unwrap_or(name);
            println!("  {:<32} [mcp:{}] {}", name, server, rest);
        }
    }
    println!();
    println!("{} tool(s).", names.len());
}

/// A short, single-line rendering of tool arguments.
fn compact_args(args: &serde_json::Value) -> String {
    let rendered = args.to_string();
    if rendered.chars().count() <= 60 {
        return rendered;
    }
    let mut out: String = rendered.chars().take(60).collect();
    out.push_str("...");
    out
}

#[derive(Parser)]
#[command(name = "jarvis")]
#[command(about = "Jarvis - Personal AI Assistant", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Ask Jarvis something
    Ask { prompt: String },
    /// Start the daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonCommands,
    },
    /// Show status
    Status,
    /// List available tools
    Tools,
    /// Manage sessions
    Session {
        #[command(subcommand)]
        action: SessionCommands,
    },
    /// Manage the permission policy
    Permissions {
        #[command(subcommand)]
        action: PermissionsCommands,
    },
    /// What Jarvis remembers about you: list, forget, edit, share
    Facts {
        #[command(subcommand)]
        action: Option<FactsCommands>,
    },
    /// Search memory across all sessions
    Recall {
        query: String,
        #[arg(short, long, default_value = "10")]
        limit: usize,
    },
    /// Backfill FTS index for existing messages
    MemoryBackfill,
    /// Show memory statistics
    MemoryStats,
    /// Show or switch the model tier: `local` or `remote`
    Tier { tier: Option<String> },
    /// List the models, or switch to one: its name or a unique part of it
    Model { name: Option<String> },
    /// Show or change the last conversation's mode: `jarvis mode approval
    /// assisted`, `jarvis mode sandbox off`, `jarvis mode autopilot`
    Mode {
        what: Option<String>,
        value: Option<String>,
    },
    /// What real use looked like: how slow, where the time went, what went
    /// wrong, what you flagged (from the turn log)
    Report,
    /// Start Ollama, load the keys, start the daemon and open the TUI
    Up {
        /// Restart a running daemon, to reload its config and keys
        #[arg(long)]
        restart: bool,
        /// Start everything but do not open the TUI
        #[arg(long)]
        no_tui: bool,
        /// Open the conversation used last instead of a new one
        #[arg(long = "continue")]
        continue_last: bool,
    },
    /// Undo Jarvis's last file change, or the one with this id
    Undo {
        /// A change id (or its start) from `--list`
        id: Option<String>,
        /// List recent changes and what undoing each would do
        #[arg(long)]
        list: bool,
        /// Undo even though the file changed after Jarvis wrote it
        #[arg(long)]
        force: bool,
    },
    /// Folders whose files may be sent to a remote model
    Egress {
        #[command(subcommand)]
        action: EgressCommands,
    },
    /// Run the eval suite and report pass rates
    #[command(args_conflicts_with_subcommands = true)]
    Eval {
        #[command(subcommand)]
        action: Option<EvalCommands>,
        /// Only cases whose id contains this, or that carry this tag
        #[arg(short, long)]
        filter: Option<String>,
        /// Attempts per case; models are not deterministic
        #[arg(short, long, default_value = "3")]
        repeat: usize,
        /// Model to evaluate instead of the configured one
        #[arg(short, long)]
        model: Option<String>,
        /// Use a scripted model and grade only what the code decides
        #[arg(long)]
        offline: bool,
        /// Evaluate the [remote] model (with --model to pick one of its models)
        #[arg(long)]
        remote: bool,
        /// Re-record web tapes from the real search and fetch servers
        #[arg(long)]
        record: bool,
        /// Seconds before a turn counts as failed
        #[arg(long, default_value = "180")]
        timeout: u64,
        /// Directory holding cases/, tapes/ and results/
        #[arg(long, default_value = "evals")]
        dir: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum EgressCommands {
    /// Allow files in this folder to be sent to a remote model
    Allow { folder: String },
    /// Stop allowing a folder
    Remove { folder: String },
    /// List allowed folders
    List,
}

#[derive(Subcommand)]
enum EvalCommands {
    /// Show which cases changed between two runs. Exits 1 if any got worse.
    ///
    /// Without arguments: the newest run against the one before it with the
    /// same model and grading. Each run is a results file or part of its id.
    Diff {
        old: Option<String>,
        new: Option<String>,
        /// Directory holding results/
        #[arg(long, default_value = "evals")]
        dir: std::path::PathBuf,
    },
    /// The retrieval eval: keyword, meaning and hybrid recall over a fixed
    /// corpus, from recorded embeddings (no model needed).
    Recall {
        /// Re-record the embeddings through the configured Ollama model
        #[arg(long)]
        record: bool,
        /// Score hybrid recall at floors 0.30 to 0.80, to choose one
        #[arg(long)]
        sweep: bool,
        /// The relevance floor (default: the shipped `[memory] semantic_floor`)
        #[arg(long)]
        floor: Option<f32>,
        /// Directory holding recall/ and results/
        #[arg(long, default_value = "evals")]
        dir: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum SessionCommands {
    /// List all sessions
    List {
        #[arg(short, long, default_value = "20")]
        limit: usize,
    },
    /// Create a new session
    New,
    /// The conversation used last (what `--continue` opens)
    Last,
    /// Delete a session
    Delete { session_id: String },
    /// Show full conversation history
    Show { session_id: String },
    /// Prune empty sessions
    Prune,
}

#[derive(Subcommand)]
enum DaemonCommands {
    /// Run daemon in foreground
    Run,
    /// Start daemon in background
    Start,
    /// Stop daemon
    Stop,
    /// Check daemon status
    Status,
}

#[derive(Subcommand)]
enum FactsCommands {
    /// Forget fact <n> (numbers from `jarvis facts`)
    Forget { n: i64 },
    /// Rewrite fact <n>, keeping its number
    Edit {
        n: i64,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Fact <n> may go to the remote model
    Share { n: i64 },
    /// Keep fact <n> on this machine only
    Unshare { n: i64 },
}

/// The daemon request for `jarvis facts ...`. Every answer is the list.
fn facts_request(action: Option<FactsCommands>) -> Request {
    match action {
        None => Request::new("facts.list", json!({})),
        Some(FactsCommands::Forget { n }) => Request::new("facts.forget", json!({ "id": n })),
        Some(FactsCommands::Edit { n, text }) => {
            Request::new("facts.edit", json!({ "id": n, "text": text.join(" ") }))
        }
        Some(FactsCommands::Share { n }) => {
            Request::new("facts.share", json!({ "id": n, "shareable": true }))
        }
        Some(FactsCommands::Unshare { n }) => {
            Request::new("facts.share", json!({ "id": n, "shareable": false }))
        }
    }
}

#[derive(Subcommand)]
enum PermissionsCommands {
    /// Show the current rules
    Show,
    /// Let a tool run without asking
    Allow { tool: String },
    /// Ask for confirmation before a tool runs
    Ask { tool: String },
    /// Never run a tool
    Deny { tool: String },
    /// Remove a rule, restoring the default behaviour
    Reset { tool: String },
    /// Manage per-command rules for shell.run
    Command {
        #[command(subcommand)]
        action: CommandRuleCommands,
    },
    /// Show recent tool decisions
    Audit {
        #[arg(short, long, default_value = "20")]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum CommandRuleCommands {
    /// Run matching commands without asking
    Allow {
        /// Glob over the whole command, e.g. "git status" or "git *"
        pattern: String,
    },
    /// Ask before running matching commands
    Ask { pattern: String },
    /// Never run matching commands
    Deny { pattern: String },
    /// Remove a command rule
    Forget { pattern: String },
}

fn get_socket_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("jarvis")
        .join("jarvis.sock")
}

fn get_pid_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("jarvis")
        .join("jarvis.pid")
}

fn get_log_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("jarvis")
        .join("jarvis.log")
}

/// Is a daemon actually listening, rather than just having left a PID file?
///
/// A successful connect is the only honest evidence: the PID file survives a
/// crash, and a shell that exited can leave a stale socket behind.
async fn daemon_responds() -> bool {
    let path = get_socket_path();
    if !path.exists() {
        return false;
    }
    tokio::net::UnixStream::connect(&path).await.is_ok()
}

/// Wait until the socket answers, or the timeout passes.
async fn wait_for_daemon(timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if daemon_responds().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until nothing answers on the socket, or the timeout passes.
async fn wait_for_daemon_to_stop(timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !daemon_responds().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn send_request(request: Request) -> anyhow::Result<Response> {
    Ok(send_request_streaming(request, false).await?.0)
}

/// Send a request and optionally print assistant chunks as they arrive.
///
/// Returns the final response and whether anything was streamed, so the caller
/// can avoid printing the answer twice. Streaming is only requested for
/// interactive `ask`; other commands have no chunks.
async fn send_request_streaming(
    request: Request,
    stream: bool,
) -> anyhow::Result<(Response, bool)> {
    let socket_path = get_socket_path();
    if !socket_path.exists() {
        anyhow::bail!("Daemon not running");
    }
    let stream_socket = UnixStream::connect(&socket_path).await?;
    exchange(stream_socket, request, stream).await
}

/// How a request to the daemon ended. `NotRunning` and `Lost` differ in
/// whether the daemon may have acted: nothing was sent, or it was and the
/// connection dropped before the answer.
#[derive(Debug)]
enum AskOutcome {
    NotRunning,
    Answered(Response, bool),
    Lost(anyhow::Error),
}

async fn ask_daemon(socket_path: &std::path::Path, request: Request, stream: bool) -> AskOutcome {
    let Ok(socket) = UnixStream::connect(socket_path).await else {
        return AskOutcome::NotRunning;
    };
    match exchange(socket, request, stream).await {
        Ok((response, printed)) => AskOutcome::Answered(response, printed),
        Err(e) => AskOutcome::Lost(e),
    }
}

/// Send `request` on an open connection and read until its response,
/// answering confirmation prompts on the way.
async fn exchange(
    socket: UnixStream,
    request: Request,
    stream: bool,
) -> anyhow::Result<(Response, bool)> {
    let (reader, mut writer) = socket.into_split();
    let request_id = request.id;

    writer
        .write_all(format!("{}\n", Message::Request(request).encode()).as_bytes())
        .await?;
    writer.flush().await?;

    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let mut printed = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            anyhow::bail!("Daemon closed the connection");
        }
        match Message::decode(&line)? {
            // The daemon needs a decision before it can answer. Prompt, send
            // the answer back, and keep reading for the real response.
            Message::ConfirmationRequest(request) => {
                let (approved, choice) = answer_confirmation(&request);
                let reply = Message::ConfirmationReply(jarvis_common::ipc::ConfirmationReply {
                    reason: None,
                    id: request.id,
                    approved,
                    choice,
                });
                writer
                    .write_all(format!("{}\n", reply.encode()).as_bytes())
                    .await?;
                writer.flush().await?;
            }
            Message::Chunk(chunk) => {
                if stream && chunk.id == request_id {
                    print!("{}", chunk.text);
                    let _ = std::io::stdout().flush();
                    printed = true;
                }
            }
            Message::Response(response) => return Ok((response, printed)),
            other => {
                info!("ignoring unexpected message from daemon: {:?}", other);
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // The daemon detaches from the terminal, so stdout is not a usable log
    // sink. Log to a file so agent turns are debuggable after the fact.
    if let Commands::Daemon {
        action: DaemonCommands::Run,
    } = cli.command
    {
        let config = jarvis_core::config::Config::load();
        let log_path = config.general.data_dir.join("jarvis.log");
        if let Err(e) = jarvis_core::init_tracing_to_file(&log_path) {
            eprintln!("warning: could not open log file: {}", e);
        }
    } else if !matches!(cli.command, Commands::Eval { .. })
        || std::env::var_os("RUST_LOG").is_some()
    {
        // An eval prints its own progress; per-turn INFO lines would bury
        // it. RUST_LOG turns them back on when debugging a case.
        init_tracing();
    }
    match cli.command {
        Commands::Eval {
            action: Some(EvalCommands::Diff { old, new, dir }),
            ..
        } => {
            return eval::diff(&dir.join("results"), old.as_deref(), new.as_deref());
        }
        Commands::Eval {
            action:
                Some(EvalCommands::Recall {
                    record,
                    sweep,
                    floor,
                    dir,
                }),
            ..
        } => {
            return eval::recall(&dir, record, sweep, floor).await;
        }
        Commands::Eval {
            action: None,
            filter,
            repeat,
            model,
            offline,
            remote,
            record,
            timeout,
            dir,
        } => {
            return eval::run(eval::EvalArgs {
                dir,
                filter,
                repeat,
                model,
                offline,
                remote,
                record,
                timeout,
            })
            .await;
        }
        Commands::Ask { prompt } => {
            // Try to connect to daemon first
            // Each CLI invocation starts a fresh session so questions don't leak
            // between separate terminal invocations.
            let session = match send_request(Request::new("session.new", json!({}))).await {
                Ok(r) if r.ok => r
                    .result
                    .and_then(|r| r["session_id"].as_str().map(String::from))
                    .unwrap_or_default(),
                // The daemon is up but could not start one: say why, rather
                // than asking without a conversation.
                Ok(r) => {
                    eprintln!(
                        "Error: could not start a conversation: {}",
                        r.error.unwrap_or_default()
                    );
                    std::process::exit(1);
                }
                // No daemon: the ask below runs in direct mode.
                Err(_) => String::new(),
            };
            let request = Request::new("ask", json!({"prompt": prompt, "session": session}));
            let interactive = std::io::stdout().is_terminal();
            match ask_daemon(&get_socket_path(), request, interactive).await {
                AskOutcome::Answered(response, printed) => {
                    if printed {
                        println!();
                    }
                    if response.ok {
                        let result = response.result.as_ref();
                        let cancelled = result
                            .and_then(|r| r.get("cancelled"))
                            .and_then(|c| c.as_bool())
                            .unwrap_or(false);
                        if cancelled {
                            // Keep any partial answer the user already saw.
                            println!("[cancelled]");
                            return Ok(());
                        }
                        if let Some(resp) = result
                            .and_then(|r| r.get("response"))
                            .and_then(|r| r.as_str())
                        {
                            if !printed {
                                println!("{}", resp);
                            }
                            if let Some(footer) = result
                                .and_then(|r| r.get("footer"))
                                .and_then(|f| f.as_str())
                            {
                                print_footer(footer, interactive);
                            }
                            return Ok(());
                        }
                    }
                    println!(
                        "Error: {}",
                        response
                            .error
                            .unwrap_or_else(|| "Unknown error".to_string())
                    );
                }
                // The daemon may have done any part of the request before the
                // connection dropped - an approved write, say - so running it
                // again here could do the same thing twice.
                AskOutcome::Lost(e) => {
                    eprintln!(
                        "The daemon stopped before answering ({}). The request may have run in part, so it was not run again. `jarvis undo --list` shows any file changes.",
                        e
                    );
                    std::process::exit(1);
                }
                AskOutcome::NotRunning => {
                    // Fallback to direct mode
                    info!("Daemon not running, using direct mode");
                    let orch = Orchestrator::new()?;
                    // A one-off ask is its own conversation.
                    let conv = orch.new_conversation();
                    let (response, footer, _timing) = orch
                        .run_with_footer(
                            &conv,
                            &prompt,
                            Some(&TerminalConfirmer),
                            None,
                            None,
                            None,
                            None,
                        )
                        .await?;
                    println!("{}", response);
                    print_footer(&footer, std::io::stdout().is_terminal());
                }
            }
        }
        Commands::Daemon { action } => match action {
            DaemonCommands::Run => {
                info!("Starting Jarvis daemon in foreground...");
                let config = jarvis_core::config::Config::load();
                let daemon = match jarvis_core::daemon::Daemon::new(config.clone()) {
                    Ok(daemon) => daemon,
                    Err(e) => {
                        // `daemon start` sends stderr to /dev/null, so the
                        // log is the only place this reason can be read.
                        error!("Daemon cannot start: {}", e);
                        eprintln!("Daemon cannot start: {}", e);
                        std::process::exit(1);
                    }
                };
                daemon.write_pid().await?;
                // Load the model now, not when the first question arrives.
                daemon.warm_up_default().await;
                // Keep stored messages embedded for recall by meaning (8a).
                daemon.start_embedding();
                let daemon_arc = std::sync::Arc::new(daemon.clone());
                let server =
                    jarvis_core::ipc::server::IpcServer::new(daemon_arc, daemon.get_socket_path());
                use tokio::signal::unix::{signal, SignalKind};
                let mut terminate = signal(SignalKind::terminate())?;
                let mut interrupt = signal(SignalKind::interrupt())?;
                let mut hangup = signal(SignalKind::hangup())?;
                let serving = server.start();
                tokio::pin!(serving);
                let why = loop {
                    tokio::select! {
                        result = &mut serving => {
                            if let Err(e) = result {
                                // The daemon is useless without a listener, so
                                // say why and exit instead of appearing alive.
                                error!("IPC server stopped: {}", e);
                                let _ = daemon.remove_pid().await;
                                std::process::exit(1);
                            }
                            break "the listener closed";
                        }
                        // `jarvis daemon stop`, the system shutting down.
                        _ = terminate.recv() => break "SIGTERM",
                        _ = interrupt.recv() => break "SIGINT",
                        // A terminal closing. The daemon belongs to no
                        // terminal, so it is not a reason to stop.
                        _ = hangup.recv() => info!("SIGHUP ignored: the daemon keeps running"),
                    }
                };
                info!("Shutting down daemon ({})", why);
                let _ = daemon.remove_pid().await;
                let _ = std::fs::remove_file(daemon.get_socket_path());
                // The MCP sidecars read their stdin until it closes, which
                // it does when this process exits: they stop with it.
                std::process::exit(0);
            }
            DaemonCommands::Start => {
                // A second daemon would unlink the live one's socket and
                // leave that process unreachable, so refuse outright.
                if daemon_responds().await {
                    println!("Daemon is already running.");
                } else {
                    // Check the provider here, in the foreground, so a typo
                    // in the config is reported to the user instead of only
                    // to a log behind a 5-second "did not start".
                    let config = jarvis_core::config::Config::load();
                    if let Err(e) = jarvis_core::provider::from_config(&config) {
                        eprintln!("Daemon cannot start: {}", e);
                        std::process::exit(1);
                    }
                    println!("Starting daemon in background...");
                    // Its own process group and no terminal: Ctrl+C or closing
                    // the terminal it was started from must not reach it.
                    use std::os::unix::process::CommandExt as _;
                    std::process::Command::new(std::env::current_exe()?)
                        .arg("daemon")
                        .arg("run")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .process_group(0)
                        .spawn()?;

                    // "Started" has to mean the socket answers. Reporting
                    // success because a process was spawned is how a dead
                    // daemon ends up looking healthy.
                    if wait_for_daemon(Duration::from_secs(5)).await {
                        println!("Daemon started");
                    } else {
                        println!("Daemon did not start. Check the log:");
                        println!("  {}", get_log_path().display());
                        std::process::exit(1);
                    }
                }
            }
            DaemonCommands::Stop => {
                let pid_path = get_pid_path();
                let socket_path = get_socket_path();

                let mut killed = false;
                if pid_path.exists() {
                    let pid = std::fs::read_to_string(&pid_path)?.trim().to_string();
                    println!("Stopping daemon (PID: {})...", pid);
                    let _ = std::process::Command::new("kill").arg(&pid).status();
                    killed = true;
                }

                let gone = wait_for_daemon_to_stop(Duration::from_secs(3)).await;
                let _ = std::fs::remove_file(&pid_path);
                if gone {
                    // Only remove the socket once nothing is listening on it.
                    let _ = std::fs::remove_file(&socket_path);
                }

                if gone && (killed || !socket_path.exists()) {
                    println!("Daemon stopped");
                } else if !gone {
                    println!("A daemon is still answering on {}", socket_path.display());
                } else {
                    println!("Daemon not running");
                }
            }
            DaemonCommands::Status => {
                let pid_path = get_pid_path();
                if daemon_responds().await {
                    let pid = std::fs::read_to_string(&pid_path)
                        .map(|p| p.trim().to_string())
                        .unwrap_or_else(|_| "unknown".to_string());
                    println!("Daemon is running (PID: {})", pid);
                    println!("Socket: {:?}", get_socket_path());
                } else if pid_path.exists() {
                    println!("Daemon is not running (stale PID file)");
                    println!("Socket: {:?}", get_socket_path());
                } else {
                    println!("Daemon is not running");
                }
            }
        },
        Commands::Status => {
            // Try daemon first
            let request = Request::new("status", json!({}));
            match send_request(request).await {
                Ok(response) => {
                    if response.ok {
                        if let Some(result) = response.result {
                            let field = |key: &str| {
                                result
                                    .get(key)
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown")
                                    .to_string()
                            };
                            println!("Daemon:   running");
                            println!("Provider: {} ({})", field("provider"), field("base_url"));
                            println!("Model:    {}", field("model"));
                            println!("Tier:     {}", field("tier"));
                            println!("Privacy:  {}", field("privacy"));
                            println!("Last:     {}", field("last_session"));
                            if let Some(line) = jarvis_common::ipc::semantic_recall_line(&result) {
                                println!("{line}");
                            }
                            if let Some(tools) = result.get("tools").and_then(|t| t.as_array()) {
                                println!();
                                print_tools(tools);
                            }
                        }
                    }
                }
                Err(_) => {
                    // Report the configuration a direct-mode turn would use,
                    // not a hard-coded default.
                    let config = jarvis_core::config::Config::load();
                    println!("Daemon:   not running (direct mode)");
                    match jarvis_core::provider::from_config(&config) {
                        Ok(provider) => {
                            println!("Provider: {} ({})", provider.name(), config.model.base_url)
                        }
                        Err(e) => println!("Provider: error - {}", e),
                    }
                    println!("Model:    {}", config.model.default_model);
                    if let Ok(destination) = jarvis_core::egress::destination(&config.model) {
                        println!("Privacy:  {}", destination.notice());
                    }
                }
            }
        }
        Commands::Tools => {
            let request = Request::new("tools.list", json!({}));
            match send_request(request).await {
                Ok(response) => {
                    if response.ok {
                        if let Some(result) = response.result {
                            match result.get("tools").and_then(|t| t.as_array()) {
                                Some(tools) => print_tools(tools),
                                None => println!("{}", serde_json::to_string_pretty(&result)?),
                            }
                        }
                    }
                }
                Err(_) => {
                    println!("Daemon not running, cannot list tools");
                }
            }
        }
        Commands::Permissions { action } => {
            let config = jarvis_core::config::Config::load();
            let manager = PermissionManager::new(&config)?;
            match action {
                PermissionsCommands::Show => {
                    println!("Policy file: {}", manager.get_config_path().display());
                    println!();
                    println!("{:<22} {:<6} EFFECT", "TOOL", "ACTION");
                    for rule in manager.rules() {
                        println!(
                            "{:<22} {:<6} {}",
                            rule.tool,
                            action_name(&rule.action),
                            rule.action.label()
                        );
                        for p in rule.patterns.iter().flatten() {
                            println!(
                                "  {:<20} {:<6} {}",
                                format!("\"{}\"", p.pattern),
                                action_name(&p.action),
                                p.action.label()
                            );
                        }
                    }
                    println!();
                    println!("A tool with no rule defaults to 'ask'.");
                    println!(
                        "For shell.run, if several patterns match, the most restrictive wins."
                    );
                }
                PermissionsCommands::Command { action } => match action {
                    CommandRuleCommands::Allow { pattern } => {
                        manager.set_pattern("shell.run", &pattern, PermissionAction::Allow)?;
                        println!("Commands matching \"{}\" will run without asking.", pattern);
                    }
                    CommandRuleCommands::Ask { pattern } => {
                        manager.set_pattern("shell.run", &pattern, PermissionAction::Ask)?;
                        println!("Commands matching \"{}\" will ask first.", pattern);
                    }
                    CommandRuleCommands::Deny { pattern } => {
                        manager.set_pattern("shell.run", &pattern, PermissionAction::Deny)?;
                        println!("Commands matching \"{}\" will never run.", pattern);
                    }
                    CommandRuleCommands::Forget { pattern } => {
                        if manager.remove_pattern("shell.run", &pattern)? {
                            println!("Removed the rule for \"{}\".", pattern);
                        } else {
                            println!("There was no rule for \"{}\".", pattern);
                        }
                    }
                },
                PermissionsCommands::Allow { tool } => {
                    set_permission(&manager, &tool, PermissionAction::Allow)?;
                }
                PermissionsCommands::Ask { tool } => {
                    set_permission(&manager, &tool, PermissionAction::Ask)?;
                }
                PermissionsCommands::Deny { tool } => {
                    set_permission(&manager, &tool, PermissionAction::Deny)?;
                }
                PermissionsCommands::Reset { tool } => {
                    if manager.remove_rule(&tool)? {
                        println!(
                            "Removed the rule for {}. It now falls back to the default (ask).",
                            tool
                        );
                    } else {
                        println!("There was no rule for {}.", tool);
                    }
                }
                PermissionsCommands::Audit { limit } => {
                    let entries = manager.get_audit_log(limit)?;
                    if entries.is_empty() {
                        println!("No tool decisions recorded yet.");
                    } else {
                        println!("{:<20} {:<16} ARGS", "TOOL", "DECISION");
                        for entry in entries {
                            println!(
                                "{:<20} {:<16} {}",
                                entry.tool,
                                entry.decision,
                                compact_args(&entry.args)
                            );
                        }
                    }
                }
            }
        }
        Commands::Session { action } => match action {
            SessionCommands::List { limit } => {
                let request = Request::new("session.list", json!({"limit": limit}));
                let current_req = Request::new("session.last", json!({}));
                match send_request(request).await {
                    Ok(response) => {
                        let current_id = if let Ok(cur) = send_request(current_req).await {
                            if cur.ok {
                                if let Some(r) = cur.result {
                                    r.get("session_id")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string())
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if response.ok {
                            if let Some(result) = response.result {
                                if let Some(sessions) =
                                    result.get("sessions").and_then(|s| s.as_array())
                                {
                                    if sessions.is_empty() {
                                        println!("No sessions found");
                                    } else {
                                        println!("Sessions:");
                                        for s in sessions {
                                            let id =
                                                s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                                            let title = s
                                                .get("title")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("Untitled");
                                            let count = s
                                                .get("message_count")
                                                .and_then(|v| v.as_i64())
                                                .unwrap_or(0);
                                            let marker = if let Some(ref cur) = current_id {
                                                if cur == id {
                                                    "*"
                                                } else {
                                                    " "
                                                }
                                            } else {
                                                " "
                                            };
                                            // Try to get relative time from updated_at
                                            let updated = s
                                                .get("updated_at")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            // Parse and format relative time (simple)
                                            let time_str = if let Ok(dt) =
                                                chrono::DateTime::parse_from_rfc3339(updated)
                                            {
                                                let dt_utc = dt.with_timezone(&chrono::Utc);
                                                let now = chrono::Utc::now();
                                                let diff = now.signed_duration_since(dt_utc);
                                                if diff.num_seconds() < 60 {
                                                    "just now".to_string()
                                                } else if diff.num_minutes() < 60 {
                                                    format!("{}m ago", diff.num_minutes())
                                                } else if diff.num_hours() < 24 {
                                                    format!("{}h ago", diff.num_hours())
                                                } else if diff.num_days() < 7 {
                                                    format!("{}d ago", diff.num_days())
                                                } else {
                                                    dt_utc.format("%Y-%m-%d").to_string()
                                                }
                                            } else {
                                                updated.to_string()
                                            };
                                            println!(
                                                "{} {} - {} ({} messages, {})",
                                                marker,
                                                &id[..8.min(id.len())],
                                                title,
                                                count,
                                                time_str
                                            );
                                        }
                                    }
                                }
                            }
                        } else {
                            println!("Error: {}", response.error.unwrap_or_default());
                        }
                    }
                    Err(_) => println!("Daemon not running"),
                }
            }
            SessionCommands::New => {
                let request = Request::new("session.new", json!({}));
                match send_request(request).await {
                    Ok(response) => {
                        if response.ok {
                            if let Some(result) = response.result {
                                if let Some(sid) = result.get("session_id").and_then(|v| v.as_str())
                                {
                                    println!("Created new session: {}", sid);
                                }
                            }
                        } else {
                            println!("Error: {}", response.error.unwrap_or_default());
                        }
                    }
                    Err(_) => println!("Daemon not running"),
                }
            }
            SessionCommands::Last => {
                match send_request(Request::new("session.last", json!({}))).await {
                    Ok(response) => match response.result.as_ref().map(conversation_from_last) {
                        Some(Ok(id)) => println!("Last conversation: {}", id),
                        Some(Err(message)) => println!("{}", message),
                        None => println!("Error: {}", response.error.unwrap_or_default()),
                    },
                    Err(_) => println!("Daemon not running"),
                }
            }
            SessionCommands::Delete { session_id } => {
                let request = Request::new("session.delete", json!({"session_id": session_id}));
                match send_request(request).await {
                    Ok(response) => {
                        if response.ok {
                            println!("Deleted session: {}", session_id);
                        } else {
                            println!("Error: {}", response.error.unwrap_or_default());
                        }
                    }
                    Err(_) => println!("Daemon not running"),
                }
            }
            SessionCommands::Show { session_id } => {
                let request = Request::new("session.show", json!({"session_id": session_id}));
                match send_request(request).await {
                    Ok(response) => {
                        if response.ok {
                            if let Some(result) = response.result {
                                if let Some(messages) =
                                    result.get("messages").and_then(|m| m.as_array())
                                {
                                    if messages.is_empty() {
                                        println!("No messages in this session");
                                    } else {
                                        for msg in messages {
                                            let role = msg
                                                .get("role")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("?");
                                            let content = msg
                                                .get("content")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            println!("[{}]: {}", role, content);
                                            if let Some(footer) =
                                                msg.get("footer").and_then(|v| v.as_str())
                                            {
                                                println!("    ({footer})");
                                            }
                                            println!("---");
                                        }
                                    }
                                }
                            }
                        } else {
                            println!("Error: {}", response.error.unwrap_or_default());
                        }
                    }
                    Err(_) => println!("Daemon not running"),
                }
            }
            SessionCommands::Prune => {
                let request = Request::new("session.prune", json!({}));
                match send_request(request).await {
                    Ok(response) => {
                        if response.ok {
                            if let Some(result) = response.result {
                                if let Some(pruned) = result.get("pruned").and_then(|v| v.as_u64())
                                {
                                    println!("Pruned {} empty session(s)", pruned);
                                }
                            }
                        } else {
                            println!("Error: {}", response.error.unwrap_or_default());
                        }
                    }
                    Err(_) => println!("Daemon not running"),
                }
            }
        },
        Commands::Facts { action } => {
            let response = send_request(facts_request(action)).await?;
            if !response.ok {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }
            let result = response.result.unwrap_or_default();
            for line in jarvis_common::ipc::facts_lines(&result) {
                println!("{line}");
            }
        }
        Commands::Recall { query, limit } => {
            let request = Request::new("memory.recall", json!({"query": query, "limit": limit}));
            match send_request(request).await {
                Ok(response) => {
                    if response.ok {
                        if let Some(result) = response.result {
                            if let Some(results) = result.get("results").and_then(|r| r.as_array())
                            {
                                if results.is_empty() {
                                    println!("No memories found.");
                                    return Ok(());
                                }
                                for r in results {
                                    let session =
                                        r.get("session_id").and_then(|s| s.as_str()).unwrap_or("?");
                                    let role =
                                        r.get("role").and_then(|s| s.as_str()).unwrap_or("?");
                                    let snip =
                                        r.get("snippet").and_then(|s| s.as_str()).unwrap_or("");
                                    let sid = if session.len() > 8 {
                                        &session[..8]
                                    } else {
                                        session
                                    };
                                    println!("[{}] {}: {}", sid, role, snip);
                                }
                                return Ok(());
                            }
                        }
                    }
                    println!("Error: {}", response.error.unwrap_or_default());
                }
                Err(_) => println!("Daemon not running"),
            }
        }
        Commands::MemoryBackfill => {
            let request = Request::new("memory.backfill", json!({}));
            match send_request(request).await {
                Ok(response) => {
                    if response.ok {
                        if let Some(result) = response.result {
                            if let Some(count) = result.get("indexed").and_then(|c| c.as_u64()) {
                                println!("Indexed {} messages.", count);
                                return Ok(());
                            }
                        }
                    }
                    println!("Error: {}", response.error.unwrap_or_default());
                }
                Err(_) => println!("Daemon not running"),
            }
        }
        Commands::Tier { tier } => {
            let session = last_conversation().await?;
            let Some(tier) = tier else {
                let response =
                    send_request(Request::new("model.list", json!({ "session": session }))).await?;
                let remote = response
                    .result
                    .as_ref()
                    .and_then(|r| r["models"].as_array().cloned())
                    .into_iter()
                    .flatten()
                    .find(|m| m["current"] == true)
                    .map(|m| m["remote"] == true);
                println!(
                    "{} (conversation {})",
                    match remote {
                        Some(true) => "remote",
                        Some(false) => "local",
                        None => "unknown",
                    },
                    short_id(&session)
                );
                return Ok(());
            };
            if tier != "local" && tier != "remote" {
                anyhow::bail!("tier must be 'local' or 'remote', not '{}'", tier);
            }
            let response = send_request(Request::new(
                "tier.set",
                json!({ "tier": tier, "session": session }),
            ))
            .await?;
            println!("Conversation {}:", short_id(&session));
            match (response.ok, response.result) {
                (true, Some(result)) => {
                    let field = |k: &str| {
                        result
                            .get(k)
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string()
                    };
                    println!("Now answering with {} ({})", field("model"), field("tier"));
                    println!("{}", field("privacy"));
                }
                _ => anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "could not switch tier".into())
                ),
            }
        }
        Commands::Up {
            restart,
            no_tui,
            continue_last,
        } => up::run(restart, !no_tui, continue_last).await?,
        Commands::Report => {
            // Read directly, so it works with the daemon stopped.
            let data = jarvis_core::config::Config::load().general.data_dir;
            let mut text = String::new();
            for name in ["turns.1.jsonl", "turns.jsonl"] {
                if let Ok(part) = std::fs::read_to_string(data.join(name)) {
                    text.push_str(&part);
                }
            }
            print!("{}", jarvis_core::turn_report::summarize(&text));
            println!("\nLog: {}", data.join("turns.jsonl").display());
        }
        Commands::Model { name } => {
            let session = last_conversation().await?;
            println!("Conversation {}:", short_id(&session));
            let Some(name) = name else {
                let response =
                    send_request(Request::new("model.list", json!({ "session": session }))).await?;
                let result = response
                    .result
                    .ok_or_else(|| anyhow::anyhow!("{}", response.error.unwrap_or_default()))?;
                for line in model_lines(&result) {
                    println!("{}", line);
                }
                return Ok(());
            };
            let response = send_request(Request::new(
                "model.set",
                json!({ "model": name, "session": session }),
            ))
            .await?;
            match (response.ok, response.result) {
                (true, Some(result)) => {
                    let field = |k: &str| {
                        result
                            .get(k)
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string()
                    };
                    println!("Now answering with {} ({})", field("model"), field("tier"));
                    println!("{}", field("privacy"));
                }
                _ => anyhow::bail!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "could not switch model".into())
                ),
            }
        }
        Commands::Mode { what, value } => {
            let session = last_conversation().await?;
            let params = match what {
                None => json!({}),
                Some(what) => jarvis_common::mode_change(&what, value.as_deref().unwrap_or(""))
                    .map_err(|e| anyhow::anyhow!(e))?,
            };
            let mut params = params;
            params["session"] = json!(session);
            let response = send_request(Request::new("mode.set", params)).await?;
            let result = response
                .result
                .ok_or_else(|| anyhow::anyhow!("{}", response.error.unwrap_or_default()))?;
            println!(
                "Conversation {}: {}",
                short_id(&session),
                result["mode_label"].as_str().unwrap_or("?")
            );
            if let Some(note) = result["note"].as_str() {
                println!("{note}");
            }
        }
        Commands::Undo { id, list, force } => {
            use jarvis_core::undo::{self, UndoPlan, UndoStore};
            // Read directly, not through the daemon: undo works with it stopped.
            let config = jarvis_core::config::Config::load();
            let store = UndoStore::for_config(&config)?;
            if list {
                let changes = store.list()?;
                if changes.is_empty() {
                    println!("No changes to undo.");
                }
                for change in changes.iter().take(20) {
                    println!("{}", undo::list_line(change));
                }
                return Ok(());
            }
            let plan = match store.plan(id.as_deref(), force) {
                Ok(plan) => plan,
                Err(jarvis_core::error::JarvisError::Tool(why)) => {
                    // "no change to undo" / "no change with id ..."
                    let mut why = why.chars();
                    let first = why
                        .next()
                        .map(|c| c.to_uppercase().to_string())
                        .unwrap_or_default();
                    eprintln!("{}{}.", first, why.as_str());
                    std::process::exit(1);
                }
                Err(e) => return Err(e.into()),
            };
            if let UndoPlan::Refuse { reason, .. } = &plan {
                eprintln!("Cannot undo: {}", reason);
                std::process::exit(1);
            }
            if force {
                eprintln!(
                    "--force: anything changed in the file after Jarvis wrote it will be lost."
                );
            }
            eprint!("{} [y/N] ", undo::describe(&plan));
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if answer.trim().eq_ignore_ascii_case("y") {
                let audit = jarvis_core::permissions::PermissionManager::new(&config)?;
                undo::apply_recorded(&store, &plan, force, &audit)?;
                println!("Undone. The undo is itself a change: `jarvis undo --list` shows its id if you need it back.");
            } else {
                println!("Nothing changed.");
            }
        }
        Commands::Egress { action } => {
            let config = jarvis_core::config::Config::load();
            let file = config
                .general
                .data_dir
                .join(jarvis_core::egress::ALLOW_FILE);
            match action {
                EgressCommands::List => {
                    let from_config = &config.egress.file_allow;
                    let from_prompts = jarvis_core::egress::allowed_folders(&file);
                    if from_config.is_empty() && from_prompts.is_empty() {
                        println!("No folders allowed: files are asked about before they are sent.");
                    }
                    for folder in from_config {
                        println!("{}  (config.toml)", folder);
                    }
                    for folder in from_prompts {
                        println!("{}", folder);
                    }
                }
                EgressCommands::Allow { folder } => {
                    let folder = absolute_folder(&folder)?;
                    let home = dirs::home_dir().unwrap_or_default();
                    let policy = jarvis_core::egress::Policy::defaults(&home);
                    if policy.is_never(&folder) {
                        anyhow::bail!(
                            "files under {} are never sent to a remote model; allowing it would have no effect",
                            folder.display()
                        );
                    }
                    let folder = folder.display().to_string();
                    if jarvis_core::egress::allow_folder(&file, &folder)? {
                        println!(
                            "Allowed: files in {} may be sent to a remote model (redacted).",
                            folder
                        );
                    } else {
                        println!("Already allowed: {}", folder);
                    }
                }
                EgressCommands::Remove { folder } => {
                    let folder = absolute_folder(&folder)?.display().to_string();
                    if jarvis_core::egress::disallow_folder(&file, &folder)? {
                        println!("Removed: files in {} will be asked about again.", folder);
                    } else {
                        println!("Not in the list: {}", folder);
                    }
                }
            }
        }
        Commands::MemoryStats => {
            let request = Request::new("memory.stats", json!({}));
            match send_request(request).await {
                Ok(response) => {
                    if response.ok {
                        if let Some(result) = response.result {
                            let msgs = result
                                .get("total_messages")
                                .and_then(|c| c.as_u64())
                                .unwrap_or(0);
                            let sessions = result
                                .get("total_sessions")
                                .and_then(|c| c.as_u64())
                                .unwrap_or(0);
                            let size = result
                                .get("db_size_bytes")
                                .and_then(|c| c.as_u64())
                                .unwrap_or(0);
                            println!("Messages: {}", msgs);
                            println!("Sessions: {}", sessions);
                            println!("DB size: {} bytes ({:.2} KB)", size, size as f64 / 1024.0);
                            return Ok(());
                        }
                    }
                    println!("Error: {}", response.error.unwrap_or_default());
                }
                Err(_) => println!("Daemon not running"),
            }
        }
    }

    Ok(())
}

/// The conversation `session.last` named, or what to do when there is none.
fn conversation_from_last(result: &serde_json::Value) -> Result<String, String> {
    result["session_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(String::from)
        .ok_or_else(|| {
            "There is no conversation yet: open one with `jarvis up` (or ask with `jarvis ask`)."
                .to_string()
        })
}

/// The conversation used last, for `jarvis model` and `jarvis tier`.
async fn last_conversation() -> anyhow::Result<String> {
    let response = send_request(Request::new("session.last", json!({}))).await?;
    let result = response
        .result
        .ok_or_else(|| anyhow::anyhow!("{}", response.error.unwrap_or_default()))?;
    conversation_from_last(&result).map_err(|message| anyhow::anyhow!(message))
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)]
}

/// `jarvis model`: one line per model, the one answering marked.
fn model_lines(result: &serde_json::Value) -> Vec<String> {
    result["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            format!(
                "{} {}  ({})",
                if m["current"].as_bool() == Some(true) {
                    "●"
                } else {
                    " "
                },
                m["name"].as_str().unwrap_or("?"),
                if m["remote"].as_bool() == Some(true) {
                    "remote"
                } else {
                    "local"
                }
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    fn socket_in_temp() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("jarvis-ask-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("jarvis.sock")
    }

    fn request() -> Request {
        Request::new("ask", json!({ "prompt": "write the file" }))
    }

    /// A daemon that reads one request, then does `then` with the socket.
    async fn fake_daemon(path: &std::path::Path, reply: Option<Response>) {
        let listener = UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut line = String::new();
            BufReader::new(reader).read_line(&mut line).await.unwrap();
            if let Some(reply) = reply {
                let text = format!("{}\n", Message::Response(reply).encode());
                writer.write_all(text.as_bytes()).await.unwrap();
            }
            // Dropped here: the connection closes.
        });
    }

    /// The request `jarvis <args>` sends for facts.
    fn facts_request_of(args: &[&str]) -> Request {
        let cli = Cli::try_parse_from(std::iter::once("jarvis").chain(args.iter().copied()))
            .expect("parses");
        match cli.command {
            Commands::Facts { action } => facts_request(action),
            _ => panic!("not a facts command"),
        }
    }

    #[test]
    fn facts_commands_become_daemon_requests() {
        let list = facts_request_of(&["facts"]);
        assert_eq!(list.method, "facts.list");
        let forget = facts_request_of(&["facts", "forget", "3"]);
        assert_eq!(forget.method, "facts.forget");
        assert_eq!(forget.params, json!({ "id": 3 }));
        let edit = facts_request_of(&["facts", "edit", "3", "The", "owner", "has", "two", "cats"]);
        assert_eq!(edit.method, "facts.edit");
        assert_eq!(
            edit.params,
            json!({ "id": 3, "text": "The owner has two cats" })
        );
        let share = facts_request_of(&["facts", "share", "1"]);
        assert_eq!(share.params, json!({ "id": 1, "shareable": true }));
        let unshare = facts_request_of(&["facts", "unshare", "1"]);
        assert_eq!(unshare.params, json!({ "id": 1, "shareable": false }));
        assert!(Cli::try_parse_from(["jarvis", "facts", "forget", "three"]).is_err());
    }

    #[tokio::test]
    async fn no_daemon_means_nothing_was_sent() {
        let path = socket_in_temp();
        assert!(matches!(
            ask_daemon(&path, request(), false).await,
            AskOutcome::NotRunning
        ));
    }

    #[tokio::test]
    async fn a_stale_socket_means_nothing_was_sent() {
        let path = socket_in_temp();
        // Bound, then dropped: the file stays and refuses connections.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(matches!(
            ask_daemon(&path, request(), false).await,
            AskOutcome::NotRunning
        ));
    }

    #[tokio::test]
    async fn a_daemon_that_dies_mid_request_is_lost_and_not_retried() {
        // It may have run an approved write before dying, so running the
        // request again in direct mode could do the same thing twice.
        let path = socket_in_temp();
        fake_daemon(&path, None).await;
        assert!(matches!(
            ask_daemon(&path, request(), false).await,
            AskOutcome::Lost(_)
        ));
    }

    #[tokio::test]
    async fn an_answer_is_returned() {
        let path = socket_in_temp();
        let req = request();
        fake_daemon(
            &path,
            Some(Response::ok(req.id, json!({ "response": "done" }))),
        )
        .await;
        match ask_daemon(&path, req, false).await {
            AskOutcome::Answered(response, printed) => {
                assert!(response.ok);
                assert!(!printed);
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn the_model_list_marks_the_current_one_and_the_remote_ones() {
        let lines = model_lines(&json!({ "models": [
            { "name": "llama3.2:1b", "remote": false, "current": false },
            { "name": "cohere/north-mini-code:free", "remote": true, "current": true },
        ]}));
        assert_eq!(
            lines,
            vec![
                "  llama3.2:1b  (local)".to_string(),
                "● cohere/north-mini-code:free  (remote)".to_string(),
            ]
        );
    }

    #[test]
    fn the_last_conversation_or_a_clear_message() {
        assert_eq!(
            conversation_from_last(&json!({ "session_id": "abc" })),
            Ok("abc".to_string())
        );
        let none = conversation_from_last(&json!({ "session_id": null })).unwrap_err();
        assert!(none.contains("no conversation yet"), "{none}");
        assert!(none.contains("jarvis up"), "says what to do: {none}");
    }
}
