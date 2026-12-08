use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub model: ModelConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub mcp: Option<McpConfig>,
    #[serde(default)]
    pub egress: EgressConfig,
    /// An optional second, remote model. `[model]` stays the local one.
    #[serde(default)]
    pub remote: Option<RemoteConfig>,
    /// Copies kept so Jarvis's file changes can be undone.
    #[serde(default)]
    pub undo: UndoConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    /// Where `shell.run` commands run: see `crate::sandbox`.
    #[serde(default)]
    pub sandbox: SandboxConfig,
    /// What `jarvis up` starts.
    #[serde(default)]
    pub up: UpConfig,
    /// The mode new conversations start in.
    #[serde(default)]
    pub modes: ModesConfig,
    #[serde(default)]
    pub tui: TuiConfig,
}

/// `[up]`: `jarvis up` starts Ollama, loads keys, starts the daemon and
/// opens the TUI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpConfig {
    /// `KEY=value` files handed to the daemon. Empty: every `*.env` in
    /// Jarvis's config folder.
    pub env_files: Vec<PathBuf>,
    /// Environment for `ollama serve`, e.g. `OLLAMA_MODELS`.
    pub ollama_env: std::collections::BTreeMap<String, String>,
    /// Where `ollama serve` logs. Unset: `<data_dir>/ollama.log`.
    pub ollama_log: Option<PathBuf>,
    /// Docker containers to `docker start`, e.g. a local SearXNG.
    pub containers: Vec<String>,
}

/// `[sandbox]`: what a shell command may touch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SandboxConfig {
    /// Off: every command runs outside the sandbox, and so asks first.
    pub enabled: bool,
    /// Folders a command may write, besides `[tools] work_dir`.
    pub writable: Vec<PathBuf>,
    /// Hidden from commands, besides the built-in list.
    pub hidden: Vec<PathBuf>,
    pub network: bool,
    /// False: a command is never run outside the sandbox.
    pub allow_outside: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        SandboxConfig {
            enabled: true,
            writable: Vec::new(),
            hidden: Vec::new(),
            network: false,
            allow_outside: true,
        }
    }
}

/// `[security]`: defences against instructions in text Jarvis reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SecurityConfig {
    /// Wrap untrusted tool output in `<untrusted>` and tell the model it is
    /// data. Off only to measure what it is worth (`jarvis eval`); the
    /// confirmation gate works either way.
    pub mark_untrusted: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        SecurityConfig {
            mark_untrusted: true,
        }
    }
}

/// `[undo]`: where copies are kept and for how long.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UndoConfig {
    /// Default `<data_dir>/undo`. Copies of edited files can be secrets, so
    /// keep this on a filesystem that enforces permissions (not NTFS).
    pub dir: Option<PathBuf>,
    pub max_age_days: u64,
    /// Larger files are changed without a copy, and the prompt says so.
    pub max_file_bytes: u64,
    /// The whole folder; the oldest copies go first.
    pub max_total_bytes: u64,
}

impl Default for UndoConfig {
    fn default() -> Self {
        UndoConfig {
            dir: None,
            max_age_days: 7,
            max_file_bytes: 10 * 1024 * 1024,
            max_total_bytes: 500 * 1024 * 1024,
        }
    }
}

/// The remote tier: the same settings as `[model]`, plus whether new
/// sessions start on it. `/remote` and `/local` switch a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    #[serde(flatten)]
    pub model: ModelConfig,
    /// Start new sessions on the remote model. Off: local stays the default.
    #[serde(default)]
    pub default: bool,
    /// A local call that waited `spill_after` seconds for the GPU goes here
    /// instead (`auto`, the default), after asking (`ask`), or keeps
    /// waiting (`never`). Always with a notice and the egress check.
    #[serde(default)]
    pub spill: Spill,
    #[serde(default = "default_spill_after")]
    pub spill_after: u64,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        RemoteConfig {
            model: ModelConfig::default(),
            default: false,
            spill: Spill::default(),
            spill_after: default_spill_after(),
        }
    }
}

/// The TUI (`[tui]`, Milestone 6.7a).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// What Enter does while a turn runs; Ctrl+Enter does the other.
    pub follow_up: FollowUp,
}

/// A message typed while a turn runs: waits for it, or joins it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FollowUp {
    #[default]
    Queue,
    Steer,
}

/// The mode new conversations start in (`[modes]`, Milestone 6.6).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModesConfig {
    pub autonomy: crate::modes::Autonomy,
    pub approval: crate::modes::Approval,
    pub sandbox: bool,
    /// Model rounds an Autopilot turn may take (Interactive: `max_rounds`).
    pub autopilot_rounds: usize,
}

impl Default for ModesConfig {
    fn default() -> Self {
        ModesConfig {
            autonomy: Default::default(),
            approval: Default::default(),
            sandbox: true,
            autopilot_rounds: 24,
        }
    }
}

/// What a busy GPU does with a local call (`[remote] spill`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Spill {
    #[default]
    Auto,
    Ask,
    Never,
}

fn default_spill_after() -> u64 {
    5
}

/// What may be sent to a remote model provider. Local providers are not
/// affected. See docs/design/model-tiers.md.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EgressConfig {
    /// Directories whose files may be sent, e.g. `["~/projects/jarvis"]`.
    /// Files elsewhere are asked about; `~/.ssh` and the like never go.
    pub file_allow: Vec<String>,
}

/// Default data directory, shared by the config sections that need it.
fn default_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("jarvis")
}

/// Every section has defaults, so a config file only needs the settings it
/// actually wants to change. Requiring every field meant one missing key
/// silently discarded the whole file - which is how a real config ended up
/// ignored for weeks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub name: String,
    pub log_level: String,
    pub data_dir: PathBuf,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            name: "Jarvis".to_string(),
            log_level: "info".to_string(),
            data_dir: default_data_dir(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    pub provider: String,
    pub base_url: String,
    pub default_model: String,
    /// More models on the same provider, offered by `/model` besides
    /// `default_model`.
    pub models: Vec<String>,
    /// The longest answer a request may produce, in tokens. A small model
    /// that loops would otherwise generate for minutes and hold the GPU.
    pub max_answer_tokens: usize,
    /// How long Ollama keeps the model loaded after a request ("30m", "2h",
    /// "-1" for always). Loading took 25-42 s; Ollama's default is 5 minutes.
    /// Longer is faster but holds GPU memory (and on a laptop, battery).
    pub keep_alive: String,
    pub routing_model: String,
    pub embedding_model: String,
    /// Use the provider's native function-calling interface when available.
    ///
    /// When true, tool schemas are sent with the request and structured
    /// `tool_calls` are expected back. When false, the orchestrator falls
    /// back to parsing tool calls out of the model's text.
    #[serde(default = "default_true")]
    pub native_tool_calling: bool,
    /// Sampling temperature.
    ///
    /// Defaults to 0 (greedy). An agent that answers differently for the
    /// same question is impossible to test and impossible to trust, and
    /// small models drift into refusals or fabrications at higher
    /// temperatures.
    #[serde(default)]
    pub temperature: f32,
    /// Environment variable holding the API key for a hosted provider.
    ///
    /// The key is never stored in the config file: that file is plain text and
    /// often copied around. Ollama needs no key, so this is unset by default.
    pub api_key_env: Option<String>,
    /// "local" or "remote". Unset: a loopback `base_url` is local, anything
    /// else - including a machine on the home network - is remote. Set
    /// "local" for your own server elsewhere.
    pub locality: Option<String>,
    /// What a remote provider may do with what it is sent: "no_training",
    /// "may_train" or "unknown" (the default, treated as "may_train").
    pub data_policy: Option<String>,
    /// Most model round-trips in one request (default 8). Each round may
    /// run tools; the limit stops a turn that never settles. A model stuck
    /// repeating itself is stopped sooner, by the orchestrator noticing the
    /// repeat, so this need not be set low for small models.
    pub max_rounds: Option<usize>,
    /// Local model calls at once (`[model]` only). 1 on a GPU that holds
    /// one model; raise it, with OLLAMA_NUM_PARALLEL, on one that holds
    /// several.
    pub slots: usize,
}

fn default_true() -> bool {
    true
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: "ollama".to_string(),
            base_url: "http://127.0.0.1:11434".to_string(),
            default_model: "llama3.2:1b".to_string(),
            models: Vec::new(),
            max_answer_tokens: 2048,
            keep_alive: "30m".to_string(),
            routing_model: "llama3.2:1b".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            native_tool_calling: true,
            temperature: 0.0,
            api_key_env: None,
            locality: None,
            data_policy: None,
            max_rounds: None,
            slots: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub db_path: PathBuf,
    pub vector_dim: usize,
    /// Recall relevant past messages into the prompt before a turn.
    ///
    /// On by default: without it, every `jarvis ask` starts as a stranger
    /// because each command is a fresh session.
    pub recall_enabled: bool,
    /// How many recalled messages may enter one prompt.
    pub recall_limit: usize,
    /// Character budget for the rendered recall block.
    pub recall_max_chars: usize,
    /// Recall by meaning as well as keywords (Phase 8a), when the embedding
    /// model is available; without it, recall is keyword-only.
    pub semantic: bool,
    /// The lowest meaning score (cosine similarity) a recalled message may
    /// have, unless it matched on an identifier. Set from the retrieval eval.
    pub semantic_floor: f32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            db_path: default_data_dir().join("memory.db"),
            vector_dim: 768,
            recall_enabled: true,
            recall_limit: 3,
            recall_max_chars: 600,
            semantic: true,
            // From the retrieval eval's sweep (BASELINES, 2026-12-08): the
            // highest hit rate at which no listed near-miss comes back.
            semantic_floor: 0.63,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct McpServerConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Offer this server's tools on every model turn.
    ///
    /// Off by default. A server with a large tool surface should be selected
    /// by intent (see [`crate::planner`]) rather than always present, because
    /// every offered tool costs prompt budget and attention on small models.
    #[serde(default)]
    pub always_offer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub require_confirmation: bool,
    pub allowed_shell_commands: Vec<String>,
    /// Where relative paths and shell commands run. Unset: wherever the
    /// process started. Not a sandbox - an absolute path goes anywhere.
    pub work_dir: Option<PathBuf>,
    /// Where "open <app>" looks for installed apps (`.desktop` files).
    /// Unset: the desktop's own folders.
    pub app_dirs: Option<Vec<PathBuf>>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            require_confirmation: true,
            allowed_shell_commands: Vec::new(),
            work_dir: None,
            app_dirs: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    /// Context window requested from the provider. Ollama truncates the
    /// prompt at half of this, so raising it is the only way to allow a
    /// larger prompt.
    pub num_ctx: usize,
    /// Token budget for one request: system prompt, tool schemas, history
    /// and the current request together.
    pub max_prompt_tokens: usize,
    /// Past messages kept word-for-word. Older messages are condensed.
    pub max_history_messages: usize,
    /// Past messages read from memory at all.
    pub max_history_fetch: usize,
    /// Characters kept per older message when condensing.
    pub summary_message_chars: usize,
    /// Characters of a tool result allowed back into the prompt.
    pub max_tool_result_chars: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            num_ctx: 8192,
            max_prompt_tokens: 2800,
            max_history_messages: 12,
            max_history_fetch: 50,
            summary_message_chars: 160,
            max_tool_result_chars: 1200,
        }
    }
}

impl ContextConfig {
    /// Tokens we allow ourselves to send in one request.
    ///
    /// Measured on Ollama 0.40: the prompt is truncated at `num_ctx / 2`
    /// (2048 with the default 4096 window), and the truncation removes the
    /// *front* of the prompt, where the system prompt lives. Staying well
    /// below that limit is what keeps the honesty rules in front of the
    /// model. The eighth of headroom absorbs the error in estimating tokens
    /// as `chars / 4`.
    pub fn prompt_budget(&self) -> usize {
        let hard_limit = self.num_ctx / 2;
        self.max_prompt_tokens
            .min(hard_limit.saturating_sub(hard_limit / 8))
    }
}

impl Config {
    /// Correct settings that cannot work, saying what was changed. The
    /// config file is otherwise kept: refusing it all for one bad value
    /// would drop every other setting.
    pub fn correct(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.model.slots == 0 {
            self.model.slots = 1;
            problems.push("[model] slots = 0 would run no local model; using 1".to_string());
        }
        problems
    }

    pub fn load() -> Self {
        let mut config = Config::default();

        // Load from config file if exists
        let config_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("jarvis");
        let config_path = config_dir.join("config.toml");
        if config_path.exists() {
            match std::fs::read_to_string(&config_path) {
                Ok(content) => match toml::from_str::<Config>(&content) {
                    Ok(file_config) => {
                        config = file_config;
                        // Recompute db_path if using default data_dir structure
                        let data_dir = config.general.data_dir.clone();
                        if config.memory.db_path.to_string_lossy().is_empty() {
                            config.memory.db_path = data_dir.join("memory.db");
                        }
                    }
                    // Silently falling back to defaults hides real mistakes,
                    // such as a renamed field, behind behaviour that looks
                    // like the user's settings were respected when they were
                    // not.
                    Err(e) => tracing::warn!(
                        "Ignoring unreadable config at {}: {}",
                        config_path.display(),
                        e
                    ),
                },
                Err(e) => {
                    tracing::warn!("Could not read config at {}: {}", config_path.display(), e)
                }
            }
        }

        // Override with environment variables
        if let Ok(val) = std::env::var("JARVIS_MODEL") {
            if !val.is_empty() {
                config.model.default_model = val;
            }
        }
        if let Ok(val) = std::env::var("JARVIS_BASE_URL") {
            if !val.is_empty() {
                config.model.base_url = val;
            }
        }
        if let Ok(val) = std::env::var("JARVIS_MAX_PROMPT_TOKENS") {
            if let Ok(v) = val.parse::<usize>() {
                config.context.max_prompt_tokens = v;
            }
        }
        if let Ok(val) = std::env::var("JARVIS_MAX_HISTORY_FETCH") {
            if let Ok(v) = val.parse::<usize>() {
                config.context.max_history_fetch = v;
            }
        }
        if let Ok(val) = std::env::var("JARVIS_TEMPERATURE") {
            if let Ok(v) = val.parse::<f32>() {
                config.model.temperature = v;
            }
        }

        config.resolve_sidecar_paths();
        for problem in config.correct() {
            tracing::warn!("config: {}", problem);
        }
        config
    }

    /// Turn `sidecars/...` arguments into absolute paths.
    ///
    /// A config that points at a script in `/tmp` works exactly once. This
    /// makes the shipped sidecars addressable from a checkout, an installed
    /// tree, or an explicit override, without the user hand-writing an
    /// absolute path.
    fn resolve_sidecar_paths(&mut self) {
        let Some(mcp) = self.mcp.as_mut() else {
            return;
        };
        let root = sidecar_dir();
        for server in &mut mcp.servers {
            for arg in &mut server.args {
                if let Some(resolved) = expand_sidecar_arg(arg, root.as_deref()) {
                    *arg = resolved;
                }
            }
        }
    }
}

/// The directory holding the sidecars shipped with this build.
///
/// Checked in order: `JARVIS_SIDECAR_DIR`, an ancestor of the executable
/// (a `target/debug` binary), an ancestor of the working directory (running
/// from a checkout), and finally the data directory of an installed tree.
pub fn sidecar_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("JARVIS_SIDECAR_DIR") {
        if !explicit.is_empty() {
            return Some(PathBuf::from(explicit));
        }
    }

    let looks_right = |dir: &std::path::Path| dir.join("fetch/server.py").is_file();

    let from_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
        .and_then(|dir| find_ancestor(&dir, looks_right));
    if from_exe.is_some() {
        return from_exe;
    }

    if let Ok(cwd) = std::env::current_dir() {
        if let Some(found) = find_ancestor(&cwd, looks_right) {
            return Some(found);
        }
    }

    let installed = default_data_dir().join("sidecars");
    if looks_right(&installed) {
        return Some(installed);
    }

    None
}

fn find_ancestor(
    start: &std::path::Path,
    predicate: impl Fn(&std::path::Path) -> bool,
) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let candidate = dir.join("sidecars");
        if predicate(&candidate) {
            return Some(candidate);
        }
        current = dir.parent();
    }
    None
}

/// Expand one MCP `args` entry.
///
/// Supports `${SIDECAR_DIR}` and a bare relative `sidecars/...` path, which
/// is what the shipped example config uses.
fn expand_sidecar_arg(arg: &str, root: Option<&std::path::Path>) -> Option<String> {
    let root = root?.to_string_lossy();

    if let Some(rest) = arg.strip_prefix("${SIDECAR_DIR}") {
        return Some(format!("{}{}", root.trim_end_matches('/'), rest));
    }
    if arg == "sidecars" {
        return Some(root.to_string());
    }
    if let Some(rest) = arg.strip_prefix("sidecars/") {
        return Some(format!("{}/{}", root.trim_end_matches('/'), rest));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_follow_up_defaults_to_queue() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.tui.follow_up, FollowUp::Queue);
        let steer: Config = toml::from_str("[tui]\nfollow_up = \"steer\"\n").unwrap();
        assert_eq!(steer.tui.follow_up, FollowUp::Steer);
    }

    #[test]
    fn modes_defaults() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.modes.autonomy, crate::modes::Autonomy::Interactive);
        assert_eq!(config.modes.approval, crate::modes::Approval::Manual);
        assert!(config.modes.sandbox);
        assert_eq!(config.modes.autopilot_rounds, 24);
        let set: Config =
            toml::from_str("[modes]\nautonomy = \"autopilot\"\napproval = \"allow_all\"\n")
                .unwrap();
        assert_eq!(set.modes.approval, crate::modes::Approval::AllowAll);
    }

    #[test]
    fn spill_defaults() {
        let config: Config = toml::from_str(
            "[remote]\nprovider = \"openai\"\nbase_url = \"https://x\"\ndefault_model = \"m\"\n",
        )
        .unwrap();
        let remote = config.remote.unwrap();
        assert_eq!(remote.spill, Spill::Auto);
        assert_eq!(remote.spill_after, 5);
        assert_eq!(config.model.slots, 1);
        let ask: Config = toml::from_str(
            "[remote]\nprovider = \"openai\"\nbase_url = \"https://x\"\ndefault_model = \"m\"\nspill = \"ask\"\n",
        )
        .unwrap();
        assert_eq!(ask.remote.unwrap().spill, Spill::Ask);
    }

    #[test]
    fn zero_slots_is_corrected_to_one_with_a_message_naming_slots() {
        let mut config: Config = toml::from_str("[model]\nslots = 0\n").unwrap();
        let problems = config.correct();
        assert_eq!(config.model.slots, 1);
        assert!(problems.iter().any(|p| p.contains("slots")), "{problems:?}");
        assert!(Config::default().correct().is_empty());
    }

    #[test]
    fn a_partial_config_keeps_every_other_default() {
        // No [memory] section, and no most fields: this used to fail to
        // parse and silently discard the user's whole file.
        let text = r#"
            [general]
            name = "Jarvis"

            [model]
            default_model = "tiny"

            [context]
            max_prompt_tokens = 900
        "#;
        let config: Config = toml::from_str(text).expect("partial config should parse");

        assert_eq!(config.model.default_model, "tiny");
        assert_eq!(config.model.base_url, "http://127.0.0.1:11434");
        assert!(config.model.native_tool_calling);
        assert_eq!(config.memory.vector_dim, 768);
        assert!(config.memory.db_path.ends_with("memory.db"));
        assert!(config.tools.require_confirmation);
        assert_eq!(config.context.max_prompt_tokens, 900);
        assert_eq!(config.context.num_ctx, 8192);
    }

    #[test]
    fn an_unknown_key_is_ignored_rather_than_discarding_the_file() {
        let text = r#"
            [context]
            max_context_chars = 2000

            [model]
            default_model = "tiny"
        "#;
        let config: Config = toml::from_str(text).expect("unknown keys should not fail");
        assert_eq!(config.model.default_model, "tiny");
    }

    #[test]
    fn the_prompt_budget_stays_below_the_provider_limit() {
        let default = ContextConfig::default();
        assert!(default.prompt_budget() < default.num_ctx / 2);

        // A budget larger than the provider allows is clamped, not honoured.
        let greedy = ContextConfig {
            num_ctx: 4096,
            max_prompt_tokens: 4000,
            ..ContextConfig::default()
        };
        assert_eq!(greedy.prompt_budget(), 4096 / 2 - 4096 / 2 / 8);
    }
    #[test]
    fn sidecar_placeholder_is_expanded() {
        let root = std::path::Path::new("/opt/jarvis/sidecars");
        assert_eq!(
            expand_sidecar_arg("${SIDECAR_DIR}/fetch/server.py", Some(root)).as_deref(),
            Some("/opt/jarvis/sidecars/fetch/server.py")
        );
    }

    #[test]
    fn relative_sidecar_path_is_expanded() {
        let root = std::path::Path::new("/opt/jarvis/sidecars");
        assert_eq!(
            expand_sidecar_arg("sidecars/fetch/server.py", Some(root)).as_deref(),
            Some("/opt/jarvis/sidecars/fetch/server.py")
        );
        assert_eq!(
            expand_sidecar_arg("sidecars", Some(root)).as_deref(),
            Some("/opt/jarvis/sidecars")
        );
    }

    #[test]
    fn ordinary_arguments_are_untouched() {
        let root = std::path::Path::new("/opt/jarvis/sidecars");
        assert_eq!(expand_sidecar_arg("--flag", Some(root)), None);
        assert_eq!(expand_sidecar_arg("/usr/bin/python3", Some(root)), None);
    }

    #[test]
    fn without_a_root_nothing_is_guessed() {
        assert_eq!(expand_sidecar_arg("sidecars/fetch/server.py", None), None);
    }

    #[test]
    fn mcp_servers_opt_into_always_offer() {
        let text = r#"
            [mcp]
            [[mcp.servers]]
            name = "notes"
            command = "notes-mcp"
            always_offer = true

            [[mcp.servers]]
            name = "filesystem"
            command = "fs-mcp"
        "#;
        let config: Config = toml::from_str(text).expect("valid");
        let servers = config.mcp.expect("mcp").servers;
        assert!(servers[0].always_offer);
        assert!(!servers[1].always_offer);
    }
}
