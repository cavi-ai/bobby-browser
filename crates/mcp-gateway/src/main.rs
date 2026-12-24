use std::path::Path;
use std::sync::Arc;

use artifact_store::ArtifactStore;

use config::AppConfig;
use interface_core::{
    ArtifactOwnershipLimits, ArtifactReader, AuthorityStore, EventStore, SessionOwnershipRegistry,
};
use mcp_gateway::{ArtifactResources, Server};
use sdk_core::{AuthenticatedRuntime, RuntimeService};
use sha2::{Digest, Sha256};
use types::{Capability, PrincipalId};
use uuid::Uuid;

const MIN_BEARER_BYTES: usize = 32;
const MAX_BEARER_BYTES: usize = 505;

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // Stdout is the protocol channel, so the gateway can never use the
    // standard observability init; stderr logging activates only when the
    // operator sets RUST_LOG.
    let _telemetry = observability::init_stdio();
    if let Err(error) = run().await {
        eprintln!("mcp gateway failed: {error}");
        std::process::exit(1);
    }
}

async fn run() -> anyhow::Result<()> {
    let owner = std::env::var("BOBBY_RUNTIME_URL").ok().or_else(|| {
        let bearer = std::env::var("AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN").ok()?;
        config::bobby_config_dir()
            .and_then(|dir| gateway_transport::live_owner_origin(&dir, &bearer))
    });
    if let Some(origin) = owner {
        let bearer = required_env("AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN")?;
        gateway_transport::connect(
            &origin,
            "mcp",
            &bearer,
            tokio::io::stdin(),
            tokio::io::stdout(),
        )
        .await?;
        // Tokio's stdin reader can hold an uncancellable blocking read after
        // the owner closes. The adapter owns no runtime resources to drain.
        std::process::exit(0);
    }
    let handle = explicit_startup_handle().await?;
    let config_path = std::env::var_os("BOBBY_BROWSER_CONFIG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("./config.toml"));
    let mut config = AppConfig::load(&config_path).map_err(|error| {
        anyhow::anyhow!(
            "failed to load config from {}: {error}",
            config_path.display()
        )
    })?;
    config.validate().map_err(anyhow::Error::msg)?;
    let (selection, _source) = firefox_companion::selection::resolve_browser_selection()?;
    // Mirror `bobby serve`: a durable profile identity (Firefox companion
    // enrollment, a named Chromium profile, or managed Chromium's shared
    // `managed-chromium` identity) promotes verified intent outcomes into the
    // shared context store. Agents run over stdio, so without this the
    // remembered-site path was serve-only.
    let durable_profile_id = selection.preference.durable_profile_id().map(str::to_owned);
    if durable_profile_id.is_some() && config.context.dir.is_none() {
        config.context.dir = Some(
            config::default_context_dir()
                .ok_or_else(|| anyhow::anyhow!("config directory unavailable"))?,
        );
    }
    // Warm the companion like `bobby serve`: cold compose only binds for the
    // first session's 30s discovery window, which never aligns with an
    // already-paired extension's reconnect schedule.
    let factory = firefox_companion::selection::compose_worker_factory_warm(&config, selection)?;
    let runtime = match durable_profile_id.as_deref() {
        Some(profile_id) => {
            RuntimeService::build_with_context_promotion(&config, Arc::clone(&factory), profile_id)
                .await
        }
        None => RuntimeService::build_with_worker_factory(&config, Arc::clone(&factory)).await,
    }
    .map_err(anyhow::Error::new)?;
    if !handle.is_valid_at(types::WireTimestamp::now()) {
        anyhow::bail!("startup credential expired during runtime construction");
    }
    let artifact_records = config.interface.max_event_retention;
    let artifact_max_bytes = config
        .browser
        .max_artifact_bytes
        .max(config.http.max_download_bytes);
    let artifact_bytes = u64::try_from(artifact_max_bytes)?
        .checked_mul(u64::try_from(artifact_records)?)
        .ok_or_else(|| anyhow::anyhow!("artifact ownership byte bound overflow"))?;
    let (ownership, recorder) = SessionOwnershipRegistry::bounded(config.browser.max_active);
    let artifact_store = ArtifactStore::new(
        config.browser.artifacts_dir.clone(),
        artifact_max_bytes,
        config.browser.max_screenshot_dimension,
    );
    let artifact_reader = ArtifactReader::new(
        artifact_store.clone(),
        ownership,
        artifact_max_bytes,
        ArtifactOwnershipLimits {
            max_records: artifact_records,
            max_bytes: artifact_bytes,
        },
    )?;
    let resources = ArtifactResources::production(
        artifact_reader,
        artifact_store,
        config.browser.downloads_dir.clone(),
        config.http.max_download_bytes,
        artifact_records,
    );
    let operational_metrics = runtime.operational_metrics();
    let authenticated = Arc::new(AuthenticatedRuntime::with_session_ownership(
        runtime.clone(),
        handle.clone(),
        recorder,
    ));
    let mut server = Server::production(
        authenticated,
        EventStore::new(config.interface.max_event_retention),
        resources,
    )
    .with_eval_fixture(gateway_transport::mcp_eval_fixture_requested())
    .with_success_screenshots(config.mcp.success_screenshots)
    .with_workflow_dirs(config.mcp.workflow_search_dirs());
    if let Some(configured) = config.mcp.startup_toolset.as_deref() {
        // A typo here is worth failing on: config is edited deliberately, and
        // silently serving the full surface would look like the setting worked.
        let toolset = mcp_gateway::Toolset::parse(configured.trim()).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid [mcp] startup_toolset {configured:?}: \
                 expected one of full, explore, act, intent, verify"
            )
        })?;
        server = server.with_startup_toolset(toolset);
    }
    let (job_port, scheduler) = match broker_jobs_for_stdio(&config).await {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!(%error, "mcp-stdio jobs disabled: scheduler failed to start");
            (None, None)
        }
    };
    if let Some(job_port) = job_port {
        server = server.with_jobs(job_port);
    }
    let _scheduler_run = scheduler.map(|scheduler| {
        tokio::spawn(async move {
            if let Err(error) = scheduler.run().await {
                tracing::warn!(%error, "mcp-stdio job scheduler stopped");
            }
        })
    });
    runtime.sessions.activate_ledger().await;
    let served = server.serve(tokio::io::stdin(), tokio::io::stdout()).await;
    write_metrics_snapshot_if_configured(&operational_metrics);
    // Firefox's RemoteAgent allows one active WebDriver session per browser
    // and keeps it past connection loss, so an unended session makes every
    // later launch fail with "Maximum number of active sessions" until the
    // browser restarts. `bobby serve` ends it on shutdown; stdio must too —
    // it is the path agents actually run, and it exits on every host restart.
    factory.shutdown().await;
    served?;
    Ok(())
}

/// `BOBBY_METRICS_SNAPSHOT_PATH` asks the gateway to dump the operational
/// metrics snapshot to a file when the host closes the stdio session. The
/// snapshot is counters and histograms only — never prompts, values, or
/// URLs — so operators and tooling can read it safely. A dump
/// failure is logged and never fails the shutdown.
fn write_metrics_snapshot_if_configured(metrics: &observability::OperationalMetrics) {
    let Some(path) = std::env::var_os("BOBBY_METRICS_SNAPSHOT_PATH") else {
        return;
    };
    if let Err(error) = write_metrics_snapshot(Path::new(&path), metrics) {
        tracing::warn!(%error, "metrics snapshot dump failed");
    }
}

fn write_metrics_snapshot(
    path: &Path,
    metrics: &observability::OperationalMetrics,
) -> anyhow::Result<()> {
    let snapshot = metrics.snapshot();
    let body = serde_json::to_vec_pretty(&snapshot)?;
    std::fs::write(path, body)?;
    Ok(())
}

async fn broker_jobs_for_stdio(
    config: &AppConfig,
) -> anyhow::Result<(
    Option<std::sync::Arc<dyn mcp_gateway::JobPort>>,
    Option<std::sync::Arc<task_scheduler::JobScheduler>>,
)> {
    let scheduler = mcp_gateway::InProcessJobPort::from_scheduler(
        task_scheduler::JobScheduler::from_config(
            task_scheduler::SchedulerConfig::default()
                .with_journal_path(config.storage.scheduler_journal_path.clone())
                .with_drain_timeout(config.server.shutdown_timeout_ms),
        )
        .await
        .map_err(anyhow::Error::new)?,
    );
    let (port, scheduler) = scheduler;
    Ok((Some(std::sync::Arc::new(port) as _), Some(scheduler)))
}

async fn explicit_startup_handle() -> anyhow::Result<interface_core::CapabilityHandle> {
    let token_hash = {
        let bearer = required_env("AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN")?;
        if !(MIN_BEARER_BYTES..=MAX_BEARER_BYTES).contains(&bearer.len())
            || !bearer.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        {
            anyhow::bail!("startup bearer is invalid");
        }
        <[u8; 32]>::from(Sha256::digest(bearer.as_bytes()))
    };
    let principal = required_env("AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL")?;
    let principal = PrincipalId::from_uuid(
        Uuid::parse_str(&principal).map_err(|_| anyhow::anyhow!("startup principal is invalid"))?,
    );
    let capabilities = required_env("AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES")?
        .split(',')
        .map(str::trim)
        .map(parse_capability)
        .collect::<anyhow::Result<Vec<_>>>()?;
    if capabilities.is_empty() {
        anyhow::bail!("startup capabilities must be explicit and nonempty");
    }
    let expires_at = types::WireTimestamp::parse_rfc3339(&required_env(
        "AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT",
    )?)
    .map_err(|_| anyhow::anyhow!("startup expiry is invalid"))?;
    if expires_at <= types::WireTimestamp::now() {
        anyhow::bail!("startup credential is expired");
    }
    AuthorityStore::with_capacity(1)
        .enroll_hash(token_hash, principal, capabilities, expires_at)
        .await
        .map_err(|_| anyhow::anyhow!("startup authority enrollment failed"))
}

fn required_env(name: &'static str) -> anyhow::Result<String> {
    std::env::var(name).map_err(|_| anyhow::anyhow!("explicit startup authority input is required"))
}

fn parse_capability(value: &str) -> anyhow::Result<Capability> {
    value.parse().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use jiff::SignedDuration as Duration;
    use tokio::sync::Mutex;

    use super::*;

    static ENVIRONMENT: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
    const SECRET: &str = "production-bootstrap-secret-000000000000000000000";

    #[tokio::test(flavor = "current_thread")]
    async fn startup_credential_is_immediately_reduced_to_a_redacted_handle() {
        let _guard = ENVIRONMENT.lock().await;
        std::env::set_var("AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN", SECRET);
        std::env::set_var(
            "AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL",
            "10000000-0000-0000-0000-000000000046",
        );
        std::env::set_var(
            "AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES",
            "session:read,artifact:read",
        );
        std::env::set_var(
            "AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT",
            (types::WireTimestamp::now() + Duration::from_hours(1)).rfc3339_seconds(),
        );

        let handle = explicit_startup_handle().await.unwrap();
        let diagnostic = format!("{handle:?}");
        assert!(handle.is_valid_at(types::WireTimestamp::now()));
        assert!(!diagnostic.contains(SECRET));

        for name in [
            "AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN",
            "AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL",
            "AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES",
            "AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT",
        ] {
            std::env::remove_var(name);
        }
    }

    #[test]
    fn startup_capability_parser_accepts_only_the_canonical_wire_vocabulary() {
        assert!(matches!(
            parse_capability("browser:mutate"),
            Ok(Capability::BrowserMutate)
        ));
        assert!(parse_capability("browser:* ").is_err());
    }

    #[test]
    fn metrics_snapshot_dump_writes_the_counter_snapshot() {
        let metrics = observability::OperationalMetrics::default();
        metrics.record_intent_resolution(
            observability::IntentMetricKind::Fill,
            observability::ResolutionSource::VisionFallback,
        );
        metrics.record_verification(observability::VerificationMetricResult::Accepted);
        let path = std::env::temp_dir().join(format!("bobby-metrics-{}.json", Uuid::new_v4()));

        write_metrics_snapshot(&path, &metrics).unwrap();

        let body: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(body["intent"]["total"], 1);
        assert_eq!(body["intent"]["visionFallback"], 1);
        assert_eq!(body["verification"]["accepted"], 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn metrics_snapshot_dump_is_a_no_op_without_the_env_var() {
        let _guard = ENVIRONMENT.lock().await;
        std::env::remove_var("BOBBY_METRICS_SNAPSHOT_PATH");
        let metrics = observability::OperationalMetrics::default();
        // Unset env: returns without touching the filesystem.
        write_metrics_snapshot_if_configured(&metrics);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn metrics_snapshot_dump_honors_the_env_var() {
        let _guard = ENVIRONMENT.lock().await;
        let path = std::env::temp_dir().join(format!("bobby-metrics-{}.json", Uuid::new_v4()));
        std::env::set_var("BOBBY_METRICS_SNAPSHOT_PATH", &path);
        let metrics = observability::OperationalMetrics::default();
        metrics.record_workflow_call(observability::WorkflowCallClass::Mutation);

        write_metrics_snapshot_if_configured(&metrics);

        let body: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(body["workflowCalls"]["mutation"], 1);
        std::env::remove_var("BOBBY_METRICS_SNAPSHOT_PATH");
        let _ = std::fs::remove_file(&path);
    }
}
