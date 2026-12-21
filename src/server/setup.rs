//! One-command MCP client setup (`pagevm setup`) and environment diagnostics (`pagevm doctor`).
//!
//! Zero external crates: uses `serde_json` to safely merge or remove the `pagevm` entry inside
//! existing MCP config files while preserving all sibling keys and creating a `.bak` copy first.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::error::{PageVmError, Result};
use crate::index::active_popcount_kernel;
use crate::mmu::page_table::{PVM_MAGIC, PVM_VERSION, PVM_VERSION_V3, PVM_VERSION_V4};
use crate::mmu::{OpenOptions, VmStore};

/// Supported MCP host clients for automatic configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpClient {
    ClaudeCode,
    ClaudeDesktop,
    Cursor,
    Windsurf,
    Vscode,
    Antigravity,
    Generic,
}

impl McpClient {
    pub const ALL_FILE_CLIENTS: [Self; 6] = [
        Self::ClaudeCode,
        Self::Cursor,
        Self::Vscode,
        Self::ClaudeDesktop,
        Self::Windsurf,
        Self::Antigravity,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::ClaudeDesktop => "claude-desktop",
            Self::Cursor => "cursor",
            Self::Windsurf => "windsurf",
            Self::Vscode => "vscode",
            Self::Antigravity => "antigravity",
            Self::Generic => "generic",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
            Self::Vscode => "VS Code",
            Self::Antigravity => "Antigravity",
            Self::Generic => "Generic MCP JSON",
        }
    }

    /// Top-level JSON object key holding server entries (`servers` for VS Code, `mcpServers` elsewhere).
    pub fn container_key(self) -> &'static str {
        match self {
            Self::Vscode => "servers",
            _ => "mcpServers",
        }
    }

    /// Whether the config file is scoped to the current project directory (`true`) or user profile (`false`).
    pub fn is_project_scoped(self) -> bool {
        matches!(self, Self::ClaudeCode | Self::Cursor | Self::Vscode)
    }

    /// Default configuration file path for this client on the current operating system.
    pub fn default_config_path(self, project_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::ClaudeCode => Some(project_dir.join(".mcp.json")),
            Self::Cursor => Some(project_dir.join(".cursor").join("mcp.json")),
            Self::Vscode => Some(project_dir.join(".vscode").join("mcp.json")),
            Self::ClaudeDesktop => claude_desktop_config_path(),
            Self::Windsurf => {
                home_dir().map(|h| h.join(".codeium").join("windsurf").join("mcp_config.json"))
            }
            Self::Antigravity => home_dir().map(|h| {
                h.join(".gemini")
                    .join("antigravity")
                    .join("mcp_config.json")
            }),
            Self::Generic => None,
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn claude_desktop_config_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|p| {
            PathBuf::from(p)
                .join("Claude")
                .join("claude_desktop_config.json")
        })
    }
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("Claude")
                .join("claude_desktop_config.json")
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".config")))
            .map(|c| c.join("Claude").join("claude_desktop_config.json"))
    }
}

/// Strip Windows extended-length prefix `\\?\` when displaying paths in JSON configs so editors accept them.
pub fn clean_display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw.into_owned()
}

fn normalize_abs(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    })
}

/// Parameters controlling [`apply_setup`].
#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub client: McpClient,
    pub project_dir: PathBuf,
    pub store_path: Option<PathBuf>,
    pub binary: Option<String>,
    pub server_name: String,
    pub budget: u32,
    pub use_mmap: bool,
    pub watch: bool,
    pub config_path: Option<PathBuf>,
    pub dry_run: bool,
    pub remove: bool,
}

/// Structured output returned by [`apply_setup`].
#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub client: String,
    pub action: String,
    pub written: bool,
    pub dry_run: bool,
    pub server_name: String,
    pub config_path: Option<String>,
    pub backup_path: Option<String>,
    pub project_dir: String,
    pub store_path: String,
    pub entry: Option<Value>,
    pub rendered_config: String,
}

/// Build the single MCP server entry JSON object for `client`.
pub fn build_server_entry(opts: &SetupOptions, abs_project: &Path, abs_store: &Path) -> Value {
    let command = opts.binary.clone().unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .map(|p| clean_display_path(&p))
            .unwrap_or_else(|| "pagevm".to_string())
    });

    let mut args = vec!["--store".to_string(), clean_display_path(abs_store)];
    if opts.use_mmap {
        args.push("--mmap".to_string());
    }
    args.push("mcp".to_string());
    if opts.watch {
        args.push("--watch".to_string());
        args.push(clean_display_path(abs_project));
    }
    args.push("--budget".to_string());
    args.push(opts.budget.to_string());

    if opts.client == McpClient::Vscode {
        json!({
            "type": "stdio",
            "command": command,
            "args": args,
        })
    } else {
        json!({
            "command": command,
            "args": args,
        })
    }
}

fn parse_config_object(path: &Path) -> Result<(Map<String, Value>, bool)> {
    if !path.exists() {
        return Ok((Map::new(), false));
    }
    let raw = fs::read_to_string(path)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok((Map::new(), true));
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|e| {
        PageVmError::Format(format!(
            "existing config '{}' is not strict JSON ({e}); aborting to avoid clobbering manual edits (comments / trailing commas are not rewritten automatically)",
            clean_display_path(path)
        ))
    })?;
    match val {
        Value::Object(map) => Ok((map, true)),
        _ => Err(PageVmError::Format(format!(
            "existing config '{}' root must be a JSON object",
            clean_display_path(path)
        ))),
    }
}

/// Safely merge (or remove) the PageVM MCP server entry into the chosen client's config file.
pub fn apply_setup(opts: &SetupOptions) -> Result<SetupReport> {
    if opts.server_name.trim().is_empty() {
        return Err(PageVmError::InvalidQuery(
            "--name must not be empty".to_string(),
        ));
    }

    let abs_project = normalize_abs(&opts.project_dir);
    let abs_store = match &opts.store_path {
        Some(p) => normalize_abs(p),
        None => abs_project.join(".pagevm"),
    };
    let entry = build_server_entry(opts, &abs_project, &abs_store);
    let key = opts.client.container_key();

    if opts.client == McpClient::Generic && opts.config_path.is_none() {
        let mut servers = Map::new();
        servers.insert(opts.server_name.clone(), entry.clone());
        let mut root = Map::new();
        root.insert(key.to_string(), Value::Object(servers));
        let rendered = serde_json::to_string_pretty(&Value::Object(root))?;
        return Ok(SetupReport {
            client: opts.client.id().to_string(),
            action: "print".to_string(),
            written: false,
            dry_run: true,
            server_name: opts.server_name.clone(),
            config_path: None,
            backup_path: None,
            project_dir: clean_display_path(&abs_project),
            store_path: clean_display_path(&abs_store),
            entry: Some(entry),
            rendered_config: rendered,
        });
    }

    let target = opts
        .config_path
        .clone()
        .or_else(|| opts.client.default_config_path(&abs_project))
        .ok_or_else(|| {
            PageVmError::NotFound(format!(
                "could not resolve default config directory for '{}'; pass --config <path>",
                opts.client.id()
            ))
        })?;

    let (mut root, existed) = parse_config_object(&target)?;

    let (action, out_entry, changed) = if opts.remove {
        let mut removed = false;
        if let Some(Value::Object(servers)) = root.get_mut(key) {
            removed = servers.remove(&opts.server_name).is_some();
        }
        (
            if removed { "removed" } else { "absent" }.to_string(),
            None,
            removed,
        )
    } else {
        let servers_val = root
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let servers = servers_val.as_object_mut().ok_or_else(|| {
            PageVmError::Format(format!(
                "expected '{}' in '{}' to be a JSON object",
                key,
                clean_display_path(&target)
            ))
        })?;
        let existed_entry = servers.get(&opts.server_name);
        let unchanged = existed_entry == Some(&entry);
        let act = if unchanged {
            "unchanged"
        } else if existed_entry.is_some() {
            "updated"
        } else {
            "added"
        };
        servers.insert(opts.server_name.clone(), entry.clone());
        (act.to_string(), Some(entry), !unchanged || !existed)
    };

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))?;
    rendered.push('\n');

    let mut backup_path = None;
    let mut written = false;

    if !opts.dry_run && changed {
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        if existed {
            let bak = PathBuf::from(format!("{}.bak", target.display()));
            fs::copy(&target, &bak)?;
            backup_path = Some(clean_display_path(&bak));
        }
        let tmp = PathBuf::from(format!("{}.pagevm.tmp", target.display()));
        fs::write(&tmp, rendered.as_bytes())?;
        if let Err(e) = fs::rename(&tmp, &target) {
            // On Windows, `rename` fails if destination already exists; overwrite directly after `.bak`.
            if target.exists() {
                fs::write(&target, rendered.as_bytes())?;
                let _ = fs::remove_file(&tmp);
            } else {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
        }
        written = true;
    }

    Ok(SetupReport {
        client: opts.client.id().to_string(),
        action,
        written,
        dry_run: opts.dry_run,
        server_name: opts.server_name.clone(),
        config_path: Some(clean_display_path(&target)),
        backup_path,
        project_dir: clean_display_path(&abs_project),
        store_path: clean_display_path(&abs_store),
        entry: out_entry,
        rendered_config: rendered,
    })
}

/// Per-client MCP config detection summary (never exposes sibling server env vars/secrets).
#[derive(Debug, Clone, Serialize)]
pub struct ClientCheck {
    pub client: String,
    pub display_name: String,
    pub scope: String,
    pub config_path: Option<String>,
    pub status: String, // "configured" | "file_exists" | "not_found" | "invalid_json" | "unknown_path"
}

/// Store health summary returned inside [`DoctorReport`].
#[derive(Debug, Clone, Serialize)]
pub struct StoreCheck {
    pub path: String,
    pub exists: bool,
    pub healthy: bool,
    pub error: Option<String>,
    pub live_docs: usize,
    pub total_pages: usize,
    pub segment_count: usize,
    pub tombstoned_docs: usize,
    pub segment_versions: BTreeMap<String, usize>,
    pub live_raw_bytes: u64,
    pub total_pvm_bytes: u64,
    pub compression_ratio: f64,
    pub mmap_zero_copy: bool,
    pub mmap_open_ms: Option<f64>,
    pub crc_verified: bool,
}

/// Full environment & store diagnostic payload produced by `pagevm doctor`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub binary_path: String,
    pub os: String,
    pub arch: String,
    pub popcount_kernel: String,
    pub parser_backend: String,
    pub current_pvm_version: u32,
    pub store: StoreCheck,
    pub mcp_clients: Vec<ClientCheck>,
    pub recommendations: Vec<String>,
}

fn sniff_pvm_version(path: &Path) -> String {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(_) => return "unreadable".to_string(),
    };
    let mut hdr = [0u8; 8];
    if f.read_exact(&mut hdr).is_err() {
        return "truncated".to_string();
    }
    if &hdr[0..4] != PVM_MAGIC {
        return "unknown_magic".to_string();
    }
    let ver = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    format!("v{ver}")
}

fn inspect_store(store_path: &Path, verify_crc: bool) -> (StoreCheck, Vec<String>) {
    let mut recs = Vec::new();
    let display = clean_display_path(&normalize_abs(store_path));
    let manifest_path = store_path.join("manifest.json");
    if !store_path.exists() || !manifest_path.exists() {
        recs.push(format!(
            "No store at '{}'. Run `pagevm index .` or start `pagevm mcp --watch .` to auto-create one.",
            clean_display_path(store_path)
        ));
        return (
            StoreCheck {
                path: display,
                exists: false,
                healthy: true,
                error: None,
                live_docs: 0,
                total_pages: 0,
                segment_count: 0,
                tombstoned_docs: 0,
                segment_versions: BTreeMap::new(),
                live_raw_bytes: 0,
                total_pvm_bytes: 0,
                compression_ratio: 0.0,
                mmap_zero_copy: false,
                mmap_open_ms: None,
                crc_verified: false,
            },
            recs,
        );
    }

    let mut versions: BTreeMap<String, usize> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(store_path) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) == Some("pvm") {
                let v = sniff_pvm_version(&p);
                *versions.entry(v).or_insert(0) += 1;
            }
        }
    }

    let t0 = Instant::now();
    match VmStore::open_with_options(store_path, OpenOptions::mmap(verify_crc)) {
        Ok(store) => {
            let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let stats = store.stats();
            let zero_copy = store.is_mmap_backed();
            let v3_count = versions
                .get(&format!("v{PVM_VERSION_V3}"))
                .copied()
                .unwrap_or(0);
            let v4_count = versions
                .get(&format!("v{PVM_VERSION_V4}"))
                .copied()
                .unwrap_or(0);
            if v3_count > 0 || v4_count > 0 {
                recs.push(format!(
                    "{} legacy PVM1 segment(s) detected (v3={v3_count}, v4={v4_count}; read transparently). Run `pagevm sleep` to upgrade in-place to v{PVM_VERSION} for sub-ms demand-paged --mmap Page Tables.",
                    v3_count + v4_count
                ));
            }
            if stats.tombstoned_docs > 0 {
                recs.push(format!(
                    "{} tombstoned doc(s) present (disables zero-metadata `count_fast`). Run `pagevm sleep` to compact.",
                    stats.tombstoned_docs
                ));
            }
            if stats.segment_count > 4 {
                recs.push(format!(
                    "{} LSM segments active. Run `pagevm sleep` offline to merge into 1 segment for single-digit µs `count()`.",
                    stats.segment_count
                ));
            }
            (
                StoreCheck {
                    path: display,
                    exists: true,
                    healthy: true,
                    error: None,
                    live_docs: stats.live_docs,
                    total_pages: stats.total_pages,
                    segment_count: stats.segment_count,
                    tombstoned_docs: stats.tombstoned_docs,
                    segment_versions: versions,
                    live_raw_bytes: stats.live_raw_bytes,
                    total_pvm_bytes: stats.total_pvm_bytes,
                    compression_ratio: stats.compression_ratio,
                    mmap_zero_copy: zero_copy,
                    mmap_open_ms: Some(open_ms),
                    crc_verified: verify_crc,
                },
                recs,
            )
        }
        Err(e) => {
            recs.push(
                "Store failed to open. Re-run with `--verify` to inspect checksums or rebuild via `pagevm index`."
                    .to_string(),
            );
            (
                StoreCheck {
                    path: display,
                    exists: true,
                    healthy: false,
                    error: Some(e.to_string()),
                    live_docs: 0,
                    total_pages: 0,
                    segment_count: versions.values().sum(),
                    tombstoned_docs: 0,
                    segment_versions: versions,
                    live_raw_bytes: 0,
                    total_pvm_bytes: 0,
                    compression_ratio: 0.0,
                    mmap_zero_copy: false,
                    mmap_open_ms: None,
                    crc_verified: verify_crc,
                },
                recs,
            )
        }
    }
}

fn check_client(client: McpClient, project_dir: &Path, server_name: &str) -> ClientCheck {
    let scope = if client.is_project_scoped() {
        "project"
    } else {
        "user"
    }
    .to_string();

    let Some(path) = client.default_config_path(project_dir) else {
        return ClientCheck {
            client: client.id().to_string(),
            display_name: client.display_name().to_string(),
            scope,
            config_path: None,
            status: "unknown_path".to_string(),
        };
    };

    let display = clean_display_path(&path);
    if !path.exists() {
        return ClientCheck {
            client: client.id().to_string(),
            display_name: client.display_name().to_string(),
            scope,
            config_path: Some(display),
            status: "not_found".to_string(),
        };
    }

    let status = match fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
    {
        Some(Value::Object(root)) => {
            let has_entry = root
                .get(client.container_key())
                .and_then(|v| v.as_object())
                .map(|m| m.contains_key(server_name))
                .unwrap_or(false);
            if has_entry {
                "configured"
            } else {
                "file_exists"
            }
        }
        _ => "invalid_json",
    };

    ClientCheck {
        client: client.id().to_string(),
        display_name: client.display_name().to_string(),
        scope,
        config_path: Some(display),
        status: status.to_string(),
    }
}

/// Inspect runtime CPU SIMD kernel, `.pagevm` store integrity, and MCP client configs.
pub fn run_doctor(store_path: &Path, project_dir: &Path, verify_crc: bool) -> DoctorReport {
    let abs_project = normalize_abs(project_dir);
    let binary_path = std::env::current_exe()
        .ok()
        .map(|p| clean_display_path(&p))
        .unwrap_or_else(|| "pagevm".to_string());

    let (store, mut recommendations) = inspect_store(store_path, verify_crc);
    let mcp_clients: Vec<ClientCheck> = McpClient::ALL_FILE_CLIENTS
        .iter()
        .map(|&c| check_client(c, &abs_project, "pagevm"))
        .collect();

    if !mcp_clients.iter().any(|c| c.status == "configured") {
        recommendations.push(
            "No MCP client configured yet. Run e.g. `pagevm setup claude-code` or `pagevm setup cursor` (preview first with `--dry-run`)."
                .to_string(),
        );
    }

    DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        binary_path,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        popcount_kernel: active_popcount_kernel().to_string(),
        parser_backend: crate::mmu::parser::active_parser_backend().to_string(),
        current_pvm_version: PVM_VERSION,
        store,
        mcp_clients,
        recommendations,
    }
}
