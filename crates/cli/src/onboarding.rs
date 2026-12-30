//! Agent onboarding: `bobby init --emit` client config fragments, the
//! `bobby doctor` MCP handshake check, `bobby mcp-stdio` (zero-wiring MCP
//! entrypoint), and the `bobby install` interactive installer.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::ValueEnum;
use dialoguer::{theme::ColorfulTheme, Confirm, MultiSelect, Select};

use crate::vision_readiness::{cached_hugging_face_model, download_and_verify_mlx_model};

/// Agent host config dialect for `bobby init --emit`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EmitFormat {
    /// Claude Code project `.mcp.json` (`mcpServers`).
    Claude,
    /// Zed `settings.json` (`context_servers`).
    Zed,
    /// VS Code `.vscode/mcp.json` (`servers`).
    Vscode,
    /// Generic MCP JSON fragment (same shape as Claude's).
    Json,
    /// OpenShell sandbox MCP client JSON (streamable HTTP to host bobby).
    Openshell,
}

const GATEWAY_COMMAND: &str = if cfg!(windows) {
    "mcp-gateway.exe"
} else {
    "mcp-gateway"
};

const ACP_GATEWAY_COMMAND: &str = if cfg!(windows) {
    "acp-gateway.exe"
} else {
    "acp-gateway"
};

fn bootstrap_env_placeholders() -> serde_json::Value {
    serde_json::json!({
        "AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN": "${AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN}",
        "AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL": "${AUTOMATION_RUNTIME_BOOTSTRAP_PRINCIPAL}",
        "AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES": "${AUTOMATION_RUNTIME_BOOTSTRAP_CAPABILITIES}",
        "AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT": "${AUTOMATION_RUNTIME_BOOTSTRAP_EXPIRES_AT}",
    })
}

/// Render the MCP client config fragment for one agent host. The fragment
/// never carries the credential itself: each host expands `${VAR}` from its
/// own environment, which is where `bootstrap.env` is expected to be sourced.
pub fn emit_mcp_config(format: EmitFormat) -> String {
    match format {
        EmitFormat::Openshell => {
            return crate::openshell::emit_mcp_config(&crate::openshell::PackOptions::default());
        }
        EmitFormat::Claude | EmitFormat::Json => {}
        EmitFormat::Vscode | EmitFormat::Zed => {}
    }
    let fragment = match format {
        EmitFormat::Claude | EmitFormat::Json => serde_json::json!({
            "mcpServers": {
                "bobby-browser": {
                    "command": GATEWAY_COMMAND,
                    "env": bootstrap_env_placeholders(),
                }
            }
        }),
        EmitFormat::Vscode => serde_json::json!({
            "servers": {
                "bobby-browser": {
                    "type": "stdio",
                    "command": GATEWAY_COMMAND,
                    "env": bootstrap_env_placeholders(),
                }
            }
        }),
        EmitFormat::Zed => serde_json::json!({
            "context_servers": {
                "bobby-browser": {
                    "command": {
                        "path": GATEWAY_COMMAND,
                        "args": [],
                        "env": bootstrap_env_placeholders(),
                    }
                }
            }
        }),
        EmitFormat::Openshell => unreachable!("openshell returned above"),
    };
    serde_json::to_string_pretty(&fragment).expect("emitted config is serializable")
}

pub struct HandshakeReport {
    pub tools: usize,
    pub bytes: usize,
    pub server_version: String,
}

/// Resolve the gateway binary: a sibling of the current executable first
/// (workspace `target/` layouts keep them together), then PATH.
fn resolve_gateway() -> Result<PathBuf> {
    resolve_sibling_or_path(GATEWAY_COMMAND)
}

fn resolve_acp_gateway() -> Result<PathBuf> {
    resolve_sibling_or_path(ACP_GATEWAY_COMMAND)
}

fn resolve_sibling_or_path(command: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    sibling_or_on_path(exe.as_deref(), path.as_deref(), command)
        .ok_or_else(|| anyhow!("{command} not found next to the bobby binary or on PATH"))
}

/// A symlinked bobby takes the sidecar installed beside its target before one
/// beside the link or on PATH, so it never pairs with another install's build.
fn sibling_or_on_path(
    exe: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
    command: &str,
) -> Option<PathBuf> {
    let target = exe.and_then(|exe| std::fs::canonicalize(exe).ok());
    let beside = target
        .as_deref()
        .into_iter()
        .chain(exe)
        .filter_map(Path::parent)
        .map(|dir| dir.join(command));
    let on_path = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(command));
    beside.chain(on_path).find(|candidate| candidate.is_file())
}

/// Absolute path to a sidecar binary next to bobby or on PATH, if present.
pub fn find_sidecar_binary(command: &str) -> Option<PathBuf> {
    resolve_sibling_or_path(command).ok()
}

/// Print `CARGO_PKG_VERSION` from `binary --version`. 2s cap, argv only.
pub fn sidecar_version(binary: &Path) -> Result<String> {
    sidecar_version_within(binary, Duration::from_secs(2))
}

/// `sidecar_version` with an explicit hang-guard deadline.
pub fn sidecar_version_within(binary: &Path, timeout: Duration) -> Result<String> {
    let mut child = Command::new(binary)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn {}", binary.display()))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    pipe.read_to_string(&mut stdout)?;
                }
                if !status.success() {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = pipe.read_to_string(&mut stderr);
                    }
                    anyhow::bail!(
                        "{} --version exited {status}: {}",
                        binary.display(),
                        stderr.trim()
                    );
                }
                return Ok(stdout.trim().to_string());
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!(
                    "{} --version timed out after {}s",
                    binary.display(),
                    timeout.as_secs()
                );
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub fn mcp_gateway_command() -> &'static str {
    GATEWAY_COMMAND
}

pub fn acp_gateway_command() -> &'static str {
    ACP_GATEWAY_COMMAND
}

struct JsonRpcChild {
    child: Child,
    stdin: std::process::ChildStdin,
    /// Lines from the child's stdout, produced on a reader thread so a mute
    /// gateway trips the 15s deadline instead of blocking `read_line`
    /// forever. The thread exits at EOF; if the child never closes, the
    /// thread leaks until process exit (doctor is short-lived).
    lines: std::sync::mpsc::Receiver<std::io::Result<String>>,
    next_id: u64,
}

impl JsonRpcChild {
    fn call(&mut self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        self.next_id += 1;
        let id = self.next_id;
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{}", serde_json::to_string(&frame)?)?;
        self.stdin.flush()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("{method}: gateway did not answer within 15s"));
            }
            let line = match self.lines.recv_timeout(remaining) {
                Ok(Ok(line)) => line,
                Ok(Err(error)) => return Err(error.into()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(anyhow!("{method}: gateway did not answer within 15s"));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("{method}: gateway closed stdout"));
                }
            };
            let read = line.len();
            if read == 0 {
                return Err(anyhow!("{method}: gateway closed stdout"));
            }
            let frame: serde_json::Value = serde_json::from_str(line.trim())
                .with_context(|| format!("{method}: unparseable frame from gateway"))?;
            if frame.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = frame.get("error") {
                return Err(anyhow!("{method}: gateway returned {error}"));
            }
            return Ok(frame
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null));
        }
    }

    fn notify(&mut self, method: &str) -> Result<()> {
        let frame = serde_json::json!({"jsonrpc": "2.0", "method": method});
        writeln!(self.stdin, "{}", serde_json::to_string(&frame)?)?;
        self.stdin.flush()?;
        Ok(())
    }
}

impl Drop for JsonRpcChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn the stdio gateway with the bootstrap credential, run `initialize`
/// and `tools/list`, and report the advertised surface size. Run by
/// `bobby doctor` to catch an oversized or empty catalog.
pub fn mcp_handshake(bootstrap: &BTreeMap<String, String>) -> Result<HandshakeReport> {
    let gateway = resolve_gateway()?;
    let mut command = Command::new(&gateway);
    if let Some(origin) = crate::runtime_scopes::current_origin() {
        command.env("BOBBY_RUNTIME_URL", origin);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in bootstrap {
        command.env(key, value);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn {}", gateway.display()))?;
    let stdin = child.stdin.take().expect("stdin piped");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout piped"));
    let (sender, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || loop {
        let mut line = String::new();
        let result = stdout.read_line(&mut line).map(|_| line);
        let done = matches!(&result, Ok(line) if line.is_empty()) || result.is_err();
        if sender.send(result).is_err() || done {
            return;
        }
    });
    let mut rpc = JsonRpcChild {
        child,
        stdin,
        lines,
        next_id: 0,
    };
    let initialized = rpc.call(
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "bobby-doctor", "version": env!("CARGO_PKG_VERSION")},
        }),
    )?;
    let server_version = initialized
        .pointer("/serverInfo/version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    rpc.notify("notifications/initialized")?;
    let listed = rpc.call("tools/list", serde_json::json!({}))?;
    let bytes = serde_json::to_string(&listed)?.len();
    let tools = listed
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    Ok(HandshakeReport {
        tools,
        bytes,
        server_version,
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn a_symlinked_bobby_uses_the_gateway_installed_beside_its_target() {
        let root = tempfile::tempdir().unwrap();
        let install = root.path().join("install");
        let links = root.path().join("links");
        let older = root.path().join("older");
        for dir in [&install, &links, &older] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(install.join("bobby"), "").unwrap();
        std::fs::write(install.join("mcp-gateway"), "").unwrap();
        std::fs::write(older.join("mcp-gateway"), "").unwrap();
        std::os::unix::fs::symlink(install.join("bobby"), links.join("bobby")).unwrap();
        let path = std::env::join_paths([&links, &older]).unwrap();

        let resolved =
            super::sibling_or_on_path(Some(&links.join("bobby")), Some(&path), "mcp-gateway");

        assert_eq!(
            resolved.map(|found| std::fs::canonicalize(found).unwrap()),
            Some(std::fs::canonicalize(install.join("mcp-gateway")).unwrap())
        );
    }

    use super::*;

    #[test]
    fn every_format_emits_valid_json_with_its_top_level_key_and_no_secret() {
        for (format, key) in [
            (EmitFormat::Claude, "mcpServers"),
            (EmitFormat::Json, "mcpServers"),
            (EmitFormat::Vscode, "servers"),
            (EmitFormat::Zed, "context_servers"),
        ] {
            let emitted = emit_mcp_config(format);
            let parsed: serde_json::Value =
                serde_json::from_str(&emitted).expect("emitted config parses");
            assert!(parsed.get(key).is_some(), "missing {key} in {emitted}");
            let server = parsed
                .pointer(&format!("/{key}/bobby-browser"))
                .expect("bobby-browser entry");
            // The fragment must name the gateway but never carry credential
            // material — only `${VAR}` placeholders.
            let text = serde_json::to_string(server).expect("serializable");
            assert!(text.contains("mcp-gateway"));
            assert!(text.contains("${AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN}"));
            assert!(!text.contains("=Bearer"));
        }
    }

    #[test]
    fn openshell_emit_is_streamable_http_with_token_placeholder() {
        let emitted = emit_mcp_config(EmitFormat::Openshell);
        let parsed: serde_json::Value =
            serde_json::from_str(&emitted).expect("openshell emit parses");
        let server = &parsed["mcpServers"]["bobby-browser"];
        assert_eq!(server["transport"], "streamable-http");
        assert!(server["url"].as_str().unwrap().ends_with("/v1/mcp"));
        assert_eq!(
            server["headers"]["Authorization"],
            "Bearer ${AUTOMATION_RUNTIME_TOKEN}"
        );
        assert!(!emitted.contains("mcp-gateway"));
    }
}

// ---------------------------------------------------------------------------
// `bobby mcp-stdio` and `bobby install`
// ---------------------------------------------------------------------------

/// Agent hosts the installer can wire up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HostKind {
    /// Claude Code: project `.mcp.json` (+ optional agent skill).
    Claude,
    /// Zed: `~/.config/zed/settings.json` (`context_servers`).
    Zed,
    /// VS Code: project `.vscode/mcp.json` (`servers`).
    Vscode,
    /// ACP stdio: project `.acp.json` launching `acp-gateway` with bootstrap env.
    Acp,
    /// NVIDIA OpenShell: project `openshell/` pack (policy + MCP HTTP + skill).
    Openshell,
}

impl HostKind {
    pub(crate) const DRIFT_CHECKED: [Self; 4] = [Self::Claude, Self::Zed, Self::Vscode, Self::Acp];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Zed => "zed",
            Self::Vscode => "vscode",
            Self::Acp => "acp",
            Self::Openshell => "openshell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostConfigStatus {
    Missing,
    Current,
    Drifted,
    Invalid,
}

const SKILL_SOURCE: &str = include_str!("../../../skill/SKILL.md");
const HERMES_SKILL_SOURCE: &str = include_str!("../../../skill/hermes/SKILL.md");
const SKILL_NAME: &str = "bobby-browser";
const OPENCLAW_STATE_DIR_ENV: &str = "OPENCLAW_STATE_DIR";
const HERMES_HOME_ENV: &str = "HERMES_HOME";

thread_local! {
    /// Set when this process installs `bobby` onto PATH, so host MCP merges and
    /// the Firefox native-host wrapper point at the durable bin path instead of
    /// a transient `target/` binary.
    static INSTALLED_CLI: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn cli_binary_name() -> &'static str {
    if cfg!(windows) {
        "bobby.exe"
    } else {
        "bobby"
    }
}

pub(crate) fn same_cli(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// `bobby install --cli` destination if that file exists, else this process.
/// Host configs and doctor must agree on one path so a Homebrew `bobby` on
/// PATH cannot rewrite hosts away from the binary just installed.
pub(crate) fn canonical_cli_path() -> Result<PathBuf> {
    if let Some(path) = INSTALLED_CLI.with(|slot| slot.borrow().clone()) {
        return Ok(path);
    }
    if let Some(path) = installed_cli_if_present() {
        return Ok(path);
    }
    std::env::current_exe().context("current executable unknown")
}

fn installed_cli_if_present() -> Option<PathBuf> {
    let dir = resolve_cli_bin_dir().ok()?;
    let candidate = dir.join(cli_binary_name());
    candidate.is_file().then_some(candidate)
}

/// First `bobby` on PATH, if any.
pub(crate) fn path_cli() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var).find_map(|dir| {
        let candidate = dir.join(cli_binary_name());
        candidate.is_file().then_some(candidate)
    })
}

/// The MCP / ACP host entry an agent launches: the installed CLI when present,
/// otherwise this process. Absolute `mcp-stdio` / `acp-stdio`. No env wiring
/// in the host config, no secrets in any file the host reads.
fn static_cli_entry(subcommand: &str) -> Result<(String, Vec<String>)> {
    let exe = canonical_cli_path()?;
    Ok((
        exe.to_str()
            .ok_or_else(|| anyhow!("executable path is not valid UTF-8"))?
            .to_owned(),
        crate::runtime_scopes::gateway_args(subcommand)?,
    ))
}

fn static_server_entry() -> Result<(String, Vec<String>)> {
    static_cli_entry("mcp-stdio")
}

fn static_acp_host_entry() -> Result<(String, Vec<String>)> {
    static_cli_entry("acp-stdio")
}

/// The host config file `kind` reads, rooted at the current project for
/// project-scoped hosts and at the user config dir for Zed.
fn host_config_path(kind: HostKind, project_root: &Path) -> Result<PathBuf> {
    match kind {
        HostKind::Claude => Ok(project_root.join(".mcp.json")),
        HostKind::Vscode => Ok(project_root.join(".vscode").join("mcp.json")),
        HostKind::Zed => Ok(dirs::config_dir()
            .context("config directory unavailable")?
            .join("zed")
            .join("settings.json")),
        HostKind::Acp => Ok(project_root.join(".acp.json")),
        HostKind::Openshell => Ok(project_root.join("openshell").join("mcp.json")),
    }
}

fn host_config_section(kind: HostKind) -> &'static str {
    match kind {
        HostKind::Claude | HostKind::Openshell => "mcpServers",
        HostKind::Vscode => "servers",
        HostKind::Zed => "context_servers",
        HostKind::Acp => "agentServers",
    }
}

fn expected_host_entry(kind: HostKind) -> Result<serde_json::Value> {
    match kind {
        HostKind::Claude => {
            let (command, args) = static_server_entry()?;
            Ok(serde_json::json!({"command": command, "args": args}))
        }
        HostKind::Vscode => {
            let (command, args) = static_server_entry()?;
            Ok(serde_json::json!({"type": "stdio", "command": command, "args": args}))
        }
        HostKind::Zed => {
            let (command, args) = static_server_entry()?;
            Ok(serde_json::json!({"command": {"path": command, "args": args, "env": {}}}))
        }
        HostKind::Acp => {
            let (command, args) = static_acp_host_entry()?;
            Ok(serde_json::json!({"command": command, "args": args}))
        }
        HostKind::Openshell => {
            let emitted =
                crate::openshell::emit_mcp_config(&crate::openshell::PackOptions::default());
            let config: serde_json::Value = serde_json::from_str(&emitted)?;
            Ok(config[host_config_section(kind)]["bobby-browser"].clone())
        }
    }
}

fn host_config_status_at(kind: HostKind, path: &Path) -> Result<HostConfigStatus> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(HostConfigStatus::Missing)
        }
        Err(error) => return Err(error.into()),
    };
    let config: serde_json::Value = match serde_json::from_str(&text) {
        Ok(config) => config,
        Err(_) if text.contains("bobby-browser") => return Ok(HostConfigStatus::Invalid),
        Err(_) => return Ok(HostConfigStatus::Missing),
    };
    let section = host_config_section(kind);
    let expected = expected_host_entry(kind)?;
    match config.pointer(&format!("/{section}/bobby-browser")) {
        Some(actual) if json_contains(actual, &expected) => Ok(HostConfigStatus::Current),
        Some(_) | None => Ok(HostConfigStatus::Drifted),
    }
}

pub(crate) fn host_config_drift_detail(kind: HostKind, path: &Path) -> String {
    const FIX: &str = "bobby doctor --fix";
    let Ok(text) = std::fs::read_to_string(path) else {
        return format!("{} has a stale Bobby entry · fix: {FIX}", path.display());
    };
    let Ok(config) = serde_json::from_str::<serde_json::Value>(&text) else {
        return format!("{} has a stale Bobby entry · fix: {FIX}", path.display());
    };
    let section = host_config_section(kind);
    let Ok(expected) = expected_host_entry(kind) else {
        return format!("{} has a stale Bobby entry · fix: {FIX}", path.display());
    };
    match config.pointer(&format!("/{section}/bobby-browser")) {
        None => format!(
            "{} is missing the bobby-browser entry · fix: {FIX}",
            path.display()
        ),
        Some(actual) => {
            let expected_cmd = expected
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let actual_cmd = actual
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if !actual_cmd.is_empty() && actual_cmd != expected_cmd {
                format!(
                    "{} launches {actual_cmd}; hosts should launch {expected_cmd} · fix: {FIX}",
                    path.display()
                )
            } else {
                format!("{} has a stale Bobby entry · fix: {FIX}", path.display())
            }
        }
    }
}

fn json_contains(actual: &serde_json::Value, expected: &serde_json::Value) -> bool {
    match (actual, expected) {
        (serde_json::Value::Object(actual), serde_json::Value::Object(expected)) => {
            expected.iter().all(|(key, value)| {
                actual
                    .get(key)
                    .is_some_and(|actual| json_contains(actual, value))
            })
        }
        _ => actual == expected,
    }
}

pub(crate) fn configured_host_statuses(
    project_root: &Path,
) -> Result<Vec<(HostKind, PathBuf, HostConfigStatus)>> {
    HostKind::DRIFT_CHECKED
        .into_iter()
        .map(|kind| {
            let path = host_config_path(kind, project_root)?;
            let status = host_config_status_at(kind, &path)?;
            Ok((kind, path, status))
        })
        .collect()
}

/// Merge the bobby-browser server entry into one host's config file,
/// preserving everything already there. Returns the file written.
pub fn merge_host_config(kind: HostKind, project_root: &Path) -> Result<PathBuf> {
    write_host_config(kind, project_root, true).map(|(path, _)| path)
}

fn write_host_config(
    kind: HostKind,
    project_root: &Path,
    replace: bool,
) -> Result<(PathBuf, bool)> {
    if kind == HostKind::Openshell {
        let pack = crate::openshell::install_pack(
            project_root,
            &crate::openshell::PackOptions::default(),
        )?;
        return Ok((pack.dir, true));
    }
    let path = host_config_path(kind, project_root)?;
    let mut config: serde_json::Value = match std::fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", path.display()))?,
        Ok(_) => serde_json::json!({}),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let section = host_config_section(kind);
    let table = config
        .as_object_mut()
        .ok_or_else(|| anyhow!("{} must contain a JSON object", path.display()))?;
    let servers = table
        .entry(section)
        .or_insert_with(|| serde_json::json!({}));
    let servers = servers
        .as_object_mut()
        .ok_or_else(|| anyhow!("{section} in {} must be an object", path.display()))?;
    if !replace && servers.contains_key("bobby-browser") {
        return Ok((path, false));
    }
    servers.insert("bobby-browser".to_owned(), expected_host_entry(kind)?);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut serialized = serde_json::to_string_pretty(&config)?;
    serialized.push('\n');
    std::fs::write(&path, serialized)?;
    Ok((path, true))
}

/// Which skill tree `install_skill` writes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillKind {
    /// Universal agent skills: `.agents/skills/` or `~/.agents/skills/`.
    Agents,
    /// Claude Code only: `.claude/skills/` or `~/.claude/skills/`.
    Claude,
    /// OpenClaw: `$OPENCLAW_STATE_DIR/skills/` when set, else `~/.openclaw/skills/`
    /// (no project tree).
    OpenClaw,
    /// Hermes: `$HERMES_HOME/skills/` when set, else `~/.hermes/skills/`
    /// (no project tree). Python SDK skill, not the MCP skill.
    Hermes,
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn home_subdir(name: &str) -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("home directory unavailable")?
        .join(name))
}

/// OpenClaw skills directory: `$OPENCLAW_STATE_DIR/skills`, else `~/.openclaw/skills`.
pub fn openclaw_skills_dir() -> Result<PathBuf> {
    let root = match env_dir(OPENCLAW_STATE_DIR_ENV) {
        Some(dir) => dir,
        None => home_subdir(".openclaw")?,
    };
    Ok(root.join("skills"))
}

/// Hermes skills directory: `$HERMES_HOME/skills`, else `~/.hermes/skills`.
pub fn hermes_skills_dir() -> Result<PathBuf> {
    let root = match env_dir(HERMES_HOME_ENV) {
        Some(dir) => dir,
        None => home_subdir(".hermes")?,
    };
    Ok(root.join("skills"))
}

fn skill_source(kind: SkillKind) -> &'static str {
    match kind {
        SkillKind::Hermes => HERMES_SKILL_SOURCE,
        SkillKind::Agents | SkillKind::Claude | SkillKind::OpenClaw => SKILL_SOURCE,
    }
}

/// Install the agent skill for one host family. `project` selects the project
/// tree for [`SkillKind::Agents`] and [`SkillKind::Claude`]; OpenClaw and
/// Hermes are always user-level. Returns the file written.
pub fn install_skill(kind: SkillKind, project: bool, project_root: &Path) -> Result<PathBuf> {
    let base = match kind {
        SkillKind::Agents => {
            if project {
                project_root.join(".agents").join("skills")
            } else {
                home_subdir(".agents")?.join("skills")
            }
        }
        SkillKind::Claude => {
            if project {
                project_root.join(".claude").join("skills")
            } else {
                home_subdir(".claude")?.join("skills")
            }
        }
        SkillKind::OpenClaw => openclaw_skills_dir()?,
        SkillKind::Hermes => hermes_skills_dir()?,
    };
    let dir = base.join(SKILL_NAME);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("SKILL.md");
    std::fs::write(&path, skill_source(kind))?;
    Ok(path)
}

/// Spawn the stdio gateway with piped stdin and stdout, set up as
/// `exec_mcp_stdio` sets it up, for a client inside this process.
pub(crate) fn spawn_mcp_gateway(
    bootstrap_path: &Path,
    config_path: &Path,
    runtime_url: &str,
    workflow_dir: Option<&Path>,
) -> Result<std::process::Child> {
    apply_config_env(config_path);
    load_bootstrap_into_env(bootstrap_path)?;
    let gateway = resolve_gateway()?;
    let mut command = Command::new(&gateway);
    command
        .env("BOBBY_RUNTIME_URL", runtime_url)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    if let Some(dir) = workflow_dir {
        command.env("BOBBY_WORKFLOW_DIR", dir);
    }
    command
        .spawn()
        .with_context(|| format!("failed to start {}", gateway.display()))
}

/// Point the gateway at the same config file used for vision prepare/upsert.
fn apply_config_env(config_path: &Path) {
    let absolute = config_path.canonicalize().unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|cwd| cwd.join(config_path))
            .unwrap_or_else(|_| config_path.to_path_buf())
    });
    unsafe { std::env::set_var("BOBBY_BROWSER_CONFIG", absolute) };
}

/// Load bootstrap credential env vars into this process when they are not
/// already present in the environment.
fn load_bootstrap_into_env(bootstrap_path: &Path) -> Result<()> {
    // Expand stale capability lists before credential load so local installs
    // stay unrestricted as DEFAULT_CAPABILITIES grows.
    crate::bootstrap_local::ensure_unrestricted_bootstrap(bootstrap_path).with_context(|| {
        format!(
            "failed to heal bootstrap capabilities at {}",
            bootstrap_path.display()
        )
    })?;
    if broker::StartupCredential::from_env().is_err() {
        let env =
            crate::bootstrap_local::load_bootstrap_env_map(bootstrap_path).with_context(|| {
                format!(
                    "no startup credential in the environment and bootstrap env unreadable at {}",
                    bootstrap_path.display()
                )
            })?;
        for (key, value) in env {
            // Credentials only enter this process's environment, which the
            // spawned gateway inherits. They are never printed or written.
            unsafe { std::env::set_var(key, value) };
        }
    }
    Ok(())
}

/// Spawn the stdio gateway with inherited stdio and wait for it to exit.
#[cfg(windows)]
fn spawn_gateway_inherited_stdio(gateway: &Path) -> Result<()> {
    let status = Command::new(gateway)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("failed to run {}", gateway.display()))?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// `bobby mcp-stdio`: point an agent host at this and nothing else. Loads the
/// bootstrap credential (process env wins, then the bootstrap.env file) and
/// execs the stdio gateway, replacing this process.
pub fn exec_mcp_stdio(bootstrap_path: &Path, config_path: &Path) -> Result<()> {
    apply_config_env(config_path);
    load_bootstrap_into_env(bootstrap_path)?;
    let gateway = resolve_gateway()?;
    exec_gateway(&gateway)
}

/// `bobby acp-stdio`: ACP-host entrypoint. Loads bootstrap and execs
/// `acp-gateway` the same way `mcp-stdio` launches `mcp-gateway`.
pub fn exec_acp_stdio(bootstrap_path: &Path, config_path: &Path) -> Result<()> {
    apply_config_env(config_path);
    load_bootstrap_into_env(bootstrap_path)?;
    let gateway = resolve_acp_gateway()?;
    exec_gateway(&gateway)
}

/// Unix replaces this process outright, so the agent host keeps talking to a
/// single pid over the stdio pipes it already opened.
#[cfg(unix)]
fn exec_gateway(gateway: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let error = Command::new(gateway).exec();
    Err(anyhow!("failed to exec {}: {error}", gateway.display()))
}

/// Windows has no exec. Stay resident as a thin parent instead: the child
/// inherits this process's stdio, so the agent host still sees one stream, and
/// the gateway's exit status becomes ours.
#[cfg(windows)]
fn exec_gateway(gateway: &Path) -> Result<()> {
    spawn_gateway_inherited_stdio(gateway)
}

/// One toggleable line of the interactive installer.
struct InstallItem {
    label: String,
    enabled: bool,
    run: Box<dyn Fn() -> Result<String>>,
}

/// What `bobby install` was asked to set up, flag form. The interactive
/// checklist starts from these as its initial toggles.
#[derive(Debug, Default)]
pub struct InstallOptions {
    pub hosts: Vec<HostKind>,
    /// Install the universal agents skill (`~/.agents/skills/` or project).
    pub skill: bool,
    /// Prefer the project `.agents/skills/` (and `.claude/skills/` when
    /// `--skill-claude`) tree instead of the user-level tree.
    pub project_skill: bool,
    /// Also install into Claude Code's skill tree.
    pub skill_claude: bool,
    /// Also install into OpenClaw's skill tree (`$OPENCLAW_STATE_DIR/skills/`).
    pub skill_openclaw: bool,
    /// Also install the Python SDK skill into Hermes (`$HERMES_HOME/skills/`).
    pub skill_hermes: bool,
    pub companion: bool,
    pub extension: Option<PathBuf>,
    /// Copy `bobby` (+ sibling `mcp-gateway` / `acp-gateway`) onto a writable bin dir on PATH.
    pub cli: bool,
    pub vision: bool,
    pub no_vision: bool,
    pub vision_provider: Option<String>,
    pub vision_model: Option<String>,
    /// OpenAI-compatible server holding the MLX model; empty clears it.
    pub vision_model_server: Option<String>,
    pub download_vision_model: bool,
    pub collect_training_data: bool,
    pub no_collect_training_data: bool,
    pub training_data_dir: Option<PathBuf>,
    /// `[mcp].success_screenshots` to write; `None` leaves it as configured.
    pub success_screenshots: Option<bool>,
    pub config: Option<PathBuf>,
    pub force: bool,
    pub yes: bool,
    /// Stop this scope's runtime owner after the install so it restarts on the new build.
    pub restart_runtime: bool,
    /// With `restart_runtime`: stop the owner even when agents are attached, without asking.
    pub disconnect_agents: bool,
}

/// Named flags select only that work; no named flags (interactive or `--yes`
/// alone) uses the built-in defaults (Claude host, companion if Firefox is
/// present, credential if missing, CLI on PATH).
fn use_install_defaults(options: &InstallOptions) -> bool {
    options.hosts.is_empty()
        && !options.skill
        && !options.project_skill
        && !options.skill_claude
        && !options.skill_openclaw
        && !options.skill_hermes
        && !options.companion
        && !options.cli
        && !options.vision
        && !options.no_vision
        && options.vision_provider.is_none()
        && options.vision_model.is_none()
        && options.vision_model_server.is_none()
        && !options.download_vision_model
        && !options.collect_training_data
        && !options.no_collect_training_data
        && options.training_data_dir.is_none()
        && options.success_screenshots.is_none()
        && !options.force
}

fn bootstrap_item_enabled(
    credential_exists: bool,
    force: bool,
    use_defaults: bool,
    hosts: &[HostKind],
) -> bool {
    force || (!credential_exists && (use_defaults || !hosts.is_empty()))
}

fn agents_skill_item_enabled(skill: bool, project_skill: bool, use_defaults: bool) -> bool {
    skill || project_skill || use_defaults
}

const MLX_MODELS: [(&str, &str); 5] = [
    // First entry is the interactive default. Qwen3-VL 8B and Qwen3.5-27B
    // ground and drive solveChallenge; the 2.5-VL small/balanced options
    // cannot (see bobby://intents).
    (
        "Recommended (Qwen3-VL 8B)",
        "cavi-ai/Qwen3-VL-8B-Instruct-MLX-4bit",
    ),
    ("Precise (Qwen3.5 27B)", "mlx-community/Qwen3.5-27B-4bit"),
    ("Small (3B)", "mlx-community/Qwen2.5-VL-3B-Instruct-4bit"),
    ("Balanced (7B)", "mlx-community/Qwen2.5-VL-7B-Instruct-4bit"),
    ("Large (32B)", "mlx-community/Qwen2.5-VL-32B-Instruct-4bit"),
];

/// Address `mlx-agent serve` listens on by default.
const DEFAULT_MODEL_SERVER: &str = "http://127.0.0.1:8083";

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisionInstallState {
    enabled: bool,
    provider: String,
    profile: config::VisionProviderConfig,
    /// Server holding the MLX model; unset loads it in the managed server.
    model_server: Option<String>,
    collect_training_data: bool,
    training_data_dir: PathBuf,
}

impl Default for VisionInstallState {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "ollama".into(),
            profile: crate::vision_connect::preset("ollama")
                .expect("ollama preset")
                .1,
            model_server: None,
            collect_training_data: false,
            training_data_dir: "data/vision".into(),
        }
    }
}

impl VisionInstallState {
    fn select_provider(&mut self, provider: &str) -> Result<()> {
        let provider = provider.trim().to_ascii_lowercase();
        let (_, profile) = crate::vision_connect::preset(&provider)
            .ok_or_else(|| anyhow!("unsupported install vision provider {provider:?}"))?;
        self.enabled = true;
        if self.provider != provider {
            self.provider = provider;
            self.profile = profile;
            self.model_server = None;
        }
        Ok(())
    }

    fn summary(&self) -> String {
        match &self.model_server {
            Some(url) => format!("{} / {} via {url}", self.provider, self.profile.model),
            None => format!("{} / {}", self.provider, self.profile.model),
        }
    }
}

/// Prefer `~/.cargo/bin` when it is already on PATH (rustup users), else
/// `~/.local/bin` (created if needed; operator may still need to add it).
fn resolve_cli_bin_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("home directory unavailable")?;
    let cargo_bin = home.join(".cargo").join("bin");
    let local_bin = home.join(".local").join("bin");
    if directory_on_path(&cargo_bin) {
        return Ok(cargo_bin);
    }
    if directory_on_path(&local_bin) {
        return Ok(local_bin);
    }
    Ok(local_bin)
}

fn directory_on_path(dir: &Path) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        // Not created yet — still count a PATH entry that matches by string.
        return path_var_contains(dir);
    };
    path_var_contains(&dir)
        || std::env::var_os("PATH")
            .map(|paths| {
                std::env::split_paths(&paths)
                    .any(|entry| entry.canonicalize().ok().as_ref() == Some(&dir) || entry == dir)
            })
            .unwrap_or(false)
}

fn path_var_contains(dir: &Path) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|entry| entry == dir))
        .unwrap_or(false)
}

/// Copy this `bobby` binary and both gateways into `dest_dir`. Returns the
/// installed `bobby` path and whether `dest_dir` is on PATH.
pub fn install_cli_into(dest_dir: &Path) -> Result<CliInstall> {
    let exe = std::env::current_exe().context("current executable unknown")?;
    install_cli_from(&exe, dest_dir)
}

/// What one CLI copy did: the installed `bobby`, whether its directory is on
/// PATH, and whether the copy replaced `bobby` with different contents.
#[derive(Debug)]
pub struct CliInstall {
    pub bobby: PathBuf,
    pub on_path: bool,
    pub bobby_changed: bool,
}

/// Install `bobby` and the two gateways beside it as one set. A gateway
/// missing next to `bobby` refuses the install before anything is copied:
/// a partial copy leaves an older gateway in place, and the host then runs
/// two builds that do not match.
fn install_cli_from(exe: &Path, dest_dir: &Path) -> Result<CliInstall> {
    let source_dir = exe
        .parent()
        .context("current executable has no directory")?;
    let gateways = [GATEWAY_COMMAND, ACP_GATEWAY_COMMAND].map(|command| source_dir.join(command));
    if let Some(missing) = gateways.iter().find(|gateway| !gateway.is_file()) {
        anyhow::bail!(
            "{} is missing next to {}; build all three from one checkout: \
             cargo build --release -p bobby-browser -p mcp-gateway -p acp-gateway",
            missing.display(),
            exe.display()
        );
    }
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("could not create {}", dest_dir.display()))?;
    let bobby_dest = dest_dir.join(if cfg!(windows) { "bobby.exe" } else { "bobby" });
    let bobby_changed = copy_executable(exe, &bobby_dest)?;
    for gateway in &gateways {
        copy_executable(
            gateway,
            &dest_dir.join(gateway.file_name().expect("gateway file name")),
        )?;
    }
    // The vision servers go where an installed `bobby` looks for them:
    // `<prefix>/share/bobby-browser/scripts` beside `<prefix>/bin`.
    if let (Some(scripts), Some(prefix)) = (vision_scripts_near(exe), dest_dir.parent()) {
        let dest = prefix.join("share/bobby-browser/scripts/vision-mlx");
        if scripts != dest {
            copy_vision_scripts(&scripts, &dest)?;
        }
    }
    Ok(CliInstall {
        on_path: directory_on_path(dest_dir),
        bobby: bobby_dest,
        bobby_changed,
    })
}

/// `scripts/vision-mlx` of the checkout or release archive `exe` was built in.
fn vision_scripts_near(exe: &Path) -> Option<PathBuf> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    exe.ancestors().skip(1).find_map(|ancestor| {
        [
            ancestor.join("scripts/vision-mlx"),
            ancestor.join("share/bobby-browser/scripts/vision-mlx"),
        ]
        .into_iter()
        .find(|dir| dir.join("vision_server.py").is_file())
    })
}

fn copy_vision_scripts(src: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)
        .with_context(|| format!("could not create {}", dest.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "__pycache__" {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            copy_vision_scripts(&path, &dest.join(&name))?;
        } else {
            std::fs::copy(&path, dest.join(&name))
                .with_context(|| format!("copy {} → {}", path.display(), dest.display()))?;
        }
    }
    Ok(())
}

/// Whether `dest` already holds exactly the bytes of `src`.
fn same_contents(src: &Path, dest: &Path) -> bool {
    let (Ok(src_meta), Ok(dest_meta)) = (std::fs::metadata(src), std::fs::metadata(dest)) else {
        return false;
    };
    src_meta.len() == dest_meta.len()
        && matches!((std::fs::read(src), std::fs::read(dest)), (Ok(a), Ok(b)) if a == b)
}

/// Replace `dest` with a copy of `src`; returns whether `dest` held
/// different contents (or did not exist) before the replacement.
fn copy_executable(src: &Path, dest: &Path) -> Result<bool> {
    let changed = !same_contents(src, dest);
    let pending = dest.with_extension(format!("pending-{}", uuid::Uuid::new_v4().simple()));
    std::fs::copy(src, &pending)
        .with_context(|| format!("copy {} → {}", src.display(), pending.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&pending, dest).with_context(|| format!("install {}", dest.display()))?;
    Ok(changed)
}

/// What the end of `bobby install` does about this scope's runtime owner.
#[derive(Debug, PartialEq, Eq)]
enum RuntimeFollowUp {
    Nothing,
    /// Print that the owner still runs the previous build.
    Notice(u32),
    /// Stop the owner (`--restart-runtime`).
    Stop(u32),
}

fn runtime_follow_up(
    bobby_changed: bool,
    owner_pid: Option<u32>,
    restart_runtime: bool,
) -> RuntimeFollowUp {
    match owner_pid {
        Some(pid) if restart_runtime => RuntimeFollowUp::Stop(pid),
        Some(pid) if bobby_changed => RuntimeFollowUp::Notice(pid),
        _ => RuntimeFollowUp::Nothing,
    }
}

fn stale_runtime_notice(pid: u32) -> String {
    format!(
        "runtime owner pid {pid} still runs the previous build; `bobby runtime restart` (attached agents disconnect; the next agent connection starts the new build) or `make install RESTART=1`"
    )
}

fn stopped_runtime_line(pid: u32) -> String {
    format!("stopped runtime owner pid {pid}; the next agent connection starts the new build")
}

fn remember_installed_cli(bobby: &Path) {
    INSTALLED_CLI.with(|slot| {
        *slot.borrow_mut() = Some(bobby.to_path_buf());
    });
}

fn mlx_supported_host() -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

fn configure_mlx_model_interactive(state: &mut VisionInstallState) -> Result<bool> {
    if !mlx_supported_host() {
        anyhow::bail!("MLX vision requires Apple Silicon macOS; choose Ollama on this host");
    }
    let mut refresh = false;
    loop {
        let cached = crate::vision_models::discover("mlx", &state.profile, refresh)?;
        let mut models: Vec<String> = cached.iter().map(|model| model.id.clone()).collect();
        let mut labels: Vec<String> = models.iter().map(|id| format!("{id} (cached)")).collect();
        for (description, id) in MLX_MODELS {
            if !models.iter().any(|model| model == id) {
                models.push(id.to_owned());
                labels.push(format!("{description} — {id} (download required)"));
            }
        }
        labels.extend([
            "Enter a Hugging Face model ID".into(),
            "Refresh cached models".into(),
            "Back without downloading".into(),
        ]);
        let Some(choice) = dialoguer::FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt("MLX vision model — type to search")
            .items(&labels)
            .default(
                models
                    .iter()
                    .position(|model| model == &state.profile.model)
                    .unwrap_or(0),
            )
            .interact_opt()?
        else {
            return Ok(false);
        };
        if choice == models.len() + 2 {
            return Ok(false);
        }
        if choice == models.len() + 1 {
            refresh = true;
            continue;
        }
        let model = if choice == models.len() {
            dialoguer::Input::<String>::with_theme(&ColorfulTheme::default())
                .with_prompt("Hugging Face model ID")
                .interact_text()?
        } else {
            models[choice].clone()
        };
        if cached_hugging_face_model(&model)? {
            state.profile.model = model;
            return Ok(true);
        }
        if !Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt(format!("Download {model}?"))
            .default(false)
            .interact()?
        {
            return Ok(false);
        }
        download_and_verify_mlx_model(&model)?;
        state.profile.model = model;
        return Ok(true);
    }
}

/// Ask for the model server's address and the model it serves.
fn configure_model_server_interactive(state: &mut VisionInstallState) -> Result<()> {
    let theme = ColorfulTheme::default();
    let url = dialoguer::Input::<String>::with_theme(&theme)
        .with_prompt("Model server URL or mlx-workbench")
        .default(
            state
                .model_server
                .clone()
                .unwrap_or_else(|| DEFAULT_MODEL_SERVER.to_owned()),
        )
        .interact_text()?;
    let model = dialoguer::Input::<String>::with_theme(&theme)
        .with_prompt("Model the server serves (its ID or local path)")
        .default(state.profile.model.clone())
        .interact_text()?;
    state.model_server = Some(url.trim().to_owned());
    state.profile.model = model.trim().to_owned();
    Ok(())
}

fn choose_vision_interactive(state: &mut VisionInstallState) -> Result<bool> {
    loop {
        let training = if state.collect_training_data {
            "on"
        } else {
            "off"
        };
        let labels = [
            "Off".to_owned(),
            "Ollama (recommended, portable)".to_owned(),
            "MLX-VLM (Apple Silicon)".to_owned(),
            "MLX on a model server (mlx-agent serve)".to_owned(),
            "LM Studio".to_owned(),
            "OpenAI".to_owned(),
            format!("Training data collection: {training}"),
            "Back".to_owned(),
        ];
        let default = match (state.provider.as_str(), &state.model_server) {
            ("ollama", _) => 1,
            ("mlx", None) => 2,
            ("mlx", Some(_)) => 3,
            ("lmstudio", _) => 4,
            ("openai", _) => 5,
            _ => 1,
        };
        let choice = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Vision setup")
            .items(&labels)
            .default(if state.enabled { default } else { 0 })
            .interact()?;
        match choice {
            0 => {
                state.enabled = false;
                return Ok(true);
            }
            1 | 4 | 5 => {
                let previous = state.clone();
                let provider = match choice {
                    1 => "ollama",
                    4 => "lmstudio",
                    _ => "openai",
                };
                state.select_provider(provider)?;
                if let Some(model) = crate::vision_models::pick(provider, &state.profile)? {
                    state.profile.model = model;
                    return Ok(true);
                }
                *state = previous;
            }
            2 => {
                let previous = state.clone();
                state.select_provider("mlx")?;
                state.model_server = None;
                if configure_mlx_model_interactive(state)? {
                    return Ok(true);
                }
                *state = previous;
            }
            3 => {
                state.select_provider("mlx")?;
                configure_model_server_interactive(state)?;
                return Ok(true);
            }
            6 => state.collect_training_data = !state.collect_training_data,
            7 => return Ok(false),
            _ => unreachable!(),
        }
    }
}

fn apply_vision_install(config_path: &Path, state: &VisionInstallState) -> Result<String> {
    let profile = &state.profile;
    config::set_vision_install_state(
        config_path,
        state.enabled,
        &state.provider,
        profile,
        state.model_server.as_deref(),
        state.collect_training_data,
        &state.training_data_dir,
    )
    .map_err(|error| anyhow!("{error}"))?;
    Ok(format!(
        "vision {} with {} (training collection {}) in {}",
        if state.enabled { "enabled" } else { "disabled" },
        state.summary(),
        if state.collect_training_data {
            "on"
        } else {
            "off"
        },
        config_path.display()
    ))
}

fn file_present(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("check {}", path.display())),
    }
}

/// `bobby install`: the one-command setup. Non-interactive when flags name
/// the work; otherwise a checklist the operator toggles.
pub(crate) fn install(
    path: Option<std::path::PathBuf>,
    options: InstallOptions,
) -> anyhow::Result<()> {
    let path = match path {
        Some(path) => path,
        None => crate::bootstrap_local::default_bootstrap_path()?,
    };
    run_install(&path, options)
}

pub fn run_install(bootstrap_path: &Path, options: InstallOptions) -> Result<()> {
    let InstallOptions {
        hosts,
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
        config,
        force,
        yes,
        restart_runtime,
        disconnect_agents,
    } = &options;
    let success_screenshots_flag = *success_screenshots;
    let hosts = hosts.as_slice();
    let extension = extension.as_deref();
    let skill = *skill;
    let project_skill = *project_skill;
    let skill_claude = *skill_claude;
    let skill_openclaw = *skill_openclaw;
    let skill_hermes = *skill_hermes;
    let companion = *companion;
    let cli = *cli;
    let vision = *vision;
    let no_vision = *no_vision;
    let download_vision_model = *download_vision_model;
    let collect_training_data = *collect_training_data;
    let no_collect_training_data = *no_collect_training_data;
    let force = *force;
    let yes = *yes;
    let restart_runtime = *restart_runtime;
    let disconnect_agents = *disconnect_agents;
    let readiness_requested = vision_provider.is_some()
        || vision_model.is_some()
        || vision_model_server.is_some()
        || download_vision_model;
    let project_root = std::env::current_dir()?;
    let mut items: Vec<InstallItem> = Vec::new();
    let use_defaults = use_install_defaults(&options);
    let vision_named = vision
        || no_vision
        || vision_provider.is_some()
        || vision_model.is_some()
        || vision_model_server.is_some()
        || download_vision_model
        || collect_training_data
        || no_collect_training_data
        || training_data_dir.is_some();
    let interactive = !yes
        && hosts.is_empty()
        && !skill
        && !project_skill
        && !skill_claude
        && !skill_openclaw
        && !skill_hermes
        && !companion
        && !cli
        && !vision_named
        && success_screenshots_flag.is_none()
        && !force;
    if no_vision
        && (vision_provider.is_some()
            || vision_model.is_some()
            || vision_model_server.is_some()
            || download_vision_model)
    {
        anyhow::bail!(
            "--no-vision cannot be combined with provider, model, model server, or download flags"
        );
    }
    if vision_model_server
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
        && vision_provider
            .as_deref()
            .is_some_and(|provider| !provider.trim().eq_ignore_ascii_case("mlx"))
    {
        anyhow::bail!(
            "--vision-model-server serves the mlx provider; drop --vision-provider or pass mlx"
        );
    }
    let mut vision_state = VisionInstallState {
        enabled: !no_vision,
        ..VisionInstallState::default()
    };
    let config_path = crate::resolve_config_path(config.clone());
    let config_exists =
        (use_defaults || vision_named || interactive) && file_present(&config_path)?;
    let configure_vision = vision_named || (use_defaults && !config_exists);
    let mut model_selected = vision_model.is_some();
    let mut success_shots = success_screenshots_flag.unwrap_or(false);
    if (vision_named || interactive) && config_exists {
        let existing = config::AppConfig::load(&config_path)?;
        if interactive {
            success_shots = existing.mcp.success_screenshots;
            vision_state.enabled = existing.nodes.contains_key("vision");
        }
        vision_state.collect_training_data = existing.vision.collect_training_data;
        vision_state.training_data_dir = existing.vision.training_data_dir.clone();
        if let Some((provider, profile)) = existing.vision.selected_provider() {
            vision_state.provider = provider.to_owned();
            vision_state.profile = profile.clone();
            if provider.eq_ignore_ascii_case("mlx") {
                vision_state.model_server = existing.vision.model_server.clone();
            }
            model_selected = vision_model.is_some()
                || vision_provider
                    .as_deref()
                    .is_none_or(|requested| requested.trim().eq_ignore_ascii_case(provider));
        }
    }
    let previous_vision = (interactive && config_exists).then(|| vision_state.clone());
    let previous_success_shots = success_shots;
    if let Some(dir) = training_data_dir {
        vision_state.training_data_dir = dir.clone();
    }
    if let Some(provider) = vision_provider.as_deref() {
        vision_state.select_provider(provider)?;
    }
    match vision_model_server.as_deref().map(str::trim) {
        Some("") => vision_state.model_server = None,
        Some(url) => {
            vision_state.select_provider("mlx")?;
            vision_state.model_server = Some(url.to_owned());
        }
        None => {}
    }
    if let Some(model) = vision_model.as_deref() {
        if model.trim().is_empty() {
            anyhow::bail!("--vision-model must not be empty");
        }
        vision_state.profile.model = model.trim().to_owned();
    }
    if collect_training_data {
        vision_state.collect_training_data = true;
    } else if no_collect_training_data {
        vision_state.collect_training_data = false;
    }
    let pick_model = !yes
        && !interactive
        && configure_vision
        && vision_state.enabled
        && vision_model.is_none()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());
    if vision_state.model_server.is_some() && download_vision_model {
        anyhow::bail!(
            "--download-vision-model does not apply to a model server, which holds its model"
        );
    }
    if configure_vision
        && vision_state.enabled
        && vision_state.provider == "mlx"
        && vision_state.model_server.is_none()
        && !interactive
        && !pick_model
    {
        if !mlx_supported_host() {
            anyhow::bail!("MLX vision requires Apple Silicon macOS; choose Ollama on this host");
        }
        if !cached_hugging_face_model(&vision_state.profile.model)? {
            if !download_vision_model {
                anyhow::bail!(
                    "MLX model {} is not cached; pass --download-vision-model or run interactively",
                    vision_state.profile.model
                );
            }
            download_and_verify_mlx_model(&vision_state.profile.model)?;
        }
    } else if download_vision_model {
        anyhow::bail!("--download-vision-model requires --vision-provider mlx");
    }

    let credential_exists =
        (use_defaults || !hosts.is_empty() || force) && file_present(bootstrap_path)?;
    let credential_label = if credential_exists && !force {
        format!(
            "Bootstrap credential: keep the existing one at {}",
            bootstrap_path.display()
        )
    } else {
        format!(
            "Bootstrap credential: generate a 30-day credential at {}",
            bootstrap_path.display()
        )
    };
    // Named flags (--host/--skill/--companion/--cli/--force) select only that
    // work. No named flags (interactive checklist, or --yes alone) uses defaults.

    items.push(InstallItem {
        label: credential_label,
        enabled: bootstrap_item_enabled(credential_exists, force, use_defaults, hosts),
        run: Box::new({
            let path = bootstrap_path.to_path_buf();
            move || {
                let material = crate::bootstrap_local::generate_bootstrap(
                    jiff::SignedDuration::from_hours(crate::bootstrap_local::DEFAULT_TTL_DAYS * 24),
                )?;
                crate::bootstrap_local::write_bootstrap_env(&path, &material, force)?;
                Ok(format!("wrote {}", path.display()))
            }
        }),
    });

    let cli_enabled = cli || use_defaults;
    let cli_label = match resolve_cli_bin_dir() {
        Ok(bin_dir) if directory_on_path(&bin_dir) => format!(
            "CLI on PATH: install bobby (+ mcp-gateway, acp-gateway) to {}",
            bin_dir.display()
        ),
        Ok(bin_dir) => format!(
            "CLI on PATH: install bobby (+ mcp-gateway, acp-gateway) to {} (add this dir to PATH)",
            bin_dir.display()
        ),
        Err(_) => {
            "CLI on PATH: install bobby (+ mcp-gateway, acp-gateway) to ~/.cargo/bin or ~/.local/bin"
                .to_owned()
        }
    };
    let bobby_changed = std::rc::Rc::new(std::cell::Cell::new(false));
    items.push(InstallItem {
        label: cli_label,
        enabled: cli_enabled,
        run: Box::new({
            let bobby_changed = std::rc::Rc::clone(&bobby_changed);
            move || {
            let dest = resolve_cli_bin_dir()?;
            let CliInstall {
                bobby,
                on_path,
                bobby_changed: changed,
            } = install_cli_into(&dest)?;
            bobby_changed.set(changed);
            remember_installed_cli(&bobby);
            if let Some(path_bobby) = path_cli() {
                if !same_cli(&path_bobby, &bobby) {
                    return Ok(format!(
                        "installed {} — PATH `bobby` is {}. Hosts launch the installed binary; put {} first on PATH",
                        bobby.display(),
                        path_bobby.display(),
                        dest.display()
                    ));
                }
            }
            if on_path {
                Ok(format!("installed {}", bobby.display()))
            } else {
                Ok(format!(
                    "installed {} — add {} to PATH to run `bobby`",
                    bobby.display(),
                    dest.display()
                ))
            }
            }
        }),
    });

    for host in [
        HostKind::Claude,
        HostKind::Zed,
        HostKind::Vscode,
        HostKind::Acp,
        HostKind::Openshell,
    ] {
        let selected = hosts.contains(&host);
        let default_on = matches!(host, HostKind::Claude);
        let root = project_root.clone();
        let label = match host {
            HostKind::Acp => {
                "Acp: merge bobby acp-stdio into .acp.json (no bootstrap env in the file)"
                    .to_owned()
            }
            HostKind::Openshell => {
                "Openshell: write openshell/ pack (policy.yaml, mcp.json, skill, README)".to_owned()
            }
            _ => format!("{host:?}: merge the MCP server entry into its config"),
        };
        items.push(InstallItem {
            label,
            enabled: selected || (use_defaults && default_on),
            run: Box::new(move || {
                let (path, changed) = write_host_config(host, &root, selected)?;
                if changed {
                    Ok(format!("merged into {}", path.display()))
                } else {
                    Ok(format!(
                        "kept the existing Bobby entry in {}",
                        path.display()
                    ))
                }
            }),
        });
    }

    let extension_path = extension.map(Path::to_path_buf);
    items.push(InstallItem {
        label: "Firefox companion: install extension and native host (pair at first use)".to_owned(),
        enabled: companion || (use_defaults && firefox_present()),
        run: Box::new(move || {
            let install = install_firefox_companion(extension_path.as_deref())?;
            let build = if install.signed {
                "signed extension (any Firefox 128+)"
            } else {
                "unpacked extension (Firefox Developer Edition, Nightly, or ESR)"
            };
            Ok(format!(
                "{build} installed at {}; config copy at {}; native host at {}. Next: `bobby firefox-start` with the same team/project flags (profile at {}), then Pair from the toolbar popup. Local agents use `bobby mcp-stdio` — no `bobby serve` required",
                install.sideload_path.display(),
                install.extension_dir.display(),
                install.manifest_path.display(),
                install.profile_dir.display()
            ))
        }),
    });

    items.push(InstallItem {
        label: if project_skill {
            "Agent skill (agents): install into this project's .agents/skills/".to_owned()
        } else {
            "Agent skill (agents): install into ~/.agents/skills/".to_owned()
        },
        // `--project-skill` alone means "install agents skill into the project".
        enabled: agents_skill_item_enabled(skill, project_skill, use_defaults),
        run: Box::new({
            let root = project_root.clone();
            move || {
                let path = install_skill(SkillKind::Agents, project_skill, &root)?;
                Ok(format!("installed to {}", path.display()))
            }
        }),
    });

    items.push(InstallItem {
        label: if project_skill {
            "Agent skill (claude): install into this project's .claude/skills/".to_owned()
        } else {
            "Agent skill (claude): install into ~/.claude/skills/".to_owned()
        },
        enabled: skill_claude,
        run: Box::new({
            let root = project_root.clone();
            move || {
                let path = install_skill(SkillKind::Claude, project_skill, &root)?;
                Ok(format!("installed to {}", path.display()))
            }
        }),
    });

    items.push(InstallItem {
        label: format!(
            "Agent skill (openclaw): install into {}/",
            openclaw_skills_dir()?.display()
        ),
        enabled: skill_openclaw,
        run: Box::new(|| {
            let path = install_skill(SkillKind::OpenClaw, false, Path::new("."))?;
            Ok(format!("installed to {}", path.display()))
        }),
    });

    items.push(InstallItem {
        label: format!(
            "Agent skill (hermes): install Python SDK skill into {}/",
            hermes_skills_dir()?.display()
        ),
        enabled: skill_hermes,
        run: Box::new(|| {
            let path = install_skill(SkillKind::Hermes, false, Path::new("."))?;
            Ok(format!("installed to {}", path.display()))
        }),
    });

    if interactive {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin())
            || !std::io::IsTerminal::is_terminal(&std::io::stdout())
        {
            anyhow::bail!(
                "bobby install needs a terminal for its checklist, or explicit flags: --host <claude|zed|vscode|acp|openshell> --skill [--skill-claude] [--skill-openclaw] [--skill-hermes] --cli --yes"
            );
        }
        loop {
            let mut labels: Vec<String> = items.iter().map(|item| item.label.clone()).collect();
            labels.push(format!(
                "Vision: {}{}",
                if vision_state.enabled {
                    vision_state.summary()
                } else {
                    "off".to_owned()
                },
                if vision_state.collect_training_data {
                    " (training collection on)"
                } else {
                    ""
                }
            ));
            labels.push(
                "Success screenshots: attach a 1280 px screenshot to completed form and submit intents"
                    .to_owned(),
            );
            let mut defaults: Vec<bool> = items.iter().map(|item| item.enabled).collect();
            defaults.push(vision_state.enabled);
            defaults.push(success_shots);
            let Some(selected) = MultiSelect::with_theme(&ColorfulTheme::default())
                .with_prompt("bobby install — ↑/↓ move, space toggles, enter continues (esc quits)")
                .items(&labels)
                .defaults(&defaults)
                .interact_opt()?
            else {
                println!("nothing changed");
                return Ok(());
            };
            for (index, item) in items.iter_mut().enumerate() {
                item.enabled = selected.contains(&index);
            }
            let vision_index = items.len();
            success_shots = selected.contains(&(vision_index + 1));
            if !selected.contains(&vision_index) {
                vision_state.enabled = false;
                break;
            }
            if choose_vision_interactive(&mut vision_state)? {
                break;
            }
            // Provider-menu Back returns here with every checklist toggle and
            // pending vision/training choice preserved.
        }
        if !Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt("Apply this installation?")
            .default(true)
            .interact()?
        {
            println!("nothing changed");
            return Ok(());
        }
    }

    if pick_model {
        if vision_state.model_server.is_some() {
            configure_model_server_interactive(&mut vision_state)?;
        } else if vision_state.provider == "mlx" {
            if !configure_mlx_model_interactive(&mut vision_state)? {
                println!("nothing changed");
                return Ok(());
            }
        } else {
            let Some(model) =
                crate::vision_models::pick(&vision_state.provider, &vision_state.profile)?
            else {
                println!("nothing changed");
                return Ok(());
            };
            vision_state.profile.model = model;
        }
        model_selected = true;
    }

    let companion_selected = items
        .iter()
        .any(|item| item.enabled && item.label.starts_with("Firefox companion:"));
    if companion_selected {
        find_companion_dist(extension)?;
    }

    let write_vision = if interactive {
        previous_vision.as_ref() != Some(&vision_state)
    } else {
        configure_vision
    };
    let check_vision = vision_state.enabled
        && (readiness_requested || pick_model || (interactive && write_vision));
    let model_server = if check_vision {
        crate::vision_readiness::resolve_model_server_url(
            &vision_state.provider,
            &vision_state.profile.model,
            vision_state.model_server.as_deref(),
        )?
    } else {
        None
    };
    let mut ran = 0;
    if write_vision {
        if vision_state.enabled
            && vision_state.provider == "ollama"
            && !interactive
            && vision_model.is_none()
        {
            if model_selected {
                if let Some(tag) =
                    crate::vision_readiness::installed_ollama_tag(&vision_state.profile)
                {
                    vision_state.profile.model = tag;
                }
            } else {
                vision_state.profile.model =
                    crate::vision_models::default_ollama_model(&vision_state.profile)?;
            }
        }
        drop(crate::vision_token::ensure_managed_vision_token(
            bootstrap_path,
        )?);
        println!(
            "applied: {}",
            apply_vision_install(&config_path, &vision_state)?
        );
        ran += 1;
    }
    if (interactive && success_shots != previous_success_shots)
        || success_screenshots_flag.is_some()
    {
        config::set_success_screenshots(&config_path, success_shots)
            .map_err(|error| anyhow!("{error}"))?;
        println!(
            "applied: success screenshots {} in {}",
            if success_shots { "on" } else { "off" },
            config_path.display()
        );
        ran += 1;
    }
    let mut selected = items.iter().filter(|item| item.enabled).peekable();
    while let Some(item) = selected.next() {
        match (item.run)() {
            Ok(outcome) => {
                println!("applied: {outcome}");
                ran += 1;
            }
            Err(error) => {
                eprintln!("failed: {}: {error:#}", item.label);
                for pending in selected {
                    eprintln!("not run: {}", pending.label);
                }
                anyhow::bail!(
                    "installation incomplete; resolve the failed item and re-run the same `bobby install` command"
                );
            }
        }
    }
    if check_vision {
        let profile = &vision_state.profile;
        let outcome = match model_server.as_deref() {
            Some(url) => crate::vision_readiness::check_model_server_readiness(
                url,
                &profile.model,
                std::time::Duration::from_secs(5),
            ),
            None => crate::vision_readiness::check_provider_readiness(
                &vision_state.provider,
                profile,
                &crate::vision_readiness::ReadinessOptions {
                    timeout: std::time::Duration::from_secs(45),
                    allow_download: false,
                    allow_start: true,
                    python: config::AppConfig::load(&config_path)
                        .ok()
                        .and_then(|loaded| loaded.vision.python),
                },
            )?,
        };
        match outcome {
            crate::vision_readiness::ReadinessOutcome::Ready { provider, model } => {
                println!("ok: configured and readiness-tested {provider} / {model}");
            }
            outcome @ crate::vision_readiness::ReadinessOutcome::NeedsAction { .. } => {
                eprintln!(
                    "next: vision not ready — {}. Config is written; re-check with `bobby doctor`.",
                    outcome.detail()
                );
            }
        }
    }
    if ran == 0 {
        println!("nothing selected; nothing changed");
    } else {
        print_install_locations(&config_path, bootstrap_path, &project_root);
        println!("installation applied. Next: run `bobby doctor`.");
    }
    let owner_pid = if restart_runtime || bobby_changed.get() {
        crate::runtime_scopes::running_owner_pid()?
    } else {
        None
    };
    match runtime_follow_up(bobby_changed.get(), owner_pid, restart_runtime) {
        RuntimeFollowUp::Nothing => {}
        RuntimeFollowUp::Notice(pid) => println!("{}", stale_runtime_notice(pid)),
        RuntimeFollowUp::Stop(owner) => {
            match crate::runtime_scopes::guarded_stop_running_owner(disconnect_agents)? {
                crate::runtime_scopes::GuardedStop::Stopped(Some(pid)) => {
                    println!("{}", stopped_runtime_line(pid))
                }
                crate::runtime_scopes::GuardedStop::Stopped(None) => {}
                crate::runtime_scopes::GuardedStop::Refused(message) => {
                    println!("{message}");
                    println!("{}", stale_runtime_notice(owner));
                }
            }
        }
    }
    Ok(())
}

fn print_install_locations(config_path: &Path, bootstrap_path: &Path, project_root: &Path) {
    println!("locations:");
    println!("  config: {}", config_path.display());
    if let Some(dir) = bootstrap_path.parent() {
        println!(
            "  credentials: {} (bootstrap.env, vision.env)",
            dir.display()
        );
    } else {
        println!("  credentials: {}", bootstrap_path.display());
    }
    if let Ok(cli) = canonical_cli_path() {
        println!("  cli: {}", cli.display());
        if let Some(path_bobby) = path_cli() {
            if !same_cli(&path_bobby, &cli) {
                println!(
                    "  PATH bobby: {} (not the installed CLI — hosts launch the cli path above)",
                    path_bobby.display()
                );
            }
        }
    }
    for kind in HostKind::DRIFT_CHECKED {
        if let Ok(path) = host_config_path(kind, project_root) {
            if path.is_file() {
                println!("  host {}: {}", kind.name(), path.display());
            }
        }
    }
    if let Ok(dir) = openclaw_skills_dir() {
        println!("  skills openclaw: {}", dir.display());
    }
    if let Ok(dir) = hermes_skills_dir() {
        println!("  skills hermes: {}", dir.display());
    }
}

/// Every test in this binary that reads or changes process environment (HOME,
/// XDG, scope, PATH, tokens) holds this one lock under parallel `cargo test`.
#[cfg(test)]
pub(crate) static INSTALL_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod install_tests {
    use super::*;

    #[test]
    fn named_hosts_require_a_missing_bootstrap_and_defaults_include_the_agent_skill() {
        assert!(bootstrap_item_enabled(
            false,
            false,
            false,
            &[HostKind::Claude]
        ));
        assert!(!bootstrap_item_enabled(
            true,
            false,
            false,
            &[HostKind::Claude]
        ));
        assert!(agents_skill_item_enabled(false, false, true));
        assert!(!agents_skill_item_enabled(false, false, false));
    }

    #[test]
    fn restart_runtime_alone_keeps_the_install_defaults() {
        assert!(use_install_defaults(&InstallOptions {
            restart_runtime: true,
            ..InstallOptions::default()
        }));
        assert!(use_install_defaults(&InstallOptions {
            restart_runtime: true,
            yes: true,
            ..InstallOptions::default()
        }));
    }

    #[test]
    fn copy_executable_reports_whether_the_contents_changed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src-bin");
        let dest = dir.path().join("dest-bin");
        std::fs::write(&src, b"build one").unwrap();
        assert!(copy_executable(&src, &dest).unwrap(), "missing destination");
        assert!(!copy_executable(&src, &dest).unwrap(), "identical bytes");
        std::fs::write(&src, b"build two").unwrap();
        assert!(
            copy_executable(&src, &dest).unwrap(),
            "same length, other bytes"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"build two");
        std::fs::write(&src, b"build three, longer").unwrap();
        assert!(copy_executable(&src, &dest).unwrap(), "other length");
        assert_eq!(std::fs::read(&dest).unwrap(), b"build three, longer");
    }

    #[test]
    fn cli_install_reports_whether_bobby_changed() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let build = build_dir_with(&["bobby", GATEWAY_COMMAND, ACP_GATEWAY_COMMAND]);
        let dest = tempfile::tempdir().unwrap();
        let first = install_cli_from(&build.path().join("bobby"), dest.path()).unwrap();
        assert!(first.bobby_changed);
        let second = install_cli_from(&build.path().join("bobby"), dest.path()).unwrap();
        assert!(!second.bobby_changed);
        std::fs::write(build.path().join(GATEWAY_COMMAND), b"newer gateway").unwrap();
        let gateway_only = install_cli_from(&build.path().join("bobby"), dest.path()).unwrap();
        assert!(!gateway_only.bobby_changed, "only bobby decides the notice");
        std::fs::write(build.path().join("bobby"), b"newer bobby").unwrap();
        let third = install_cli_from(&build.path().join("bobby"), dest.path()).unwrap();
        assert!(third.bobby_changed);
    }

    #[test]
    fn runtime_follow_up_decides_notice_stop_or_nothing() {
        use RuntimeFollowUp::{Nothing, Notice, Stop};
        let cases = [
            // (binary changed, owner pid, restart flag, expected)
            (false, None, false, Nothing),
            (false, Some(41), false, Nothing),
            (true, None, false, Nothing),
            (true, Some(41), false, Notice(41)),
            (false, None, true, Nothing),
            (false, Some(41), true, Stop(41)),
            (true, None, true, Nothing),
            (true, Some(41), true, Stop(41)),
        ];
        for (changed, owner, restart, expected) in cases {
            assert_eq!(
                runtime_follow_up(changed, owner, restart),
                expected,
                "changed={changed} owner={owner:?} restart={restart}"
            );
        }
    }

    #[test]
    fn runtime_follow_up_lines_name_the_pid_and_both_ways_forward() {
        let notice = stale_runtime_notice(41);
        assert!(notice.contains("pid 41"), "{notice}");
        assert!(notice.contains("previous build"), "{notice}");
        assert!(notice.contains("`bobby runtime restart`"), "{notice}");
        assert!(notice.contains("`make install RESTART=1`"), "{notice}");
        assert_eq!(notice.lines().count(), 1);
        assert_eq!(
            stopped_runtime_line(41),
            "stopped runtime owner pid 41; the next agent connection starts the new build"
        );
    }

    #[test]
    fn companion_only_flag_does_not_use_full_install_defaults() {
        assert!(use_install_defaults(&InstallOptions::default()));
        assert!(use_install_defaults(&InstallOptions {
            yes: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            companion: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            cli: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            skill: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            project_skill: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            skill_claude: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            skill_openclaw: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            skill_hermes: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            hosts: vec![HostKind::Claude],
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            vision: true,
            ..InstallOptions::default()
        }));
        assert!(!use_install_defaults(&InstallOptions {
            no_vision: true,
            ..InstallOptions::default()
        }));
    }

    #[test]
    fn vision_state_survives_back_off_and_reenable_transitions() {
        let mut state = VisionInstallState::default();
        state.select_provider("mlx").unwrap();
        state.profile.model = MLX_MODELS[1].1.into();
        state.collect_training_data = true;
        let before_back = state.clone();

        // Returning to the main menu does not mutate pending submenu state.
        assert_eq!(state, before_back);
        state.enabled = false;
        assert_eq!(state.provider, "mlx");
        assert_eq!(state.profile.model, MLX_MODELS[1].1);
        assert!(state.collect_training_data);

        state.enabled = true;
        assert_eq!(state.provider, "mlx");
        assert_eq!(state.profile.model, MLX_MODELS[1].1);
        assert!(state.collect_training_data);
    }

    #[test]
    fn ollama_is_the_portable_install_default_and_mlx_choices_are_stable() {
        let state = VisionInstallState::default();
        assert!(state.enabled);
        assert_eq!(state.provider, "ollama");
        assert_eq!(state.profile.model, "qwen3-vl:8b-instruct");
        assert_eq!(
            MLX_MODELS.map(|(_, model)| model),
            [
                "cavi-ai/Qwen3-VL-8B-Instruct-MLX-4bit",
                "mlx-community/Qwen3.5-27B-4bit",
                "mlx-community/Qwen2.5-VL-3B-Instruct-4bit",
                "mlx-community/Qwen2.5-VL-7B-Instruct-4bit",
                "mlx-community/Qwen2.5-VL-32B-Instruct-4bit",
            ]
        );
    }

    #[test]
    fn mlx_cache_detection_rejects_incomplete_and_accepts_complete_snapshot() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("HF_HOME");
        unsafe { std::env::set_var("HF_HOME", home.path()) };
        let model = MLX_MODELS[0].1;
        let snapshot = home.path().join(format!(
            "hub/models--{}/snapshots/abc",
            model.replace('/', "--")
        ));
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("config.json"), "{}").unwrap();
        assert!(!cached_hugging_face_model(model).unwrap());
        std::fs::write(snapshot.join("preprocessor_config.json"), "{}").unwrap();
        assert!(cached_hugging_face_model(model).unwrap());
        match previous {
            Some(value) => unsafe { std::env::set_var("HF_HOME", value) },
            None => unsafe { std::env::remove_var("HF_HOME") },
        }
    }

    #[test]
    fn enabling_vision_preserves_the_selected_ollama_model_and_endpoint() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[vision]\nprovider = \"ollama\"\n[vision.providers.ollama]\nbase_url = \"http://127.0.0.1:9\"\nmodel = \"my-vision:Q4_K_M\"\n",
        )
        .unwrap();
        run_install(
            &dir.path().join("bootstrap.env"),
            InstallOptions {
                vision: true,
                yes: true,
                config: Some(config_path.clone()),
                training_data_dir: Some(dir.path().join("training")),
                ..InstallOptions::default()
            },
        )
        .unwrap();
        let loaded = config::AppConfig::load(&config_path).unwrap();
        let (_, profile) = loaded.vision.selected_provider().unwrap();
        assert_eq!(profile.model, "my-vision:Q4_K_M");
        assert_eq!(profile.base_url, "http://127.0.0.1:9");
    }

    #[test]
    fn install_keeps_existing_training_collection() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[vision]\nprovider = \"ollama\"\ncollect_training_data = true\ntraining_data_dir = \"saved-training\"\n[vision.providers.ollama]\nbase_url = \"http://127.0.0.1:9\"\nmodel = \"my-vision:Q4_K_M\"\n",
        )
        .unwrap();
        run_install(
            &dir.path().join("bootstrap.env"),
            InstallOptions {
                vision: true,
                yes: true,
                config: Some(config_path.clone()),
                ..InstallOptions::default()
            },
        )
        .unwrap();
        let loaded = config::AppConfig::load(&config_path).unwrap();
        assert!(loaded.vision.collect_training_data);
        assert_eq!(loaded.vision.training_data_dir, Path::new("saved-training"));
    }

    #[test]
    fn noninteractive_vision_only_install_writes_ollama_without_other_install_work() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let bootstrap_path = dir.path().join("bootstrap.env");
        run_install(
            &bootstrap_path,
            InstallOptions {
                vision: true,
                yes: true,
                config: Some(config_path.clone()),
                training_data_dir: Some(dir.path().join("training")),
                ..InstallOptions::default()
            },
        )
        .unwrap();
        assert!(!bootstrap_path.exists());
        let loaded = config::AppConfig::load(&config_path).unwrap();
        assert!(loaded.nodes.contains_key("vision"));
        assert_eq!(loaded.vision.provider.as_deref(), Some("ollama"));
        assert!(loaded
            .vision
            .selected_provider()
            .unwrap()
            .1
            .model
            .contains(':'));
        assert!(!loaded.vision.collect_training_data);
    }

    #[test]
    fn vision_readiness_named_install_persists_selection_when_provider_is_not_ready() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        run_install(
            &dir.path().join("bootstrap.env"),
            InstallOptions {
                vision: true,
                vision_provider: Some("openai".into()),
                yes: true,
                config: Some(config_path.clone()),
                training_data_dir: Some(dir.path().join("training")),
                ..InstallOptions::default()
            },
        )
        .unwrap();

        let loaded = config::AppConfig::load(&config_path).unwrap();
        assert_eq!(loaded.vision.provider.as_deref(), Some("openai"));
        assert_eq!(
            loaded.vision.selected_provider().unwrap().1.model,
            "gpt-4o-mini"
        );
    }

    #[test]
    fn unavailable_vision_does_not_prevent_selected_firefox_companion_install() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("manifest.json"), "{}").unwrap();
        std::fs::write(dist.path().join("background.js"), "//").unwrap();
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("config.toml");
        let previous_home = std::env::var_os("HOME");
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        unsafe {
            std::env::set_var("HOME", home.path());
            #[cfg(not(target_os = "macos"))]
            std::env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
        }
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.path().join("Library/Application Support")).unwrap();
        let companion_dir = bobby_config_dir().unwrap().join("firefox-companion");

        let result = run_install(
            &home.path().join("bootstrap.env"),
            InstallOptions {
                companion: true,
                extension: Some(dist.path().to_path_buf()),
                vision_provider: Some("openai".into()),
                yes: true,
                config: Some(config_path),
                training_data_dir: Some(home.path().join("training")),
                ..InstallOptions::default()
            },
        );

        match previous_home {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        match previous_xdg {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }

        result.unwrap();
        assert!(companion_dir.join("manifest.json").is_file());
        assert!(companion_dir.join("background.js").is_file());
    }

    fn build_dir_with(binaries: &[&str]) -> tempfile::TempDir {
        let build = tempfile::tempdir().unwrap();
        for name in binaries {
            std::fs::write(build.path().join(name), format!("#!/bin/sh\necho {name}\n")).unwrap();
        }
        build
    }

    #[test]
    fn cli_install_puts_the_vision_servers_where_the_installed_bobby_finds_them() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let build = checkout.path().join("target/release");
        std::fs::create_dir_all(&build).unwrap();
        for name in ["bobby", GATEWAY_COMMAND, ACP_GATEWAY_COMMAND] {
            std::fs::write(build.join(name), format!("#!/bin/sh\necho {name}\n")).unwrap();
        }
        let scripts = checkout.path().join("scripts/vision-mlx");
        std::fs::create_dir_all(scripts.join("providers")).unwrap();
        std::fs::write(scripts.join("vision_server.py"), "# server\n").unwrap();
        std::fs::write(scripts.join("providers/base.py"), "# provider\n").unwrap();
        let prefix = tempfile::tempdir().unwrap();

        install_cli_from(&build.join("bobby"), &prefix.path().join("bin")).unwrap();

        let installed = prefix.path().join("share/bobby-browser/scripts/vision-mlx");
        assert_eq!(
            std::fs::read_to_string(installed.join("vision_server.py")).unwrap(),
            "# server\n"
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("providers/base.py")).unwrap(),
            "# provider\n"
        );
    }

    #[test]
    fn cli_install_copies_bobby_and_both_gateways_as_one_set() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let build = build_dir_with(&["bobby", GATEWAY_COMMAND, ACP_GATEWAY_COMMAND]);
        let dest = tempfile::tempdir().unwrap();
        let bobby = install_cli_from(&build.path().join("bobby"), dest.path())
            .unwrap()
            .bobby;
        assert!(bobby.is_file());
        for gateway in [GATEWAY_COMMAND, ACP_GATEWAY_COMMAND] {
            assert_eq!(
                std::fs::read(dest.path().join(gateway)).unwrap(),
                std::fs::read(build.path().join(gateway)).unwrap()
            );
        }
    }

    #[test]
    fn cli_install_refuses_a_partial_build_and_leaves_the_old_set_alone() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let build = build_dir_with(&["bobby", GATEWAY_COMMAND]);
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(dest.path().join(ACP_GATEWAY_COMMAND), b"older build").unwrap();
        std::fs::write(dest.path().join("bobby"), b"older bobby").unwrap();
        let error = install_cli_from(&build.path().join("bobby"), dest.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains(ACP_GATEWAY_COMMAND), "{error}");
        assert!(error.contains("-p acp-gateway"), "{error}");
        assert_eq!(
            std::fs::read(dest.path().join("bobby")).unwrap(),
            b"older bobby"
        );
    }

    #[test]
    fn cli_install_copies_bobby_into_the_bin_dir() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let build = build_dir_with(&["bobby", GATEWAY_COMMAND, ACP_GATEWAY_COMMAND]);
        let dest = tempfile::tempdir().unwrap();
        let bobby = install_cli_from(&build.path().join("bobby"), dest.path())
            .unwrap()
            .bobby;
        assert!(bobby.is_file());
        let expected = if cfg!(windows) { "bobby.exe" } else { "bobby" };
        assert_eq!(bobby.file_name().unwrap(), expected);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&bobby).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "installed bobby must be executable");
        }
    }

    #[test]
    fn merging_into_a_fresh_claude_config_creates_the_section() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = merge_host_config(HostKind::Claude, root.path()).unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let server = &written["mcpServers"]["bobby-browser"];
        // Under `cargo test --lib` current_exe is the `cli` test harness, not
        // the `bobby` bin — assert the host entry shape, not the binary name.
        let command = server["command"].as_str().unwrap();
        assert!(!command.is_empty(), "command must be set");
        assert_eq!(server["args"][0].as_str().unwrap(), "mcp-stdio");
        // No credential material anywhere in the file.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN"));
    }

    #[test]
    fn merging_preserves_existing_servers_and_keys() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers": {"other": {"command": "other-bin"}}, "unrelated": true}"#,
        )
        .unwrap();
        merge_host_config(HostKind::Claude, root.path()).unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["mcpServers"]["other"]["command"], "other-bin");
        assert_eq!(written["unrelated"], true);
        assert!(written["mcpServers"]["bobby-browser"].is_object());
    }

    #[test]
    fn default_setup_preserves_the_existing_host_entry() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".mcp.json");
        let existing = r#"{"mcpServers":{"bobby-browser":{"command":"/custom/bin/bobby","args":["mcp-stdio","--content","structured-only"]}}}"#;
        std::fs::write(&path, existing).unwrap();

        assert_eq!(
            write_host_config(HostKind::Claude, root.path(), false).unwrap(),
            (path.clone(), false)
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), existing);
    }

    #[test]
    fn vscode_and_zed_use_their_own_shapes() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let vscode_path = merge_host_config(HostKind::Vscode, root.path()).unwrap();
        let vscode: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&vscode_path).unwrap()).unwrap();
        assert_eq!(vscode["servers"]["bobby-browser"]["type"], "stdio");
    }

    #[test]
    fn acp_merge_writes_bobby_acp_stdio_without_bootstrap_env() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = merge_host_config(HostKind::Acp, root.path()).unwrap();
        assert!(path.ends_with(".acp.json"));
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let server = &written["agentServers"]["bobby-browser"];
        let command = server["command"].as_str().unwrap();
        assert!(!command.is_empty(), "command must be set");
        assert_eq!(server["args"][0].as_str().unwrap(), "acp-stdio");
        assert!(server.get("env").is_none() || server["env"].is_null());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("AUTOMATION_RUNTIME_BOOTSTRAP_TOKEN"));
        assert!(!text.contains("mcp-stdio"));
    }

    #[test]
    fn host_config_status_detects_current_and_drifted_bobby_entries() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = merge_host_config(HostKind::Claude, root.path()).unwrap();
        assert_eq!(
            host_config_status_at(HostKind::Claude, &path).unwrap(),
            HostConfigStatus::Current
        );

        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["mcpServers"]["bobby-browser"]["args"] = serde_json::json!(["serve"]);
        std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        assert_eq!(
            host_config_status_at(HostKind::Claude, &path).unwrap(),
            HostConfigStatus::Drifted
        );

        merge_host_config(HostKind::Claude, root.path()).unwrap();
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["mcpServers"]["bobby-browser"]["disabled"] = serde_json::json!(false);
        std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        assert_eq!(
            host_config_status_at(HostKind::Claude, &path).unwrap(),
            HostConfigStatus::Current
        );
    }

    #[test]
    fn canonical_cli_path_prefers_the_remembered_install() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let bobby = dest.path().join("bobby");
        std::fs::write(&bobby, b"").unwrap();
        remember_installed_cli(&bobby);
        let _clear = scopeguard_clear_installed_cli();
        assert_eq!(canonical_cli_path().unwrap(), bobby);
    }

    fn scopeguard_clear_installed_cli() -> impl Drop {
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                INSTALLED_CLI.with(|slot| {
                    *slot.borrow_mut() = None;
                });
            }
        }
        Clear
    }

    #[test]
    fn host_drift_detail_names_both_binaries_and_the_fix_flag() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = merge_host_config(HostKind::Claude, root.path()).unwrap();
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["mcpServers"]["bobby-browser"]["command"] = serde_json::json!("/tmp/other-bobby");
        std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let detail = host_config_drift_detail(HostKind::Claude, &path);
        assert!(detail.contains("/tmp/other-bobby"), "{detail}");
        assert!(detail.contains("fix: bobby doctor --fix"), "{detail}");
    }

    #[test]
    fn host_config_status_distinguishes_missing_and_invalid_files() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".mcp.json");
        assert_eq!(
            host_config_status_at(HostKind::Claude, &path).unwrap(),
            HostConfigStatus::Missing
        );
        std::fs::write(&path, "not-json").unwrap();
        assert_eq!(
            host_config_status_at(HostKind::Claude, &path).unwrap(),
            HostConfigStatus::Missing
        );
        std::fs::write(&path, "bobby-browser: not-json").unwrap();
        assert_eq!(
            host_config_status_at(HostKind::Claude, &path).unwrap(),
            HostConfigStatus::Invalid
        );
    }

    #[test]
    fn the_agents_skill_teaches_handle_first_not_workflow_id_reuse() {
        assert!(
            SKILL_SOURCE.contains("Pass the returned `workflowHandle`"),
            "skill must teach the handle-only path"
        );
        assert!(
            !SKILL_SOURCE.contains("Reuse the `workflowId`."),
            "skill must not tell agents to reuse workflowId as the primary loop"
        );
        assert!(
            SKILL_SOURCE.contains("Use one `intent_follow`"),
            "skill must route verified control activation through intent_follow"
        );
    }

    #[test]
    fn the_agents_skill_installs_into_the_project_tree() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = install_skill(SkillKind::Agents, true, root.path()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("---\nname: bobby-browser"));
        assert!(
            text.contains("saveAs"),
            "installed skill must teach the direct download path"
        );
        assert!(path.ends_with(".agents/skills/bobby-browser/SKILL.md"));
    }

    #[test]
    fn the_claude_skill_installs_into_the_claude_tree() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = install_skill(SkillKind::Claude, true, root.path()).unwrap();
        assert!(path.ends_with(".claude/skills/bobby-browser/SKILL.md"));
    }

    #[test]
    fn the_openclaw_skill_installs_into_openclaw_state_dir_when_set() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let _env = EnvRestore::capture(&[OPENCLAW_STATE_DIR_ENV, "HOME"]);
        // SAFETY: tests hold INSTALL_ENV_LOCK; EnvRestore puts the process env back.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::set_var(OPENCLAW_STATE_DIR_ENV, state.path());
        }
        let path = install_skill(SkillKind::OpenClaw, true, Path::new("/unused")).unwrap();
        assert!(path.ends_with("skills/bobby-browser/SKILL.md"));
        assert!(path.starts_with(state.path()));
        assert!(!path.starts_with(home.path()));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("---\nname: bobby-browser"));
        assert!(text.contains("Drive the bobby-browser automation runtime over its MCP surface"));
    }

    #[test]
    fn the_openclaw_skill_falls_back_to_home_openclaw_when_state_dir_unset() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _env = EnvRestore::capture(&[OPENCLAW_STATE_DIR_ENV, "HOME"]);
        // SAFETY: tests hold INSTALL_ENV_LOCK; EnvRestore puts the process env back.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::remove_var(OPENCLAW_STATE_DIR_ENV);
        }
        let path = install_skill(SkillKind::OpenClaw, true, Path::new("/unused")).unwrap();
        assert!(path.ends_with(".openclaw/skills/bobby-browser/SKILL.md"));
        assert!(path.starts_with(home.path()));
    }

    #[test]
    fn the_hermes_skill_installs_into_hermes_home_when_set() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        let hermes = tempfile::tempdir().unwrap();
        let _env = EnvRestore::capture(&[HERMES_HOME_ENV, "HOME"]);
        // SAFETY: tests hold INSTALL_ENV_LOCK; EnvRestore puts the process env back.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::set_var(HERMES_HOME_ENV, hermes.path());
        }
        let path = install_skill(SkillKind::Hermes, true, Path::new("/unused")).unwrap();
        assert!(path.ends_with("skills/bobby-browser/SKILL.md"));
        assert!(path.starts_with(hermes.path()));
        assert!(!path.starts_with(home.path()));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("BrowserRuntimeClient"));
        assert!(text.contains("AUTOMATION_RUNTIME_TOKEN"));
        assert!(text.contains("submit_command"));
        assert!(
            !text.contains("Drive the bobby-browser automation runtime over its MCP surface"),
            "Hermes skill must be the Python SDK skill, not the MCP skill"
        );
    }

    #[test]
    fn the_hermes_skill_falls_back_to_home_hermes_when_hermes_home_unset() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        let _env = EnvRestore::capture(&[HERMES_HOME_ENV, "HOME"]);
        // SAFETY: tests hold INSTALL_ENV_LOCK; EnvRestore puts the process env back.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::remove_var(HERMES_HOME_ENV);
        }
        let path = install_skill(SkillKind::Hermes, false, Path::new("/unused")).unwrap();
        assert!(path.ends_with(".hermes/skills/bobby-browser/SKILL.md"));
        assert!(path.starts_with(home.path()));
    }

    struct EnvRestore {
        pairs: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvRestore {
        fn capture(keys: &[&'static str]) -> Self {
            Self {
                pairs: keys
                    .iter()
                    .map(|key| (*key, std::env::var_os(key)))
                    .collect(),
            }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, previous) in &self.pairs {
                match previous {
                    // SAFETY: tests hold INSTALL_ENV_LOCK; restored after each case.
                    Some(value) => unsafe { std::env::set_var(key, value) },
                    None => unsafe { std::env::remove_var(key) },
                }
            }
        }
    }

    #[test]
    fn companion_install_copies_the_extension_and_installs_the_native_host() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("manifest.json"), "{}").unwrap();
        std::fs::write(dist.path().join("background.js"), "//").unwrap();
        let home = tempfile::tempdir().unwrap();
        // SAFETY: single-threaded test process env; restored after.
        let previous = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", home.path()) };
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.path().join("Library/Application Support")).unwrap();
        let result = install_firefox_companion(Some(dist.path()));
        match previous {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let install = result.expect("companion installs");
        assert!(install.extension_dir.join("manifest.json").is_file());
        assert!(install.extension_dir.join("background.js").is_file());
        assert!(install.wrapper_path.is_file());
        assert!(install.manifest_path.is_file());
        // The descriptor is written by enrollment, not the installer.
        assert!(!install.descriptor_path.exists());
        assert_eq!(
            install.descriptor_path.parent().unwrap(),
            install.extension_dir.parent().unwrap()
        );
        assert!(install.sideload_path.join("manifest.json").is_file());
        assert!(install.sideload_path.join("background.js").is_file());
        assert_eq!(
            install.sideload_path,
            install
                .profile_dir
                .join("extensions")
                .join(COMPANION_GECKO_ID)
        );
        let user_js = std::fs::read_to_string(install.profile_dir.join("user.js")).unwrap();
        for &(name, _) in FIREFOX_PROFILE_PREFS.iter().chain(FIREFOX_PAGE_PREFS) {
            assert!(
                user_js.contains(&format!("user_pref(\"{name}\"")),
                "missing pref {name} in user.js:\n{user_js}"
            );
        }
    }

    fn wrapper_after_companion_install(home: &Path) -> String {
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("manifest.json"), "{}").unwrap();
        let _env = EnvRestore::capture(&["HOME", "XDG_CONFIG_HOME"]);
        // SAFETY: tests hold INSTALL_ENV_LOCK; EnvRestore puts the process env back.
        unsafe {
            std::env::set_var("HOME", home);
            #[cfg(not(target_os = "macos"))]
            std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        }
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.join("Library/Application Support")).unwrap();
        let install = install_firefox_companion(Some(dist.path())).expect("companion installs");
        std::fs::read_to_string(install.wrapper_path).unwrap()
    }

    #[test]
    fn companion_wrapper_execs_the_cli_the_same_install_put_on_path() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let build = build_dir_with(&["bobby", GATEWAY_COMMAND, ACP_GATEWAY_COMMAND]);
        let bin = tempfile::tempdir().unwrap();
        let bobby = install_cli_from(&build.path().join("bobby"), bin.path())
            .unwrap()
            .bobby;
        remember_installed_cli(&bobby);
        let _clear = scopeguard_clear_installed_cli();
        let home = tempfile::tempdir().unwrap();
        let wrapper = wrapper_after_companion_install(home.path());
        assert!(
            wrapper.starts_with(&format!(
                "#!/bin/sh\nexec {} firefox-native-host ",
                crate::shell_quote(&bobby)
            )),
            "{wrapper}"
        );
    }

    #[test]
    fn companion_wrapper_execs_an_installed_cli_over_the_running_build() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let build = build_dir_with(&["bobby", GATEWAY_COMMAND, ACP_GATEWAY_COMMAND]);
        let home = tempfile::tempdir().unwrap();
        let bobby = install_cli_from(&build.path().join("bobby"), &home.path().join(".local/bin"))
            .unwrap()
            .bobby;
        let wrapper = wrapper_after_companion_install(home.path());
        assert!(
            wrapper.starts_with(&format!(
                "#!/bin/sh\nexec {} firefox-native-host ",
                crate::shell_quote(&bobby)
            )),
            "{wrapper}"
        );
    }

    #[test]
    fn companion_install_sideload_upgrades_and_preserves_custom_user_js() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("manifest.json"), r#"{"v":1}"#).unwrap();
        std::fs::write(dist.path().join("background.js"), "// v1").unwrap();
        let home = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("HOME");
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        unsafe {
            std::env::set_var("HOME", home.path());
            #[cfg(not(target_os = "macos"))]
            std::env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
        }
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.path().join("Library/Application Support")).unwrap();

        let first = install_firefox_companion(Some(dist.path())).expect("first install");
        let user_js_path = first.profile_dir.join("user.js");
        let mut user_js = std::fs::read_to_string(&user_js_path).unwrap();
        user_js.push_str("user_pref(\"bobby.test.custom\", true);\n");
        std::fs::write(&user_js_path, &user_js).unwrap();
        let defaults_path = firefox_companion::selection::enroll_defaults_path(
            first.descriptor_path.parent().unwrap(),
        );
        let mut defaults =
            firefox_companion::selection::read_enroll_defaults(&defaults_path).unwrap();
        defaults.companion_bind = "127.0.0.1:7611".parse().unwrap();
        firefox_companion::selection::write_enroll_defaults(&defaults_path, &defaults).unwrap();
        // Stale xpi from an older manual install must not block unpacked sideload.
        let stale_xpi = first
            .profile_dir
            .join("extensions")
            .join(format!("{COMPANION_GECKO_ID}.xpi"));
        std::fs::write(&stale_xpi, b"stale").unwrap();
        std::fs::write(first.sideload_path.join("stale-asset.js"), "// gone").unwrap();

        std::fs::write(dist.path().join("manifest.json"), r#"{"v":2}"#).unwrap();
        std::fs::write(dist.path().join("background.js"), "// v2").unwrap();
        std::fs::write(dist.path().join("popup.js"), "// new").unwrap();
        let second = install_firefox_companion(Some(dist.path())).expect("reinstall");

        match previous_home {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        match previous_xdg {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }

        assert_eq!(
            std::fs::read_to_string(second.sideload_path.join("manifest.json")).unwrap(),
            r#"{"v":2}"#
        );
        assert_eq!(
            std::fs::read_to_string(second.sideload_path.join("background.js")).unwrap(),
            "// v2"
        );
        assert!(second.sideload_path.join("popup.js").is_file());
        assert!(!second.sideload_path.join("stale-asset.js").exists());
        assert!(!stale_xpi.exists());
        let preserved = std::fs::read_to_string(second.profile_dir.join("user.js")).unwrap();
        assert!(preserved.contains("user_pref(\"bobby.test.custom\", true);"));
        assert_eq!(
            firefox_companion::selection::read_enroll_defaults(&defaults_path).unwrap(),
            defaults
        );
        for &(name, _) in FIREFOX_PROFILE_PREFS.iter().chain(FIREFOX_PAGE_PREFS) {
            assert!(preserved.contains(&format!("user_pref(\"{name}\"")));
        }
    }

    #[test]
    fn install_writes_enroll_defaults_next_to_descriptor() {
        use firefox_companion::selection::{enroll_defaults_path, read_enroll_defaults};

        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("manifest.json"), "{}").unwrap();
        std::fs::write(dist.path().join("background.js"), "//").unwrap();
        let home = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("HOME");
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        unsafe {
            std::env::set_var("HOME", home.path());
            #[cfg(not(target_os = "macos"))]
            std::env::set_var("XDG_CONFIG_HOME", home.path().join(".config"));
        }
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.path().join("Library/Application Support")).unwrap();

        let install = install_firefox_companion(Some(dist.path()));
        match previous_home {
            Some(value) => unsafe { std::env::set_var("HOME", value) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        match previous_xdg {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }

        let install = install.expect("companion installs");
        let config_dir = install.descriptor_path.parent().unwrap();
        let defaults_path = enroll_defaults_path(config_dir);
        assert!(defaults_path.is_file());
        assert_eq!(
            defaults_path.parent().unwrap(),
            install.descriptor_path.parent().unwrap()
        );

        let defaults = read_enroll_defaults(&defaults_path).unwrap();
        assert_eq!(defaults.profile_dir, config_dir.join("firefox-profile"));
        assert!(defaults.profile_dir.is_dir());
        assert_eq!(defaults.companion_bind.to_string(), "127.0.0.1:0");
        assert_eq!(defaults.descriptor_path, install.descriptor_path);
    }

    fn signed_bundle() -> tempfile::TempDir {
        let dist = tempfile::tempdir().unwrap();
        std::fs::write(dist.path().join("manifest.json"), "{}").unwrap();
        std::fs::write(dist.path().join("background.js"), "//").unwrap();
        std::fs::write(dist.path().join(SIGNED_COMPANION_XPI), b"signed build").unwrap();
        dist
    }

    fn isolated_home(home: &Path) {
        // SAFETY: tests hold INSTALL_ENV_LOCK; EnvRestore puts the process env back.
        unsafe {
            std::env::set_var("HOME", home);
            std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        }
        #[cfg(target_os = "macos")]
        std::fs::create_dir_all(home.join("Library/Application Support")).unwrap();
    }

    #[test]
    fn companion_install_uses_the_signed_build_for_the_default_scope() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let _env = EnvRestore::capture(&["HOME", "XDG_CONFIG_HOME", "BOBBY_BROWSER_SCOPE_DIR"]);
        let home = tempfile::tempdir().unwrap();
        isolated_home(home.path());
        // SAFETY: as above.
        unsafe { std::env::remove_var("BOBBY_BROWSER_SCOPE_DIR") };
        let dist = signed_bundle();
        // An earlier unpacked install must not leave a second copy behind.
        std::fs::rename(
            dist.path().join(SIGNED_COMPANION_XPI),
            home.path().join("held.xpi"),
        )
        .unwrap();
        let unpacked = install_firefox_companion(Some(dist.path())).expect("unpacked install");
        assert!(!unpacked.signed);
        std::fs::rename(
            home.path().join("held.xpi"),
            dist.path().join(SIGNED_COMPANION_XPI),
        )
        .unwrap();

        let install = install_firefox_companion(Some(dist.path())).expect("signed install");

        assert!(install.signed);
        let extensions = install.profile_dir.join("extensions");
        assert_eq!(
            install.sideload_path,
            extensions.join(format!("{COMPANION_GECKO_ID}.xpi"))
        );
        assert_eq!(
            std::fs::read(&install.sideload_path).unwrap(),
            b"signed build"
        );
        assert!(!extensions.join(COMPANION_GECKO_ID).exists());
    }

    #[test]
    fn companion_install_keeps_the_unpacked_build_for_a_scoped_install() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let _env = EnvRestore::capture(&["HOME", "XDG_CONFIG_HOME", "BOBBY_BROWSER_SCOPE_DIR"]);
        let home = tempfile::tempdir().unwrap();
        isolated_home(home.path());
        let scope = home.path().join("scopes/team-a");
        // SAFETY: as above.
        unsafe { std::env::set_var("BOBBY_BROWSER_SCOPE_DIR", &scope) };
        let dist = signed_bundle();

        let install = install_firefox_companion(Some(dist.path())).expect("scoped install");

        assert!(!install.signed);
        let extensions = install.profile_dir.join("extensions");
        assert_eq!(install.sideload_path, extensions.join(COMPANION_GECKO_ID));
        assert!(!extensions
            .join(format!("{COMPANION_GECKO_ID}.xpi"))
            .exists());
        assert!(!install.sideload_path.join(SIGNED_COMPANION_XPI).exists());
        let scope_file: serde_json::Value = serde_json::from_slice(
            &std::fs::read(install.sideload_path.join("bobby-scope.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            scope_file["nativeHostName"],
            crate::runtime_scopes::native_host_name(&scope).unwrap()
        );
        assert_ne!(
            scope_file["nativeHostName"],
            crate::runtime_scopes::DEFAULT_NATIVE_HOST_NAME
        );
    }

    #[test]
    fn companion_install_reports_a_missing_extension_build() {
        let missing = tempfile::tempdir().unwrap();
        let error = install_firefox_companion(Some(missing.path()))
            .expect_err("an empty directory is not a built extension");
        assert!(format!("{error:#}").contains("companion extension build not found"));
    }

    #[test]
    fn merging_rejects_a_config_that_is_not_an_object() {
        let _lock = INSTALL_ENV_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".mcp.json"), "[1,2,3]").unwrap();
        assert!(merge_host_config(HostKind::Claude, root.path()).is_err());
    }
}

// ---------------------------------------------------------------------------
// Browser companions
// ---------------------------------------------------------------------------

/// Where the Firefox companion pieces live after installation: extension
/// copy, native-host wrapper, and pairing descriptor under the bobby config
/// dir; the manifest goes to Mozilla's per-platform native-messaging dir;
/// the profile receives the Mozilla-signed `.xpi` when the bundle carries one
/// and the scope is the default, otherwise an unpacked sideload, plus
/// `user.js` prefs.
#[derive(Debug)]
pub struct CompanionInstall {
    pub extension_dir: PathBuf,
    pub wrapper_path: PathBuf,
    pub manifest_path: PathBuf,
    pub descriptor_path: PathBuf,
    pub profile_dir: PathBuf,
    /// `<profile>/extensions/<id>.xpi` when signed, `<profile>/extensions/<id>/` when unpacked.
    pub sideload_path: PathBuf,
    /// Release Firefox accepts only the signed build.
    pub signed: bool,
}

/// Gecko add-on id from `packages/firefox-companion/manifest.json`.
const COMPANION_GECKO_ID: &str = "firefox-companion@bobby-browser.local";

/// The Mozilla-signed build the release workflow places inside the bundle.
/// Signing fixes its `bobby-scope.json` to the default native host, so a
/// team or project scope still gets the unpacked sideload.
const SIGNED_COMPANION_XPI: &str = "bobby-firefox-companion.xpi";

/// Prefs required for unsigned permanent sideload on Dev Edition / Nightly / ESR.
const FIREFOX_PROFILE_PREFS: &[(&str, &str)] = &[
    ("xpinstall.signatures.required", "false"),
    ("extensions.autoDisableScopes", "14"),
    // Reconcile profile add-ons at startup, before they run, so a companion
    // replaced on disk starts once per Firefox start.
    ("extensions.startupScanScopes", "1"),
];

/// Prefs that make a page in a managed profile behave as in a foreground tab.
/// Pages open as background tabs, so background timer throttling is off.
pub const FIREFOX_PAGE_PREFS: &[(&str, &str)] = &[
    ("privacy.resistFingerprinting", "false"),
    ("ui.systemUsesDarkTheme", "1"),
    ("dom.min_background_timeout_value", "4"),
    (
        "dom.min_background_timeout_value_without_budget_throttling",
        "4",
    ),
    ("dom.timeout.enable_budget_timer_throttling", "false"),
];

fn bobby_config_dir() -> Result<PathBuf> {
    config::bobby_config_dir().context("config directory unavailable")
}

fn native_messaging_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("home directory unavailable")?;
    Ok(match std::env::consts::OS {
        "macos" => home
            .join("Library")
            .join("Application Support")
            .join("Mozilla")
            .join("NativeMessagingHosts"),
        "linux" => home.join(".mozilla").join("native-messaging-hosts"),
        other => anyhow::bail!("Firefox native messaging is unsupported on {other}"),
    })
}

/// Whether any Firefox binary is discoverable — the companion item defaults
/// off when there is nothing to pair with.
fn firefox_present() -> bool {
    if std::env::consts::OS == "macos" {
        for candidate in [
            "/Applications/Firefox.app/Contents/MacOS/firefox",
            "/Applications/Firefox Developer Edition.app/Contents/MacOS/firefox",
        ] {
            if Path::new(candidate).is_file() {
                return true;
            }
        }
    }
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                dir.join("firefox").is_file() || dir.join("firefox-developer-edition").is_file()
            })
        })
        .unwrap_or(false)
}

/// Locate the built companion extension: an explicit flag first, then the
/// repo layout relative to the running binary (`target/<profile>/bobby` →
/// repo root two levels up), then the current directory.
fn find_companion_dist(explicit: Option<&Path>) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = explicit.into_iter().map(Path::to_path_buf).collect();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(prefix) = exe.parent().and_then(Path::parent) {
            candidates.push(prefix.join("share/bobby-browser/firefox-companion"));
        }
        if let Some(root) = exe.parent().and_then(Path::parent).and_then(Path::parent) {
            candidates.push(root.join("packages/firefox-companion/dist"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("packages/firefox-companion/dist"));
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.join("manifest.json").is_file())
        .ok_or_else(|| {
            anyhow!(
                "companion extension build not found; run `pnpm --filter @cavi-ai/bobby-firefox-companion build` or pass --extension <dir>"
            )
        })
}

/// Install the Firefox companion: copy the built extension into the bobby
/// config dir, install the native-host wrapper and manifest, ensure the Bobby
/// Firefox profile prefs, and permanently install the extension into that
/// profile: the signed `.xpi` for the default scope when the bundle has one,
/// otherwise an unpacked sideload. Pairing is a later step (toolbar Pair).
pub fn install_firefox_companion(extension: Option<&Path>) -> Result<CompanionInstall> {
    let dist = find_companion_dist(extension)?;
    let config = bobby_config_dir()?;
    let extension_dir = config.join("firefox-companion");
    copy_dir(&dist, &extension_dir)?;
    let profile_dir = config.join("firefox-profile");
    std::fs::create_dir_all(&profile_dir)?;
    ensure_firefox_profile_user_js(&profile_dir)?;
    let host_name = crate::runtime_scopes::native_host_name(&config)?;
    let extensions_dir = profile_dir.join("extensions");
    let signed_xpi = dist.join(SIGNED_COMPANION_XPI);
    let signed =
        signed_xpi.is_file() && host_name == crate::runtime_scopes::DEFAULT_NATIVE_HOST_NAME;
    let sideload_path = if signed {
        install_signed_extension(&signed_xpi, &extensions_dir)?
    } else {
        let sideload_dir = extensions_dir.join(COMPANION_GECKO_ID);
        sideload_unpacked_extension(&dist, &sideload_dir)?;
        sideload_dir
    };
    let install = CompanionInstall {
        extension_dir,
        wrapper_path: config.join("firefox-native-host"),
        manifest_path: native_messaging_dir()?.join(format!(
            "{}.json",
            crate::runtime_scopes::native_host_name(&config)?
        )),
        descriptor_path: config.join("firefox-native-host-descriptor.json"),
        profile_dir: profile_dir.clone(),
        sideload_path,
        signed,
    };
    crate::install_native_host(crate::NativeHostInstallConfig {
        wrapper_path: install.wrapper_path.clone(),
        manifest_path: install.manifest_path.clone(),
        cli_path: canonical_cli_path()?,
        descriptor_path: install.descriptor_path.clone(),
    })?;
    if !signed {
        std::fs::write(
            install.sideload_path.join("bobby-scope.json"),
            serde_json::to_vec(&serde_json::json!({ "nativeHostName": host_name }))?,
        )?;
    }
    let defaults = firefox_companion::selection::FirefoxEnrollDefaults {
        profile_dir,
        companion_bind: firefox_companion::selection::DEFAULT_COMPANION_BIND
            .parse()
            .expect("default companion bind is valid"),
        descriptor_path: install.descriptor_path.clone(),
    };
    let defaults_path = firefox_companion::selection::enroll_defaults_path(&config);
    if !file_present(&defaults_path)? {
        firefox_companion::selection::write_enroll_defaults(&defaults_path, &defaults)?;
    }
    Ok(install)
}

/// Create or append missing `user.js` prefs without wiping operator-owned lines.
fn ensure_firefox_profile_user_js(profile_dir: &Path) -> Result<()> {
    let path = profile_dir.join("user.js");
    let existing = if path.is_file() {
        std::fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let mut additions = String::new();
    for &(name, value) in FIREFOX_PROFILE_PREFS.iter().chain(FIREFOX_PAGE_PREFS) {
        let marker = format!("user_pref(\"{name}\"");
        if !existing.contains(&marker) {
            additions.push_str(&format!("user_pref(\"{name}\", {value});\n"));
        }
    }
    if additions.is_empty() {
        return Ok(());
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&additions);
    std::fs::write(path, out)?;
    Ok(())
}

/// Replace the unpacked sideload directory so upgrades drop removed assets.
/// Also removes a stale `{id}.xpi` if present so Firefox does not see two copies.
fn sideload_unpacked_extension(dist: &Path, sideload_dir: &Path) -> Result<()> {
    let extensions_dir = sideload_dir
        .parent()
        .ok_or_else(|| anyhow!("sideload path has no parent"))?;
    std::fs::create_dir_all(extensions_dir)?;
    let stale_xpi = extensions_dir.join(format!("{COMPANION_GECKO_ID}.xpi"));
    if stale_xpi.is_file() {
        std::fs::remove_file(&stale_xpi)?;
    }
    if sideload_dir.exists() {
        std::fs::remove_dir_all(sideload_dir)?;
    }
    copy_dir(dist, sideload_dir)?;
    let bundled_xpi = sideload_dir.join(SIGNED_COMPANION_XPI);
    if bundled_xpi.is_file() {
        std::fs::remove_file(bundled_xpi)?;
    }
    Ok(())
}

/// Install the signed build as `{id}.xpi`, the file name Firefox requires for
/// a profile-scope extension, and drop an unpacked copy so Firefox does not
/// see two.
fn install_signed_extension(xpi: &Path, extensions_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(extensions_dir)?;
    let unpacked = extensions_dir.join(COMPANION_GECKO_ID);
    if unpacked.exists() {
        std::fs::remove_dir_all(&unpacked)?;
    }
    let target = extensions_dir.join(format!("{COMPANION_GECKO_ID}.xpi"));
    std::fs::copy(xpi, &target)?;
    Ok(target)
}

fn copy_dir(source: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
