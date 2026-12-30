mod audit_bundle;
mod audit_replay;
mod bootstrap_local;
mod deployment_profiles;
mod doctor;
mod host_stdio;
mod jobs_client;
mod onboarding;
mod openshell;
mod restart_guard;
mod runtime_scopes;
mod v1_client;
mod vision_child;
mod vision_collect;
mod vision_commands;
mod vision_connect;
mod vision_login;
mod vision_models;
mod vision_readiness;
mod vision_solve;
mod vision_token;
mod workflow_runner;

use anyhow::{Context, Result};
use companion_core::{
    run_native_host_logged, EnrollFinalize, EnrollHostError, LifecycleLog, NativeConnectRequest,
    NativeHostConfig, NativeHostEnroll,
};
use config::{ensure_loopback_vision_defaults, upsert_vision_platform, AppConfig};
use firefox_companion::read_bidi_url_from_profile_dir;
#[cfg(test)]
use firefox_companion::selection::write_enroll_defaults;
pub use firefox_companion::selection::{
    build_enrolled_browser_selection, compose_worker_factory,
    compose_worker_factory_with_enrolled_firefox, compose_worker_factory_with_pairing_observer,
    default_selection_path, parse_selection, persist_browser_selection, preferred_engine,
    resolve_browser_selection, set_default_engine, start_firefox_profile_enrollment,
    EnrolledFirefoxProfile, FirefoxProfileEnrollmentConfig, SelectionSource, SELECTION_ENV,
};
use firefox_companion::selection::{
    enroll_defaults_path, read_enroll_defaults, FirefoxEnrollDefaults, FirefoxProfileEnrollment,
    NativeHostDescriptor,
};
pub use onboarding::FIREFOX_PAGE_PREFS;
use std::{
    future::Future,
    io::IsTerminal,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use url::Url;
use vision_child::{
    decide_vision_child, enforce_force_on_spawn, ManagedVisionProxy, VisionChildDecision,
    VisionSpawnPolicy,
};
use vision_proxy::{
    serve_with_ready as serve_vision_proxy_with_ready, MlxUpstream, OllamaUpstream, OpenAiUpstream,
    ProxyConfig, UpstreamKind,
};

#[derive(Clone)]
pub struct NativeHostInstallConfig {
    pub wrapper_path: PathBuf,
    pub manifest_path: PathBuf,
    pub cli_path: PathBuf,
    pub descriptor_path: PathBuf,
}

#[derive(clap::Parser)]
#[command(name = "bobby", version, about = "bobby-browser automation runtime")]
struct Cli {
    #[command(flatten)]
    scope: runtime_scopes::Scope,
    #[command(subcommand)]
    command: Option<CliCommand>,
}

impl Cli {
    fn parse_args() -> Self {
        <Self as clap::Parser>::parse()
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum EngineChoice {
    #[value(alias = "chrome")]
    Chromium,
    Firefox,
}

impl From<EngineChoice> for config::BrowserEngineConfig {
    fn from(choice: EngineChoice) -> Self {
        match choice {
            EngineChoice::Chromium => Self::Chromium,
            EngineChoice::Firefox => Self::Firefox,
        }
    }
}

#[derive(clap::Subcommand)]
enum CliCommand {
    /// Open this scope's installed Firefox profile for pairing or browsing.
    FirefoxStart,
    /// Manage shared local runtime owners.
    Runtime {
        #[command(subcommand)]
        command: runtime_scopes::RuntimeCommand,
    },
    #[command(hide = true)]
    RuntimeOwner {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        bootstrap_env: PathBuf,
        #[arg(long, conflicts_with = "no_vision")]
        vision: bool,
        #[arg(long, conflicts_with = "vision")]
        no_vision: bool,
    },
    /// Show or set the browser engine sessions use by default
    Engine {
        /// Engine to make the default; omit to show the current one
        #[arg(value_enum)]
        engine: Option<EngineChoice>,
    },
    /// Generate a loopback bootstrap credential
    Init {
        /// Overwrite an existing bootstrap file
        #[arg(long)]
        force: bool,
        /// Days until the bootstrap credential expires
        #[arg(long, default_value_t = bootstrap_local::DEFAULT_TTL_DAYS as u32)]
        ttl_days: u32,
        /// Capability floor: agent (default, no authority:admin), unrestricted,
        /// or a host floor: claude, codex, openshell
        #[arg(long, value_enum, default_value_t = bootstrap_local::BootstrapPreset::Agent)]
        preset: bootstrap_local::BootstrapPreset,
        /// Bootstrap env file path
        #[arg(long)]
        path: Option<PathBuf>,
        /// Print an MCP client config fragment for an agent host (claude, zed, vscode, json, openshell)
        #[arg(long)]
        emit: Option<onboarding::EmitFormat>,
    },
    /// Run the MCP stdio gateway with the bootstrap credential loaded for you.
    /// This is the command agent hosts should point at: no env wiring needed.
    McpStdio {
        /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
        #[arg(long)]
        bootstrap_env: Option<PathBuf>,
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, conflicts_with = "no_vision")]
        vision: bool,
        #[arg(long, conflicts_with = "vision")]
        no_vision: bool,
    },
    /// Run the ACP stdio gateway with the bootstrap credential loaded for you.
    /// ACP hosts should point here: no env wiring needed in the host config.
    AcpStdio {
        /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
        #[arg(long)]
        bootstrap_env: Option<PathBuf>,
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, conflicts_with = "no_vision")]
        vision: bool,
        #[arg(long, conflicts_with = "vision")]
        no_vision: bool,
    },
    /// One-command agent setup: credential, host MCP config, agent skill
    #[command(visible_alias = "setup")]
    Install {
        /// Host to wire (repeatable; non-interactive when given)
        #[arg(long)]
        host: Vec<onboarding::HostKind>,
        /// Install the agent skill (to ~/.agents/skills/, or the project with --project-skill)
        #[arg(long)]
        skill: bool,
        /// Install the agents skill into this project's .agents/skills/ instead of user-level
        #[arg(long)]
        project_skill: bool,
        /// Also install the skill for Claude Code (~/.claude/skills/, or project with --project-skill)
        #[arg(long)]
        skill_claude: bool,
        /// Also install the skill for OpenClaw ($OPENCLAW_STATE_DIR/skills/, else ~/.openclaw/skills/)
        #[arg(long)]
        skill_openclaw: bool,
        /// Also install the Python SDK skill for Hermes ($HERMES_HOME/skills/, else ~/.hermes/skills/)
        #[arg(long)]
        skill_hermes: bool,
        /// Install the Firefox companion (extension, native host, descriptor)
        #[arg(long)]
        companion: bool,
        /// Path to a built companion extension (else built from the repo)
        #[arg(long)]
        extension: Option<PathBuf>,
        /// Install `bobby` (+ `mcp-gateway`, `acp-gateway`) onto PATH (~/.cargo/bin or ~/.local/bin)
        #[arg(long)]
        cli: bool,
        /// Enable managed vision (Ollama when --vision-provider is omitted)
        #[arg(long, conflicts_with = "no_vision")]
        vision: bool,
        /// Disable the active vision node while retaining provider/model settings
        #[arg(long, conflicts_with = "vision")]
        no_vision: bool,
        /// Vision upstream: ollama, mlx, lmstudio, or openai
        #[arg(long, value_name = "PROVIDER")]
        vision_provider: Option<String>,
        /// Override the provider model (required to select a non-default MLX model)
        #[arg(long, value_name = "MODEL")]
        vision_model: Option<String>,
        /// MLX server URL, or `mlx-workbench` with the exact Vision slot model path (empty clears)
        #[arg(long, value_name = "URL|mlx-workbench")]
        vision_model_server: Option<String>,
        /// Explicitly allow downloading the selected MLX model
        #[arg(long, requires = "vision_model")]
        download_vision_model: bool,
        /// Capture proxy examples for the training pipeline
        #[arg(long, conflicts_with = "no_collect_training_data")]
        collect_training_data: bool,
        /// Disable proxy training-data capture
        #[arg(long, conflicts_with = "collect_training_data")]
        no_collect_training_data: bool,
        /// Training-data output directory
        #[arg(long, default_value = "data/vision")]
        training_data_dir: PathBuf,
        /// Attach a compact screenshot to completed form and submit intents by default
        #[arg(long, conflicts_with = "no_success_screenshots")]
        success_screenshots: bool,
        /// Attach success screenshots only when an intent call asks for one
        #[arg(long, conflicts_with = "success_screenshots")]
        no_success_screenshots: bool,
        /// Bobby config file updated by vision setup
        #[arg(long)]
        config: Option<PathBuf>,
        /// Regenerate the bootstrap credential even if one exists
        #[arg(long)]
        force: bool,
        /// Run with defaults, no interactive checklist
        #[arg(long)]
        yes: bool,
        /// After installing, stop this scope's running runtime owner so the next agent connection starts the new build
        #[arg(long)]
        restart_runtime: bool,
        /// With --restart-runtime, stop the runtime even when agents are attached, without asking
        #[arg(long)]
        disconnect_agents: bool,
        /// Bootstrap env file path
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Run the runtime server (default)
    Serve {
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
        #[arg(long)]
        bootstrap_env: Option<PathBuf>,
        #[arg(long, conflicts_with = "no_vision")]
        vision: bool,
        #[arg(long, conflicts_with = "vision")]
        no_vision: bool,
    },
    /// Run the runtime with authenticated CDP enabled on the dedicated port
    Cdp {
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
        #[arg(long)]
        bootstrap_env: Option<PathBuf>,
        /// CDP listen port override
        #[arg(long)]
        cdp_port: Option<u16>,
        #[arg(long, conflicts_with = "no_vision")]
        vision: bool,
        #[arg(long, conflicts_with = "vision")]
        no_vision: bool,
    },
    /// Run the Firefox native-messaging host
    FirefoxNativeHost {
        /// Absolute path to the native-host descriptor JSON
        #[arg(long)]
        descriptor: PathBuf,
    },
    /// Install the Firefox native-host wrapper and manifest
    InstallFirefoxNativeHost {
        #[arg(long)]
        wrapper: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        cli: PathBuf,
        #[arg(long)]
        descriptor: PathBuf,
    },
    /// Run a one-time Firefox companion enrollment and print the discovered
    /// profile id as a ready-to-use AUTOMATION_RUNTIME_BROWSER_SELECTION value
    EnrollFirefoxProfile {
        /// Absolute path the native-host descriptor is published to
        #[arg(long)]
        descriptor: PathBuf,
        /// Loopback address the pairing server binds to; the OS picks the port
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: SocketAddr,
        /// BiDi WebSocket URL of the running Firefox (e.g. ws://127.0.0.1:9224/session)
        #[arg(long)]
        bidi_url: String,
        /// Firefox profile directory the companion extension runs in
        #[arg(long)]
        profile_dir: PathBuf,
        /// Seconds to wait for the extension to pair
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
    },
    /// Check local setup: config, bootstrap credential, storage, browsers
    Doctor {
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
        #[arg(long)]
        bootstrap_env: Option<PathBuf>,
        /// Skip probing GET /healthz on the configured bind address
        #[arg(long)]
        skip_health: bool,
        /// Repair safe Bobby-owned setup issues, then run doctor again
        #[arg(long)]
        fix: bool,
        /// Allow --fix to download the already-selected local MLX model
        #[arg(long, requires = "fix")]
        download_model: bool,
        /// Convert healthy offline idempotency ledgers for use by older binaries
        #[arg(long, requires = "fix", conflicts_with = "download_model")]
        downgrade_idempotency: bool,
        /// Export read-only storage diagnostics and source hashes to a new JSON file
        #[arg(long, conflicts_with_all = ["fix", "json", "bootstrap_env", "profile", "download_model", "downgrade_idempotency"])]
        incident_bundle: Option<PathBuf>,
        /// Print the report as JSON on stdout
        #[arg(long)]
        json: bool,
        /// Validate a deployment profile (desktop, headless-ci, openshell, remote)
        #[arg(long, value_enum)]
        profile: Option<deployment_profiles::DeploymentProfile>,
    },
    /// List supported deployment profiles and their operational contract
    Profiles {
        /// Print the catalog as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the current bootstrap bearer for SDK / HTTP / CDP clients
    Token {
        /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
        #[arg(long)]
        bootstrap_env: Option<PathBuf>,
        /// Print even when stdout is not a terminal (piping a secret is a
        /// deliberate act, so it takes a deliberate flag)
        #[arg(long)]
        stdout: bool,
    },
    /// Submit / inspect / cancel broker jobs (`/v1/jobs`)
    Jobs {
        #[command(subcommand)]
        command: JobsCommand,
    },
    /// NVIDIA OpenShell host: pack, provision, revoke sandbox principals
    Openshell {
        #[command(subcommand)]
        command: OpenshellCommand,
    },
    /// Inspect or erase remembered site context (durable context graph)
    Context {
        /// Runtime configuration, including context path and resource limits
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: ContextCommands,
    },
    /// Export or verify a signed audit bundle for one workflow
    Audit {
        #[command(subcommand)]
        command: AuditCommands,
    },
    /// Check, describe or run workflow files
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommands,
    },
    /// Vision provider setup and loopback proxy
    Vision {
        #[command(subcommand)]
        command: VisionCommands,
    },
    /// Configure a vision provider profile in config.toml (deprecated alias)
    #[command(name = "vision-connect", hide = true)]
    VisionConnect(VisionConnectArgs),
    /// Run the loopback vision proxy (propose/extract → OpenAI, Ollama, or MLX)
    #[command(hide = true)]
    VisionProxy {
        /// Bind address (loopback default)
        #[arg(long, default_value = "127.0.0.1:9100")]
        bind: String,
        /// HTTP path for propose/extract POST
        #[arg(long, default_value = "/vision")]
        path: String,
        /// Upstream provider: "openai", "ollama", or "mlx"
        #[arg(long, default_value = "openai")]
        upstream: String,
        /// Model id (defaults per upstream: gpt-4o / qwen3-vl:8b-instruct / Qwen3-VL-8B-Instruct-MLX-4bit)
        #[arg(long)]
        model: Option<String>,
        /// Vision upstream base URL (defaults per upstream: openai / 11434 / 9101)
        #[arg(long)]
        vision_base_url: Option<String>,
        /// Spawn the canonical Python vision server as a managed child (mlx upstream)
        #[arg(long)]
        spawn_server: bool,
        /// Path to vision_server.py when spawning (env BOBBY_VISION_SERVER_SCRIPT; auto-detect from repo layout)
        #[arg(long)]
        server_script: Option<PathBuf>,
        /// Python interpreter for the spawned vision servers (env BOBBY_VISION_PYTHON; default python3 on PATH)
        #[arg(long)]
        python: Option<PathBuf>,
        /// OpenAI-compatible server the spawned MLX vision server sends its
        /// requests to, in place of loading --model itself
        #[arg(long, requires = "spawn_server")]
        model_server: Option<String>,
        /// Enable training data collection (logs all vision proposals to disk)
        #[arg(long)]
        collect_training_data: bool,
        /// Output directory for training data (default: data/vision/)
        #[arg(long, default_value = "data/vision/")]
        training_data_dir: String,
        /// Upstream API key env var (default OPENAI_API_KEY; empty value skips key)
        #[arg(long)]
        api_key_env: Option<String>,
        /// Text-tier vision server (vision_server.py with a text provider) that
        /// answers candidate windows without a screenshot
        #[arg(long, requires = "text_model")]
        text_base_url: Option<String>,
        /// Model the text tier serves, recorded with its training data
        #[arg(long, requires = "text_base_url")]
        text_model: Option<String>,
        /// Spawn the text-tier vision server as a managed child, bound to the
        /// --text-base-url address
        #[arg(long, requires = "text_base_url")]
        spawn_text_server: bool,
        /// Adapter directory the spawned text-tier model loads
        #[arg(long, requires = "spawn_text_server")]
        text_adapter: Option<PathBuf>,
        /// Run as a runtime's sidecar: print `listening <addr>` once bound and
        /// exit when the parent closes stdin
        #[arg(long)]
        managed: bool,
    },
}

#[derive(clap::Args)]
struct VisionConnectArgs {
    /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Provider preset: openai, ollama, lmstudio, mlx, or custom
    #[arg(long)]
    provider: Option<String>,
    /// Backend transport: direct or acp
    #[arg(long, default_value = "direct")]
    backend: String,
    /// ACP harness executable (for --backend acp)
    #[arg(long)]
    command: Option<String>,
    /// Argument passed to the ACP harness executable; repeatable
    #[arg(long = "arg")]
    args: Vec<String>,
    /// Authentication path: advertised, oauth-authorization-code, oauth-device-code, environment, existing-session, or none
    #[arg(long, default_value = "advertised")]
    auth: String,
    /// Upstream base URL (required for custom; overrides preset default)
    #[arg(long)]
    base_url: Option<String>,
    /// Model id (required for custom; overrides preset default)
    #[arg(long)]
    model: Option<String>,
    /// Env var holding upstream API key (custom only; empty omits)
    #[arg(long)]
    api_key_env: Option<String>,
    /// Accept defaults without interactive prompts
    #[arg(long)]
    yes: bool,
    /// Load/readiness-test the selected provider after writing config
    #[arg(long)]
    activate: bool,
    /// Allow activation to download the already-selected MLX model
    #[arg(long, requires = "activate")]
    download_model: bool,
    /// Text-tier model that answers candidate windows without a screenshot
    #[arg(long)]
    text_model: Option<String>,
    /// Adapter directory the text-tier model loads
    #[arg(long, requires = "text_model")]
    text_adapter: Option<PathBuf>,
    /// Text-tier server address (default http://127.0.0.1:9102)
    #[arg(long, requires = "text_model")]
    text_base_url: Option<String>,
    /// Python interpreter with the vision server's packages (written to [vision].python)
    #[arg(long)]
    python: Option<PathBuf>,
}

#[derive(clap::Args)]
struct VisionLoginArgs {
    /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Named ACP vision profile to authenticate
    name: String,
}

impl From<VisionConnectArgs> for vision_connect::ConnectOpts {
    fn from(args: VisionConnectArgs) -> Self {
        Self {
            config: args.config,
            provider: args.provider,
            backend: args.backend,
            command: args.command,
            args: args.args,
            auth: args.auth,
            base_url: args.base_url,
            model: args.model,
            api_key_env: args.api_key_env,
            yes: args.yes,
            activate: args.activate,
            download_model: args.download_model,
            text_model: args.text_model,
            text_adapter: args.text_adapter,
            text_base_url: args.text_base_url,
            python: args.python,
        }
    }
}

#[derive(clap::Subcommand)]
enum VisionCommands {
    /// Configure a vision provider profile in config.toml
    Connect(VisionConnectArgs),
    /// Establish or verify the configured ACP harness login
    Login(VisionLoginArgs),
    /// Show the selected provider, model, and local service state
    Status {
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Run the configured local vision service in the foreground
    Start {
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Collect vision training data
    Collect {
        /// Output directory (default: data/vision/)
        #[arg(long, default_value = "data/vision/")]
        output: String,
        /// Number of examples to collect per journey (default: 100)
        #[arg(long, default_value_t = 100)]
        examples: usize,
        /// Specific journey to collect (default: all)
        #[arg(long)]
        journey: Option<String>,
    },
    /// Solve a captcha or verification challenge on a page via the vision loop
    Solve {
        /// What to solve, e.g. "solve the reCAPTCHA challenge"
        #[arg(long)]
        purpose: String,
        /// Create a fresh session and navigate here before solving
        #[arg(long)]
        url: Option<String>,
        /// Act on an existing session (requires --page; skips creation)
        #[arg(long)]
        session: Option<String>,
        /// Act on an existing page (requires --session)
        #[arg(long)]
        page: Option<String>,
        /// Vision node the session escalates to
        #[arg(long, default_value = "vision")]
        node: String,
        /// Solve budget in milliseconds
        #[arg(long, default_value_t = 120_000)]
        timeout_ms: u64,
        /// ZigZagZig mode: humanized input timing + fingerprint spoofing
        #[arg(long)]
        zigzagzig: bool,
        #[command(flatten)]
        common: JobsCommonArgs,
    },
    /// Classify a challenge on a page without acting (read-only detection)
    Detect {
        /// What to look for, e.g. "check for a captcha blocking signup"
        #[arg(long)]
        purpose: String,
        /// Create a fresh session and navigate here before detecting
        #[arg(long)]
        url: Option<String>,
        /// Act on an existing session (requires --page; skips creation)
        #[arg(long)]
        session: Option<String>,
        /// Act on an existing page (requires --session)
        #[arg(long)]
        page: Option<String>,
        /// Vision node the session escalates to
        #[arg(long, default_value = "vision")]
        node: String,
        /// Detection budget in milliseconds
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
        #[command(flatten)]
        common: JobsCommonArgs,
    },
}

#[derive(clap::Subcommand)]
enum AuditCommands {
    /// Bundle a workflow's journal lines, checkpoint, and artifacts into a
    /// tar with a signed manifest of SHA-256 digests
    Export {
        /// Workflow id, as returned by workflow_start or any command result
        #[arg(long)]
        workflow: String,
        /// Output path (default: bobby-audit-<workflow>.tar); must not exist
        #[arg(long)]
        out: Option<PathBuf>,
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Signing key (default: <config dir>/audit-signing-key.pk8, created on first use)
        #[arg(long)]
        key: Option<PathBuf>,
    },
    /// Check a bundle's digests and signature
    Verify {
        bundle: PathBuf,
        /// Require this signer (hex public key from `bobby audit key`)
        #[arg(long)]
        public_key: Option<String>,
    },
    /// Render a verified bundle as a self-contained HTML replay: every
    /// command with its phases, outcome, evidence, and screenshots
    Replay {
        bundle: PathBuf,
        /// Output path (default: the bundle path with an .html extension)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Require this signer (hex public key from `bobby audit key`)
        #[arg(long)]
        public_key: Option<String>,
    },
    /// Print the audit signing public key, creating the key on first use
    Key {
        #[arg(long)]
        key: Option<PathBuf>,
    },
}

#[derive(clap::Subcommand)]
enum WorkflowCommands {
    /// Check workflow files; with none given, every file in the workflow directories
    Validate {
        files: Vec<PathBuf>,
        /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Print the JSON Schema of a workflow file
    Schema,
    /// Run a workflow in a fresh session; exit 0 passed, 1 failed, 2 could not run
    Run(Box<workflow_runner::WorkflowRunArgs>),
}

#[derive(clap::Subcommand)]
enum ContextCommands {
    /// List remembered sites for a profile
    List {
        /// Durable profile id (Firefox companion enrollment)
        #[arg(long)]
        profile: String,
        /// Store root (defaults to <config-dir>/bobby-browser/context)
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Erase every remembered byte for one site, immediately and totally
    Forget {
        /// Site key, e.g. https://example.com
        site: String,
        /// Durable profile id (Firefox companion enrollment)
        #[arg(long)]
        profile: String,
        /// Store root (defaults to <config-dir>/bobby-browser/context)
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(clap::Subcommand)]
enum JobsCommand {
    /// POST /v1/jobs
    Submit {
        #[command(flatten)]
        common: JobsCommonArgs,
        /// Job handler name (e.g. echo)
        #[arg(long)]
        name: String,
        /// JSON payload string
        #[arg(long, default_value = "{}")]
        payload: String,
        /// Path to a JSON payload file (overrides --payload)
        #[arg(long)]
        payload_file: Option<PathBuf>,
        /// Job priority
        #[arg(long, value_enum, default_value_t = jobs_client::JobPriorityArg::Normal)]
        priority: jobs_client::JobPriorityArg,
        /// Max retries before permanent failure
        #[arg(long, default_value_t = 3)]
        max_retries: u32,
        /// Optional per-job timeout in milliseconds
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Optional idempotency key header
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// GET /v1/jobs/{id}
    Status {
        #[command(flatten)]
        common: JobsCommonArgs,
        /// Job id
        job_id: String,
    },
    /// DELETE /v1/jobs/{id}
    Cancel {
        #[command(flatten)]
        common: JobsCommonArgs,
        /// Job id
        job_id: String,
    },
}

#[derive(clap::Subcommand)]
enum OpenshellCommand {
    /// Write the openshell/ pack (policy, mcp.json, skill, README)
    Install {
        /// Project root (default: cwd)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Host gateway hostname the sandbox dials (OpenShell policy + MCP URL)
        #[arg(long, default_value = "host.docker.internal")]
        mcp_host: String,
        /// Host bobby port
        #[arg(long, default_value_t = 7777)]
        mcp_port: u16,
        /// Agent whose OpenShell binary allowlist is emitted
        #[arg(long, value_enum, default_value_t = openshell::OpenshellAgent::Codex)]
        agent: openshell::OpenshellAgent,
        /// Explicit agent binary path (replaces the selected agent allowlist)
        #[arg(long)]
        agent_binary: Option<String>,
    },
    /// Mint one agent-scoped principal for a sandbox; write injection env (0600)
    Provision {
        #[command(flatten)]
        common: JobsCommonArgs,
        /// Sandbox id (1–128 chars of [A-Za-z0-9_-]); one principal per id
        #[arg(long)]
        sandbox: String,
        /// Principal TTL in hours (default 12)
        #[arg(long)]
        ttl_hours: Option<i64>,
        /// Host gateway hostname recorded in the injection env MCP URL
        #[arg(long, default_value = "host.docker.internal")]
        mcp_host: String,
        #[arg(long, default_value_t = 7777)]
        mcp_port: u16,
        /// Capability floor: openshell (default, narrow) or agent (full minus admin)
        #[arg(long, value_enum, default_value_t = openshell::OpenshellCapabilityPreset::Openshell)]
        capabilities_preset: openshell::OpenshellCapabilityPreset,
    },
    /// Alias for provision (revokes prior principal, mints a fresh one)
    Rotate {
        #[command(flatten)]
        common: JobsCommonArgs,
        #[arg(long)]
        sandbox: String,
        #[arg(long)]
        ttl_hours: Option<i64>,
        #[arg(long, default_value = "host.docker.internal")]
        mcp_host: String,
        #[arg(long, default_value_t = 7777)]
        mcp_port: u16,
        #[arg(long, value_enum, default_value_t = openshell::OpenshellCapabilityPreset::Openshell)]
        capabilities_preset: openshell::OpenshellCapabilityPreset,
    },
    /// List locally recorded OpenShell sandboxes (no secrets)
    List,
    /// Show non-secret status for one sandbox
    Status {
        #[arg(long)]
        sandbox: String,
    },
    /// Revoke the principal previously provisioned for a sandbox
    Revoke {
        #[command(flatten)]
        common: JobsCommonArgs,
        /// Sandbox id that was passed to provision
        #[arg(long)]
        sandbox: String,
    },
}

#[derive(clap::Args)]
struct JobsCommonArgs {
    /// Path to config.toml (overrides BOBBY_BROWSER_CONFIG)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Path to bootstrap.env (overrides BOBBY_BROWSER_BOOTSTRAP_ENV)
    #[arg(long)]
    bootstrap_env: Option<PathBuf>,
    /// Broker base URL (else http://{config.server.host}:{config.server.port})
    #[arg(long)]
    base_url: Option<String>,
    /// Bearer token override (else AUTOMATION_RUNTIME_TOKEN, else bootstrap.env)
    #[arg(long)]
    token: Option<String>,
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse_args();
    let Some(command) = cli.command else {
        use clap::CommandFactory;
        Cli::command().print_help()?;
        println!();
        println!("\nFirst run: `bobby install`, then `bobby doctor`.");
        return Ok(());
    };
    cli.scope.apply()?;
    match command {
        CliCommand::FirefoxStart => runtime_scopes::firefox_start().await?,
        CliCommand::Engine { engine } => run_engine(engine)?,
        CliCommand::Runtime { command } => runtime_scopes::run(command).await?,
        CliCommand::RuntimeOwner {
            state_dir,
            config,
            bootstrap_env,
            vision,
            no_vision,
        } => {
            runtime_scopes::detached_owner(
                state_dir,
                config,
                bootstrap_env,
                policy_from_flags(vision, no_vision),
            )
            .await?
        }
        CliCommand::Init {
            force,
            ttl_days,
            preset,
            path,
            emit,
        } => run_init(force, ttl_days, preset, path, emit)?,
        CliCommand::McpStdio {
            bootstrap_env,
            config,
            vision,
            no_vision,
        } => {
            host_stdio::run(
                host_stdio::Protocol::Mcp,
                bootstrap_env,
                config,
                policy_from_flags(vision, no_vision),
            )
            .await?;
        }
        CliCommand::AcpStdio {
            bootstrap_env,
            config,
            vision,
            no_vision,
        } => {
            host_stdio::run(
                host_stdio::Protocol::Acp,
                bootstrap_env,
                config,
                policy_from_flags(vision, no_vision),
            )
            .await?;
        }
        CliCommand::Install {
            host,
            skill,
            project_skill,
            skill_claude,
            skill_openclaw,
            skill_hermes,
            companion,
            extension,
            cli,
            vision,
            no_vision,
            vision_provider,
            vision_model,
            vision_model_server,
            download_vision_model,
            collect_training_data,
            no_collect_training_data,
            training_data_dir,
            success_screenshots,
            no_success_screenshots,
            config,
            force,
            yes,
            restart_runtime,
            disconnect_agents,
            path,
        } => {
            onboarding::install(
                path,
                onboarding::InstallOptions {
                    hosts: host,
                    skill,
                    project_skill,
                    skill_claude,
                    skill_openclaw,
                    skill_hermes,
                    companion,
                    extension,
                    cli,
                    vision,
                    no_vision,
                    vision_provider,
                    vision_model,
                    vision_model_server,
                    download_vision_model,
                    collect_training_data,
                    no_collect_training_data,
                    training_data_dir,
                    success_screenshots: if success_screenshots {
                        Some(true)
                    } else if no_success_screenshots {
                        Some(false)
                    } else {
                        None
                    },
                    config,
                    force,
                    yes,
                    restart_runtime,
                    disconnect_agents,
                },
            )?;
        }
        CliCommand::Serve {
            config,
            bootstrap_env,
            vision,
            no_vision,
        } => {
            runtime_scopes::serve(
                config,
                bootstrap_env,
                policy_from_flags(vision, no_vision),
                false,
                None,
            )
            .await?;
        }
        CliCommand::Cdp {
            config,
            bootstrap_env,
            cdp_port,
            vision,
            no_vision,
        } => {
            runtime_scopes::serve(
                config,
                bootstrap_env,
                policy_from_flags(vision, no_vision),
                true,
                cdp_port,
            )
            .await?;
        }
        CliCommand::FirefoxNativeHost { descriptor } => {
            run_configured_native_host(descriptor).await?
        }
        CliCommand::InstallFirefoxNativeHost {
            wrapper,
            manifest,
            cli,
            descriptor,
        } => install_configured_native_host(wrapper, manifest, cli, descriptor)?,
        CliCommand::EnrollFirefoxProfile {
            descriptor,
            bind,
            bidi_url,
            profile_dir,
            timeout_secs,
        } => {
            run_firefox_profile_enroll(descriptor, bind, bidi_url, profile_dir, timeout_secs)
                .await?
        }
        CliCommand::Doctor {
            config,
            bootstrap_env,
            skip_health,
            fix,
            download_model,
            downgrade_idempotency,
            incident_bundle,
            json,
            profile,
        } => {
            doctor::run_cli(doctor::DoctorCliOptions {
                options: doctor::DoctorFixOptions {
                    config,
                    bootstrap_env,
                    check_health: !skip_health,
                    download_model,
                    profile,
                },
                fix,
                downgrade_idempotency,
                incident_bundle,
                json,
            })?;
        }

        CliCommand::Profiles { json } => deployment_profiles::print_catalog(json),
        CliCommand::Token {
            bootstrap_env,
            stdout,
        } => run_token(bootstrap_env, stdout)?,
        CliCommand::Jobs { command } => run_jobs(command)?,
        CliCommand::Openshell { command } => run_openshell(command)?,
        CliCommand::Context { command, config } => run_context(command, config).await?,
        CliCommand::Audit { command } => run_audit(command)?,
        CliCommand::Workflow {
            command: WorkflowCommands::Run(args),
        } => {
            let code = workflow_runner::run(*args).await.unwrap_or_else(|error| {
                eprintln!("error: {error:#}");
                2
            });
            std::process::exit(code);
        }
        CliCommand::Workflow { command } => run_workflow(command)?,
        CliCommand::Vision { command } => vision_commands::run(command).await?,
        CliCommand::VisionConnect(args) => vision_connect::connect(args.into())?,
        CliCommand::VisionProxy {
            bind,
            path,
            upstream,
            model,
            vision_base_url,
            spawn_server,
            server_script,
            python,
            model_server,
            collect_training_data,
            training_data_dir,
            api_key_env,
            text_base_url,
            text_model,
            spawn_text_server,
            text_adapter,
            managed,
        } => {
            run_vision_proxy(VisionProxyRunArgs {
                bind,
                path,
                upstream,
                model,
                vision_base_url,
                spawn_server,
                server_script,
                python,
                model_server,
                collect_training_data,
                training_data_dir,
                api_key_env,
                text_base_url,
                text_model,
                spawn_text_server,
                text_adapter,
                endpoint_url: None,
                managed,
            })
            .await?;
        }
    }

    Ok(())
}

fn policy_from_flags(vision: bool, no_vision: bool) -> VisionSpawnPolicy {
    if no_vision {
        VisionSpawnPolicy::Off
    } else if vision {
        VisionSpawnPolicy::ForceOn
    } else {
        VisionSpawnPolicy::Auto
    }
}

async fn run_broker_serve(
    config_cli: Option<PathBuf>,
    bootstrap_env: Option<PathBuf>,
    policy: VisionSpawnPolicy,
    force_cdp: bool,
    cdp_port: Option<u16>,
) -> Result<()> {
    let config_path = resolve_config_path(config_cli);
    let bootstrap_path = resolve_bootstrap_path(bootstrap_env)?;
    load_managed_vision_token(&bootstrap_path, "BOBBY_VISION_TOKEN")?;
    let config_existed = config_path.exists();
    let config = AppConfig::load(&config_path)
        .with_context(|| format!("failed to load config from {}", config_path.display()))?;
    let (mut config, decision, _vision_child) = prepare_vision_child(&config_path, config, policy)?;
    if force_cdp {
        config.cdp.enabled = true;
        if let Some(port) = cdp_port {
            config.cdp.port = port;
        }
    }
    if decision.should_spawn {
        tracing::info!(
            bind = %decision.bind,
            path = %decision.path,
            reason = %decision.reason,
            "spawned loopback vision-proxy sidecar"
        );
    } else if matches!(policy, VisionSpawnPolicy::ForceOn) {
        tracing::info!(reason = %decision.reason, "vision sidecar not spawned");
    }
    let heal = bootstrap_local::ensure_unrestricted_bootstrap(&bootstrap_path)
        .context("failed to heal bootstrap capabilities")?;
    if heal.changed() {
        tracing::info!(
            added = ?heal.added,
            file_rewritten = heal.file_rewritten,
            env_updated = heal.env_updated,
            "healed bootstrap capabilities to current defaults"
        );
    }
    let resolved = bootstrap_local::resolve_startup_credential_with(
        &config.server.host,
        &bootstrap_path,
        broker::StartupCredential::from_env,
    )?;
    let startup = match resolved {
        bootstrap_local::ResolveOutcome::FromEnv(c)
        | bootstrap_local::ResolveOutcome::FromFile(c) => c,
        bootstrap_local::ResolveOutcome::Generated {
            credential,
            material,
        } => {
            eprintln!(
                "Generated loopback bootstrap at {}",
                bootstrap_path.display()
            );
            eprintln!("Bootstrap bearer (copy now; will not be shown again):");
            eprintln!("{}", material.bearer());
            credential
        }
    };
    let _telemetry = observability::init(&config.observability)?;
    if config_existed {
        tracing::info!(path = %config_path.display(), "loaded config file");
    } else {
        tracing::info!(
            path = %config_path.display(),
            "config file not found, using built-in defaults"
        );
    }
    let (selection, _source) = resolve_browser_selection()?;
    let durable_profile_id = selection.preference.durable_profile_id().map(str::to_owned);
    if durable_profile_id.is_some() && config.context.dir.is_none() {
        config.context.dir = Some(
            config::default_context_dir()
                .ok_or_else(|| anyhow::anyhow!("config directory unavailable"))?,
        );
    }
    let factory = firefox_companion::selection::compose_worker_factory_warm(&config, selection)?;
    let serve_result = match durable_profile_id {
        Some(profile_id) => {
            broker::serve_with_context_promotion(config, startup, Arc::clone(&factory), profile_id)
                .await
        }
        None => broker::serve_with_worker_factory(config, startup, Arc::clone(&factory)).await,
    };
    // The serve future resolved on the shutdown signal: end shared browser
    // resources (the Firefox BiDi WebDriver session) before exiting, or the
    // browser keeps them and refuses later sessions.
    factory.shutdown().await;
    serve_result?;
    Ok(())
}

fn prepare_vision_child(
    config_path: &Path,
    mut config: AppConfig,
    policy: VisionSpawnPolicy,
) -> Result<(AppConfig, VisionChildDecision, Option<ManagedVisionProxy>)> {
    if matches!(policy, VisionSpawnPolicy::ForceOn) {
        ensure_loopback_vision_defaults(&mut config.vision);
        let Some((provider_name, profile)) = config.vision.selected_provider() else {
            anyhow::bail!("no vision provider configured; run `bobby vision connect` first");
        };
        let endpoint_url = config
            .vision
            .endpoint_url
            .as_deref()
            .context("vision endpoint_url missing after defaults")?;
        let token_env = config
            .vision
            .token_env
            .as_deref()
            .context("vision token_env missing after defaults")?;
        upsert_vision_platform(config_path, endpoint_url, token_env, provider_name, profile)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        config = AppConfig::load(config_path)
            .with_context(|| format!("failed to reload config from {}", config_path.display()))?;
    }

    let decision = decide_vision_child(&config, policy);
    enforce_force_on_spawn(policy, &decision)?;

    let vision_child = if decision.should_spawn {
        let (provider_name, profile) = config
            .vision
            .selected_provider()
            .context("no vision provider configured; run `bobby vision connect` first")?;
        let token_env = config
            .nodes
            .get("vision")
            .and_then(|node| node.token_env.as_deref())
            .or(config.vision.token_env.as_deref())
            .context("vision token_env not configured")?;
        if std::env::var(token_env)
            .ok()
            .is_none_or(|value| value.is_empty())
        {
            let bootstrap_path = bootstrap_local::default_bootstrap_path()?;
            let token = vision_token::ensure_managed_vision_token(&bootstrap_path)?;
            unsafe { std::env::set_var(token_env, token) };
        }
        let proxy = ManagedVisionProxy::spawn_from_current_exe(
            &decision,
            provider_name,
            profile,
            token_env,
            &config.vision,
        )?;
        vision_child::point_vision_nodes_at(&mut config, &decision, proxy.endpoint());
        Some(proxy)
    } else {
        None
    };

    Ok((config, decision, vision_child))
}

fn load_managed_vision_token(bootstrap_path: &Path, token_env: &str) -> Result<()> {
    if std::env::var(token_env)
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Ok(());
    }
    if let Ok(token) = vision_token::resolve_vision_token(bootstrap_path) {
        unsafe { std::env::set_var(token_env, token) };
    }
    Ok(())
}

fn require_vision_proxy_bearer() -> Result<String> {
    vision_token::resolve_vision_token(&bootstrap_local::default_bootstrap_path()?)
}

fn require_upstream_api_key(api_key_env: Option<&str>) -> Result<String> {
    match api_key_env.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(String::new()),
        Some(name) => std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("{name} is missing or empty")),
    }
}

struct VisionProxyRunArgs {
    bind: String,
    path: String,
    upstream: String,
    model: Option<String>,
    vision_base_url: Option<String>,
    spawn_server: bool,
    server_script: Option<PathBuf>,
    python: Option<PathBuf>,
    model_server: Option<String>,
    collect_training_data: bool,
    training_data_dir: String,
    api_key_env: Option<String>,
    text_base_url: Option<String>,
    text_model: Option<String>,
    spawn_text_server: bool,
    text_adapter: Option<PathBuf>,
    endpoint_url: Option<String>,
    managed: bool,
}

fn configured_vision_proxy_args(config_cli: Option<PathBuf>) -> Result<VisionProxyRunArgs> {
    let config_path = resolve_config_path(config_cli);
    let config = AppConfig::load(&config_path)
        .with_context(|| format!("failed to load config from {}", config_path.display()))?;
    let (provider, profile) = config
        .vision
        .selected_provider()
        .context("no vision provider configured; run `bobby vision connect` first")?;
    let endpoint = config
        .vision
        .endpoint_url
        .as_deref()
        .unwrap_or("http://127.0.0.1:9100/vision");
    let url = Url::parse(endpoint).context("configured vision endpoint is invalid")?;
    let host = url
        .host_str()
        .context("configured vision endpoint has no host")?;
    let port = url
        .port_or_known_default()
        .context("configured vision endpoint has no port")?;
    let text_tier = config.vision.text_tier.as_ref();
    Ok(VisionProxyRunArgs {
        bind: format!("{host}:{port}"),
        path: if url.path().is_empty() {
            "/vision".to_string()
        } else {
            url.path().to_string()
        },
        upstream: provider.to_string(),
        model: Some(profile.model.clone()),
        vision_base_url: Some(profile.base_url.clone()),
        spawn_server: provider.eq_ignore_ascii_case("mlx"),
        server_script: None,
        python: config.vision.python.clone(),
        model_server: vision_readiness::resolve_model_server_url(
            provider,
            &profile.model,
            config.vision.model_server.as_deref(),
        )?,
        collect_training_data: config.vision.collect_training_data,
        training_data_dir: config.vision.training_data_dir.display().to_string(),
        api_key_env: profile.api_key_env.clone(),
        text_base_url: text_tier.map(|tier| tier.base_url.clone()),
        text_model: text_tier.map(|tier| tier.model.clone()),
        spawn_text_server: text_tier.is_some_and(vision_child::text_tier_is_local),
        text_adapter: text_tier.and_then(|tier| tier.adapter.clone()),
        endpoint_url: Some(url.to_string()),
        managed: false,
    })
}

enum VisionServiceState {
    Running,
    Stopped,
    Unknown,
    Unreachable,
}

async fn probe_vision_service(endpoint: &str) -> VisionServiceState {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(750))
        .build()
    {
        Ok(client) => client,
        Err(_) => return VisionServiceState::Unreachable,
    };
    match client.get(endpoint).send().await {
        Ok(response)
            if response.status().is_success()
                && response
                    .headers()
                    .get("x-bobby-vision")
                    .is_some_and(|value| value == "ready") =>
        {
            VisionServiceState::Running
        }
        Ok(_) => VisionServiceState::Unknown,
        Err(error) if error.is_connect() => VisionServiceState::Stopped,
        Err(_) => VisionServiceState::Unreachable,
    }
}

async fn vision_status(config_cli: Option<PathBuf>) -> Result<()> {
    let args = configured_vision_proxy_args(config_cli)?;
    let state = probe_vision_service(
        args.endpoint_url
            .as_deref()
            .context("configured vision endpoint is missing")?,
    )
    .await;
    println!(
        "vision-config: {} / {}",
        args.upstream,
        args.model.as_deref().unwrap_or("default")
    );
    println!(
        "vision-service: {} at http://{}{}",
        match state {
            VisionServiceState::Running => "running",
            VisionServiceState::Stopped => "stopped (starts on demand)",
            VisionServiceState::Unknown => "occupied by an unknown service",
            VisionServiceState::Unreachable => "unreachable",
        },
        args.bind,
        args.path
    );
    Ok(())
}

async fn run_configured_vision_service(config_cli: Option<PathBuf>) -> Result<()> {
    drop(vision_token::ensure_managed_vision_token(
        &bootstrap_local::default_bootstrap_path()?,
    )?);
    run_vision_proxy(configured_vision_proxy_args(config_cli)?).await
}

async fn run_vision_proxy(args: VisionProxyRunArgs) -> Result<()> {
    let VisionProxyRunArgs {
        bind,
        path,
        upstream,
        model,
        vision_base_url,
        spawn_server,
        server_script,
        python,
        model_server,
        collect_training_data,
        training_data_dir,
        api_key_env,
        text_base_url,
        text_model,
        spawn_text_server,
        text_adapter,
        endpoint_url: _,
        managed,
    } = args;
    let bind: SocketAddr = bind.parse().context("invalid --bind address")?;
    let bearer_token = require_vision_proxy_bearer()?;

    let collector = collect_training_data.then(|| {
        Arc::new(vision_proxy::VisionDataCollector::new(
            vision_proxy::DataCollectorConfig {
                output_dir: PathBuf::from(training_data_dir),
                enabled: true,
                flush_interval_ms: 1000,
            },
        ))
    });

    let upstream_kind = upstream.trim().to_ascii_lowercase();
    // Managed Python child (mlx --spawn-server) must outlive serve.
    let mut _python_child: Option<ManagedPythonServer> = None;
    let (upstream, kind): (Arc<dyn vision_proxy::Upstream>, UpstreamKind) =
        match upstream_kind.as_str() {
            "openai" => {
                let api_key = match api_key_env {
                    None => require_upstream_api_key(Some("OPENAI_API_KEY"))?,
                    Some(name) if name.trim().is_empty() => require_upstream_api_key(None)?,
                    Some(name) => require_upstream_api_key(Some(name.trim()))?,
                };
                let model = model.unwrap_or_else(|| vision_proxy::OPENAI_DEFAULT_MODEL.to_string());
                let base_url = vision_base_url
                    .unwrap_or_else(|| vision_proxy::OPENAI_DEFAULT_BASE_URL.to_string());
                (
                    Arc::new(OpenAiUpstream::new(api_key, model, base_url)),
                    UpstreamKind::OpenAi,
                )
            }
            "ollama" => {
                let model = model.unwrap_or_else(|| vision_proxy::OLLAMA_DEFAULT_MODEL.to_string());
                let base_url = vision_base_url
                    .unwrap_or_else(|| vision_proxy::OLLAMA_DEFAULT_BASE_URL.to_string());
                let mut upstream = OllamaUpstream::new(model, base_url);
                if let Some(collector) = &collector {
                    upstream = upstream.with_data_collector(collector.clone());
                }
                (Arc::new(upstream), UpstreamKind::Ollama)
            }
            "mlx" => {
                let model = model.unwrap_or_else(|| vision_proxy::MLX_DEFAULT_MODEL.to_string());
                let base_url = vision_base_url
                    .unwrap_or_else(|| vision_proxy::MLX_DEFAULT_BASE_URL.to_string());
                if spawn_server {
                    let provider = if model_server.is_some() {
                        "mlx-server"
                    } else {
                        "mlx-vlm"
                    };
                    _python_child = Some(spawn_vision_server(
                        &base_url,
                        provider,
                        &model,
                        None,
                        model_server.as_deref(),
                        server_script.clone(),
                        python.as_deref(),
                    )?);
                }
                let mut upstream = MlxUpstream::new(model, base_url);
                if let Some(collector) = &collector {
                    upstream = upstream.with_data_collector(collector.clone());
                }
                (Arc::new(upstream), UpstreamKind::Mlx)
            }
            _other => anyhow::bail!(
                "unsupported upstream {upstream:?}; expected \"openai\", \"ollama\", or \"mlx\""
            ),
        };

    // A text-tier server speaks the same wire as the canonical vision server.
    let mut _text_child: Option<ManagedPythonServer> = None;
    let text_upstream = match (text_base_url, text_model) {
        (Some(base_url), Some(model)) => {
            if spawn_text_server {
                _text_child = Some(spawn_vision_server(
                    &base_url,
                    "v1",
                    &model,
                    text_adapter.as_deref(),
                    None,
                    server_script,
                    python.as_deref(),
                )?);
            }
            let mut upstream = MlxUpstream::new(model, base_url);
            if let Some(collector) = &collector {
                upstream = upstream.with_data_collector(collector.clone());
            }
            Some(Arc::new(upstream) as Arc<dyn vision_proxy::Upstream>)
        }
        (None, None) => None,
        _ => anyhow::bail!("--text-base-url and --text-model go together"),
    };

    let config = ProxyConfig {
        bind,
        path,
        bearer_token,
        upstream_kind: kind,
    };

    if managed {
        // A runtime's sidecar lives exactly as long as the runtime: its stdin
        // is a pipe from the parent, which closes however the parent ends.
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            std::process::exit(0);
        });
    }
    serve_vision_proxy_with_ready(config, upstream, text_upstream, |address| {
        if managed {
            use std::io::Write;
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "listening {address}");
            let _ = stdout.flush();
        }
    })
    .await
    .context("vision-proxy server failed")?;

    Ok(())
}

/// Interpreter that runs the managed vision servers: the configured one, else
/// `BOBBY_VISION_PYTHON`, else `python3` from PATH.
pub(crate) fn vision_python(configured: Option<&Path>) -> PathBuf {
    configured
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("BOBBY_VISION_PYTHON").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("python3"))
}

/// Spawn the canonical Python vision server for `provider` as a managed child.
/// `model_server` is the OpenAI-compatible server an `mlx-server` provider
/// sends its requests to. The child is killed when it goes out of scope.
fn spawn_vision_server(
    base_url: &str,
    provider: &str,
    model: &str,
    adapter: Option<&Path>,
    model_server: Option<&str>,
    server_script: Option<PathBuf>,
    python: Option<&Path>,
) -> Result<ManagedPythonServer> {
    let script = server_script
        .or_else(|| std::env::var_os("BOBBY_VISION_SERVER_SCRIPT").map(PathBuf::from))
        .map(Ok)
        .unwrap_or_else(find_vision_server_script)
        .context(
            "could not locate vision_server.py; pass --server-script or set \
             BOBBY_VISION_SERVER_SCRIPT",
        )?;
    let bind = url::Url::parse(base_url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            let port = url.port_or_known_default()?;
            Some(format!("{host}:{port}"))
        })
        .unwrap_or_else(|| "127.0.0.1:9101".to_string());

    let python = vision_python(python);
    let mut cmd = std::process::Command::new(&python);
    cmd.arg(&script)
        .arg("--bind")
        .arg(&bind)
        .arg("--provider")
        .arg(provider)
        .arg("--model")
        .arg(model);
    if let Some(adapter) = adapter {
        cmd.env("VISION_V1_ADAPTER", adapter);
    }
    if let Some(url) = model_server {
        cmd.env("VISION_MLX_SERVER_URL", url);
    }
    // Homebrew Python + MLX both link libomp; without this the child dies
    // on startup with a duplicate-runtime abort.
    cmd.env("KMP_DUPLICATE_LIB_OK", "TRUE");
    // The server exits when its stdin closes, which happens however this
    // process ends, signals included.
    cmd.arg("--exit-with-stdin");
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn vision_server.py with {}", python.display()))?;
    let lifeline = child.stdin.take().context("vision_server.py stdin")?;

    // Do not wait for readiness here: the caller (bobby serve) probes the
    // proxy's own bind on a deadline, and blocking on Python startup (inter-
    // preter + mlx imports) can exceed it. The proxy binds immediately; a
    // request that lands before the server is up gets a 502, which the
    // intent engine treats as a retryable provider failure.
    Ok(ManagedPythonServer {
        child,
        _lifeline: lifeline,
    })
}

/// Locate vision_server.py from the repo layout relative to the bobby
/// executable (source checkout or installed alongside the repo).
fn find_vision_server_script() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    // A `bobby` reached through a symlink finds the scripts installed beside its target.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    for ancestor in exe.ancestors().skip(1) {
        for candidate in [
            ancestor.join("scripts/vision-mlx/vision_server.py"),
            ancestor.join("share/bobby-browser/scripts/vision-mlx/vision_server.py"),
        ] {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let cwd_candidate = PathBuf::from("scripts/vision-mlx/vision_server.py");
    if cwd_candidate.is_file() {
        return Ok(cwd_candidate);
    }
    anyhow::bail!("vision_server.py not found near {}", exe.display())
}

/// Kill-on-drop guard for the spawned Python vision server.
struct ManagedPythonServer {
    child: std::process::Child,
    _lifeline: std::process::ChildStdin,
}

impl Drop for ManagedPythonServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) fn default_context_dir() -> Result<PathBuf> {
    config::default_context_dir().ok_or_else(|| anyhow::anyhow!("config directory unavailable"))
}

fn run_workflow(command: WorkflowCommands) -> Result<()> {
    use mcp_gateway::workflows;
    let (files, config) = match command {
        WorkflowCommands::Schema => {
            print!("{}", workflows::WORKFLOW_SCHEMA);
            return Ok(());
        }
        WorkflowCommands::Validate { files, config } => (files, config),
        WorkflowCommands::Run(_) => unreachable!("workflow run is dispatched before this"),
    };
    let checked: Vec<(PathBuf, Option<workflows::WorkflowError>)> = if files.is_empty() {
        let config = config::AppConfig::load(&resolve_config_path(config))?;
        let dirs = config.mcp.workflow_search_dirs();
        let listed = workflows::list_files(&dirs);
        if listed.is_empty() {
            let dirs: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
            println!("no workflow files in {}", dirs.join(", "));
        }
        listed
            .into_iter()
            .map(|listed| (listed.path, listed.error))
            .collect()
    } else {
        files
            .into_iter()
            .map(|path| {
                let error = workflows::validate_file(&path).err();
                (path, error)
            })
            .collect()
    };
    let mut invalid = 0;
    for (path, error) in &checked {
        match error {
            None => println!("ok {}", path.display()),
            Some(error) => {
                invalid += 1;
                println!("invalid {}: {error}", path.display());
            }
        }
    }
    if invalid > 0 {
        anyhow::bail!("{invalid} of {} workflow files are invalid", checked.len());
    }
    Ok(())
}

fn run_audit(command: AuditCommands) -> Result<()> {
    match command {
        AuditCommands::Export {
            workflow,
            out,
            config,
            key,
        } => {
            let workflow = types::WorkflowId(
                uuid::Uuid::parse_str(workflow.trim())
                    .map_err(|_| anyhow::anyhow!("--workflow must be a workflow id (UUID)"))?,
            );
            let config_path = resolve_config_path(config);
            let config = config::AppConfig::load(&config_path)
                .with_context(|| format!("failed to load config from {}", config_path.display()))?;
            let key_path = match key {
                Some(path) => path,
                None => audit_bundle::default_key_path()?,
            };
            let key = audit_bundle::load_or_create_key(&key_path)?;
            let out =
                out.unwrap_or_else(|| PathBuf::from(format!("bobby-audit-{}.tar", workflow.0)));
            let summary = audit_bundle::export(
                &audit_bundle::BundleSources::from_config(&config),
                &workflow,
                &key,
                &out,
            )?;
            println!("{}", summary.path.display());
            eprintln!(
                "{} files ({} journal lines), signed by {}",
                summary.files, summary.journal_lines, summary.public_key
            );
            if !summary.missing_artifacts.is_empty() {
                eprintln!(
                    "artifacts no longer on disk: {}",
                    summary.missing_artifacts.join(", ")
                );
            }
        }
        AuditCommands::Verify { bundle, public_key } => {
            let summary = audit_bundle::verify(&bundle, public_key.as_deref())?;
            println!(
                "verified: workflow {}, {} files, signed by {} ({})",
                summary.workflow_id,
                summary.files,
                summary.public_key,
                if summary.pinned {
                    "pinned"
                } else {
                    "not pinned; pass --public-key to require a signer"
                }
            );
            if !summary.missing_artifacts.is_empty() {
                println!(
                    "artifacts missing at export: {}",
                    summary.missing_artifacts.join(", ")
                );
            }
        }
        AuditCommands::Replay {
            bundle,
            out,
            public_key,
        } => {
            let verified = audit_bundle::open_verified(&bundle, public_key.as_deref())?;
            let html = audit_replay::render(&verified)?;
            let out = out.unwrap_or_else(|| bundle.with_extension("html"));
            std::fs::write(&out, html).with_context(|| format!("write {}", out.display()))?;
            println!("{}", out.display());
        }
        AuditCommands::Key { key } => {
            let key_path = match key {
                Some(path) => path,
                None => audit_bundle::default_key_path()?,
            };
            let key = audit_bundle::load_or_create_key(&key_path)?;
            println!("{}", audit_bundle::public_key_hex(&key));
        }
    }
    Ok(())
}

async fn run_context(command: ContextCommands, config_path: Option<PathBuf>) -> Result<()> {
    let config = config::AppConfig::load(&resolve_config_path(config_path))?;
    let limits = config.context.limits;
    match command {
        ContextCommands::List { profile, dir } => {
            let dir = match dir.or_else(|| config.context.dir.clone()) {
                Some(dir) => dir,
                None => default_context_dir()?,
            };
            let (store, report) =
                context_store::ContextStore::open_with_limits(&dir, &profile, limits)
                    .await
                    .map_err(|error| match error {
                        context_store::ContextStoreError::AlreadyLocked => anyhow::anyhow!(
                            "context store is held by a running bobby process; stop it first"
                        ),
                        context_store::ContextStoreError::LockUnusable(reason) => {
                            anyhow::anyhow!("context store lockfile is unusable: {reason}")
                        }
                        other => anyhow::anyhow!("{other}"),
                    })?;
            for skipped in &report.skipped {
                eprintln!(
                    "skipped unreadable site file {} ({})",
                    skipped.file.display(),
                    skipped.reason
                );
            }
            if report.skipped_total > report.skipped.len() {
                eprintln!(
                    "{} additional site files skipped",
                    report.skipped_total - report.skipped.len()
                );
            }
            let sites = store.list_sites().await;
            if sites.is_empty() {
                println!("no remembered sites for profile {profile}");
            } else {
                for site in sites {
                    let challenges = store
                        .site(&site)
                        .await
                        .map(|context| context.challenges)
                        .unwrap_or_default();
                    if challenges.is_empty() {
                        println!("{site}");
                    } else {
                        let summary = challenges
                            .iter()
                            .map(|(kind, stats)| {
                                format!(
                                    "{kind}({}/{} solved)",
                                    stats.success_count,
                                    stats.success_count + stats.failure_count
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        println!("{site}  challenges: {summary}");
                    }
                }
            }
        }
        ContextCommands::Forget { site, profile, dir } => {
            let dir = match dir.or_else(|| config.context.dir.clone()) {
                Some(dir) => dir,
                None => default_context_dir()?,
            };
            let (store, _) = context_store::ContextStore::open_with_limits(&dir, &profile, limits)
                .await
                .map_err(|error| match error {
                    context_store::ContextStoreError::AlreadyLocked => anyhow::anyhow!(
                        "context store is held by a running bobby process; stop it first"
                    ),
                    context_store::ContextStoreError::LockUnusable(reason) => {
                        anyhow::anyhow!("context store lockfile is unusable: {reason}")
                    }
                    other => anyhow::anyhow!("{other}"),
                })?;
            store.forget(&site).await?;
            drop(store);
            let (reopened, _) =
                context_store::ContextStore::open_with_limits(&dir, &profile, limits).await?;
            anyhow::ensure!(
                reopened.site(&site).await.is_none(),
                "forget of {site} did not take"
            );
            println!("forgot {site}");
        }
    }
    Ok(())
}

fn run_jobs(command: JobsCommand) -> Result<()> {
    match command {
        JobsCommand::Submit {
            common,
            name,
            payload,
            payload_file,
            priority,
            max_retries,
            timeout_ms,
            idempotency_key,
        } => {
            let (base_url, bearer) = prepare_jobs_client(&common)?;
            let payload = jobs_client::resolve_submit_payload(&payload, payload_file.as_deref())?;
            jobs_client::submit_job(
                &base_url,
                bearer,
                jobs_client::SubmitJobOptions {
                    name: &name,
                    payload,
                    priority,
                    max_retries,
                    timeout_ms,
                    idempotency_key,
                },
            )?;
        }
        JobsCommand::Status { common, job_id } => {
            let (base_url, bearer) = prepare_jobs_client(&common)?;
            jobs_client::job_status(&base_url, bearer, &job_id)?;
        }
        JobsCommand::Cancel { common, job_id } => {
            let (base_url, bearer) = prepare_jobs_client(&common)?;
            jobs_client::cancel_job(&base_url, bearer, &job_id)?;
        }
    }
    Ok(())
}

fn run_openshell(command: OpenshellCommand) -> Result<()> {
    match command {
        OpenshellCommand::Install {
            path,
            mcp_host,
            mcp_port,
            agent,
            agent_binary,
        } => {
            let root = match path {
                Some(path) => path,
                None => std::env::current_dir()?,
            };
            let options = openshell::PackOptions {
                mcp_host,
                mcp_port,
                agent,
                agent_binary,
            };
            let pack = openshell::install_pack(&root, &options)?;
            println!("ok: wrote OpenShell pack at {}", pack.dir.display());
            println!("  policy  {}", pack.policy.display());
            println!("  network {}", pack.policy_network.display());
            println!("  mcp     {}", pack.mcp.display());
            println!("  readme  {}", pack.readme.display());
            println!("  skill   {}", pack.skill.display());
            println!("next: `bobby serve`, then `bobby openshell provision --sandbox <id>`");
        }
        OpenshellCommand::Provision {
            common,
            sandbox,
            ttl_hours,
            mcp_host,
            mcp_port,
            capabilities_preset,
        }
        | OpenshellCommand::Rotate {
            common,
            sandbox,
            ttl_hours,
            mcp_host,
            mcp_port,
            capabilities_preset,
        } => {
            let config_path = resolve_config_path(common.config);
            let config = AppConfig::load(&config_path)
                .with_context(|| format!("failed to load config from {}", config_path.display()))?;
            let bootstrap_path = resolve_bootstrap_path(common.bootstrap_env)?;
            let pack = openshell::PackOptions {
                mcp_host,
                mcp_port,
                ..openshell::PackOptions::default()
            };
            let result = openshell::provision_sandbox(
                &sandbox,
                common.base_url,
                &config,
                &bootstrap_path,
                common.token,
                ttl_hours,
                &pack,
                capabilities_preset,
            )?;
            if result.replaced_prior {
                println!(
                    "ok: replaced prior principal for sandbox `{}`",
                    result.sandbox
                );
            }
            println!(
                "ok: provisioned sandbox `{}` principal {} expires {}",
                result.sandbox, result.principal_id, result.expires_at
            );
            println!(
                "injection env (0600, do not commit): {}",
                result.env_path.display()
            );
            println!(
                "inject AUTOMATION_RUNTIME_TOKEN from that file into the OpenShell sandbox; MCP URL {}",
                result.mcp_url
            );
        }
        OpenshellCommand::List => {
            let list = openshell::list_sandboxes()?;
            if list.is_empty() {
                println!("no local OpenShell sandboxes");
            } else {
                for status in list {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        status.sandbox,
                        status.principal_id,
                        status.capabilities_preset,
                        status.expires_at,
                        status.mcp_url
                    );
                }
            }
        }
        OpenshellCommand::Status { sandbox } => {
            let status = openshell::read_sandbox_status(&sandbox)?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        OpenshellCommand::Revoke { common, sandbox } => {
            let config_path = resolve_config_path(common.config);
            let config = AppConfig::load(&config_path)
                .with_context(|| format!("failed to load config from {}", config_path.display()))?;
            let bootstrap_path = resolve_bootstrap_path(common.bootstrap_env)?;
            let meta = openshell::revoke_sandbox(
                &sandbox,
                common.base_url,
                &config,
                &bootstrap_path,
                common.token,
            )?;
            println!(
                "ok: revoked sandbox `{sandbox}` (cleared {})",
                meta.display()
            );
        }
    }
    Ok(())
}

fn prepare_jobs_client(common: &JobsCommonArgs) -> Result<(String, String)> {
    let config = jobs_client::load_config_for_jobs(common.config.clone())?;
    let bootstrap_path = resolve_bootstrap_path(common.bootstrap_env.clone())?;
    let bearer = jobs_client::resolve_jobs_auth(common.token.clone(), &bootstrap_path)?;
    let base_url = jobs_client::resolve_jobs_base_url(common.base_url.clone(), &config);
    Ok((base_url, bearer))
}

/// `--config`, then `BOBBY_BROWSER_CONFIG`, then the scope's own
/// `config.toml`. The working directory never picks the config: agents
/// started anywhere must reach the same runtime.
pub(crate) fn resolve_config_path(cli: Option<PathBuf>) -> PathBuf {
    cli.or_else(|| std::env::var_os("BOBBY_BROWSER_CONFIG").map(PathBuf::from))
        .or_else(runtime_scopes::default_config_path)
        .unwrap_or_else(|| PathBuf::from("config.toml"))
}

pub(crate) fn resolve_bootstrap_path(cli: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = cli {
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("BOBBY_BROWSER_BOOTSTRAP_ENV") {
        return Ok(PathBuf::from(path));
    }
    bootstrap_local::default_bootstrap_path()
}

/// Print the enrolled bootstrap bearer.
///
/// `bobby init` prints the plaintext once, at creation. Every client snippet
/// then asks for `AUTOMATION_RUNTIME_TOKEN` with no supported way to read it
/// back, so the answer was "open the dotenv and copy the field yourself".
fn run_engine(engine: Option<EngineChoice>) -> Result<()> {
    if let Some(engine) = engine {
        let env = std::env::var(SELECTION_ENV).ok();
        set_default_engine(env.as_deref(), &default_selection_path()?, engine.into())?;
        println!("A running runtime keeps its default until `bobby runtime restart`.");
    }
    let (selection, source) = resolve_browser_selection()?;
    let default = match preferred_engine(&selection.preference) {
        Some(config::BrowserEngineConfig::Firefox) => "firefox",
        Some(config::BrowserEngineConfig::Chromium) => "chromium",
        Some(config::BrowserEngineConfig::WebKit) => "webkit",
        None => "none",
    };
    let source = match source {
        SelectionSource::Environment => SELECTION_ENV.to_owned(),
        SelectionSource::Persisted(path) => path.display().to_string(),
        SelectionSource::Default => "built-in default".to_owned(),
    };
    println!("default engine: {default} ({source})");
    println!(
        "per session (executionPolicy.engine): chromium{}",
        if selection.firefox.is_empty() {
            ""
        } else {
            ", firefox"
        }
    );
    Ok(())
}

fn run_token(bootstrap_env: Option<PathBuf>, stdout: bool) -> Result<()> {
    let path = resolve_bootstrap_path(bootstrap_env)?;
    let bearer = bootstrap_local::load_bootstrap_bearer(&path).with_context(|| {
        format!(
            "no bootstrap credential at {}; run `bobby init` first",
            path.display()
        )
    })?;
    // A redirected stdout is a log, a file, or another process's buffer. Writing
    // a live bearer there by accident is the one failure this command must not
    // make easy, so it takes --stdout to say that was the intent.
    if !stdout && !std::io::stdout().is_terminal() {
        anyhow::bail!(
            "refusing to write the bearer to a non-terminal stdout; pass --stdout if that is intended"
        );
    }
    println!("{bearer}");
    Ok(())
}

async fn run_firefox_profile_enroll(
    descriptor: PathBuf,
    bind: SocketAddr,
    bidi_url: String,
    profile_dir: PathBuf,
    timeout_secs: u64,
) -> Result<()> {
    if timeout_secs == 0 {
        anyhow::bail!("--timeout-secs must be positive");
    }
    let enrollment = start_firefox_profile_enrollment(
        FirefoxProfileEnrollmentConfig {
            companion_bind: bind,
            descriptor_path: descriptor.clone(),
            timeout: Duration::from_secs(timeout_secs),
            pairing_code_ttl: Duration::from_secs(300),
            attachment_ttl: Duration::from_secs(300),
        },
        Arc::new(|_| {}),
    )
    .await
    .map_err(|error| anyhow::anyhow!("{}", error.message))?;
    let enrolled = enrollment
        .wait()
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message))?;
    let selection = build_enrolled_browser_selection(
        enrolled.profile_id(),
        &bidi_url,
        &profile_dir,
        bind,
        &descriptor,
    );
    println!("{}", serde_json::to_string(&selection)?);
    let persist = default_selection_path()
        .and_then(|path| persist_browser_selection(&path, &selection).map(|()| path));
    match persist {
        Ok(path) => eprintln!(
            "Enrollment paired and persisted to {}. `bobby serve`, the MCP gateway, and \
             `bobby doctor` now resolve this selection with no environment wiring; \
             {SELECTION_ENV} remains an override.",
            path.display()
        ),
        Err(error) => eprintln!(
            "Enrollment paired but could not persist the selection ({error:#}). \
             Export the line above as {SELECTION_ENV}."
        ),
    }
    Ok(())
}

fn run_init(
    force: bool,
    ttl_days: u32,
    preset: bootstrap_local::BootstrapPreset,
    path: Option<PathBuf>,
    emit: Option<onboarding::EmitFormat>,
) -> Result<()> {
    let path = match path {
        Some(path) => path,
        None => bootstrap_local::default_bootstrap_path()?,
    };
    let material = bootstrap_local::generate_bootstrap_for_preset(
        jiff::SignedDuration::from_hours(
            (i64::from(ttl_days))
                .checked_mul(24)
                .expect("duration overflow"),
        ),
        preset,
    )?;
    bootstrap_local::write_bootstrap_env(&path, &material, force)?;
    println!("{}", material.bearer());
    eprintln!("Wrote bootstrap env to {}", path.display());
    eprintln!(
        "Preset: {} ({})",
        preset.as_str(),
        preset.capability_preset().summary()
    );
    eprintln!("Map this bearer to AUTOMATION_RUNTIME_TOKEN / Authorization bearer for the SDK.");
    eprintln!(
        "Passing --force regenerates and invalidates the previous bearer for new enrollment."
    );
    if let Some(format) = emit {
        println!("{}", onboarding::emit_mcp_config(format));
        eprintln!(
            "Source {} into the agent host's environment so the ${{...}} placeholders resolve.",
            path.display()
        );
    }
    Ok(())
}

fn install_configured_native_host(
    wrapper: PathBuf,
    manifest: PathBuf,
    cli: PathBuf,
    descriptor: PathBuf,
) -> Result<()> {
    install_native_host(NativeHostInstallConfig {
        wrapper_path: wrapper,
        manifest_path: manifest,
        cli_path: cli,
        descriptor_path: descriptor,
    })?;
    Ok(())
}

pub fn install_native_host(config: NativeHostInstallConfig) -> Result<()> {
    for path in [
        &config.wrapper_path,
        &config.manifest_path,
        &config.cli_path,
        &config.descriptor_path,
    ] {
        if !path.is_absolute() {
            anyhow::bail!("native-host installation paths must be absolute");
        }
    }
    let _install_lock = NativeHostInstallLock::acquire(&config.manifest_path)?;
    let wrapper = format!(
        "#!/bin/sh\nexec {} firefox-native-host --descriptor {}\n",
        shell_quote(&config.cli_path),
        shell_quote(&config.descriptor_path),
    );
    let host_name = config
        .manifest_path
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| valid_native_host_name(name))
        .unwrap_or("com.bobby_browser.companion");
    let manifest = native_host_manifest_bytes_named(&config.wrapper_path, host_name)?;
    // Refuse operator-owned destinations before writing either file.
    preflight_install_destination(
        &config.wrapper_path,
        wrapper.as_bytes(),
        0o700,
        NativeHostFileKind::Wrapper,
    )?;
    preflight_install_destination(
        &config.manifest_path,
        &manifest,
        0o600,
        NativeHostFileKind::Manifest,
    )?;
    let wrapper_install = install_exact_file(
        &config.wrapper_path,
        wrapper.as_bytes(),
        0o700,
        NativeHostFileKind::Wrapper,
    )?;
    if let Err(error) = install_exact_file(
        &config.manifest_path,
        &manifest,
        0o600,
        NativeHostFileKind::Manifest,
    ) {
        if let Err(rollback_error) = wrapper_install.rollback(&config.wrapper_path) {
            return Err(anyhow::Error::new(error).context(format!(
                "native-host manifest installation failed and wrapper rollback also failed: {rollback_error}"
            )));
        }
        return Err(error.into());
    }
    Ok(())
}

fn valid_native_host_name(name: &str) -> bool {
    name == "com.bobby_browser.companion"
        || name
            .strip_prefix("com.bobby_browser.companion.scope_")
            .is_some_and(|suffix| {
                suffix.len() == 16
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
}

fn native_host_manifest_bytes_named(wrapper_path: &Path, host_name: &str) -> Result<Vec<u8>> {
    // Insert alphabetically so reinstalls stay byte-stable across serde versions.
    let mut map = serde_json::Map::new();
    map.insert(
        "allowed_extensions".to_owned(),
        serde_json::json!(["firefox-companion@bobby-browser.local"]),
    );
    map.insert(
        "description".to_owned(),
        serde_json::json!("Bobby Browser Firefox companion native host"),
    );
    map.insert("name".to_owned(), serde_json::json!(host_name));
    map.insert(
        "path".to_owned(),
        serde_json::Value::String(wrapper_path.display().to_string()),
    );
    map.insert("type".to_owned(), serde_json::json!("stdio"));
    Ok(serde_json::to_vec_pretty(&serde_json::Value::Object(map))?)
}

#[derive(Clone, Copy)]
enum NativeHostFileKind {
    Wrapper,
    Manifest,
}

impl NativeHostFileKind {
    fn is_managed(self, contents: &[u8]) -> bool {
        match self {
            Self::Wrapper => is_bobby_managed_wrapper(contents),
            Self::Manifest => is_bobby_managed_manifest(contents),
        }
    }
}

fn is_bobby_managed_wrapper(contents: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(contents) else {
        return false;
    };
    let Some(command) = text
        .strip_prefix("#!/bin/sh\nexec ")
        .and_then(|text| text.strip_suffix('\n'))
    else {
        return false;
    };
    if command.contains('\n') {
        return false;
    }
    let Some(rest) = consume_shell_quoted(command) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(" firefox-native-host --descriptor ") else {
        return false;
    };
    consume_shell_quoted(rest).is_some_and(str::is_empty)
}

/// Consume exactly the single-quoted form emitted by [`shell_quote`],
/// including its close-escape-reopen form for an embedded apostrophe.
fn consume_shell_quoted(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len() {
        if bytes[index] != b'\'' {
            index += 1;
            continue;
        }
        if bytes.get(index..index + 4) == Some(b"'\\''") {
            index += 4;
            continue;
        }
        return Some(&input[index + 1..]);
    }
    None
}

fn is_bobby_managed_manifest(contents: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(contents) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    object
        .get("name")
        .and_then(|value| value.as_str())
        .is_some_and(valid_native_host_name)
        && object.get("type").and_then(|value| value.as_str()) == Some("stdio")
        && object
            .get("allowed_extensions")
            .and_then(|value| value.as_array())
            .is_some_and(|extensions| {
                extensions.iter().any(|extension| {
                    extension.as_str() == Some("firefox-companion@bobby-browser.local")
                })
            })
}

struct NativeHostInstallLock {
    _file: std::fs::File,
}

impl NativeHostInstallLock {
    fn acquire(manifest_path: &Path) -> std::io::Result<Self> {
        let lock_path = manifest_path.with_extension("install.lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&lock_path) {
            if !metadata.file_type().is_file() {
                return Err(unsafe_install_lock());
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let file = options.open(&lock_path)?;
        verify_install_lock_identity(&lock_path, &file)?;
        file.lock()?;
        verify_install_lock_identity(&lock_path, &file)?;
        Ok(Self { _file: file })
    }
}

fn unsafe_install_lock() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "native-host installer lock path is unsafe",
    )
}

fn verify_install_lock_identity(path: &Path, file: &std::fs::File) -> std::io::Result<()> {
    let path_metadata = std::fs::symlink_metadata(path)?;
    let file_metadata = file.metadata()?;
    if !path_metadata.file_type().is_file() || !file_metadata.file_type().is_file() {
        return Err(unsafe_install_lock());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if path_metadata.dev() != file_metadata.dev()
            || path_metadata.ino() != file_metadata.ino()
            || file_metadata.permissions().mode() & 0o777 != 0o600
        {
            return Err(unsafe_install_lock());
        }
    }
    Ok(())
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn destination_already_exists() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "native-host installation destination already exists",
    )
}

fn preflight_install_destination(
    path: &Path,
    contents: &[u8],
    mode: u32,
    kind: NativeHostFileKind,
) -> std::io::Result<()> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => match verify_exact_file(path, contents, mode) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing = std::fs::read(path)?;
                if kind.is_managed(&existing) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        },
    }
}

fn verify_exact_file(path: &Path, contents: &[u8], mode: u32) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let mode_matches = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777 == mode
    };
    #[cfg(not(unix))]
    let mode_matches = {
        let _ = mode;
        true
    };
    if metadata.file_type().is_file() && std::fs::read(path)? == contents && mode_matches {
        Ok(())
    } else {
        Err(destination_already_exists())
    }
}

enum InstallFileOutcome {
    Unchanged,
    Created(CreatedInstallFile),
    Replaced { previous: Vec<u8>, mode: u32 },
}

impl InstallFileOutcome {
    fn rollback(self, path: &Path) -> std::io::Result<()> {
        match self {
            Self::Unchanged => Ok(()),
            Self::Created(created) => created.rollback(path),
            Self::Replaced { previous, mode } => write_exact_file_atomic(path, &previous, mode),
        }
    }
}

struct CreatedInstallFile {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl CreatedInstallFile {
    fn from_metadata(metadata: std::fs::Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Ok(Self {})
        }
    }

    fn rollback(self, path: &Path) -> std::io::Result<()> {
        self.rollback_ref(path)
    }

    fn rollback_ref(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            if metadata.dev() == self.device && metadata.ino() == self.inode {
                std::fs::remove_file(path)?;
            }
            Ok(())
        }
        #[cfg(not(unix))]
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn write_exact_file_atomic(path: &Path, contents: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pending = path.with_extension(format!("pending-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = options.open(&pending)?;
        file.write_all(contents)?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Creation honors umask. Restore the intended access bits on the
            // open file before publishing it, including on wrapper rollback.
            file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&pending, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&pending);
    }
    result
}

fn install_exact_file(
    path: &Path,
    contents: &[u8],
    mode: u32,
    kind: NativeHostFileKind,
) -> std::io::Result<InstallFileOutcome> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.symlink_metadata().is_ok() {
        if verify_exact_file(path, contents, mode).is_ok() {
            return Ok(InstallFileOutcome::Unchanged);
        }
        let previous = std::fs::read(path)?;
        let previous_mode = installed_file_mode(path, mode)?;
        if !kind.is_managed(&previous) {
            return Err(destination_already_exists());
        }
        write_exact_file_atomic(path, contents, mode)?;
        return Ok(InstallFileOutcome::Replaced {
            previous,
            mode: previous_mode,
        });
    }
    let pending = path.with_extension(format!("pending-{}", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let result = (|| {
        use std::io::Write;
        let mut file = options.open(&pending)?;
        file.write_all(contents)?;
        file.flush()?;
        file.sync_all()?;
        let created = CreatedInstallFile::from_metadata(file.metadata()?)?;
        match std::fs::hard_link(&pending, path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if verify_exact_file(path, contents, mode).is_ok() {
                    std::fs::remove_file(&pending)?;
                    return Ok(InstallFileOutcome::Unchanged);
                }
                let previous = std::fs::read(path)?;
                let previous_mode = installed_file_mode(path, mode)?;
                if !kind.is_managed(&previous) {
                    return Err(destination_already_exists());
                }
                std::fs::rename(&pending, path)?;
                return Ok(InstallFileOutcome::Replaced {
                    previous,
                    mode: previous_mode,
                });
            }
            Err(error) => return Err(error),
        }
        if let Err(error) = std::fs::remove_file(&pending) {
            if let Err(rollback_error) = created.rollback(path) {
                return Err(std::io::Error::new(
                    rollback_error.kind(),
                    format!(
                        "failed to remove pending native-host file ({error}); rollback also failed: {rollback_error}"
                    ),
                ));
            }
            return Err(error);
        }
        Ok(InstallFileOutcome::Created(created))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(pending);
    }
    result
}

fn installed_file_mode(path: &Path, _fallback: u32) -> std::io::Result<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(std::fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(_fallback)
    }
}

/// The Firefox native host's lifecycle log, written beside its descriptor.
pub const FIREFOX_NATIVE_HOST_LOG: &str = "firefox-native-host.log";

async fn run_configured_native_host(descriptor_path: PathBuf) -> Result<()> {
    let _telemetry = observability::init(&Default::default())?;
    if !descriptor_path.is_absolute() {
        anyhow::bail!("firefox native-host descriptor path must be absolute");
    }
    // Beside the descriptor, mode 0600: lets a respawned host reconnect after
    // the descriptor was unpublished. Rotated on every pairing, deleted when
    // refused or when the endpoint owner changes.
    let credential_path = descriptor_path.with_file_name("firefox-native-host-credential.json");
    let config = match std::fs::read(&descriptor_path) {
        Ok(bytes) => {
            let descriptor: NativeHostDescriptor = serde_json::from_slice(&bytes)?;
            Some(follow_native_host_descriptor(
                NativeHostConfig::new(descriptor.endpoint, descriptor.pairing_code)
                    .with_ownership_id(descriptor.ownership_id)
                    .with_credential_store(credential_path),
                descriptor_path.clone(),
            )?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            NativeHostConfig::from_credential_store(credential_path)
                .map(|config| follow_native_host_descriptor(config, descriptor_path.clone()))
                .transpose()?
        }
        Err(error) => return Err(error.into()),
    };
    let config_dir = descriptor_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("firefox native-host descriptor path has no parent"))?
        .to_path_buf();
    let log = LifecycleLog::open(&config_dir.join(FIREFOX_NATIVE_HOST_LOG));
    log.record(
        "start",
        &format!(
            "bobby {} {}",
            env!("CARGO_PKG_VERSION"),
            if config.is_some() {
                "paired"
            } else {
                "enrolling"
            }
        ),
    );
    let enroll = NativeHostFirefoxEnroll::new(config_dir, Duration::from_secs(120));
    let result = run_native_host_logged(
        tokio::io::stdin(),
        tokio::io::stdout(),
        config,
        Some(enroll),
        &log,
    )
    .await;
    log.record("exit", if result.is_ok() { "code 0" } else { "code 1" });
    result?;
    Ok(())
}

/// Follow OS file-change events so port reassignment moves existing relays.
fn follow_native_host_descriptor(
    config: NativeHostConfig,
    path: PathBuf,
) -> Result<NativeHostConfig> {
    use notify::Watcher;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("descriptor has no parent"))?
        .canonicalize()?;
    let watched_path = parent.join(
        path.file_name()
            .ok_or_else(|| anyhow::anyhow!("descriptor has no filename"))?,
    );
    let (changed, changes) = tokio::sync::watch::channel(0_u64);
    let changed = std::sync::Arc::new(changed);
    let notified = std::sync::Arc::clone(&changed);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|event| descriptor_event_requires_refresh(&event, &watched_path)) {
            notified.send_modify(|version| *version = version.wrapping_add(1));
        }
    })?;
    watcher.watch(&parent, notify::RecursiveMode::NonRecursive)?;
    recheck_descriptor(path.clone(), changed, DESCRIPTOR_RECHECK);
    let watcher = std::sync::Mutex::new(watcher);
    Ok(config.with_config_refresh(changes, move || {
        let _keep_watcher_alive = &watcher;
        let bytes = std::fs::read(&path).ok()?;
        let descriptor: NativeHostDescriptor = serde_json::from_slice(&bytes).ok()?;
        Some(
            NativeHostConfig::new(descriptor.endpoint, descriptor.pairing_code)
                .with_ownership_id(descriptor.ownership_id),
        )
    }))
}

/// How often the descriptor is compared while the file watcher stays silent.
const DESCRIPTOR_RECHECK: Duration = Duration::from_secs(1);

/// File events can be dropped under load, so a descriptor change the watcher
/// missed is still reported within `interval`. Ends when no receiver is left.
fn recheck_descriptor(
    path: PathBuf,
    changed: std::sync::Arc<tokio::sync::watch::Sender<u64>>,
    interval: Duration,
) {
    let identity = |path: &Path| {
        let file = std::fs::File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        let handle = same_file::Handle::from_file(file).ok()?;
        Some((handle, metadata.modified().ok()?, metadata.len()))
    };
    let mut seen = identity(&path);
    std::thread::spawn(move || {
        while !changed.is_closed() {
            std::thread::sleep(interval);
            let current = identity(&path);
            if current != seen {
                seen = current;
                changed.send_modify(|version| *version = version.wrapping_add(1));
            }
        }
    });
}

fn descriptor_event_requires_refresh(event: &notify::Event, path: &Path) -> bool {
    // Linux inotify reports opens and reads. Reloading the descriptor generates
    // these events itself and can otherwise cancel every WebSocket handshake.
    let changed = !event.kind.is_access()
        || matches!(
            event.kind,
            notify::EventKind::Access(notify::event::AccessKind::Close(
                notify::event::AccessMode::Write
            ))
        );
    changed && event.paths.iter().any(|event_path| event_path == path)
}

struct NativeHostFirefoxEnroll {
    defaults_path: PathBuf,
    timeout: Duration,
    state: Mutex<NativeHostFirefoxEnrollState>,
}

#[derive(Default)]
struct NativeHostFirefoxEnrollState {
    enrollment: Option<FirefoxProfileEnrollment>,
    /// True when enroll reused a reachable serve descriptor (no temp bind).
    used_live_descriptor: bool,
    bidi_url: Option<String>,
    defaults: Option<FirefoxEnrollDefaults>,
}

impl NativeHostFirefoxEnroll {
    fn new(config_dir: PathBuf, timeout: Duration) -> Self {
        Self {
            defaults_path: enroll_defaults_path(&config_dir),
            timeout,
            state: Mutex::new(NativeHostFirefoxEnrollState::default()),
        }
    }
}

/// Prefer a serve-published descriptor when its endpoint is already accepting.
fn load_usable_live_descriptor(path: &Path) -> Option<NativeHostConfig> {
    let bytes = std::fs::read(path).ok()?;
    let descriptor: NativeHostDescriptor = serde_json::from_slice(&bytes).ok()?;
    if descriptor.pairing_code.is_empty() || descriptor.pairing_code.len() > 512 {
        return None;
    }
    let url = Url::parse(&descriptor.endpoint).ok()?;
    if url.scheme() != "ws" {
        return None;
    }
    let host = url.host_str()?;
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false);
    if !loopback {
        return None;
    }
    let port = url.port()?;
    let addr = if host.eq_ignore_ascii_case("localhost") {
        SocketAddr::from(([127, 0, 0, 1], port))
    } else {
        SocketAddr::new(host.parse().ok()?, port)
    };
    if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
        return None;
    }
    follow_native_host_descriptor(
        NativeHostConfig::new(descriptor.endpoint, descriptor.pairing_code)
            .with_ownership_id(descriptor.ownership_id),
        path.to_path_buf(),
    )
    .ok()
}

impl NativeHostEnroll for NativeHostFirefoxEnroll {
    #[allow(clippy::manual_async_fn)]
    fn enroll_and_wait_for_pair(
        &self,
        _pair: NativeConnectRequest,
    ) -> impl Future<Output = Result<NativeHostConfig, EnrollHostError>> + Send {
        async move {
            let defaults = read_enroll_defaults(&self.defaults_path)
                .map_err(|_| EnrollHostError::DefaultsMissing)?;
            let bidi_url = read_bidi_url_from_profile_dir(&defaults.profile_dir)
                .map_err(|_| EnrollHostError::BidiMissing)?;

            // Day-2 Re-pair: serve already holds the bind and published a descriptor.
            // Reachability probe is blocking TCP — keep it off the async runtime.
            let descriptor_path = defaults.descriptor_path.clone();
            let live =
                tokio::task::spawn_blocking(move || load_usable_live_descriptor(&descriptor_path))
                    .await
                    .ok()
                    .flatten();
            if let Some(config) = live {
                let mut state = self.state.lock().await;
                state.enrollment = None;
                state.used_live_descriptor = true;
                state.bidi_url = Some(bidi_url.to_string());
                state.defaults = Some(defaults);
                return Ok(config);
            }

            // First-time enroll: bootstrap a temporary companion on the defaults bind.
            let enrollment = match start_firefox_profile_enrollment(
                FirefoxProfileEnrollmentConfig {
                    companion_bind: defaults.companion_bind,
                    descriptor_path: defaults.descriptor_path.clone(),
                    timeout: self.timeout,
                    pairing_code_ttl: Duration::from_secs(300),
                    attachment_ttl: Duration::from_secs(300),
                },
                Arc::new(|_| {}),
            )
            .await
            {
                Ok(enrollment) => enrollment,
                Err(_) => return Err(EnrollHostError::ListenerUnavailable),
            };
            let descriptor: NativeHostDescriptor = serde_json::from_slice(
                &std::fs::read(&defaults.descriptor_path)
                    .map_err(|_| EnrollHostError::ListenerUnavailable)?,
            )
            .map_err(|_| EnrollHostError::ListenerUnavailable)?;
            let config = follow_native_host_descriptor(
                NativeHostConfig::new(descriptor.endpoint, descriptor.pairing_code)
                    .with_ownership_id(descriptor.ownership_id),
                defaults.descriptor_path.clone(),
            )
            .map_err(|_| EnrollHostError::ListenerUnavailable)?;
            let mut state = self.state.lock().await;
            state.enrollment = Some(enrollment);
            state.used_live_descriptor = false;
            state.bidi_url = Some(bidi_url.to_string());
            state.defaults = Some(defaults);
            Ok(config)
        }
    }

    #[allow(clippy::manual_async_fn)]
    fn complete_enrollment(
        &self,
        pair: &NativeConnectRequest,
    ) -> impl Future<Output = Result<EnrollFinalize, EnrollHostError>> + Send {
        let profile_id = pair.profile_id.clone();
        async move {
            let (enrollment, bidi_url, defaults, used_live) = {
                let mut state = self.state.lock().await;
                (
                    state.enrollment.take(),
                    state
                        .bidi_url
                        .take()
                        .ok_or(EnrollHostError::ListenerUnavailable)?,
                    state
                        .defaults
                        .take()
                        .ok_or(EnrollHostError::DefaultsMissing)?,
                    state.used_live_descriptor,
                )
            };

            if used_live {
                let selection = build_enrolled_browser_selection(
                    &profile_id,
                    &bidi_url,
                    &defaults.profile_dir,
                    defaults.companion_bind,
                    &defaults.descriptor_path,
                );
                let path = self
                    .defaults_path
                    .parent()
                    .ok_or(EnrollHostError::DefaultsMissing)?
                    .join("browser-selection.json");
                persist_browser_selection(&path, &selection)
                    .map_err(|_| EnrollHostError::ListenerUnavailable)?;
                return Ok(EnrollFinalize::KeepRelay);
            }

            let enrollment = enrollment.ok_or(EnrollHostError::ListenerUnavailable)?;
            let enrolled = enrollment.wait().await.map_err(|error| {
                if error.message.to_ascii_lowercase().contains("timed out") {
                    EnrollHostError::Timeout
                } else {
                    EnrollHostError::ListenerUnavailable
                }
            })?;
            if enrolled.profile_id() != &profile_id {
                return Err(EnrollHostError::ListenerUnavailable);
            }
            let selection = build_enrolled_browser_selection(
                enrolled.profile_id(),
                &bidi_url,
                &defaults.profile_dir,
                defaults.companion_bind,
                &defaults.descriptor_path,
            );
            let path = self
                .defaults_path
                .parent()
                .ok_or(EnrollHostError::DefaultsMissing)?
                .join("browser-selection.json");
            persist_browser_selection(&path, &selection)
                .map_err(|_| EnrollHostError::ListenerUnavailable)?;
            // Drop the temporary companion so day-2 `bobby serve` can bind.
            drop(enrolled);
            Ok(EnrollFinalize::ReleaseListener)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::doctor::{
        check_bootstrap_expiry, check_vision_acp, check_vision_provider, check_vision_upstream_key,
        run_doctor, run_doctor_fix, run_doctor_with_profile, vision_auth_discovery_check,
        vision_endpoint_unreachable_detail, DoctorColorMode, DoctorFixOptions, DoctorFixStatus,
        DoctorReport, DoctorStatus, BOOTSTRAP_EXPIRY_WARN_DAYS,
    };
    use super::*;
    use auth_broker::{AuthCapabilities, AuthStrategy};
    use clap::Parser;
    use companion_protocol::{
        BrowserEngine, BrowserIdentity, CompanionCapabilities, PROTOCOL_VERSION,
    };
    use config::VisionConfig;
    use config::VisionProviderConfig;
    use std::collections::BTreeMap;
    use types::{CompanionId, ProfileId};

    fn sample_native_connect_request() -> NativeConnectRequest {
        NativeConnectRequest {
            protocol_version: PROTOCOL_VERSION,
            companion_id: CompanionId::new(),
            profile_id: ProfileId::new(),
            identity: BrowserIdentity {
                engine: BrowserEngine::Firefox,
                browser_name: "Firefox".into(),
                browser_version: "stable".into(),
                os: "macos".into(),
                profile_label: "default-release".into(),
            },
            capabilities: CompanionCapabilities {
                observe: true,
                navigate: true,
                native_input: false,
                tabs: true,
                frames: true,
                native_dialogs: false,
            },
            extension_build_id: None,
        }
    }

    #[test]
    fn doctor_render_plain_preserves_status_text_without_ansi() {
        let mut report = DoctorReport::default();
        report.ok("config", "loaded".to_string());
        report.warn("model", "not loaded".to_string());
        report.fail("health", "unreachable".to_string());

        let mut output = Vec::new();
        report
            .render_to(&mut output, DoctorColorMode::Never)
            .unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "next: bobby doctor --fix\n\n[ok] config: loaded\n[warn] model: not loaded\n[fail] health: unreachable · fix: bobby doctor --fix\ndoctor: 1 failure(s), 1 warning(s)\n"
        );
    }

    #[test]
    fn doctor_render_color_distinguishes_each_severity() {
        let mut report = DoctorReport::default();
        report.ok("config", "loaded".to_string());
        report.warn("model", "not loaded".to_string());
        report.fail("health", "unreachable".to_string());

        let mut output = Vec::new();
        report
            .render_to(&mut output, DoctorColorMode::Always)
            .unwrap();
        let output = String::from_utf8(output).unwrap();

        assert!(output.contains("[\u{1b}[32mok\u{1b}[0m] config: loaded"));
        assert!(output.contains("[\u{1b}[33mwarn\u{1b}[0m] model: not loaded"));
        assert!(output
            .contains("[\u{1b}[31mfail\u{1b}[0m] health: unreachable · fix: bobby doctor --fix"));
    }

    #[test]
    fn doctor_render_color_keeps_zero_summary_counts_green() {
        let mut report = DoctorReport::default();
        report.ok("config", "loaded".to_string());
        let mut output = Vec::new();

        report
            .render_to(&mut output, DoctorColorMode::Always)
            .unwrap();
        let output = String::from_utf8(output).unwrap();

        assert!(output.contains("\u{1b}[32m0 failure(s)\u{1b}[0m"));
        assert!(output.contains("\u{1b}[32m0 warning(s)\u{1b}[0m"));
    }

    #[test]
    fn doctor_cli_parses_fix_and_explicit_model_download() {
        let cli = Cli::try_parse_from(["bobby", "doctor", "--fix", "--download-model"])
            .expect("doctor repair flags should parse together");

        match cli.command {
            Some(CliCommand::Doctor {
                fix,
                download_model,
                ..
            }) => {
                assert!(fix);
                assert!(download_model);
            }
            _ => panic!("expected doctor command"),
        }
    }

    #[test]
    fn doctor_cli_rejects_model_download_without_fix() {
        assert!(Cli::try_parse_from(["bobby", "doctor", "--download-model"]).is_err());
    }

    #[test]
    fn doctor_cli_requires_explicit_fix_for_idempotency_downgrade() {
        assert!(
            Cli::try_parse_from(["bobby", "doctor", "--fix", "--downgrade-idempotency"]).is_ok()
        );
        assert!(Cli::try_parse_from(["bobby", "doctor", "--downgrade-idempotency"]).is_err());
    }

    #[test]
    fn doctor_cli_parses_json() {
        let cli = Cli::try_parse_from(["bobby", "doctor", "--json"]).unwrap();
        match cli.command {
            Some(CliCommand::Doctor { json, fix, .. }) => {
                assert!(json);
                assert!(!fix);
            }
            _ => panic!("expected doctor command"),
        }
    }

    #[test]
    fn doctor_cli_parses_deployment_profile() {
        let cli = Cli::try_parse_from(["bobby", "doctor", "--profile", "headless-ci"]).unwrap();
        match cli.command {
            Some(CliCommand::Doctor { profile, .. }) => assert_eq!(
                profile,
                Some(deployment_profiles::DeploymentProfile::HeadlessCi)
            ),
            _ => panic!("expected doctor command"),
        }
    }

    #[test]
    fn doctor_does_not_rewrite_bootstrap_capabilities() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let bootstrap = root.path().join("bootstrap.env");
        let material =
            bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();
        let original = std::fs::read_to_string(&bootstrap).unwrap();
        let stripped = original.replace(",browser:fingerprint", "");
        assert_ne!(stripped, original);
        std::fs::write(&bootstrap, &stripped).unwrap();

        let report = run_doctor(Some(config), Some(bootstrap.clone()), false).unwrap();
        assert_eq!(std::fs::read_to_string(&bootstrap).unwrap(), stripped);
        assert_eq!(
            report.check("bootstrap-capabilities").unwrap().status,
            DoctorStatus::Warn
        );
    }

    #[test]
    fn doctor_does_not_create_missing_storage_dirs() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not-created");
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"[storage]
journal_path = "{0}/journal.jsonl"
checkpoints_dir = "{0}/checkpoints"
authority_path = "{0}/authority.json"
scheduler_journal_path = "{0}/scheduler-jobs.jsonl"

[browser]
artifacts_dir = "{0}/artifacts"
profiles_dir = "{1}/profiles"
headless = true
max_active = 1
upload_roots = []
downloads_dir = "{1}/downloads"
max_artifact_bytes = 1048576
max_screenshot_dimension = 1024
max_js_result_bytes = 65536
max_js_timeout_ms = 5000
"#,
                missing.display(),
                root.path().display(),
            ),
        )
        .unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();
        assert!(!missing.exists());
        assert_eq!(
            report.check("storage-journal-dir").unwrap().status,
            DoctorStatus::Fail
        );
    }

    #[test]
    fn vision_connect_cli_supports_explicit_activation_and_download_consent() {
        let cli = Cli::try_parse_from([
            "bobby",
            "vision",
            "connect",
            "--yes",
            "--provider",
            "mlx",
            "--activate",
            "--download-model",
        ])
        .unwrap();
        match cli.command {
            Some(CliCommand::Vision {
                command: VisionCommands::Connect(args),
            }) => {
                assert!(args.activate);
                assert!(args.download_model);
            }
            _ => panic!("expected vision connect"),
        }
        assert!(Cli::try_parse_from([
            "bobby",
            "vision",
            "connect",
            "--yes",
            "--provider",
            "mlx",
            "--download-model",
        ])
        .is_err());
    }

    #[test]
    fn doctor_fix_normalizes_selected_vision_once_without_changing_model() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[vision]
provider = "mlx"

[vision.providers.mlx]
base_url = "http://127.0.0.1:19101"
model = "mlx-community/example-selected"
"#,
        )
        .unwrap();

        assert!(super::doctor::repair_vision_config(&config_path).unwrap());
        let first = std::fs::read_to_string(&config_path).unwrap();
        assert!(first.contains("mlx-community/example-selected"));
        assert!(first.contains("[nodes.vision]"));

        assert!(!super::doctor::repair_vision_config(&config_path).unwrap());
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), first);
    }

    #[test]
    fn native_host_descriptor_reads_do_not_trigger_refresh() {
        use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind};
        use notify::{Event, EventKind};
        let path = Path::new("descriptor.json");
        for kind in [
            AccessKind::Read,
            AccessKind::Open(AccessMode::Read),
            AccessKind::Open(AccessMode::Any),
            AccessKind::Close(AccessMode::Read),
        ] {
            let event = Event::new(EventKind::Access(kind)).add_path(path.to_path_buf());
            assert!(!descriptor_event_requires_refresh(&event, path), "{kind:?}");
        }
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::File),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
        ] {
            let event = Event::new(kind).add_path(path.to_path_buf());
            assert!(descriptor_event_requires_refresh(&event, path), "{kind:?}");
            assert!(!descriptor_event_requires_refresh(
                &event,
                Path::new("other.json")
            ));
        }
    }

    #[tokio::test]
    async fn native_host_recovers_restarted_owner_on_the_same_port() {
        use companion_core::{CompanionServer, CompanionServerConfig};
        let root = tempfile::tempdir().unwrap();
        let descriptor = root.path().join("descriptor.json");
        let server_config = |bind_addr| CompanionServerConfig {
            bind_addr,
            pairing_code_ttl: Duration::from_secs(60),
            attachment_ttl: Duration::from_secs(60),
        };
        let first = CompanionServer::bind_loopback(server_config("127.0.0.1:0".parse().unwrap()))
            .await
            .unwrap();
        let addr = first.local_addr();
        let code = first.registry().issue_pairing_code().await;
        std::fs::write(
            &descriptor,
            serde_json::to_vec(&NativeHostDescriptor {
                endpoint: format!("ws://{addr}/v1/companion"),
                pairing_code: code.clone(),
                ownership_id: uuid::Uuid::new_v4().to_string(),
            })
            .unwrap(),
        )
        .unwrap();
        let config = follow_native_host_descriptor(
            NativeHostConfig::new(format!("ws://{addr}/v1/companion"), code),
            descriptor.clone(),
        )
        .unwrap();
        let (stream, mut extension) =
            tokio::io::duplex(2 * companion_core::MAX_NATIVE_MESSAGE_BYTES);
        let (reader, writer) = tokio::io::split(stream);
        let host = tokio::spawn(companion_core::run_native_host(reader, writer, config));
        companion_core::write_native_message(
            &mut extension,
            &serde_json::json!({"kind":"pair","input":sample_native_connect_request()}),
        )
        .await
        .unwrap();
        assert_eq!(
            companion_core::read_native_message(&mut extension)
                .await
                .unwrap()
                .unwrap()["kind"],
            "paired"
        );
        first.disconnect_clients();
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(server) = CompanionServer::bind_loopback(server_config(addr)).await {
                    break server;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        std::fs::write(
            &descriptor,
            serde_json::to_vec(&NativeHostDescriptor {
                endpoint: format!("ws://{addr}/v1/companion"),
                pairing_code: second.registry().issue_pairing_code().await,
                ownership_id: uuid::Uuid::new_v4().to_string(),
            })
            .unwrap(),
        )
        .unwrap();
        let message = tokio::time::timeout(
            Duration::from_secs(2),
            companion_core::read_native_message(&mut extension),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(
            message["kind"], "paired",
            "a new owner must recover even when its endpoint is unchanged"
        );
        drop(extension);
        host.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_descriptor_change_is_reported_without_a_file_event() {
        let root = tempfile::tempdir().unwrap();
        let descriptor = root.path().join("descriptor.json");
        let (changed, mut changes) = tokio::sync::watch::channel(0_u64);
        recheck_descriptor(
            descriptor.clone(),
            std::sync::Arc::new(changed),
            Duration::from_millis(20),
        );
        std::fs::write(&descriptor, b"{}").unwrap();
        tokio::time::timeout(Duration::from_secs(5), changes.changed())
            .await
            .expect("the recheck must report the new descriptor")
            .unwrap();
    }

    #[tokio::test]
    async fn a_descriptor_replacement_with_matching_metadata_is_reported_without_a_file_event() {
        let root = tempfile::tempdir().unwrap();
        let descriptor = root.path().join("descriptor.json");
        let pending = root.path().join("pending.json");
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (path, port) in [(&descriptor, 4010), (&pending, 4011)] {
            let file = std::fs::File::create(path).unwrap();
            serde_json::to_writer(
                &file,
                &NativeHostDescriptor {
                    endpoint: format!("ws://127.0.0.1:{port}/v1/companion"),
                    pairing_code: "pairing-code".into(),
                    ownership_id: "owner".into(),
                },
            )
            .unwrap();
            file.set_modified(modified).unwrap();
        }
        let original = std::fs::metadata(&descriptor).unwrap();
        let (changed, mut changes) = tokio::sync::watch::channel(0_u64);
        recheck_descriptor(
            descriptor.clone(),
            std::sync::Arc::new(changed),
            Duration::from_millis(20),
        );

        std::fs::rename(pending, &descriptor).unwrap();
        let replacement = std::fs::metadata(&descriptor).unwrap();
        assert_eq!(original.len(), replacement.len());
        assert_eq!(
            original.modified().unwrap(),
            replacement.modified().unwrap()
        );

        tokio::time::timeout(Duration::from_secs(5), changes.changed())
            .await
            .expect("the recheck must report the replaced descriptor")
            .unwrap();
    }

    #[tokio::test]
    async fn native_host_follows_atomic_descriptor_reassignment() {
        use companion_core::{CompanionServer, CompanionServerConfig};
        let root = tempfile::tempdir().unwrap();
        let descriptor = root.path().join("descriptor.json");
        let first = CompanionServer::bind_loopback(CompanionServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            pairing_code_ttl: Duration::from_secs(60),
            attachment_ttl: Duration::from_secs(60),
        })
        .await
        .unwrap();
        let second = CompanionServer::bind_loopback(CompanionServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            pairing_code_ttl: Duration::from_secs(60),
            attachment_ttl: Duration::from_secs(60),
        })
        .await
        .unwrap();
        let config = follow_native_host_descriptor(
            NativeHostConfig::new(
                format!("ws://{}/v1/companion", first.local_addr()),
                first.registry().issue_pairing_code().await,
            ),
            descriptor.clone(),
        )
        .unwrap();
        let (stream, mut extension) =
            tokio::io::duplex(2 * companion_core::MAX_NATIVE_MESSAGE_BYTES);
        let (reader, writer) = tokio::io::split(stream);
        let host = tokio::spawn(companion_core::run_native_host(reader, writer, config));
        companion_core::write_native_message(
            &mut extension,
            &serde_json::json!({"kind":"pair","input":sample_native_connect_request()}),
        )
        .await
        .unwrap();
        assert_eq!(
            companion_core::read_native_message(&mut extension)
                .await
                .unwrap()
                .unwrap()["kind"],
            "paired"
        );
        let pending = root.path().join("pending.json");
        std::fs::write(
            &pending,
            serde_json::to_vec(&NativeHostDescriptor {
                endpoint: format!("ws://{}/v1/companion", second.local_addr()),
                pairing_code: second.registry().issue_pairing_code().await,
                ownership_id: uuid::Uuid::new_v4().to_string(),
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::hard_link(&pending, &descriptor).unwrap();
        std::fs::remove_file(pending).unwrap();
        let paired = tokio::time::timeout(
            Duration::from_secs(5),
            companion_core::read_native_message(&mut extension),
        )
        .await
        .expect("native relay must follow the published fallback endpoint")
        .unwrap()
        .unwrap();
        assert_eq!(paired["kind"], "paired");
        drop(extension);
        host.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn native_host_enroll_maps_missing_defaults() {
        let root = tempfile::tempdir().unwrap();
        let enroll =
            NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
        let error = enroll
            .enroll_and_wait_for_pair(sample_native_connect_request())
            .await
            .unwrap_err();
        assert_eq!(error, EnrollHostError::DefaultsMissing);
        assert_eq!(error.code(), "defaultsMissing");
    }

    #[tokio::test]
    async fn native_host_enroll_maps_missing_bidi_endpoint() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = root.path().join("firefox-profile");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let defaults = FirefoxEnrollDefaults {
            profile_dir,
            companion_bind: "127.0.0.1:9876".parse().unwrap(),
            descriptor_path: root.path().join("firefox-native-host-descriptor.json"),
        };
        write_enroll_defaults(&enroll_defaults_path(root.path()), &defaults).unwrap();
        let enroll =
            NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
        let error = enroll
            .enroll_and_wait_for_pair(sample_native_connect_request())
            .await
            .unwrap_err();
        assert_eq!(error, EnrollHostError::BidiMissing);
        assert_eq!(error.code(), "bidiMissing");
    }

    fn write_test_bidi_endpoint(profile_dir: &Path) {
        std::fs::create_dir_all(profile_dir).unwrap();
        std::fs::write(
            profile_dir.join("WebDriverBiDiServer.json"),
            br#"{"ws_host":"127.0.0.1","ws_port":9222}"#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn native_host_enroll_uses_live_descriptor_without_temp_bind() {
        use companion_core::{CompanionServer, CompanionServerConfig};

        let root = tempfile::tempdir().unwrap();
        let profile_dir = root.path().join("firefox-profile");
        write_test_bidi_endpoint(&profile_dir);

        let server = CompanionServer::bind_loopback(CompanionServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            pairing_code_ttl: Duration::from_secs(60),
            attachment_ttl: Duration::from_secs(300),
        })
        .await
        .unwrap();
        let bind = server.local_addr();
        let pairing_code = server.registry().issue_pairing_code().await;
        let descriptor_path = root.path().join("firefox-native-host-descriptor.json");
        let descriptor = NativeHostDescriptor {
            endpoint: format!("ws://{bind}/v1/companion"),
            pairing_code: pairing_code.clone(),
            ownership_id: uuid::Uuid::new_v4().to_string(),
        };
        std::fs::write(&descriptor_path, serde_json::to_vec(&descriptor).unwrap()).unwrap();

        let defaults = FirefoxEnrollDefaults {
            profile_dir,
            // Same bind serve holds — bootstrap would AddrInUse if attempted.
            companion_bind: bind,
            descriptor_path,
        };
        write_enroll_defaults(&enroll_defaults_path(root.path()), &defaults).unwrap();

        let enroll =
            NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
        let config = enroll
            .enroll_and_wait_for_pair(sample_native_connect_request())
            .await
            .expect("live descriptor enroll must succeed without temp bind");
        let state = enroll.state.lock().await;
        assert!(state.used_live_descriptor);
        assert!(state.enrollment.is_none());
        drop(state);

        // Config must authenticate against the live listener.
        let request = config
            .pair_request(sample_native_connect_request())
            .expect("pair request from live descriptor");
        let _ = request;
        assert!(pairing_code.len() > 8);
        drop(server);
    }

    #[tokio::test]
    async fn native_host_enroll_reassigns_occupied_port_without_live_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = root.path().join("firefox-profile");
        write_test_bidi_endpoint(&profile_dir);

        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = holder.local_addr().unwrap();
        let defaults = FirefoxEnrollDefaults {
            profile_dir,
            companion_bind: bind,
            // No descriptor file — live path unavailable.
            descriptor_path: root.path().join("missing-descriptor.json"),
        };
        write_enroll_defaults(&enroll_defaults_path(root.path()), &defaults).unwrap();

        let enroll =
            NativeHostFirefoxEnroll::new(root.path().to_path_buf(), Duration::from_secs(5));
        let _config = enroll
            .enroll_and_wait_for_pair(sample_native_connect_request())
            .await
            .expect("native-host enrollment must reassign an occupied port");
        let descriptor: NativeHostDescriptor = serde_json::from_slice(
            &std::fs::read(root.path().join("missing-descriptor.json")).unwrap(),
        )
        .unwrap();
        assert_ne!(
            Url::parse(&descriptor.endpoint).unwrap().port(),
            Some(bind.port())
        );
        drop(holder);
    }

    #[cfg(unix)]
    #[test]
    fn installed_native_host_wrapper_passes_descriptor_without_environment_injection() {
        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-install-{}",
            uuid::Uuid::new_v4()
        ));
        let wrapper = root.join("firefox-native-host");
        let manifest = root.join("com.bobby_browser.companion.json");
        let descriptor = root.join("dynamic-descriptor.json");
        let config = NativeHostInstallConfig {
            wrapper_path: wrapper.clone(),
            manifest_path: manifest.clone(),
            cli_path: PathBuf::from("/bin/echo"),
            descriptor_path: descriptor.clone(),
        };
        install_native_host(config.clone()).unwrap();
        install_native_host(config).unwrap();
        let output = std::process::Command::new(&wrapper)
            .env_remove("AUTOMATION_RUNTIME_FIREFOX_DESCRIPTOR")
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("firefox-native-host --descriptor"));
        assert!(stdout.contains(descriptor.to_str().unwrap()));
        assert!(!stdout.contains("AUTOMATION_RUNTIME_FIREFOX_DESCRIPTOR"));
        let installed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(installed["path"], wrapper.to_string_lossy().as_ref());
        assert!(!String::from_utf8_lossy(&std::fs::read(&wrapper).unwrap()).contains("pairing"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_file(wrapper).unwrap();
        std::fs::remove_file(manifest).unwrap();
        std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn native_host_installation_never_clobbers_operator_owned_files() {
        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-no-clobber-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let wrapper = root.join("firefox-native-host");
        let manifest = root.join("com.bobby_browser.companion.json");
        let original = b"operator-owned";
        std::fs::write(&wrapper, original).unwrap();
        let result = install_native_host(NativeHostInstallConfig {
            wrapper_path: wrapper.clone(),
            manifest_path: manifest.clone(),
            cli_path: PathBuf::from("/bin/echo"),
            descriptor_path: root.join("dynamic-descriptor.json"),
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&wrapper).unwrap(), original);
        assert!(!manifest.exists());
        std::fs::remove_file(wrapper).unwrap();
        std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn native_host_wrapper_ownership_requires_exact_generated_grammar() {
        for managed in [
            b"#!/bin/sh\nexec '/opt/bobby' firefox-native-host --descriptor '/tmp/descriptor.json'\n"
                .as_slice(),
            b"#!/bin/sh\nexec '/opt/bob'\\''by' firefox-native-host --descriptor '/tmp/descriptor with space.json'\n"
                .as_slice(),
        ] {
            assert!(is_bobby_managed_wrapper(managed), "managed: {managed:?}");
        }

        for operator_owned in [
            b"#!/bin/sh\n# example firefox-native-host --descriptor config.json\nexec /opt/operator\n"
                .as_slice(),
            b"#!/bin/sh\nexec /opt/operator\nprintf ' firefox-native-host --descriptor '\n"
                .as_slice(),
            b"#!/bin/sh\n'/opt/bobby' firefox-native-host --descriptor '/tmp/descriptor.json'\n"
                .as_slice(),
            b"#!/bin/sh\nexec '/opt/bobby' firefox-native-host --descriptor '/tmp/descriptor.json'\necho extra\n"
                .as_slice(),
            b"#!/bin/sh\nexec '/opt/bobby firefox-native-host --descriptor '/tmp/descriptor.json'\n"
                .as_slice(),
            b"#!/bin/sh\nexec '/opt/bobby' other-command --descriptor '/tmp/descriptor.json'\n"
                .as_slice(),
            b"\xff\xfe".as_slice(),
        ] {
            assert!(
                !is_bobby_managed_wrapper(operator_owned),
                "operator-owned: {operator_owned:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_host_installation_upgrades_bobby_managed_files() {
        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-upgrade-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let wrapper = root.join("firefox-native-host");
        let manifest = root.join("com.bobby_browser.companion.json");
        let descriptor = root.join("dynamic-descriptor.json");
        let first = NativeHostInstallConfig {
            wrapper_path: wrapper.clone(),
            manifest_path: manifest.clone(),
            cli_path: PathBuf::from("/bin/echo"),
            descriptor_path: descriptor.clone(),
        };
        install_native_host(first).unwrap();

        // Stale key order + different bobby path (common upgrade / make firefox case).
        let stale_manifest = br#"{
  "name": "com.bobby_browser.companion",
  "description": "Bobby Browser Firefox companion native host",
  "path": "/tmp/old-wrapper",
  "type": "stdio",
  "allowed_extensions": [
    "firefox-companion@bobby-browser.local"
  ]
}"#;
        std::fs::write(&manifest, stale_manifest).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&manifest).unwrap().permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(&manifest, perms).unwrap();
        }
        std::fs::write(
            &wrapper,
            b"#!/bin/sh\nexec '/old/bobby' firefox-native-host --descriptor '/old/descriptor.json'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
            perms.set_mode(0o700);
            std::fs::set_permissions(&wrapper, perms).unwrap();
        }

        let upgraded = NativeHostInstallConfig {
            wrapper_path: wrapper.clone(),
            manifest_path: manifest.clone(),
            cli_path: PathBuf::from("/usr/bin/true"),
            descriptor_path: descriptor.clone(),
        };
        install_native_host(upgraded.clone()).unwrap();
        install_native_host(upgraded).unwrap();

        let wrapper_text = String::from_utf8(std::fs::read(&wrapper).unwrap()).unwrap();
        assert!(wrapper_text.contains("/usr/bin/true"));
        assert!(!wrapper_text.contains("/old/bobby"));
        let installed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        assert_eq!(installed["path"], wrapper.to_string_lossy().as_ref());
        assert_eq!(
            installed["allowed_extensions"][0],
            "firefox-companion@bobby-browser.local"
        );

        std::fs::remove_file(wrapper).unwrap();
        std::fs::remove_file(manifest).unwrap();
        std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn native_host_manifest_conflict_rolls_back_wrapper_created_by_attempt() {
        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-manifest-conflict-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let wrapper = root.join("firefox-native-host");
        let manifest = root.join("com.bobby_browser.companion.json");
        let original = b"operator-owned-manifest";
        std::fs::write(&manifest, original).unwrap();

        let result = install_native_host(NativeHostInstallConfig {
            wrapper_path: wrapper.clone(),
            manifest_path: manifest.clone(),
            cli_path: PathBuf::from("/bin/echo"),
            descriptor_path: root.join("dynamic-descriptor.json"),
        });

        assert!(result.is_err());
        assert!(!wrapper.exists());
        assert_eq!(std::fs::read(&manifest).unwrap(), original);
        std::fs::remove_file(manifest).unwrap();
        std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_host_replacement_rollback_restores_original_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-rollback-mode-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let wrapper = root.join("firefox-native-host");
        let original =
            b"#!/bin/sh\nexec '/old/bobby' firefox-native-host --descriptor '/old/descriptor.json'\n";
        std::fs::write(&wrapper, original).unwrap();
        let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
        permissions.set_mode(0o750);
        std::fs::set_permissions(&wrapper, permissions).unwrap();

        let outcome = install_exact_file(
            &wrapper,
            b"#!/bin/sh\nexec '/new/bobby' firefox-native-host --descriptor '/new/descriptor.json'\n",
            0o700,
            NativeHostFileKind::Wrapper,
        )
        .unwrap();
        outcome.rollback(&wrapper).unwrap();

        assert_eq!(std::fs::read(&wrapper).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777,
            0o750
        );
        std::fs::remove_file(wrapper).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn native_host_replacement_rollback_reports_restore_failure() {
        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-rollback-failure-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let wrapper = root.join("firefox-native-host");
        std::fs::write(
            &wrapper,
            b"#!/bin/sh\nexec '/old/bobby' firefox-native-host --descriptor '/old/descriptor.json'\n",
        )
        .unwrap();
        let outcome = install_exact_file(
            &wrapper,
            b"#!/bin/sh\nexec '/new/bobby' firefox-native-host --descriptor '/new/descriptor.json'\n",
            0o700,
            NativeHostFileKind::Wrapper,
        )
        .unwrap();
        std::fs::remove_file(&wrapper).unwrap();
        std::fs::create_dir(&wrapper).unwrap();

        let error = outcome.rollback(&wrapper).unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);

        std::fs::remove_dir(wrapper).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_identical_native_host_installers_are_both_successful() {
        let root = std::env::temp_dir().join(format!(
            "bobby-native-host-concurrent-{}",
            uuid::Uuid::new_v4()
        ));
        let config = NativeHostInstallConfig {
            wrapper_path: root.join("firefox-native-host"),
            manifest_path: root.join("com.bobby_browser.companion.json"),
            cli_path: PathBuf::from("/bin/echo"),
            descriptor_path: root.join("dynamic-descriptor.json"),
        };
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let attempts = (0..2)
            .map(|_| {
                let config = config.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    install_native_host(config)
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        for attempt in attempts {
            attempt.join().unwrap().unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&config.wrapper_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&config.manifest_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_file(config.wrapper_path).unwrap();
        std::fs::remove_file(config.manifest_path).unwrap();
        std::fs::remove_file(root.join("com.bobby_browser.companion.install.lock")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn runtime_stop_clap_parses_disconnect_agents() {
        use clap::Parser;
        for (args, expected) in [
            (vec!["bobby", "runtime", "stop"], false),
            (
                vec!["bobby", "runtime", "stop", "--disconnect-agents"],
                true,
            ),
        ] {
            match Cli::try_parse_from(args).unwrap().command {
                Some(CliCommand::Runtime {
                    command: runtime_scopes::RuntimeCommand::Stop { disconnect_agents },
                }) => assert_eq!(disconnect_agents, expected),
                _ => panic!("unexpected parse"),
            }
        }
    }

    #[test]
    fn runtime_restart_clap_parses_with_and_without_force() {
        use clap::Parser;
        let plain = Cli::try_parse_from(["bobby", "runtime", "restart"]).unwrap();
        assert!(matches!(
            plain.command,
            Some(CliCommand::Runtime {
                command: runtime_scopes::RuntimeCommand::Restart {
                    force: false,
                    disconnect_agents: false
                }
            })
        ));
        let forced = Cli::try_parse_from([
            "bobby",
            "--team",
            "dev",
            "runtime",
            "restart",
            "--force",
            "--disconnect-agents",
        ])
        .unwrap();
        assert!(matches!(
            forced.command,
            Some(CliCommand::Runtime {
                command: runtime_scopes::RuntimeCommand::Restart {
                    force: true,
                    disconnect_agents: true
                }
            })
        ));
    }

    #[test]
    fn jobs_submit_clap_parses_required_name() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "bobby",
            "jobs",
            "submit",
            "--name",
            "echo",
            "--payload",
            r#"{"ok":true}"#,
            "--priority",
            "high",
            "--max-retries",
            "1",
            "--timeout-ms",
            "5000",
            "--idempotency-key",
            "k1",
        ])
        .unwrap();
        match cli.command {
            Some(CliCommand::Jobs {
                command:
                    JobsCommand::Submit {
                        name,
                        payload,
                        priority,
                        max_retries,
                        timeout_ms,
                        idempotency_key,
                        ..
                    },
            }) => {
                assert_eq!(name, "echo");
                assert_eq!(payload, r#"{"ok":true}"#);
                assert_eq!(priority, jobs_client::JobPriorityArg::High);
                assert_eq!(max_retries, 1);
                assert_eq!(timeout_ms, Some(5000));
                assert_eq!(idempotency_key.as_deref(), Some("k1"));
            }
            _ => panic!("unexpected jobs submit parse"),
        }
    }

    #[test]
    fn jobs_status_and_cancel_clap_parse_job_id() {
        use clap::Parser;
        let status = Cli::try_parse_from(["bobby", "jobs", "status", "job-123"]).unwrap();
        match status.command {
            Some(CliCommand::Jobs {
                command: JobsCommand::Status { job_id, .. },
            }) => assert_eq!(job_id, "job-123"),
            _ => panic!("unexpected status parse"),
        }
        let cancel = Cli::try_parse_from(["bobby", "jobs", "cancel", "job-456"]).unwrap();
        match cancel.command {
            Some(CliCommand::Jobs {
                command: JobsCommand::Cancel { job_id, .. },
            }) => assert_eq!(job_id, "job-456"),
            _ => panic!("unexpected cancel parse"),
        }
    }

    #[test]
    fn openshell_clap_parses_install_provision_revoke() {
        use clap::Parser;
        let install = Cli::try_parse_from([
            "bobby",
            "openshell",
            "install",
            "--mcp-host",
            "host.containers.internal",
            "--mcp-port",
            "8888",
        ])
        .unwrap();
        match install.command {
            Some(CliCommand::Openshell {
                command:
                    OpenshellCommand::Install {
                        mcp_host,
                        mcp_port,
                        agent,
                        agent_binary,
                        ..
                    },
            }) => {
                assert_eq!(mcp_host, "host.containers.internal");
                assert_eq!(mcp_port, 8888);
                assert_eq!(agent, openshell::OpenshellAgent::Codex);
                assert_eq!(agent_binary, None);
            }
            _ => panic!("unexpected openshell install parse"),
        }
        let claude =
            Cli::try_parse_from(["bobby", "openshell", "install", "--agent", "claude"]).unwrap();
        match claude.command {
            Some(CliCommand::Openshell {
                command: OpenshellCommand::Install { agent, .. },
            }) => assert_eq!(agent, openshell::OpenshellAgent::Claude),
            _ => panic!("unexpected Claude OpenShell install parse"),
        }
        let custom = Cli::try_parse_from([
            "bobby",
            "openshell",
            "install",
            "--agent-binary",
            "/opt/agents/custom",
        ])
        .unwrap();
        match custom.command {
            Some(CliCommand::Openshell {
                command: OpenshellCommand::Install { agent_binary, .. },
            }) => assert_eq!(agent_binary.as_deref(), Some("/opt/agents/custom")),
            _ => panic!("unexpected custom-binary OpenShell install parse"),
        }
        let provision = Cli::try_parse_from([
            "bobby",
            "openshell",
            "provision",
            "--sandbox",
            "demo-1",
            "--capabilities-preset",
            "agent",
        ])
        .unwrap();
        match provision.command {
            Some(CliCommand::Openshell {
                command:
                    OpenshellCommand::Provision {
                        sandbox,
                        capabilities_preset,
                        ..
                    },
            }) => {
                assert_eq!(sandbox, "demo-1");
                assert_eq!(
                    capabilities_preset,
                    openshell::OpenshellCapabilityPreset::Agent
                );
            }
            _ => panic!("unexpected openshell provision parse"),
        }
        let revoke =
            Cli::try_parse_from(["bobby", "openshell", "revoke", "--sandbox", "demo-1"]).unwrap();
        match revoke.command {
            Some(CliCommand::Openshell {
                command: OpenshellCommand::Revoke { sandbox, .. },
            }) => assert_eq!(sandbox, "demo-1"),
            _ => panic!("unexpected openshell revoke parse"),
        }
    }

    #[test]
    fn context_command_parses() {
        use clap::Parser;
        let parsed = Cli::try_parse_from([
            "bobby",
            "context",
            "forget",
            "https://example.com",
            "--profile",
            "profile-a",
        ])
        .unwrap();
        match parsed.command {
            Some(CliCommand::Context {
                config: None,
                command:
                    ContextCommands::Forget {
                        site,
                        profile,
                        dir: None,
                    },
            }) => {
                assert_eq!(site, "https://example.com");
                assert_eq!(profile, "profile-a");
            }
            _ => panic!("unexpected context parse"),
        }
    }

    #[tokio::test]
    async fn context_forget_is_immediate_and_total() {
        let root = tempfile::tempdir().unwrap();
        let (store, _) = context_store::ContextStore::open(root.path(), "profile-a")
            .await
            .unwrap();
        let mut intents = std::collections::BTreeMap::new();
        intents.insert(
            "fill".to_string(),
            context_store::IntentStats {
                success_count: 1,
                failure_count: 0,
                last_verified_day: Some(100),
                source: None,
            },
        );
        let mut forms = std::collections::BTreeMap::new();
        forms.insert(
            "page".to_string(),
            context_store::FormContext {
                controls: vec![context_store::ControlContext {
                    role: "textbox".into(),
                    accessible_name: "Email".into(),
                    ordinal: None,
                    form_membership: "page".into(),
                    intents,
                }],
            },
        );
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(
            "/login".to_string(),
            context_store::PageContext {
                forms,
                ..Default::default()
            },
        );
        store
            .upsert_site(
                "https://example.com",
                context_store::SiteContext {
                    pages,
                    ..context_store::SiteContext::default()
                },
            )
            .await;
        assert!(store.flush().await.is_empty());
        drop(store);

        run_context(
            ContextCommands::Forget {
                site: "https://example.com".to_string(),
                profile: "profile-a".to_string(),
                dir: Some(root.path().to_path_buf()),
            },
            Some(root.path().join("missing-config.toml")),
        )
        .await
        .unwrap();

        let (reopened, report) = context_store::ContextStore::open(root.path(), "profile-a")
            .await
            .unwrap();
        assert_eq!(report.sites_loaded, 0);
        assert!(reopened.list_sites().await.is_empty());
        assert!(std::fs::read_dir(reopened.root())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".json")));
    }

    #[test]
    fn doctor_report_counts_and_indexes_checks() {
        let mut report = DoctorReport::default();
        report.ok("a", "fine".to_string());
        report.warn("b", "meh".to_string());
        report.fail("c", "broken".to_string());
        report.fail("d", "also broken".to_string());

        assert_eq!(report.failures(), 2);
        assert_eq!(report.warnings(), 1);
        assert_eq!(report.check("c").unwrap().status, DoctorStatus::Fail);
        assert!(report.check("missing").is_none());
    }

    #[test]
    fn doctor_json_includes_groups_and_null_next_when_healthy() {
        let mut report = DoctorReport::default();
        report.ok("config", "built-in defaults (no config file)".to_string());
        report.ok("healthz", "not running".to_string());
        let mut buf = Vec::new();
        report.render_json_to(&mut buf).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["version"], 1);
        assert_eq!(v["failures"], 0);
        assert!(v["nextAction"].is_null());
        assert_eq!(v["groups"][0]["name"], "setup");
        assert_eq!(v["groups"][1]["name"], "runtime");
    }

    #[test]
    fn doctor_next_action_prefers_first_fail() {
        let mut report = DoctorReport::default();
        report.warn("healthz", "down".to_string());
        report.fail("bootstrap-expiry", "expired".to_string());
        let next = report.next_action().unwrap();
        assert_eq!(next.command, "bobby init --force");
    }

    #[test]
    fn bootstrap_expiry_check_fails_when_expired_warns_when_near_and_passes_beyond() {
        let expired = check_bootstrap_expiry(
            types::WireTimestamp::now() - jiff::SignedDuration::from_hours(1),
        );
        assert_eq!(expired.status, DoctorStatus::Fail);
        assert!(expired.detail.contains("expired"));

        let soon = check_bootstrap_expiry(
            types::WireTimestamp::now()
                + jiff::SignedDuration::from_hours(
                    (BOOTSTRAP_EXPIRY_WARN_DAYS - 1)
                        .checked_mul(24)
                        .expect("duration overflow"),
                ),
        );
        assert_eq!(soon.status, DoctorStatus::Warn);
        assert!(soon.detail.contains("expires in"));

        let later = check_bootstrap_expiry(
            types::WireTimestamp::now()
                + jiff::SignedDuration::from_hours(
                    (BOOTSTRAP_EXPIRY_WARN_DAYS + 10)
                        .checked_mul(24)
                        .expect("duration overflow"),
                ),
        );
        assert_eq!(later.status, DoctorStatus::Ok);
        assert!(later.detail.contains("valid"));
    }

    /// `run_doctor` reads process env; serialize these tests and restore every
    /// variable they touch so they cannot leak into each other or the host.
    struct DoctorEnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _home: tempfile::TempDir,
    }

    impl DoctorEnvGuard {
        const VARS: [&'static str; 12] = [
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            "AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN",
            "AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL",
            "AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES",
            "AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT",
            "BOBBY_BROWSER_BOOTSTRAP_ENV",
            "BOBBY_BROWSER_SCOPE_DIR",
            "BOBBY_VISION_TOKEN",
            "HOME",
            "OPENAI_API_KEY",
            "PATH",
            "XDG_CONFIG_HOME",
        ];

        /// Clears the variables and gives doctor an empty home, so it never
        /// reads this machine's scope, running runtime, or host configs.
        fn clear() -> Self {
            let saved = Self::VARS
                .iter()
                .map(|name| {
                    let value = std::env::var_os(name);
                    unsafe { std::env::remove_var(name) };
                    (*name, value)
                })
                .collect();
            let home = tempfile::tempdir().unwrap();
            #[cfg(target_os = "macos")]
            std::fs::create_dir_all(home.path().join("Library/Application Support")).unwrap();
            unsafe {
                std::env::set_var("HOME", home.path());
                std::env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
            }
            Self { saved, _home: home }
        }

        fn set(&self, name: &str, value: &str) {
            assert!(Self::VARS.contains(&name));
            unsafe { std::env::set_var(name, value) };
        }
    }

    impl Drop for DoctorEnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => unsafe { std::env::set_var(name, value) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }

    use crate::onboarding::INSTALL_ENV_LOCK as DOCTOR_ENV_LOCK;

    fn doctor_config_fixture(root: &Path) -> PathBuf {
        let path = root.join("config.toml");
        let text = format!(
            r#"[server]
host = "127.0.0.1"
port = 17987

[browser]
profiles_dir = "{0}/profiles"
headless = true
max_active = 1
upload_roots = []
downloads_dir = "{0}/downloads"
artifacts_dir = "{0}/artifacts"
max_artifact_bytes = 1048576
max_screenshot_dimension = 1024
max_js_result_bytes = 65536
max_js_timeout_ms = 5000

[storage]
journal_path = "{0}/storage/journal.jsonl"
checkpoints_dir = "{0}/storage/checkpoints"
authority_path = "{0}/storage/authority.json"
scheduler_journal_path = "{0}/storage/scheduler-jobs.jsonl"
"#,
            root.display()
        );
        std::fs::write(&path, text).unwrap();
        for dir in [
            "profiles",
            "downloads",
            "artifacts",
            "storage",
            "storage/checkpoints",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        path
    }

    #[test]
    fn doctor_validates_the_selected_deployment_profile() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let bootstrap = root.path().join("bootstrap.env");
        let material =
            bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor_with_profile(
            Some(config),
            Some(bootstrap),
            false,
            Some(deployment_profiles::DeploymentProfile::HeadlessCi),
        )
        .unwrap();
        for name in [
            "deployment-profile",
            "deployment-transport",
            "deployment-auth",
            "deployment-bind",
            "deployment-browser",
            "deployment-storage",
        ] {
            assert_eq!(report.check(name).unwrap().status, DoctorStatus::Ok);
        }
    }

    #[test]
    fn doctor_flags_a_malformed_config_and_skips_dependent_checks() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, "not = [valid").unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();

        assert_eq!(report.failures(), 1, "{:?}", report.checks);
        assert_eq!(report.check("config").unwrap().status, DoctorStatus::Fail);
        assert!(report.check("engine-satisfiability").is_none());
        assert!(report.check("storage-journal-dir").is_none());
        assert_eq!(
            report.check("browser-selection").unwrap().status,
            DoctorStatus::Ok
        );
    }

    #[test]
    fn doctor_accepts_a_valid_config_and_a_satisfiable_selection() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let bootstrap = root.path().join("bootstrap.env");
        let material =
            bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();

        assert_eq!(report.failures(), 0, "{:?}", report.checks);
        assert_eq!(report.check("config").unwrap().status, DoctorStatus::Ok);
        assert_eq!(
            report.check("browser-selection").unwrap().status,
            DoctorStatus::Ok
        );
        assert_eq!(
            report.check("engine-satisfiability").unwrap().status,
            DoctorStatus::Ok
        );
        assert!(
            !report
                .check("mcp-handshake")
                .unwrap()
                .detail
                .contains("deferred until Firefox"),
            "Chromium-only installs must still validate the MCP gateway"
        );
        assert_eq!(
            report.check("artifacts-dir").unwrap().status,
            DoctorStatus::Ok
        );
        assert!(root.path().join("artifacts").is_dir());
    }

    #[test]
    fn doctor_fails_on_an_unparseable_browser_selection() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set("AUTOMATION_RUNTIME_BROWSER_SELECTION", "{not json");
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();

        assert_eq!(report.failures(), 1, "{:?}", report.checks);
        assert_eq!(
            report.check("browser-selection").unwrap().status,
            DoctorStatus::Fail
        );
        assert!(report.check("engine-satisfiability").is_none());
    }

    #[test]
    fn policy_from_flags_maps_cli_vision_switches() {
        assert_eq!(policy_from_flags(false, false), VisionSpawnPolicy::Auto);
        assert_eq!(policy_from_flags(true, false), VisionSpawnPolicy::ForceOn);
        assert_eq!(policy_from_flags(false, true), VisionSpawnPolicy::Off);
    }

    #[test]
    fn install_and_setup_parse_vision_provider_training_and_download_flags() {
        for command in ["install", "setup"] {
            let cli = Cli::try_parse_from([
                "bobby",
                command,
                "--vision",
                "--vision-provider",
                "mlx",
                "--vision-model",
                "mlx-community/Qwen2.5-VL-7B-Instruct-4bit",
                "--download-vision-model",
                "--collect-training-data",
                "--training-data-dir",
                "training",
                "--yes",
            ])
            .unwrap();
            match cli.command {
                Some(CliCommand::Install {
                    vision,
                    no_vision,
                    vision_provider,
                    vision_model,
                    download_vision_model,
                    collect_training_data,
                    training_data_dir,
                    ..
                }) => {
                    assert!(vision);
                    assert!(!no_vision);
                    assert_eq!(vision_provider.as_deref(), Some("mlx"));
                    assert_eq!(
                        vision_model.as_deref(),
                        Some("mlx-community/Qwen2.5-VL-7B-Instruct-4bit")
                    );
                    assert!(download_vision_model);
                    assert!(collect_training_data);
                    assert_eq!(training_data_dir, PathBuf::from("training"));
                }
                _ => panic!("unexpected install/setup parse"),
            }
        }
    }

    #[test]
    fn install_parses_openclaw_and_hermes_skill_flags() {
        let cli = Cli::try_parse_from([
            "bobby",
            "install",
            "--skill-openclaw",
            "--skill-hermes",
            "--yes",
        ])
        .unwrap();
        match cli.command {
            Some(CliCommand::Install {
                skill_openclaw,
                skill_hermes,
                yes,
                ..
            }) => {
                assert!(skill_openclaw);
                assert!(skill_hermes);
                assert!(yes);
            }
            _ => panic!("unexpected install parse"),
        }
    }

    #[test]
    fn install_parses_restart_runtime_flag() {
        let cli = Cli::try_parse_from(["bobby", "install", "--yes", "--restart-runtime"]).unwrap();
        match cli.command {
            Some(CliCommand::Install {
                restart_runtime,
                yes,
                ..
            }) => {
                assert!(restart_runtime);
                assert!(yes);
            }
            _ => panic!("unexpected install parse"),
        }
        match Cli::try_parse_from(["bobby", "install", "--disconnect-agents"])
            .unwrap()
            .command
        {
            Some(CliCommand::Install {
                disconnect_agents, ..
            }) => assert!(disconnect_agents),
            _ => panic!("unexpected install parse"),
        }
        match Cli::try_parse_from(["bobby", "install"]).unwrap().command {
            Some(CliCommand::Install {
                restart_runtime, ..
            }) => assert!(!restart_runtime),
            _ => panic!("unexpected install parse"),
        }
    }

    #[test]
    fn install_rejects_conflicting_vision_switches_at_parse_time() {
        assert!(Cli::try_parse_from(["bobby", "install", "--vision", "--no-vision"]).is_err());
        assert!(Cli::try_parse_from([
            "bobby",
            "install",
            "--collect-training-data",
            "--no-collect-training-data"
        ])
        .is_err());
    }

    #[test]
    fn vision_connect_clap_parses_nested_subcommand() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "bobby",
            "vision",
            "connect",
            "--yes",
            "--provider",
            "lmstudio",
            "--config",
            "/tmp/config.toml",
        ])
        .unwrap();
        match cli.command {
            Some(CliCommand::Vision {
                command:
                    VisionCommands::Connect(VisionConnectArgs {
                        yes,
                        provider,
                        config,
                        ..
                    }),
            }) => {
                assert!(yes);
                assert_eq!(provider.as_deref(), Some("lmstudio"));
                assert_eq!(config.as_deref(), Some(Path::new("/tmp/config.toml")));
            }
            _ => panic!("unexpected vision connect parse"),
        }
    }

    #[test]
    fn vision_connect_clap_parses_legacy_alias() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["bobby", "vision-connect", "--yes", "--provider", "openai"])
            .unwrap();
        match cli.command {
            Some(CliCommand::VisionConnect(VisionConnectArgs { yes, provider, .. })) => {
                assert!(yes);
                assert_eq!(provider.as_deref(), Some("openai"));
            }
            _ => panic!("unexpected vision-connect alias parse"),
        }
    }

    #[test]
    fn vision_login_clap_parses_named_profile() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "bobby",
            "vision",
            "login",
            "codex",
            "--config",
            "/tmp/config.toml",
        ])
        .unwrap();
        match cli.command {
            Some(CliCommand::Vision {
                command: VisionCommands::Login(VisionLoginArgs { name, config }),
            }) => {
                assert_eq!(name, "codex");
                assert_eq!(config.as_deref(), Some(Path::new("/tmp/config.toml")));
            }
            _ => panic!("unexpected vision login parse"),
        }
    }

    #[test]
    fn vision_provider_check_warns_when_profile_missing() {
        let vision = VisionConfig {
            provider: Some("ghost".into()),
            ..VisionConfig::default()
        };
        let check = check_vision_provider(&vision).unwrap();
        assert_eq!(check.status, DoctorStatus::Warn);
        assert_eq!(check.name, "vision-config");
        assert!(check.detail.contains("ghost"));
    }

    #[test]
    fn vision_upstream_key_skipped_for_local_provider() {
        let vision = VisionConfig {
            provider: Some("lmstudio".into()),
            providers: BTreeMap::from([(
                "lmstudio".into(),
                VisionProviderConfig {
                    base_url: "http://127.0.0.1:1234/v1".into(),
                    model: "local-model".into(),
                    api_key_env: None,
                },
            )]),
            ..VisionConfig::default()
        };
        assert!(check_vision_upstream_key(&vision).is_none());
    }

    #[test]
    fn doctor_acp_checks_are_separate_and_do_not_call_a_model() {
        let config = AppConfig::from_toml_str(
            r#"
[vision]
backend = "acp"
profile = "fake"
[vision.acp_profiles.fake]
command = "definitely-not-a-real-acp-harness"
auth = "oauth-device-code"
"#,
        )
        .unwrap();
        let checks = check_vision_acp(&config);
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].name, "vision-routing");
        assert_eq!(checks[1].name, "vision-acp-reachability");
        assert_eq!(checks[2].name, "vision-auth-path");
        assert!(checks[2].detail.contains("could not discover"));
    }

    #[test]
    fn doctor_auth_path_warns_when_configured_strategy_is_not_advertised() {
        let check = vision_auth_discovery_check(
            AuthStrategy::OAuthDeviceCode,
            Ok(AuthCapabilities::new([AuthStrategy::Advertised])),
        );
        assert_eq!(check.status, DoctorStatus::Warn);
        assert!(check.detail.contains("OAuthDeviceCode"));
        assert!(check.detail.contains("Advertised"));
        assert!(check.detail.contains("misconfigured"));
    }

    #[test]
    fn vision_endpoint_unreachable_detail_distinguishes_loopback_from_external() {
        let loopback = vision_endpoint_unreachable_detail("http://127.0.0.1:9100/vision");
        assert!(loopback.contains("no vision provider is selected"));
        assert!(loopback.contains("bobby vision connect"));
        assert!(!loopback.contains("vision-proxy"));

        let external = vision_endpoint_unreachable_detail("https://vision.example.com/propose");
        assert!(external.contains("external vision endpoint"));
        assert!(!external.contains("auto-spawn"));
    }

    #[test]
    fn doctor_warns_when_vision_assist_has_no_route() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let bootstrap = root.path().join("bootstrap.env");
        let material =
            bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
        let check = report.check("vision-route").expect("vision-route check");
        assert_eq!(check.status, DoctorStatus::Warn);
        assert!(check.detail.contains("bobby vision connect"));
    }

    #[test]
    fn doctor_ok_when_vision_assist_has_endpoint_route() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            r#"[vision]
endpoint_url = "http://127.0.0.1:9100/vision"
"#,
        )
        .unwrap();
        let bootstrap = root.path().join("bootstrap.env");
        let material =
            bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
        let check = report.check("vision-route").expect("vision-route check");
        assert_eq!(check.status, DoctorStatus::Ok);
        let gate = report
            .check("vision-session-gate")
            .expect("vision-session-gate check");
        assert_eq!(gate.status, DoctorStatus::Ok);
        assert!(gate.detail.contains("executionPolicy.visionAssist"));
        let js_gate = report
            .check("javascript-session-gate")
            .expect("javascript-session-gate check");
        assert_eq!(js_gate.status, DoctorStatus::Ok);
        assert!(js_gate
            .detail
            .contains("executionPolicy.javascriptEvaluation"));
        let jobs = report.check("job-handlers").expect("job-handlers check");
        assert_eq!(jobs.status, DoctorStatus::Ok);
        assert!(jobs.detail.contains("echo"));
        assert!(jobs.detail.contains("sleep"));
        assert!(jobs.detail.contains("http_probe"));
        assert!(jobs.detail.contains("http_wait"));
        assert!(jobs.detail.contains("http_fetch"));
    }

    #[test]
    fn doctor_warns_on_dual_vision_and_nodes_config() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            r#"[vision]
endpoint_url = "https://legacy.example/propose"

[nodes.local]
kind = "vision"
endpoint_url = "http://127.0.0.1:8080/propose"
"#,
        )
        .unwrap();
        let bootstrap = root.path().join("bootstrap.env");
        let material =
            bootstrap_local::generate_bootstrap(jiff::SignedDuration::from_hours(720)).unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
        let check = report
            .check("vision-config-dual")
            .expect("vision-config-dual check");
        assert_eq!(check.status, DoctorStatus::Warn);
        assert!(check.detail.contains("[nodes] wins"));
        let route = report.check("vision-route").expect("vision-route check");
        assert_eq!(route.status, DoctorStatus::Ok);
    }

    #[test]
    fn doctor_reports_agent_bootstrap_preset() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let bootstrap = root.path().join("bootstrap.env");
        let material = bootstrap_local::generate_bootstrap_for_preset(
            jiff::SignedDuration::from_hours(720),
            bootstrap_local::BootstrapPreset::Agent,
        )
        .unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
        let check = report
            .check("bootstrap-preset")
            .expect("bootstrap-preset check");
        assert_eq!(check.status, DoctorStatus::Ok);
        assert!(check.detail.contains("agent"));
        assert!(check.detail.contains("no authority:admin"));
    }

    #[test]
    fn doctor_warns_when_a_host_preset_holds_more_than_its_floor() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let bootstrap = root.path().join("bootstrap.env");
        let material = bootstrap_local::generate_bootstrap_for_preset(
            jiff::SignedDuration::from_hours(720),
            bootstrap_local::BootstrapPreset::Claude,
        )
        .unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();

        let report = run_doctor(Some(config.clone()), Some(bootstrap.clone()), false).unwrap();
        let check = report.check("bootstrap-preset").expect("bootstrap-preset");
        assert_eq!(check.status, DoctorStatus::Ok, "{check:?}");
        assert!(check.detail.starts_with("claude ("), "{check:?}");
        assert!(
            report
                .check("bootstrap-capabilities")
                .is_none_or(|check| !check.detail.contains("browser:fingerprint")),
            "a claude credential is not expected to hold browser:fingerprint"
        );

        let widened = std::fs::read_to_string(&bootstrap)
            .unwrap()
            .replace("session:read,", "session:read,javascript:evaluate,");
        std::fs::write(&bootstrap, widened).unwrap();
        let report = run_doctor(Some(config), Some(bootstrap), false).unwrap();
        let check = report.check("bootstrap-preset").expect("bootstrap-preset");
        assert_eq!(check.status, DoctorStatus::Warn, "{check:?}");
        assert!(check.detail.contains("javascript:evaluate"), "{check:?}");
        assert!(check.detail.contains("--preset claude"), "{check:?}");
    }

    #[test]
    fn doctor_fix_rotates_expired_agent_bootstrap() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let bootstrap = root.path().join("bootstrap.env");
        let material = bootstrap_local::generate_bootstrap_for_preset(
            jiff::SignedDuration::from_hours(-1),
            bootstrap_local::BootstrapPreset::Agent,
        )
        .unwrap();
        bootstrap_local::write_bootstrap_env(&bootstrap, &material, true).unwrap();
        let old_token = material.bearer().to_string();

        let report = run_doctor_fix(DoctorFixOptions {
            config: Some(config),
            bootstrap_env: Some(bootstrap.clone()),
            check_health: false,
            download_model: false,
            profile: None,
        })
        .unwrap();

        let after = std::fs::read_to_string(&bootstrap).unwrap();
        assert!(!after.contains(&old_token), "token must rotate");
        assert!(after.contains("bobby-bootstrap-preset: agent"));
        assert!(
            !after.contains("authority:admin"),
            "agent preset must not widen"
        );
        let loaded = bootstrap_local::load_startup_from_env_file(&bootstrap).unwrap();
        assert!(loaded.expires_at() > types::WireTimestamp::now());
        let action = report
            .actions
            .iter()
            .find(|action| action.name == "bootstrap")
            .unwrap();
        assert_eq!(action.status, DoctorFixStatus::Fixed);
        assert!(action.detail.contains("rotated"));
    }

    /// Answers every request with an Ollama model listing that holds only `qwen3:8b`.
    fn fake_ollama_serving_only_qwen3_8b() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request);
                let body = r#"{"object":"list","data":[{"id":"qwen3:8b"}]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn doctor_fix_selects_the_installed_tag_of_an_untagged_ollama_model() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "[vision]\nprovider = \"ollama\"\n\n[vision.providers.ollama]\nbase_url = \"{}\"\nmodel = \"qwen3\"\n",
                fake_ollama_serving_only_qwen3_8b()
            ),
        )
        .unwrap();

        let report = run_doctor_fix(DoctorFixOptions {
            config: Some(config.clone()),
            bootstrap_env: Some(root.path().join("bootstrap.env")),
            check_health: false,
            download_model: false,
            profile: None,
        })
        .unwrap();

        let action = report
            .actions
            .iter()
            .find(|action| action.name == "vision-model")
            .expect("doctor --fix reports the vision model it selected");
        assert_eq!(action.status, DoctorFixStatus::Fixed, "{}", action.detail);
        let loaded = AppConfig::load(&config).unwrap();
        assert_eq!(
            loaded.vision.selected_provider().unwrap().1.model,
            "qwen3:8b"
        );
        assert_eq!(
            report.post_fix.check("vision-readiness").unwrap().status,
            DoctorStatus::Ok
        );
    }

    #[test]
    fn doctor_fix_generates_missing_private_credentials() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let bootstrap = root.path().join("bootstrap.env");
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            r#"[vision]
provider = "lmstudio"

[vision.providers.lmstudio]
base_url = "http://127.0.0.1:1234/v1"
model = "local-model"

[nodes.vision]
kind = "vision"
endpoint_url = "http://127.0.0.1:9100/vision"
token_env = "BOBBY_VISION_TOKEN"
"#,
        )
        .unwrap();

        let report = run_doctor_fix(DoctorFixOptions {
            config: Some(config),
            bootstrap_env: Some(bootstrap.clone()),
            check_health: false,
            download_model: false,
            profile: None,
        })
        .unwrap();

        assert!(bootstrap.is_file());
        assert!(root.path().join("vision.env").is_file());
        for name in ["bootstrap", "vision-token"] {
            assert_eq!(
                report
                    .actions
                    .iter()
                    .find(|action| action.name == name)
                    .unwrap()
                    .status,
                DoctorFixStatus::Fixed
            );
        }
        assert_eq!(
            report.post_fix.check("vision-token").unwrap().status,
            DoctorStatus::Ok,
            "post-fix doctor must read the token beside --bootstrap-env"
        );
    }

    #[test]
    fn doctor_warns_on_missing_vision_provider_profile() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            r#"[vision]
provider = "ghost"
endpoint_url = "http://127.0.0.1:9100/vision"
"#,
        )
        .unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();

        assert_eq!(
            report.check("vision-config").unwrap().status,
            DoctorStatus::Warn
        );
        assert!(report.check("vision-upstream-key").is_none());
    }

    #[test]
    fn doctor_warns_when_upstream_api_key_env_is_empty() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            r#"[vision]
provider = "openai"
endpoint_url = "http://127.0.0.1:9100/vision"

[vision.providers.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"
"#,
        )
        .unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();

        assert_eq!(
            report.check("vision-upstream-key").unwrap().status,
            DoctorStatus::Warn
        );
        assert!(report
            .check("vision-upstream-key")
            .unwrap()
            .detail
            .contains("OPENAI_API_KEY"));
    }

    #[test]
    fn serve_reads_engine_capture_from_config_independently_of_proxy_logging() {
        use clap::Parser;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let corpus = root.path().join("selector");
        let config = format!(
            "[vision]\ncorpus_mode = 'structural'\ncorpus_dir = {}\n",
            toml::Value::String(corpus.display().to_string())
        );
        std::fs::write(&path, config).unwrap();
        let cli = Cli::try_parse_from([
            "bobby",
            "serve",
            "--vision",
            "--config",
            path.to_str().unwrap(),
        ])
        .unwrap();
        let Some(CliCommand::Serve {
            config: Some(file),
            vision: true,
            ..
        }) = cli.command
        else {
            panic!("expected the configured vision route")
        };
        let vision = AppConfig::load(&file).unwrap().vision;
        assert_eq!(vision.corpus_dir, Some(corpus));
        assert_eq!(vision.corpus_mode, config::VisionCorpusMode::Structural);
        assert!(!vision.collect_training_data);
        assert!(
            Cli::try_parse_from(["bobby", "serve", "--vision", "--collect-training-data"]).is_err()
        );
    }

    #[test]
    fn serve_and_mcp_stdio_reject_conflicting_vision_flags() {
        use clap::Parser;
        assert!(Cli::try_parse_from(["bobby", "serve", "--vision", "--no-vision"]).is_err());
        assert!(Cli::try_parse_from(["bobby", "mcp-stdio", "--vision", "--no-vision"]).is_err());
        assert!(Cli::try_parse_from(["bobby", "acp-stdio", "--vision", "--no-vision"]).is_err());
    }

    #[test]
    fn acp_stdio_command_parses() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["bobby", "acp-stdio"]).unwrap();
        assert!(matches!(cli.command, Some(CliCommand::AcpStdio { .. })));
    }

    #[test]
    fn doctor_warns_when_sidecar_gateways_are_missing() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let _env = DoctorEnvGuard::clear();
        // Clear PATH so siblings of the test harness are the only candidates;
        // the cargo test binary has no mcp-gateway / acp-gateway next to it.
        let previous = std::env::var_os("PATH");
        unsafe { std::env::set_var("PATH", "") };
        let root = tempfile::tempdir().unwrap();
        let report = run_doctor(
            Some(root.path().join("missing-config.toml")),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();
        assert_eq!(
            report.check("mcp-gateway").unwrap().status,
            DoctorStatus::Warn
        );
        assert_eq!(
            report.check("acp-gateway").unwrap().status,
            DoctorStatus::Warn
        );
        assert!(report
            .check("mcp-gateway")
            .unwrap()
            .detail
            .contains("bobby install --cli"));
        assert!(
            report.check("sidecar-version").is_none(),
            "sidecar-version is omitted when both gateways are missing"
        );
        match previous {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }

    #[test]
    fn cdp_command_parses_port_override() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["bobby", "cdp", "--cdp-port", "9333"]).unwrap();
        match cli.command {
            Some(CliCommand::Cdp {
                cdp_port,
                vision,
                no_vision,
                ..
            }) => {
                assert_eq!(cdp_port, Some(9333));
                assert!(!vision);
                assert!(!no_vision);
            }
            _ => panic!("expected Cdp command"),
        }
    }

    #[test]
    fn doctor_reports_cdp_listen_when_enabled_in_config() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(
            r#"
[cdp]
enabled = true
host = "127.0.0.1"
port = 9333
"#,
        );
        std::fs::write(&config, text).unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();

        let check = report.check("cdp-listen").expect("cdp-listen check");
        assert_eq!(check.status, DoctorStatus::Ok);
        assert!(check.detail.contains("127.0.0.1:9333"));
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_version_reads_stdout_within_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-gateway");
        std::fs::write(&script, "#!/bin/sh\necho 0.0.0\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        assert_eq!(
            onboarding::sidecar_version_within(&script, std::time::Duration::from_secs(30))
                .unwrap(),
            "0.0.0"
        );
    }

    #[test]
    fn doctor_fails_command_journal_torn_tail_without_rewriting() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let journal = root.path().join("storage/journal.jsonl");
        let complete = concat!(
            r#"{"sequence":0,"recordedAt":"2026-07-22T16:31:49.071530Z","commandId":"00000000-0000-4000-8000-000000000001","phase":"accepted","envelope":null,"outcome":null}"#,
            "\n"
        );
        let mut bytes = complete.as_bytes().to_vec();
        bytes.extend_from_slice(br#"{"sequence":1"#);
        std::fs::write(&journal, &bytes).unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            false,
        )
        .unwrap();
        assert_eq!(std::fs::read(&journal).unwrap(), bytes);
        let check = report.check("command-journal").expect("command-journal");
        assert_eq!(check.status, DoctorStatus::Fail);
        assert!(check.detail.contains("torn"), "{check:?}");
        assert!(check.detail.contains("preserve") && check.detail.contains("reconcile"));
    }

    #[test]
    fn doctor_healthz_unreachable_is_ok_not_running() {
        let _lock = DOCTOR_ENV_LOCK.lock().unwrap();
        let env = DoctorEnvGuard::clear();
        env.set(
            "AUTOMATION_RUNTIME_BROWSER_SELECTION",
            r#"{"preference":{"mode":"managedChromium"}}"#,
        );
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let root = tempfile::tempdir().unwrap();
        let config = doctor_config_fixture(root.path());
        let mut text = std::fs::read_to_string(&config).unwrap();
        text = text.replace("port = 17987", &format!("port = {port}"));
        std::fs::write(&config, text).unwrap();

        let report = run_doctor(
            Some(config),
            Some(root.path().join("missing-bootstrap.env")),
            true,
        )
        .unwrap();
        let check = report.check("healthz").expect("healthz");
        assert_eq!(check.status, DoctorStatus::Ok);
        assert!(check.detail.contains("not running"), "{check:?}");
        assert!(report.check("jobs-queue").is_none());
    }
}
