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
        #[arg(long)]
        training_data_dir: Option<PathBuf>,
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
mod tests;
