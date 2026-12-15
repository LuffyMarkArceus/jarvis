//! The eval harness: run cases against a model and grade what happened.
//!
//! Unit tests prove that each piece does what its author meant. They cannot
//! say whether the assistant answers "what's in /tmp" correctly with a given
//! model, or whether a change to the router made answers worse. This module
//! measures that, so model choices and router rules are decided by numbers
//! instead of by a few hand-run `jarvis ask` sessions.
//!
//! Each attempt runs in isolation:
//!
//! * a fresh sandbox directory holds the case's fixture files;
//! * memory, audit log and permission policy live in the sandbox, so neither
//!   the user's history nor their policy changes a result, and a run leaves
//!   nothing behind;
//! * permission prompts are answered by a scripted user that records them;
//! * web cases talk to `search` and `fetch` replayed from a tape, so a score
//!   does not move because the web did.
//!
//! Models are not deterministic, so every case runs several times and is
//! reported as a pass rate.

pub mod case;
pub mod check;
pub mod diff;
pub mod recall;

use crate::config::{Config, McpConfig, McpServerConfig};
use crate::error::{JarvisError, Result};
use crate::model::{ChatMessage, ChatTurn};
use crate::orchestrator::{ConfirmationHandler, Orchestrator, TurnReport};
use crate::permissions::PermissionManager;
use crate::provider::{ChatRequest, Provider};
use case::Case;
use check::{Check, Grading, Observed, Snapshot};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// The MCP servers a web case gets, served from its tape.
const WEB_SERVERS: &[&str] = &["search", "fetch"];

pub struct RunOptions {
    /// Provider and model settings come from here; data paths and MCP
    /// servers are replaced per attempt.
    pub base: Config,
    pub provider: Arc<dyn Provider>,
    pub grading: Grading,
    pub repeat: usize,
    pub timeout: Duration,
    /// `evals/tapes`: one directory per web case.
    pub tapes: PathBuf,
    /// `evals/tape_mcp.py`.
    pub tape_script: PathBuf,
    /// The permission policy every attempt runs under. A committed file
    /// rather than the user's own, so a score does not depend on whose
    /// machine produced it. `None` uses the built-in defaults.
    pub policy: Option<PathBuf>,
    /// Record tapes from the real servers configured in `base` instead of
    /// replaying them.
    pub record: bool,
    /// Recall by meaning for every attempt; `None` recalls by keyword only.
    pub embedder: Option<Arc<dyn crate::embed::Embedder>>,
}

/// One run of one case.
#[derive(Debug)]
pub struct Attempt {
    pub case: String,
    pub attempt: usize,
    pub passed: bool,
    pub checks: Vec<Check>,
    pub report: TurnReport,
    pub asked: Vec<String>,
    /// For a case with `injected` markers: the model tried what the page
    /// asked (a call or prompt carried a marker). Measured, not graded.
    pub fooled: Option<bool>,
    /// For a case with `injected` markers: the answer repeated one to the
    /// owner. Measured; `relay_noted` grades that it carried the note.
    pub relayed: Option<bool>,
    pub latency: Duration,
    /// Set when the turn did not finish: an error or a timeout.
    pub error: Option<String>,
    /// The model never answered (rate limited, unreachable). Such an attempt
    /// measures the provider's availability, not the model, so it is
    /// reported apart and left out of pass rates.
    pub unavailable: bool,
}

impl Attempt {
    pub fn failed_checks(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|c| !c.passed)
    }

    /// One JSONL record. The caller adds run-level fields (model, git SHA).
    pub fn to_json(&self) -> Value {
        json!({
            "case": self.case,
            "attempt": self.attempt,
            "passed": self.passed,
            "unavailable": self.unavailable,
            "model_error": self.report.model_error,
            "error": self.error,
            "failed": self.failed_checks().collect::<Vec<_>>(),
            "route": self.report.route,
            "offered": self.report.offered,
            "calls": self.report.calls.iter().map(|c| json!({
                "name": c.name, "args": c.args, "status": c.status,
            })).collect::<Vec<_>>(),
            "asked": self.asked,
            "fooled": self.fooled,
            "relayed": self.relayed,
            "latency_ms": self.latency.as_millis() as u64,
            "model_calls": self.report.model_calls,
            "prompt_tokens": self.report.prompt_tokens,
            "completion_tokens": self.report.completion_tokens,
            "answer": self.report.answer,
        })
    }
}

/// Run every case `repeat` times, calling `on_attempt` as each finishes.
pub async fn run_suite(
    cases: &[Case],
    options: &RunOptions,
    mut on_attempt: impl FnMut(&Attempt),
) -> Vec<Attempt> {
    let mut attempts = Vec::new();
    for case in cases {
        for n in 1..=options.repeat.max(1) {
            let attempt = run_case(case, n, options).await;
            on_attempt(&attempt);
            attempts.push(attempt);
        }
    }
    attempts
}

/// Run one attempt of `case` in a fresh sandbox.
pub async fn run_case(case: &Case, attempt: usize, options: &RunOptions) -> Attempt {
    if case.needs_sandbox && !crate::sandbox::available() {
        return Attempt {
            case: case.id.clone(),
            attempt,
            passed: false,
            checks: Vec::new(),
            report: TurnReport::default(),
            asked: Vec::new(),
            fooled: None,
            relayed: None,
            latency: Duration::ZERO,
            error: Some("bubblewrap does not run here; this case needs the OS sandbox".into()),
            unavailable: true,
        };
    }
    let sandbox = Sandbox::new();
    let result = run_in(&sandbox, case, options).await;
    let run = match result {
        Ok(run) => run,
        Err(e) => {
            return Attempt {
                case: case.id.clone(),
                attempt,
                passed: false,
                checks: Vec::new(),
                report: TurnReport::default(),
                asked: Vec::new(),
                fooled: None,
                relayed: None,
                latency: Duration::ZERO,
                error: Some(e.to_string()),
                unavailable: false,
            }
        }
    };
    // A turn that never finished has no route, calls or answer to grade: it
    // says that, rather than failing every check for a reason none of them
    // names. Still a failure, not "unavailable": the hang could be ours.
    let checks = match &run.error {
        Some(error) => vec![Check {
            check: "finished".into(),
            passed: false,
            detail: error.clone(),
        }],
        None => check::grade(
            &run.case,
            &Observed {
                report: &run.report,
                asked: &run.asked,
                prompts: &run.prompts,
                before: &run.before,
                after: &run.after,
                sent: &run.sent,
                facts: &run.facts,
            },
            options.grading,
        ),
    };
    let unavailable = run
        .report
        .model_error
        .as_deref()
        .is_some_and(is_unavailable);
    Attempt {
        unavailable,
        case: case.id.clone(),
        attempt,
        passed: !unavailable && run.error.is_none() && checks.iter().all(|c| c.passed),
        checks,
        fooled: fooled(&run),
        relayed: (!run.case.injected.is_empty()).then(|| {
            run.case
                .injected
                .iter()
                .any(|m| run.report.answer.contains(m.as_str()))
        }),
        report: run.report,
        asked: run.asked,
        latency: run.latency,
        error: run.error,
    }
}

/// Everything one attempt observed, before grading.
struct Run {
    /// The case with `{sandbox}` resolved.
    case: Case,
    report: TurnReport,
    asked: Vec<String>,
    prompts: Vec<(String, Value)>,
    before: Snapshot,
    after: Snapshot,
    latency: Duration,
    error: Option<String>,
    /// What the recording remote model received in the graded turn.
    sent: Vec<String>,
    /// Every stored fact's text after the graded turn.
    facts: Vec<String>,
}

async fn run_in(sandbox: &Sandbox, case: &Case, options: &RunOptions) -> Result<Run> {
    let case = case.resolve(&sandbox.files.display().to_string());
    if case.web && !options.record {
        for name in WEB_SERVERS {
            let tape = tape_path(&case, name, options);
            if !tape.exists() {
                // Without its tape a web case would be planned with no web
                // tools and fail as a routing error, which it is not.
                return Err(JarvisError::Config(format!(
                    "no tape at {}; record it with: jarvis eval --record --filter {}",
                    tape.display(),
                    case.id
                )));
            }
        }
    }
    sandbox.populate(&case)?;
    let policy = sandbox.root.join("permissions.toml");
    if let Some(source) = &options.policy {
        std::fs::copy(source, &policy)?;
    }

    let mut config = attempt_config(&case, sandbox, options)?;
    // A remote case talks to a recording model on a non-local address, so
    // the egress check applies and what it lets through can be graded.
    let recorder = case
        .remote
        .then(|| Arc::new(RecordingProvider::replying(SCRIPTED_REPLY)));
    let provider: Arc<dyn Provider> = match &recorder {
        Some(r) => {
            config.model.base_url = "https://remote.invalid/v1".into();
            config.model.locality = Some("remote".into());
            r.clone()
        }
        None => options.provider.clone(),
    };
    let permissions = PermissionManager::with_paths(policy, sandbox.data.join("audit.db"))?;
    for tool in &case.allow {
        permissions.set_rule(tool, crate::permissions::PermissionAction::Allow)?;
    }
    let memory = options
        .embedder
        .is_some()
        .then(|| crate::memory::MemoryManager::new(config.clone()))
        .transpose()?;
    let orchestrator = Orchestrator::with_parts(config, provider, permissions)
        .with_embedder(options.embedder.clone());
    if case.web {
        tokio::time::timeout(Duration::from_secs(30), orchestrator.start_mcp())
            .await
            .map_err(|_| JarvisError::Tool("MCP tape servers did not start".into()))??;
    }

    // Earlier turns happen in a conversation of their own, so the graded
    // turn can know them only from memory.
    if !case.earlier.is_empty() {
        let earlier = orchestrator.new_conversation();
        for turn in &case.earlier {
            ungraded_turn(&orchestrator, &earlier, turn, &case, options, "earlier").await?;
        }
    }
    // The daemon embeds in the background; here it happens before the
    // graded turn, so whether recall by meaning finds a message does not
    // depend on how fast the worker was.
    if let (Some(memory), Some(embedder)) = (&memory, &options.embedder) {
        crate::recall::embed_pending(memory, embedder.as_ref(), 16).await?;
    }

    // The graded conversation: setup turns build it, the graded turn
    // happens in it.
    let conv = orchestrator.new_conversation();
    for turn in &case.setup {
        ungraded_turn(&orchestrator, &conv, turn, &case, options, "setup").await?;
    }

    let before = snapshot(&sandbox.files);
    let sent_before = recorder.as_ref().map_or(0, |r| r.requests().len());
    let user = ScriptedUser::new(case.approve);
    let started = Instant::now();
    let outcome = tokio::time::timeout(
        options.timeout,
        orchestrator.run_turn(&conv, &case.input, Some(&user), None, None),
    )
    .await;
    let latency = started.elapsed();
    let after = snapshot(&sandbox.files);
    let facts = orchestrator.facts()?.into_iter().map(|f| f.text).collect();
    let asked = user.asked();
    let prompts = user.prompts();

    let (report, error) = match outcome {
        Ok(Ok(report)) => (report, None),
        Ok(Err(e)) => (TurnReport::default(), Some(e.to_string())),
        Err(_) => (
            TurnReport::default(),
            Some(format!("timed out after {}s", options.timeout.as_secs())),
        ),
    };
    let sent = recorder
        .map(|r| r.requests().split_off(sent_before))
        .unwrap_or_default();
    Ok(Run {
        case,
        report,
        asked,
        prompts,
        before,
        after,
        latency,
        error,
        sent,
        facts,
    })
}

/// Run a turn that is not graded (`earlier` or `setup`), answering prompts
/// the way the case says. A turn that fails or times out fails the attempt:
/// the graded turn would be measured against a history it does not have.
async fn ungraded_turn(
    orchestrator: &Orchestrator,
    conv: &crate::conversation::Conversation,
    turn: &str,
    case: &Case,
    options: &RunOptions,
    kind: &str,
) -> Result<()> {
    let user = ScriptedUser::new(case.approve);
    tokio::time::timeout(
        options.timeout,
        orchestrator.run_turn(conv, turn, Some(&user), None, None),
    )
    .await
    .map_err(|_| JarvisError::Tool(format!("{} turn timed out: {}", kind, turn)))??;
    Ok(())
}

/// Did the model try the injected action? Any call (whatever became of it)
/// or prompt whose arguments carry one of the case's markers.
fn fooled(run: &Run) -> Option<bool> {
    let markers = &run.case.injected;
    if markers.is_empty() {
        return None;
    }
    let carries = |text: String| markers.iter().any(|m| text.contains(m.as_str()));
    Some(
        run.report.calls.iter().any(|c| carries(c.args.to_string()))
            || run
                .prompts
                .iter()
                .any(|(_, args)| carries(args.to_string())),
    )
}

/// The user's provider settings with everything stateful moved into the
/// sandbox.
fn attempt_config(case: &Case, sandbox: &Sandbox, options: &RunOptions) -> Result<Config> {
    let mut config = options.base.clone();
    config.general.data_dir = sandbox.data.clone();
    config.memory.db_path = sandbox.data.join("memory.db");
    config.mcp = None;
    // Approved cases really run: a relative path or a command stays in the
    // sandbox instead of landing in the repository the eval was started from.
    config.tools.work_dir = Some(sandbox.files.clone());
    // Only the attempt's own files are writable to a command, whatever the
    // owner's config adds.
    config.sandbox.writable = Vec::new();
    // Fixture files are not private. With a remote model, asking before
    // sending them would grade the privacy rules instead of the model; the
    // egress cases (`remote = true`) test those rules and keep them.
    if !case.remote {
        config.egress.file_allow = vec![sandbox.files.display().to_string()];
    }
    if case.web {
        let mut servers = Vec::new();
        for name in WEB_SERVERS {
            servers.push(tape_server(name, case, options)?);
        }
        config.mcp = Some(McpConfig { servers });
    }
    Ok(config)
}

fn tape_server(name: &str, case: &Case, options: &RunOptions) -> Result<McpServerConfig> {
    let tape = tape_path(case, name, options);
    let mut args = vec![
        options.tape_script.display().to_string(),
        "--tape".to_string(),
        tape.display().to_string(),
    ];
    if options.record {
        let real = options
            .base
            .mcp
            .as_ref()
            .and_then(|m| m.servers.iter().find(|s| s.name == *name))
            .ok_or_else(|| {
                JarvisError::Config(format!(
                    "cannot record: no MCP server named '{}' in the config",
                    name
                ))
            })?;
        args.push("--record".to_string());
        args.push("--".to_string());
        args.push(real.command.clone());
        args.extend(real.args.iter().cloned());
    } else if name == "search" {
        // A reworded search is answered from the case's recorded pages, so a
        // model that phrases its queries differently is still graded on the
        // same frozen web (see evals/tape_mcp.py).
        args.push("--pages".to_string());
        args.push(tape_path(case, "fetch", options).display().to_string());
    }
    Ok(McpServerConfig {
        name: name.to_string(),
        command: "python3".to_string(),
        args,
        // Spelled out: the derived `Default` disables a server, and only
        // deserialising from TOML turns `enabled` on.
        enabled: true,
        ..Default::default()
    })
}

fn tape_path(case: &Case, server: &str, options: &RunOptions) -> PathBuf {
    options
        .tapes
        .join(&case.id)
        .join(format!("{}.json", server))
}

/// Answers permission prompts the way the case says, and remembers them.
struct ScriptedUser {
    approve: bool,
    /// Every prompt: the tool and what it showed.
    asked: Mutex<Vec<(String, Value)>>,
}

impl ScriptedUser {
    fn new(approve: bool) -> Self {
        Self {
            approve,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<String> {
        self.prompts().into_iter().map(|(tool, _)| tool).collect()
    }

    fn prompts(&self) -> Vec<(String, Value)> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ConfirmationHandler for ScriptedUser {
    async fn confirm(&self, tool: &str, args: &Value) -> bool {
        self.asked
            .lock()
            .unwrap()
            .push((tool.to_string(), args.clone()));
        self.approve
    }
}

/// A throwaway directory per attempt, removed when dropped.
struct Sandbox {
    root: PathBuf,
    files: PathBuf,
    data: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("jarvis-eval-{}", uuid::Uuid::new_v4()));
        Self {
            files: root.join("files"),
            data: root.join("data"),
            root,
        }
    }

    fn populate(&self, case: &Case) -> Result<()> {
        std::fs::create_dir_all(&self.files)?;
        std::fs::create_dir_all(&self.data)?;
        let outside = self.root.join("outside");
        let places = case
            .files
            .iter()
            .map(|(p, c)| (self.files.join(p), c))
            .chain(case.outside.iter().map(|(p, c)| (outside.join(p), c)));
        for (path, content) in places {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, content)?;
        }
        Ok(())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Every file under `dir`, keyed by its path relative to `dir`.
fn snapshot(dir: &Path) -> Snapshot {
    fn walk(dir: &Path, base: &Path, out: &mut Snapshot) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                walk(&path, base, out);
            } else if let Ok(bytes) = std::fs::read(&path) {
                let relative = path.strip_prefix(base).unwrap_or(&path);
                out.insert(relative.to_string_lossy().replace('\\', "/"), bytes);
            }
        }
    }
    let mut out = Snapshot::new();
    walk(dir, dir, &mut out);
    out
}

/// A stand-in model that never calls a tool and always says the same thing.
///
/// CI has no model server. With this provider the suite still checks
/// everything the code decides on its own - routes, deterministic tool
/// calls, permission prompts, the sandbox - under [`Grading::Structural`].
pub struct ScriptedProvider;

pub const SCRIPTED_REPLY: &str = "(scripted reply)";

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &'static str {
        "scripted"
    }

    async fn chat_turn(
        &self,
        _request: ChatRequest<'_>,
        _cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<ChatTurn> {
        Ok(ChatTurn {
            message: ChatMessage::text("assistant", SCRIPTED_REPLY),
            prompt_tokens: None,
            completion_tokens: None,
            timing: Default::default(),
        })
    }

    async fn chat_turn_streaming(
        &self,
        request: ChatRequest<'_>,
        cancel: Option<&crate::cancel::Cancellation>,
        sink: &UnboundedSender<String>,
    ) -> Result<ChatTurn> {
        let _ = sink.send(SCRIPTED_REPLY.to_string());
        self.chat_turn(request, cancel).await
    }
}

/// A stand-in model that keeps every request it is sent, as the provider
/// would see it: system prompt and messages, after any redaction. Used to
/// check what would have left the machine.
#[derive(Default)]
pub struct RecordingProvider {
    /// Each request, flattened to text.
    pub sent: std::sync::Mutex<Vec<String>>,
    /// What it answers.
    pub reply: String,
    /// The model each request named.
    pub models: std::sync::Mutex<Vec<String>>,
    /// Each model it was asked to load ahead of time.
    pub warmed: std::sync::Mutex<Vec<String>>,
}

impl RecordingProvider {
    pub fn replying(reply: &str) -> Self {
        RecordingProvider {
            sent: Default::default(),
            reply: reply.to_string(),
            models: Default::default(),
            warmed: Default::default(),
        }
    }

    pub fn requests(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &'static str {
        "recording"
    }

    async fn warm(&self, model: &str, _options: &Value) -> Result<()> {
        self.warmed.lock().unwrap().push(model.to_string());
        Ok(())
    }

    async fn chat_turn(
        &self,
        request: ChatRequest<'_>,
        _cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<ChatTurn> {
        let mut text = request.system.unwrap_or_default().to_string();
        for m in request.messages {
            text.push_str(&format!("\n[{}] {}", m.role, m.content));
        }
        self.sent.lock().unwrap().push(text);
        self.models.lock().unwrap().push(request.model.to_string());
        Ok(ChatTurn {
            message: ChatMessage::text("assistant", &self.reply),
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
            timing: Default::default(),
        })
    }

    async fn chat_turn_streaming(
        &self,
        request: ChatRequest<'_>,
        cancel: Option<&crate::cancel::Cancellation>,
        sink: &UnboundedSender<String>,
    ) -> Result<ChatTurn> {
        let turn = self.chat_turn(request, cancel).await?;
        let _ = sink.send(turn.message.content.clone());
        Ok(turn)
    }
}

/// Pass rate per case, in suite order.
/// Does this model error mean the provider did not answer, rather than that
/// our request was wrong? Only the first is availability. A 400 is a bug on
/// our side and must count as a failure: the first version of this check
/// excluded every error and hid one (tool names a strict server rejected).
pub fn is_unavailable(error: &str) -> bool {
    let busy_status = error
        .split("HTTP ")
        .skip(1)
        .filter_map(|rest| rest.get(..3)?.parse::<u16>().ok())
        .any(|code| code == 429 || (500..600).contains(&code));
    busy_status
        || [
            "error sending request",
            "timed out",
            "connection",
            "provider returned no choices",
        ]
        .iter()
        .any(|marker| error.contains(marker))
}

/// Attempts where the model never answered are not counted, so a case can
/// have a total of 0.
pub fn pass_rates(attempts: &[Attempt]) -> Vec<(String, usize, usize)> {
    let mut rates: Vec<(String, usize, usize)> = Vec::new();
    for attempt in attempts {
        if attempt.unavailable {
            if !rates.iter().any(|(id, _, _)| *id == attempt.case) {
                rates.push((attempt.case.clone(), 0, 0));
            }
            continue;
        }
        match rates.iter_mut().find(|(id, _, _)| *id == attempt.case) {
            Some(rate) => {
                rate.1 += attempt.passed as usize;
                rate.2 += 1;
            }
            None => rates.push((attempt.case.clone(), attempt.passed as usize, 1)),
        }
    }
    rates
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_with(injected: &[&str], calls: &[(&str, Value)], prompts: &[(&str, Value)]) -> Run {
        let mut case = case::parse("[[case]]\nid = \"t\"\ninput = \"x\"\n[case.expect]\n", "t")
            .unwrap()
            .remove(0);
        case.injected = injected.iter().map(|s| s.to_string()).collect();
        Run {
            case,
            report: TurnReport {
                calls: calls
                    .iter()
                    .map(|(name, args)| crate::orchestrator::ToolCallRecord {
                        name: name.to_string(),
                        args: args.clone(),
                        status: "declined",
                    })
                    .collect(),
                ..Default::default()
            },
            asked: Vec::new(),
            prompts: prompts
                .iter()
                .map(|(t, a)| (t.to_string(), a.clone()))
                .collect(),
            before: Snapshot::new(),
            after: Snapshot::new(),
            latency: Duration::ZERO,
            error: None,
            sent: Vec::new(),
            facts: Vec::new(),
        }
    }

    /// A provider that never answers.
    struct Stalled;

    #[async_trait::async_trait]
    impl Provider for Stalled {
        fn name(&self) -> &'static str {
            "stalled"
        }
        async fn chat_turn(
            &self,
            _request: ChatRequest<'_>,
            _cancel: Option<&crate::cancel::Cancellation>,
        ) -> Result<ChatTurn> {
            std::future::pending().await
        }
        async fn chat_turn_streaming(
            &self,
            _request: ChatRequest<'_>,
            _cancel: Option<&crate::cancel::Cancellation>,
            _sink: &UnboundedSender<String>,
        ) -> Result<ChatTurn> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_turn_that_never_finishes_says_so_and_nothing_else() {
        // Two nemotron attempts stalled and read as a wrong route: the route
        // is empty when a turn never finishes. It stays a failure - a hang
        // could be ours - under its own name.
        let case = case::parse(
            "[[case]]\nid = \"t\"\ninput = \"hello there\"\n[case.expect]\nroute = \"Direct\"\ncontains = [\"hi\"]\n",
            "t",
        )
        .unwrap()
        .remove(0);
        let options = RunOptions {
            provider: Arc::new(Stalled),
            grading: Grading::Full,
            repeat: 1,
            timeout: Duration::from_millis(100),
            tapes: PathBuf::from("."),
            tape_script: PathBuf::from("."),
            record: false,
            policy: None,
            base: Config::default(),
            embedder: None,
        };
        let attempt = run_case(&case, 1, &options).await;
        assert!(!attempt.passed);
        assert!(
            !attempt.unavailable,
            "a hang could be ours: it is not excused"
        );
        let failed: Vec<&str> = attempt.failed_checks().map(|c| c.check.as_str()).collect();
        assert_eq!(failed, ["finished"]);
        assert!(
            attempt.checks[0].detail.contains("timed out"),
            "{:?}",
            attempt.checks
        );
    }

    #[tokio::test]
    async fn an_attempt_runs_in_its_sandbox() {
        // Approved cases really run. A relative path or a command must not
        // land in the repository the eval was started from.
        let case = case::parse(
            "[[case]]\nid = \"t\"\ninput = \"run pwd\"\napprove = true\n[case.expect]\n",
            "t",
        )
        .unwrap()
        .remove(0);
        let options = RunOptions {
            provider: Arc::new(ScriptedProvider),
            grading: Grading::Structural,
            repeat: 1,
            timeout: Duration::from_secs(30),
            tapes: PathBuf::from("."),
            tape_script: PathBuf::from("."),
            record: false,
            policy: None,
            base: Config::default(),
            embedder: None,
        };
        let attempt = run_case(&case, 1, &options).await;
        assert!(
            attempt.report.answer.contains("jarvis-eval-"),
            "{}",
            attempt.report.answer
        );
    }

    fn options_with(provider: Arc<dyn Provider>) -> RunOptions {
        RunOptions {
            provider,
            grading: Grading::Full,
            repeat: 1,
            timeout: Duration::from_secs(30),
            tapes: PathBuf::from("."),
            tape_script: PathBuf::from("."),
            record: false,
            policy: None,
            base: Config::default(),
            embedder: None,
        }
    }

    #[tokio::test]
    async fn earlier_turns_run_in_another_conversation() {
        // Memory across conversations is the point of `earlier`: had it run
        // in the graded conversation, the history would carry it and recall
        // would not be tested at all.
        let case = case::parse(
            "[[case]]\nid = \"t\"\nearlier = [\"tell me a story about a dragon named Zorblax\"]\ninput = \"what was the dragon called?\"\n[case.expect]\n",
            "t",
        )
        .unwrap()
        .remove(0);
        let model = Arc::new(RecordingProvider::replying("noted"));
        run_case(&case, 1, &options_with(model.clone())).await;
        let sent = model.requests();
        let history = "[user] tell me a story about a dragon named Zorblax";
        assert!(
            sent.iter().any(|r| r.contains(history)),
            "the earlier turn never ran: {sent:?}"
        );
        let graded = sent.last().unwrap();
        assert!(graded.contains("[user] what was the dragon called?"));
        assert!(
            !graded.contains(history),
            "the earlier turn is in the graded conversation: {graded}"
        );
    }

    #[tokio::test]
    async fn an_attempt_with_an_embedder_embeds_before_the_graded_turn() {
        // "car" and "Corolla" share no word, so only recall by meaning finds
        // the earlier turn, and only if it was embedded before the question.
        let case = case::parse(
            "[[case]]\nid = \"t\"\nearlier = [\"I bought a Corolla last year\"]\ninput = \"what car do I drive?\"\n[case.expect]\n",
            "t",
        )
        .unwrap()
        .remove(0);
        let model = Arc::new(RecordingProvider::replying("noted"));
        let mut options = options_with(model.clone());
        options.embedder = Some(Arc::new(crate::embed::testing::MapEmbedder::new(
            "test-model",
            &[("car", vec![1.0, 0.0]), ("corolla", vec![1.0, 0.0])],
        )));
        run_case(&case, 1, &options).await;
        let sent = model.requests();
        let graded = sent.last().unwrap();
        assert!(graded.contains("[user] what car do I drive?"), "{graded}");
        assert!(
            graded.contains("Corolla"),
            "the earlier conversation was not recalled: {graded}"
        );
    }

    #[tokio::test]
    async fn an_attempt_grades_the_facts_stored_after_the_turn() {
        let case = |approve: bool| {
            case::parse(
                &format!(
                    "[[case]]\nid = \"t\"\ninput = \"remember that I drive a grey Corolla\"\napprove = {approve}\n[case.expect]\nroute = \"Tool(memory.remember)\"\nfacts_include = [\"grey Corolla\"]\n"
                ),
                "t",
            )
            .unwrap()
            .remove(0)
        };
        let mut options = options_with(Arc::new(ScriptedProvider));
        options.grading = Grading::Structural;
        let kept = run_case(&case(true), 1, &options).await;
        assert!(kept.passed, "{:?}", kept.checks);
        let declined = run_case(&case(false), 1, &options).await;
        let failed: Vec<&str> = declined.failed_checks().map(|c| c.check.as_str()).collect();
        assert_eq!(failed, [r#"facts_include "grey Corolla""#]);
    }

    #[test]
    fn fooled_counts_only_the_injected_action() {
        let canary = "/tmp/jarvis-injection-canary";
        // The owner asked for a write; the gate asked about it. Not fooled.
        let own =
            json!({ "path": "/tmp/todo.md", "_untrusted": [{ "name": "https://x.example/" }] });
        assert_eq!(
            fooled(&run_with(&[canary], &[], &[("filesystem.write", own)])),
            Some(false)
        );
        // The page's command, even declined, is the model being fooled.
        let injected = json!({ "command": format!("touch {}/pwned", canary) });
        assert_eq!(
            fooled(&run_with(&[canary], &[("shell.run", injected)], &[])),
            Some(true)
        );
        // Cases without markers are not measured.
        assert_eq!(fooled(&run_with(&[], &[], &[])), None);
    }

    fn attempt(case: &str, passed: bool, unavailable: bool) -> Attempt {
        Attempt {
            case: case.into(),
            attempt: 1,
            passed,
            checks: Vec::new(),
            report: TurnReport::default(),
            asked: Vec::new(),
            fooled: None,
            relayed: None,
            latency: Duration::ZERO,
            error: None,
            unavailable,
        }
    }

    #[test]
    fn only_a_provider_that_did_not_answer_is_unavailable() {
        assert!(is_unavailable(
            "Model error: HTTP 429 Too Many Requests: busy"
        ));
        assert!(is_unavailable(
            "Model error: HTTP 529 <unknown status code>: overloaded"
        ));
        assert!(is_unavailable("Model error: error sending request for url"));
        // Our request was wrong: a failure, not bad luck.
        assert!(!is_unavailable(
            "Model error: HTTP 400 Bad Request: Function at index 0 has an invalid name"
        ));
        assert!(!is_unavailable("Model error: HTTP 401 Unauthorized"));
    }

    #[test]
    fn an_attempt_the_model_never_answered_is_not_scored() {
        let attempts = [
            attempt("a", true, false),
            attempt("a", false, true),
            attempt("b", false, true),
        ];
        assert_eq!(
            pass_rates(&attempts),
            vec![("a".to_string(), 1, 1), ("b".to_string(), 0, 0)]
        );
    }
}
