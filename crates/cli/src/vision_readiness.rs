use std::{
    io::Read,
    net::{SocketAddr, TcpStream},
    num::NonZeroU16,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use config::VisionProviderConfig;

#[derive(Debug, Clone)]
pub(crate) struct ReadinessOptions {
    pub(crate) timeout: Duration,
    pub(crate) allow_download: bool,
    pub(crate) allow_start: bool,
    /// Interpreter for the MLX vision server; unset runs `python3` from PATH.
    pub(crate) python: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadinessOutcome {
    Ready {
        provider: String,
        model: String,
    },
    NeedsAction {
        provider: String,
        model: String,
        detail: String,
    },
}

impl ReadinessOutcome {
    pub(crate) fn detail(&self) -> &str {
        match self {
            Self::Ready { .. } => "ready",
            Self::NeedsAction { detail, .. } => detail,
        }
    }
}

pub(crate) fn hugging_face_cache_root() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("HF_HOME") {
        return Ok(PathBuf::from(root).join("hub"));
    }
    Ok(dirs::home_dir()
        .context("home directory unavailable")?
        .join(".cache/huggingface/hub"))
}

pub(crate) fn cached_hugging_face_model(model: &str) -> Result<bool> {
    // A local model directory loads the same way a cached snapshot does.
    if is_model_dir(Path::new(model)) {
        return Ok(true);
    }
    cached_hugging_face_model_at(
        hugging_face_cache_root()?
            .parent()
            .context("Hugging Face cache root has no parent")?,
        model,
    )
}

fn cached_hugging_face_model_at(hf_home: &Path, model: &str) -> Result<bool> {
    let snapshots = hf_home
        .join("hub")
        .join(format!("models--{}", model.replace('/', "--")))
        .join("snapshots");
    let Ok(entries) = std::fs::read_dir(snapshots) else {
        return Ok(false);
    };
    Ok(entries.flatten().any(|entry| is_model_dir(&entry.path())))
}

fn is_model_dir(dir: &Path) -> bool {
    dir.join("config.json").is_file() && dir.join("preprocessor_config.json").is_file()
}

/// Bytes of the weights a cached Hugging Face model loads: the
/// `.safetensors` files of its largest cached snapshot. `None` when no
/// snapshot holds weights.
pub(crate) fn hugging_face_weight_bytes(model: &str) -> Option<u64> {
    hugging_face_weight_bytes_at(&hugging_face_cache_root().ok()?, model)
}

fn hugging_face_weight_bytes_at(hub: &Path, model: &str) -> Option<u64> {
    let snapshots = hub
        .join(format!("models--{}", model.replace('/', "--")))
        .join("snapshots");
    std::fs::read_dir(snapshots)
        .ok()?
        .flatten()
        .filter_map(|snapshot| {
            let bytes = std::fs::read_dir(snapshot.path())
                .ok()?
                .flatten()
                .map(|file| file.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "safetensors")
                })
                // Snapshot files link into the blob store; metadata follows the link.
                .filter_map(|path| std::fs::metadata(path).ok())
                .map(|metadata| metadata.len())
                .sum::<u64>();
            (bytes > 0).then_some(bytes)
        })
        .max()
}

fn hugging_face_download_command(model: &str) -> Result<Command> {
    for binary in ["hf", "huggingface-cli"] {
        if let Some(path) = crate::onboarding::find_sidecar_binary(binary) {
            let mut command = Command::new(path);
            command.arg("download").arg(model);
            return Ok(command);
        }
    }
    anyhow::bail!("Hugging Face downloader not found; install huggingface_hub so hf is on PATH")
}

/// The published interactable-control detector, at the revision the runtime was verified with.
const DETECTOR_REPO: &str = "cavi-ai/bobby-control-detector";
const DETECTOR_REVISION: &str = "88eafaf5e235a83d41a3421e235d9d2bbe264119";
const DETECTOR_FILE: &str = "onnx/model.onnx";

fn cached_detector_model_at(hub: &Path) -> Option<PathBuf> {
    let path = hub
        .join(format!("models--{}", DETECTOR_REPO.replace('/', "--")))
        .join("snapshots")
        .join(DETECTOR_REVISION)
        .join(DETECTOR_FILE);
    path.is_file().then_some(path)
}

/// Downloads the control detector into the Hugging Face cache, unless it is
/// there already, and returns the cached ONNX file.
pub(crate) fn download_detector_model() -> Result<PathBuf> {
    let hub = hugging_face_cache_root()?;
    if let Some(path) = cached_detector_model_at(&hub) {
        return Ok(path);
    }
    let status = hugging_face_download_command(DETECTOR_REPO)?
        .arg(DETECTOR_FILE)
        .arg("--revision")
        .arg(DETECTOR_REVISION)
        .status()
        .with_context(|| format!("failed to download {DETECTOR_REPO}"))?;
    if !status.success() {
        anyhow::bail!("Hugging Face download failed for {DETECTOR_REPO} with {status}");
    }
    cached_detector_model_at(&hub).ok_or_else(|| {
        anyhow::anyhow!("download finished but {DETECTOR_FILE} of {DETECTOR_REPO} is not cached")
    })
}

pub(crate) fn download_and_verify_mlx_model(model: &str) -> Result<()> {
    let status = hugging_face_download_command(model)?
        .status()
        .with_context(|| format!("failed to download {model}"))?;
    if !status.success() {
        anyhow::bail!("Hugging Face download failed for {model} with {status}");
    }
    if !cached_hugging_face_model(model)? {
        anyhow::bail!("download finished but no complete cached snapshot was found for {model}");
    }
    Ok(())
}

pub(crate) fn check_provider_readiness(
    provider_name: &str,
    profile: &VisionProviderConfig,
    options: &ReadinessOptions,
) -> Result<ReadinessOutcome> {
    let provider = provider_name.trim().to_ascii_lowercase();
    if provider == "mlx" {
        if !cached_hugging_face_model(&profile.model)? {
            if options.allow_download {
                download_and_verify_mlx_model(&profile.model)?;
            } else {
                return Ok(ReadinessOutcome::NeedsAction {
                    provider,
                    model: profile.model.clone(),
                    detail: format!(
                        "selected MLX model {} is not cached; run `bobby doctor --fix --download-model`",
                        profile.model
                    ),
                });
            }
        }
        if endpoint_socket(&profile.base_url)
            .is_some_and(|address| TcpStream::connect_timeout(&address, options.timeout).is_ok())
        {
            return Ok(ReadinessOutcome::Ready {
                provider,
                model: profile.model.clone(),
            });
        }
        if !options.allow_start {
            return Ok(ReadinessOutcome::NeedsAction {
                provider,
                model: profile.model.clone(),
                detail: format!(
                    "MLX vision server is not running at {}; `bobby vision connect --activate` starts and tests it",
                    profile.base_url
                ),
            });
        }
        return check_mlx_readiness(profile, options.python.as_deref(), options.timeout);
    }

    let api_key = if let Some(name) = profile
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        match std::env::var(name).ok().filter(|value| !value.is_empty()) {
            Some(value) => Some(value),
            None => {
                return Ok(ReadinessOutcome::NeedsAction {
                    provider,
                    model: profile.model.clone(),
                    detail: format!(
                        "{name} is missing or empty; set it before loading model {}",
                        profile.model
                    ),
                });
            }
        }
    } else {
        None
    };

    let mut probe =
        openai_compatible_models_probe(&provider, profile, api_key.as_deref(), options.timeout);
    if matches!(probe, ProbeResult::Unreachable)
        && options.allow_start
        && provider == "ollama"
        && try_start_ollama(profile, options.timeout)
    {
        probe =
            openai_compatible_models_probe(&provider, profile, api_key.as_deref(), options.timeout);
    }

    match probe {
        ProbeResult::Reachable { models } => {
            if provider == "ollama" {
                if let Some(models) = models {
                    if !ollama_model_listed(&profile.model, &models) {
                        if options.allow_download && pull_ollama_model(&profile.model) {
                            return Ok(ReadinessOutcome::Ready {
                                provider,
                                model: profile.model.clone(),
                            });
                        }
                        let installed = other_installed_tags(&profile.model, &models);
                        let detail = match installed.first() {
                            Some(tag) => format!(
                                "Ollama at {} serves {} but not {}; run `bobby vision connect --provider ollama --model {tag}` or `ollama pull {}`",
                                profile.base_url,
                                installed.join(", "),
                                ollama_tagged(&profile.model),
                                profile.model
                            ),
                            None => format!(
                                "Ollama is running at {} but model {} is not installed; run `ollama pull {}`",
                                profile.base_url, profile.model, profile.model
                            ),
                        };
                        return Ok(ReadinessOutcome::NeedsAction {
                            provider,
                            model: profile.model.clone(),
                            detail,
                        });
                    }
                }
            }
            Ok(ReadinessOutcome::Ready {
                provider,
                model: profile.model.clone(),
            })
        }
        ProbeResult::Unreachable => Ok(ReadinessOutcome::NeedsAction {
            provider: provider.clone(),
            model: profile.model.clone(),
            detail: match provider.as_str() {
                "ollama" => format!(
                    "Ollama is not reachable at {}; run `ollama serve` and ensure model {} is installed",
                    profile.base_url, profile.model
                ),
                "lmstudio" => format!(
                    "LM Studio is not reachable at {}; load {} and start the local server in LM Studio",
                    profile.base_url, profile.model
                ),
                "mlx" => format!(
                    "MLX model {} is cached but not loaded; Bobby must start its managed worker",
                    profile.model
                ),
                _ => format!(
                    "provider {provider} is not reachable at {} for model {}",
                    profile.base_url, profile.model
                ),
            },
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeResult {
    Unreachable,
    Reachable { models: Option<Vec<String>> },
}

pub(crate) fn models_probe_urls(provider: &str, base_url: &str) -> Vec<String> {
    let base = base_url.trim().trim_end_matches('/');
    let base = if provider.eq_ignore_ascii_case("ollama") {
        base.strip_suffix("/v1/chat/completions")
            .or_else(|| base.strip_suffix("/chat/completions"))
            .unwrap_or(base)
    } else {
        base
    };
    if provider.eq_ignore_ascii_case("ollama") && !base.ends_with("/v1") {
        vec![format!("{base}/v1/models"), format!("{base}/api/tags")]
    } else {
        vec![format!("{base}/models")]
    }
}

/// Ollama resolves a model name without a tag to `<name>:latest`.
fn ollama_tagged(name: &str) -> String {
    let name = name.trim();
    let last_segment = name.rsplit('/').next().unwrap_or(name);
    if last_segment.contains(':') {
        name.to_owned()
    } else {
        format!("{name}:latest")
    }
}

fn ollama_untagged(tagged: &str) -> &str {
    tagged.rsplit_once(':').map_or(tagged, |(name, _)| name)
}

pub(crate) fn ollama_model_listed(configured: &str, listed: &[String]) -> bool {
    if configured.trim().is_empty() {
        return false;
    }
    let wanted = ollama_tagged(configured);
    listed.iter().any(|id| ollama_tagged(id) == wanted)
}

/// Installed tags of the configured model other than the one it resolves to.
fn other_installed_tags(configured: &str, listed: &[String]) -> Vec<String> {
    let wanted = ollama_tagged(configured);
    let name = ollama_untagged(&wanted);
    let mut tags: Vec<String> = listed
        .iter()
        .map(|id| ollama_tagged(id))
        .filter(|id| ollama_untagged(id) == name && *id != wanted)
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// The installed tag that serves an untagged model name whose `:latest`
/// Ollama does not have; a name with an explicit tag is never replaced.
pub(crate) fn installed_tag_for_untagged(configured: &str, listed: &[String]) -> Option<String> {
    let configured = configured.trim();
    let last_segment = configured.rsplit('/').next().unwrap_or(configured);
    if configured.is_empty()
        || last_segment.contains(':')
        || ollama_model_listed(configured, listed)
    {
        return None;
    }
    other_installed_tags(configured, listed).into_iter().next()
}

/// The installed tag a running Ollama serves for the profile's untagged
/// model when it does not have the model's `:latest`; never starts Ollama.
pub(crate) fn installed_ollama_tag(profile: &VisionProviderConfig) -> Option<String> {
    if profile
        .model
        .rsplit('/')
        .next()
        .is_some_and(|name| name.contains(':'))
    {
        return None;
    }
    match openai_compatible_models_probe("ollama", profile, None, Duration::from_secs(2)) {
        ProbeResult::Reachable {
            models: Some(listed),
        } => installed_tag_for_untagged(&profile.model, &listed),
        _ => None,
    }
}

/// Memory an Ollama model costs: resident bytes while it is loaded, else its
/// size on disk, which is what loading it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OllamaModelMemory {
    Loaded(u64),
    OnDisk(u64),
}

/// Reads the profile's model from a running Ollama's `/api/ps`, then
/// `/api/tags`; never starts Ollama. `None` when neither lists it.
pub(crate) fn ollama_model_memory(
    profile: &VisionProviderConfig,
    timeout: Duration,
) -> Option<OllamaModelMemory> {
    let base = profile.base_url.trim().trim_end_matches('/');
    let base = base
        .strip_suffix("/v1/chat/completions")
        .or_else(|| base.strip_suffix("/chat/completions"))
        .unwrap_or(base);
    let base = base.strip_suffix("/v1").unwrap_or(base).to_owned();
    let local =
        endpoint_socket(&profile.base_url).is_some_and(|address| address.ip().is_loopback());
    let wanted = ollama_tagged(&profile.model);
    std::thread::spawn(move || {
        let mut builder = reqwest::blocking::Client::builder().timeout(timeout);
        if local {
            builder = builder.no_proxy();
        }
        let client = builder.build().ok()?;
        let size_of = |path: &str| -> Option<u64> {
            let body: serde_json::Value = client
                .get(format!("{base}{path}"))
                .send()
                .ok()?
                .error_for_status()
                .ok()?
                .json()
                .ok()?;
            body.get("models")?.as_array()?.iter().find_map(|model| {
                (ollama_tagged(model.get("name")?.as_str()?) == wanted)
                    .then(|| model.get("size")?.as_u64())
                    .flatten()
            })
        };
        size_of("/api/ps")
            .map(OllamaModelMemory::Loaded)
            .or_else(|| size_of("/api/tags").map(OllamaModelMemory::OnDisk))
    })
    .join()
    .ok()
    .flatten()
}

fn listed_models(body: &str) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if let Some(data) = value.get("data").and_then(|value| value.as_array()) {
        return Some(
            data.iter()
                .filter_map(|model| {
                    model
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .collect(),
        );
    }
    if let Some(models) = value.get("models").and_then(|value| value.as_array()) {
        return Some(
            models
                .iter()
                .filter_map(|model| {
                    model
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .collect(),
        );
    }
    None
}

fn openai_compatible_models_probe(
    provider: &str,
    profile: &VisionProviderConfig,
    api_key: Option<&str>,
    timeout: Duration,
) -> ProbeResult {
    let urls = models_probe_urls(provider, &profile.base_url);
    let local_endpoint =
        endpoint_socket(&profile.base_url).is_some_and(|address| address.ip().is_loopback());
    let api_key = api_key.map(str::to_owned);
    std::thread::spawn(move || {
        let mut builder = reqwest::blocking::Client::builder().timeout(timeout);
        if local_endpoint {
            builder = builder.no_proxy();
        }
        let Ok(client) = builder.build() else {
            return ProbeResult::Unreachable;
        };
        for url in urls {
            let mut request = client.get(&url);
            if let Some(api_key) = api_key.as_deref() {
                request = request.bearer_auth(api_key);
            }
            let Ok(response) = request.send() else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let body = response.text().unwrap_or_default();
            return ProbeResult::Reachable {
                models: listed_models(&body),
            };
        }
        ProbeResult::Unreachable
    })
    .join()
    .unwrap_or(ProbeResult::Unreachable)
}

fn try_start_ollama(profile: &VisionProviderConfig, timeout: Duration) -> bool {
    let Some(address) = endpoint_socket(&profile.base_url) else {
        return false;
    };
    if !address.ip().is_loopback() {
        return false;
    }
    if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
        return true;
    }
    let Some(binary) = crate::onboarding::find_sidecar_binary("ollama") else {
        return false;
    };
    let Ok(mut child) = Command::new(binary)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let _ = child.try_wait();
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn pull_ollama_model(model: &str) -> bool {
    let Some(binary) = crate::onboarding::find_sidecar_binary("ollama") else {
        return false;
    };
    Command::new(binary)
        .arg("pull")
        .arg(model)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .ok()
        .is_some_and(|status| status.success())
}

// A 64 × 64 solid green RGB image.
pub(crate) const VISION_PROBE_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x40, 0x08, 0x02, 0x00, 0x00, 0x00, 0x25, 0x0b, 0xe6,
    0x89, 0x00, 0x00, 0x00, 0x4b, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0xed, 0xcf, 0x41, 0x09, 0x00,
    0x00, 0x08, 0x00, 0xb1, 0xeb, 0x5f, 0x5a, 0x23, 0xf8, 0x16, 0x06, 0x2b, 0xb0, 0x9a, 0x7e, 0x13,
    0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10,
    0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10,
    0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0xb8, 0x2c,
    0xb8, 0xec, 0xf0, 0xe2, 0x71, 0x2a, 0x53, 0x31, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

pub(crate) const WORKBENCH_MODEL_SERVER: &str = "mlx-workbench";

#[derive(serde::Deserialize)]
struct WorkbenchFleet {
    slots: Vec<WorkbenchSlot>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkbenchSlot {
    role: Option<String>,
    enabled: bool,
    port: NonZeroU16,
    model_path: String,
    #[serde(rename = "apiKeySHA256")]
    api_key_digest: Option<serde::de::IgnoredAny>,
}

pub(crate) fn resolve_model_server_url(
    provider: &str,
    model: &str,
    configured: Option<&str>,
) -> Result<Option<String>> {
    if !provider.eq_ignore_ascii_case("mlx") {
        return Ok(None);
    }
    if configured != Some(WORKBENCH_MODEL_SERVER) {
        return Ok(configured.map(str::to_owned));
    }
    let path = dirs::data_dir()
        .context("user application data directory is unavailable")?
        .join("mlx-workbench/endpoint-fleet.json");
    workbench_model_server_url(&path, model).map(Some)
}

fn workbench_model_server_url(path: &Path, model: &str) -> Result<String> {
    const MAX_FLEET_BYTES: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FLEET_BYTES + 1).read_to_end(&mut bytes))
        .context("could not read the saved MLX Workbench endpoint fleet")?;
    ensure!(
        bytes.len() as u64 <= MAX_FLEET_BYTES,
        "saved MLX Workbench endpoint fleet is too large"
    );
    let [fleet]: [WorkbenchFleet; 1] =
        serde_json::from_slice(&bytes).context("invalid saved MLX Workbench endpoint fleet")?;
    let mut slots = fleet
        .slots
        .iter()
        .filter(|slot| slot.role.as_deref() == Some("vision"));
    let slot = slots.next().context("MLX Workbench has no Vision slot")?;
    ensure!(
        slots.next().is_none(),
        "MLX Workbench has multiple Vision slots"
    );
    ensure!(slot.enabled, "the MLX Workbench Vision slot is disabled");
    ensure!(
        !model.is_empty() && slot.model_path == model,
        "[vision.providers.mlx].model must match the MLX Workbench Vision slot's model path"
    );
    ensure!(
        slot.api_key_digest.is_none(),
        "the MLX Workbench Vision slot requires an unsupported API key"
    );
    ensure!(
        fleet
            .slots
            .iter()
            .filter(|entry| entry.port == slot.port)
            .count()
            == 1,
        "the MLX Workbench Vision slot shares its port with another slot"
    );
    Ok(format!("http://127.0.0.1:{}", slot.port))
}

pub(crate) fn check_provider_or_model_server_readiness(
    provider: &str,
    profile: &VisionProviderConfig,
    model_server: Option<&str>,
    model_server_timeout: Duration,
    options: &ReadinessOptions,
) -> Result<ReadinessOutcome> {
    match resolve_model_server_url(provider, &profile.model, model_server)? {
        Some(url) => Ok(check_model_server_readiness(
            &url,
            &profile.model,
            model_server_timeout,
        )),
        None => check_provider_readiness(provider, profile, options),
    }
}

pub(crate) fn check_model_server_readiness(
    url: &str,
    model: &str,
    timeout: Duration,
) -> ReadinessOutcome {
    let endpoint = format!("{}/v1/chat/completions", url.trim().trim_end_matches('/'));
    let model_name = model.to_owned();
    let probe = std::thread::spawn(move || probe_model_inference(&endpoint, &model_name, timeout))
        .join()
        .unwrap_or_else(|_| Err("model inference probe stopped unexpectedly".into()));
    match probe {
        Ok(()) => ReadinessOutcome::Ready {
            provider: "mlx".to_owned(),
            model: model.to_owned(),
        },
        Err(detail) => ReadinessOutcome::NeedsAction {
            provider: "mlx".to_owned(),
            model: model.to_owned(),
            detail,
        },
    }
}

fn probe_model_inference(endpoint: &str, model: &str, timeout: Duration) -> Result<(), String> {
    const RESPONSE_LIMIT: u64 = 64 * 1024;
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if endpoint_socket(endpoint).is_some_and(|address| address.ip().is_loopback()) {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|_| "could not build the model inference probe")?;
    let image = format!("data:image/png;base64,{}", BASE64.encode(VISION_PROBE_PNG));
    let response = client
        .post(endpoint)
        .json(&serde_json::json!({
            "model":model,"max_tokens":16,"temperature":0,
            "messages":[{"role":"user","content":[
                {"type":"image_url","image_url":{"url":image}},
                {"type":"text","text":"What color fills this image? Reply with just the color."}
            ]}]
        }))
        .send()
        .map_err(|error| {
            if error.is_timeout() {
                "model server inference timed out"
            } else {
                "model server is not reachable at the configured endpoint"
            }
        })?;
    if !response.status().is_success() {
        return Err(format!(
            "model server inference returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut bytes = Vec::new();
    response
        .take(RESPONSE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "model server inference response could not be read")?;
    if bytes.len() as u64 > RESPONSE_LIMIT {
        return Err("model server inference response exceeded the probe limit".into());
    }
    let reply: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| "model server inference returned invalid JSON")?;
    if reply
        .pointer("/choices/0/message/content")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|content| {
            content
                .trim_matches(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
                .eq_ignore_ascii_case("green")
        })
    {
        Ok(())
    } else {
        Err("model server did not identify the color of the probe image".into())
    }
}

/// Starts the MLX vision server itself and waits for it to accept connections:
/// a proxy binds before its server has loaded anything, so it proves nothing.
fn check_mlx_readiness(
    profile: &VisionProviderConfig,
    python: Option<&Path>,
    timeout: Duration,
) -> Result<ReadinessOutcome> {
    let address = endpoint_socket(&profile.base_url).with_context(|| {
        format!(
            "MLX base_url {} is not a loopback address bobby can start",
            profile.base_url
        )
    })?;
    let mut server = crate::spawn_vision_server(
        &profile.base_url,
        "mlx-vlm",
        &profile.model,
        None,
        None,
        None,
        python,
    )?;
    let deadline = Instant::now() + timeout;
    loop {
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
            return Ok(ReadinessOutcome::Ready {
                provider: "mlx".to_string(),
                model: profile.model.clone(),
            });
        }
        if let Some(status) = server.child.try_wait()? {
            anyhow::bail!(
                "MLX vision server exited before loading {}: {status}",
                profile.model
            );
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "MLX model {} did not become ready at {} within {} second(s)",
                profile.model,
                profile.base_url,
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn endpoint_socket(base_url: &str) -> Option<SocketAddr> {
    let url = url::Url::parse(base_url).ok()?;
    let port = url.port_or_known_default()?;
    match url.host()? {
        url::Host::Ipv4(ip) => Some(SocketAddr::new(ip.into(), port)),
        url::Host::Ipv6(ip) => Some(SocketAddr::new(ip.into(), port)),
        url::Host::Domain(name) if name.eq_ignore_ascii_case("localhost") => {
            Some(SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::VisionProviderConfig;
    use std::time::Duration;

    #[test]
    fn workbench_model_server_rejects_invalid_vision_slots() {
        use serde_json::json;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("endpoint-fleet.json");
        let model = "/models/vision";
        let vision = json!({"role": "vision", "enabled": true, "port": 20001, "modelPath": model});
        let save_slots = |slots| {
            std::fs::write(&path, json!([{"slots": slots}]).to_string()).unwrap();
        };
        assert!(workbench_model_server_url(&path, model).is_err());
        save_slots(vec![vision.clone()]);
        assert!(workbench_model_server_url(&path, "/other/vision").is_err());
        save_slots(vec![vision.clone(), vision.clone()]);
        assert!(workbench_model_server_url(&path, model).is_err());
        for (field, value) in [
            ("role", json!("general")),
            ("enabled", json!(false)),
            ("port", json!(0)),
            ("port", json!(65536)),
            ("apiKeySHA256", json!("digest")),
        ] {
            let mut slot = vision.clone();
            slot[field] = value;
            save_slots(vec![slot]);
            assert!(workbench_model_server_url(&path, model).is_err(), "{field}");
        }
    }

    #[test]
    fn vision_readiness_cache_requires_model_and_preprocessor_configs() {
        let root = tempfile::tempdir().unwrap();
        let model = "mlx-community/example-selected";
        let snapshot = root
            .path()
            .join("hub/models--mlx-community--example-selected/snapshots/revision");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("config.json"), "{}").unwrap();

        assert!(!cached_hugging_face_model_at(root.path(), model).unwrap());

        std::fs::write(snapshot.join("preprocessor_config.json"), "{}").unwrap();
        assert!(cached_hugging_face_model_at(root.path(), model).unwrap());
    }

    #[test]
    fn vision_readiness_external_provider_names_provider_specific_action() {
        let ollama = VisionProviderConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "llava".into(),
            api_key_env: None,
        };
        let lmstudio = VisionProviderConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "local-model".into(),
            api_key_env: None,
        };
        let options = ReadinessOptions {
            timeout: Duration::from_millis(10),
            allow_download: false,
            allow_start: false,
            python: None,
        };

        let ollama = check_provider_readiness("ollama", &ollama, &options).unwrap();
        let lmstudio = check_provider_readiness("lmstudio", &lmstudio, &options).unwrap();

        assert!(ollama.detail().contains("ollama serve"));
        assert!(lmstudio.detail().contains("load local-model"));
        assert!(lmstudio.detail().contains("LM Studio"));

        let openai = VisionProviderConfig {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o-mini".into(),
            api_key_env: Some("BOBBY_TEST_MISSING_OPENAI_KEY".into()),
        };
        let openai = check_provider_readiness("openai", &openai, &options).unwrap();
        assert!(openai.detail().contains("BOBBY_TEST_MISSING_OPENAI_KEY"));
    }

    #[tokio::test]
    async fn external_readiness_is_safe_inside_the_cli_async_runtime() {
        let profile = VisionProviderConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "llava".into(),
            api_key_env: None,
        };
        let outcome = check_provider_readiness(
            "ollama",
            &profile,
            &ReadinessOptions {
                timeout: Duration::from_millis(10),
                allow_download: false,
                allow_start: false,
                python: None,
            },
        )
        .unwrap();
        assert!(matches!(outcome, ReadinessOutcome::NeedsAction { .. }));
    }

    #[test]
    fn ollama_host_only_base_probes_openai_v1_models() {
        assert_eq!(
            models_probe_urls("ollama", "http://127.0.0.1:11434"),
            vec![
                "http://127.0.0.1:11434/v1/models".to_string(),
                "http://127.0.0.1:11434/api/tags".to_string(),
            ]
        );
        assert_eq!(
            models_probe_urls("ollama", "http://127.0.0.1:11434/v1"),
            vec!["http://127.0.0.1:11434/v1/models".to_string()]
        );
        assert_eq!(
            models_probe_urls("ollama", "http://127.0.0.1:11434/v1/chat/completions"),
            vec![
                "http://127.0.0.1:11434/v1/models".to_string(),
                "http://127.0.0.1:11434/api/tags".to_string(),
            ]
        );
        assert_eq!(
            models_probe_urls("openai", "https://api.openai.com/v1"),
            vec!["https://api.openai.com/v1/models".to_string()]
        );
    }

    #[test]
    fn ollama_model_listed_matches_the_tag_ollama_resolves() {
        let listed = ["llava:7b".to_string(), "qwen3.8:27b-mlx".to_string()];
        assert!(!ollama_model_listed("llava", &listed));
        assert!(ollama_model_listed("llava:7b", &listed));
        assert!(!ollama_model_listed("llava:13b", &listed));
        assert!(!ollama_model_listed("llama3.1", &listed));
        assert!(ollama_model_listed("llava", &["llava:latest".to_string()]));
        assert!(ollama_model_listed("llava:latest", &["llava".to_string()]));
        assert!(ollama_model_listed(
            "localhost:5000/team/llava",
            &["localhost:5000/team/llava:latest".to_string()]
        ));
    }

    #[test]
    fn an_untagged_model_adopts_an_installed_tag_and_a_tagged_one_never_does() {
        let listed = [
            "qwen3:8b".to_string(),
            "llava:7b".to_string(),
            "llava:13b".to_string(),
        ];
        assert_eq!(
            installed_tag_for_untagged("llava", &listed).as_deref(),
            Some("llava:13b")
        );
        assert_eq!(installed_tag_for_untagged("llava:34b", &listed), None);
        assert_eq!(installed_tag_for_untagged("bakllava", &listed), None);
        assert_eq!(
            installed_tag_for_untagged("llava", &["llava:latest".to_string()]),
            None
        );
    }

    /// Serves one `GET /v1/models` request with `body` and returns its address.
    fn serve_v1_models_once(
        body: &'static str,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut chunk = [0_u8; 256];
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            let request = String::from_utf8_lossy(&request);
            assert!(
                request.contains("GET /v1/models"),
                "host-only ollama base must probe /v1/models, got {request}"
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        (address, server)
    }

    fn ollama_readiness(address: std::net::SocketAddr, model: &str) -> ReadinessOutcome {
        let profile = VisionProviderConfig {
            base_url: format!("http://{address}"),
            model: model.into(),
            api_key_env: None,
        };
        check_provider_readiness(
            "ollama",
            &profile,
            &ReadinessOptions {
                timeout: Duration::from_secs(2),
                allow_download: false,
                allow_start: false,
                python: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn ollama_host_only_readiness_succeeds_against_v1_models() {
        let (address, server) =
            serve_v1_models_once(r#"{"object":"list","data":[{"id":"llava:7b"}]}"#);
        let outcome = ollama_readiness(address, "llava:7b");
        assert!(
            matches!(
                outcome,
                ReadinessOutcome::Ready { ref model, .. } if model == "llava:7b"
            ),
            "{outcome:?}"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn a_model_server_must_complete_the_configured_vision_request() {
        use test_site::{FixtureSite, Route};
        let model_path = "/v1/models";
        let completion_path = "/v1/chat/completions";
        for (body, ready) in [
            (r#"{"choices":[]}"#, false),
            (r#"{"choices":[{"message":{"content":"OK"}}]}"#, false),
            (r#"{"choices":[{"message":{"content":"Blue"}}]}"#, false),
            (r#"{"choices":[{"message":{"content":"Green."}}]}"#, true),
        ] {
            let site = FixtureSite::spawn(vec![
                (
                    model_path,
                    Route::Raw {
                        content_type: "application/json",
                        body: r#"{"data":[{"id":"test/vision-model"}]}"#.into(),
                    },
                ),
                (
                    completion_path,
                    Route::Raw {
                        content_type: "application/json",
                        body: body.into(),
                    },
                ),
            ])
            .await;
            let outcome = check_model_server_readiness(
                &site.url(""),
                "test/vision-model",
                Duration::from_secs(2),
            );
            assert_eq!(
                matches!(outcome, ReadinessOutcome::Ready { .. }),
                ready,
                "{outcome:?}"
            );
            let bodies = site.bodies(completion_path);
            assert_eq!(bodies.len(), 1);
            let request: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
            assert_eq!(request["model"], "test/vision-model");
            assert!(request["messages"][0]["content"][0]["image_url"]["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/png;base64,")));
        }
    }

    #[test]
    fn an_untagged_model_ollama_does_not_serve_is_not_ready_and_names_the_installed_tag() {
        let (address, server) =
            serve_v1_models_once(r#"{"object":"list","data":[{"id":"llava:7b"}]}"#);
        let outcome = ollama_readiness(address, "llava");
        let ReadinessOutcome::NeedsAction { detail, .. } = &outcome else {
            panic!("an untagged model resolves to :latest, which is not served: {outcome:?}");
        };
        assert!(detail.contains("not llava:latest"), "{detail}");
        assert!(detail.contains("--model llava:7b"), "{detail}");
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn weight_bytes_sum_the_largest_snapshots_linked_safetensors() {
        let hub = tempfile::tempdir().unwrap();
        let model = hub.path().join("models--org--text-model");
        let blobs = model.join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        for (name, bytes) in [("a", 300), ("b", 200), ("c", 50), ("config", 7)] {
            std::fs::write(blobs.join(name), vec![0_u8; bytes]).unwrap();
        }
        let link = |snapshot: &str, file: &str, blob: &str| {
            let directory = model.join("snapshots").join(snapshot);
            std::fs::create_dir_all(&directory).unwrap();
            std::os::unix::fs::symlink(blobs.join(blob), directory.join(file)).unwrap();
        };
        link("new", "model-1.safetensors", "a");
        link("new", "model-2.safetensors", "b");
        link("new", "config.json", "config");
        link("old", "model.safetensors", "c");

        assert_eq!(
            hugging_face_weight_bytes_at(hub.path(), "org/text-model"),
            Some(500)
        );
        assert_eq!(
            hugging_face_weight_bytes_at(hub.path(), "org/other-model"),
            None
        );
    }

    /// Answers each request with the body for its path, `{"models":[]}` for
    /// any other, until `requests` have been served.
    fn serve_ollama(
        routes: &'static [(&'static str, &'static str)],
        requests: usize,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 256];
                    let read = stream.read(&mut chunk).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                }
                let request = String::from_utf8_lossy(&request);
                let body = routes
                    .iter()
                    .find(|(path, _)| request.starts_with(&format!("GET {path} ")))
                    .map_or(r#"{"models":[]}"#, |(_, body)| body);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (address, server)
    }

    fn memory_of(address: std::net::SocketAddr, model: &str) -> Option<OllamaModelMemory> {
        ollama_model_memory(
            &VisionProviderConfig {
                base_url: format!("http://{address}/v1"),
                model: model.into(),
                api_key_env: None,
            },
            Duration::from_secs(2),
        )
    }

    #[test]
    fn a_loaded_ollama_model_reports_its_resident_bytes() {
        let (address, server) = serve_ollama(
            &[(
                "/api/ps",
                r#"{"models":[{"name":"other:7b","size":1},{"name":"qwen:27b","size":18200000000}]}"#,
            )],
            1,
        );
        assert_eq!(
            memory_of(address, "qwen:27b"),
            Some(OllamaModelMemory::Loaded(18_200_000_000))
        );
        server.join().unwrap();
    }

    #[test]
    fn an_unloaded_ollama_model_reports_its_size_on_disk() {
        let (address, server) = serve_ollama(
            &[(
                "/api/tags",
                r#"{"models":[{"name":"llava:latest","size":4700000000}]}"#,
            )],
            2,
        );
        assert_eq!(
            memory_of(address, "llava"),
            Some(OllamaModelMemory::OnDisk(4_700_000_000))
        );
        server.join().unwrap();
    }

    #[test]
    fn a_model_ollama_does_not_list_has_no_memory() {
        let (address, server) = serve_ollama(&[], 2);
        assert_eq!(memory_of(address, "missing:1b"), None);
        server.join().unwrap();
    }
}
