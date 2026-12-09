use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::mmu::{IndexOptions, IndexReport, VmStore};

/// Compact filesystem metadata fingerprint mapping normalized relative path -> `(byte_len, mtime_nanos)`.
pub type FileFingerprint = BTreeMap<String, (u64, u128)>;

/// Runtime telemetry for a live `--watch` background re-indexer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchStatus {
    pub dir: String,
    pub interval_ms: u64,
    pub sync_runs: u64,
    pub files_added: u64,
    pub files_updated: u64,
    pub files_pruned: u64,
    pub last_sync_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl WatchStatus {
    pub fn new(dir: &Path, interval_ms: u64) -> Self {
        Self {
            dir: dir.display().to_string(),
            interval_ms,
            sync_runs: 0,
            files_added: 0,
            files_updated: 0,
            files_pruned: 0,
            last_sync_unix: 0,
            last_error: None,
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn normalize_rel(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

/// Capture a fast metadata-only snapshot (`size` + `mtime`) of indexable files without reading file bodies.
pub fn snapshot_dir(source: &Path, store_dir: &Path, respect_gitignore: bool) -> FileFingerprint {
    let mut fp = FileFingerprint::new();
    if !source.exists() {
        return fp;
    }
    if source.is_file() {
        if let Ok(m) = fs::metadata(source) {
            let name = source
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "document".to_string());
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            fp.insert(name, (m.len(), mtime));
        }
        return fp;
    }

    let store_canon = fs::canonicalize(store_dir).ok();
    let source_canon = fs::canonicalize(source).ok();
    let store_rel_prefix: Option<String> = match (&source_canon, &store_canon) {
        (Some(sc), Some(st)) if sc == st => return fp,
        (Some(sc), Some(st)) => st
            .strip_prefix(sc)
            .ok()
            .map(normalize_rel)
            .filter(|s| !s.is_empty()),
        _ => None,
    };

    let mut wb = WalkBuilder::new(source);
    wb.hidden(true)
        .require_git(false)
        .git_ignore(respect_gitignore)
        .git_global(respect_gitignore)
        .git_exclude(respect_gitignore)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            if !e.file_type().is_some_and(|ft| ft.is_dir()) {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            if matches!(name.as_ref(), ".git" | ".pagevm") {
                return false;
            }
            if respect_gitignore
                && matches!(
                    name.as_ref(),
                    "node_modules"
                        | "target"
                        | ".venv"
                        | "venv"
                        | "__pycache__"
                        | ".next"
                        | ".nuxt"
                )
            {
                return false;
            }
            true
        });

    for entry in wb.build().flatten() {
        let path = entry.path();
        let is_file = match entry.file_type() {
            Some(ft) if ft.is_file() => true,
            Some(ft) if ft.is_symlink() => path.is_file(),
            Some(_) => false,
            None => path.is_file(),
        };
        if !is_file || path.extension().and_then(|s| s.to_str()) == Some("pvm") {
            continue;
        }
        let rel = path.strip_prefix(source).unwrap_or(path);
        let rel_str = normalize_rel(rel);
        if rel_str.starts_with(".git/") || rel_str.starts_with(".pagevm/") {
            continue;
        }
        if let Some(ref prefix) = store_rel_prefix {
            if rel_str == *prefix
                || (rel_str.starts_with(prefix.as_str())
                    && rel_str.as_bytes().get(prefix.len()) == Some(&b'/'))
            {
                continue;
            }
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            fp.insert(rel_str, (meta.len(), mtime));
        }
    }

    fp
}

/// Compare `watch_dir` against `last_fp`; if anything was added, modified, or removed,
/// incrementally append a lightweight delta `.pvm` segment (skipping LCP dupes for low latency)
/// and prune deleted paths.
pub fn sync_if_changed(
    store: &mut VmStore,
    watch_dir: &Path,
    last_fp: &mut Option<FileFingerprint>,
    status: &mut WatchStatus,
) -> Result<Option<IndexReport>> {
    let fp = snapshot_dir(watch_dir, store.root_dir(), true);
    if last_fp.as_ref() == Some(&fp) {
        return Ok(None);
    }

    let opts = IndexOptions {
        sa_rate: store.manifest().sa_rate,
        isa_rate: store.manifest().isa_rate,
        prune_deleted: true,
        detect_dupes_min_len: None,
        respect_gitignore: true,
        ..IndexOptions::default()
    };

    match store.index_path(watch_dir, &opts) {
        Ok(rep) => {
            *last_fp = Some(fp);
            status.last_error = None;
            if rep.added > 0 || rep.updated > 0 || rep.pruned > 0 {
                status.sync_runs += 1;
                status.files_added += rep.added as u64;
                status.files_updated += rep.updated as u64;
                status.files_pruned += rep.pruned as u64;
                status.last_sync_unix = now_unix();
                Ok(Some(rep))
            } else {
                Ok(None)
            }
        }
        Err(e) => {
            status.last_error = Some(e.to_string());
            Err(e)
        }
    }
}

/// RAII handle for the zero-dependency polling background watcher thread.
pub struct WatcherHandle {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<WatchStatus>>,
    join: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    /// Start a background polling thread that computes metadata snapshots outside the store lock
    /// and invokes `with_store` only when a filesystem change is detected.
    pub fn spawn<F>(
        watch_dir: PathBuf,
        store_dir: PathBuf,
        interval: Duration,
        initial_fp: Option<FileFingerprint>,
        initial_status: WatchStatus,
        mut with_store: F,
    ) -> Self
    where
        F: FnMut(&mut dyn FnMut(&mut VmStore)) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(initial_status));
        let stop_ref = Arc::clone(&stop);
        let status_ref = Arc::clone(&status);
        let poll_interval = interval.max(Duration::from_millis(250));
        let slice = Duration::from_millis(200);

        let join = thread::Builder::new()
            .name("pagevm-watcher".into())
            .spawn(move || {
                let mut last_fp = initial_fp;
                while !stop_ref.load(Ordering::Relaxed) {
                    let mut slept = Duration::ZERO;
                    while slept < poll_interval && !stop_ref.load(Ordering::Relaxed) {
                        let step = (poll_interval - slept).min(slice);
                        thread::sleep(step);
                        slept += step;
                    }
                    if stop_ref.load(Ordering::Relaxed) {
                        break;
                    }

                    // Walk metadata without holding the server/store lock.
                    let fp = snapshot_dir(&watch_dir, &store_dir, true);
                    if last_fp.as_ref() == Some(&fp) {
                        continue;
                    }

                    let mut st_local = status_ref.lock().unwrap().clone();
                    let mut synced_report: Option<IndexReport> = None;
                    let mut err_msg: Option<String> = None;

                    with_store(&mut |store: &mut VmStore| {
                        let opts = IndexOptions {
                            sa_rate: store.manifest().sa_rate,
                            isa_rate: store.manifest().isa_rate,
                            prune_deleted: true,
                            detect_dupes_min_len: None,
                            respect_gitignore: true,
                            ..IndexOptions::default()
                        };
                        match store.index_path(&watch_dir, &opts) {
                            Ok(rep) => {
                                st_local.last_error = None;
                                if rep.added > 0 || rep.updated > 0 || rep.pruned > 0 {
                                    st_local.sync_runs += 1;
                                    st_local.files_added += rep.added as u64;
                                    st_local.files_updated += rep.updated as u64;
                                    st_local.files_pruned += rep.pruned as u64;
                                    st_local.last_sync_unix = now_unix();
                                    synced_report = Some(rep);
                                }
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                st_local.last_error = Some(msg.clone());
                                err_msg = Some(msg);
                            }
                        }
                    });

                    if err_msg.is_none() {
                        last_fp = Some(fp);
                    }
                    *status_ref.lock().unwrap() = st_local;

                    if let Some(rep) = synced_report {
                        eprintln!(
                            "[pagevm watch] synced in {:.1} ms (+{} ~{} -{})",
                            rep.elapsed_ms, rep.added, rep.updated, rep.pruned
                        );
                    } else if let Some(msg) = err_msg {
                        eprintln!("[pagevm watch] error: {msg}");
                    }
                }
            })
            .ok();

        Self { stop, status, join }
    }

    pub fn status(&self) -> WatchStatus {
        self.status.lock().unwrap().clone()
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}
