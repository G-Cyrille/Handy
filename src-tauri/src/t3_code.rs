//! T3 Code integration: send voice transcripts + multi-monitor screenshots
//! directly to a new or existing T3 Code thread via the bundled `t3` CLI.

use crate::portable;
use crate::screenshot::CapturedScreenshot;
use crate::settings;
use log::{debug, info, warn};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Maximum time to wait for a `t3` CLI invocation.
const T3_CLI_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time to wait for status / thread listing queries.
const T3_STATUS_TIMEOUT: Duration = Duration::from_secs(8);

/// Keep the most recent N screen capture folders on disk so recent T3 Code
/// threads can still read their images without unbounded disk growth.
const MAX_CAPTURE_SETS: usize = 50;

static CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Summary of a T3 Code project discovered from local T3 Code state,
/// ordered by most recently used (latest thread or project activity).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct T3CodeProjectInfo {
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
    pub last_used_at: String,
    pub is_scratch: bool,
}

/// Summary of a T3 Code thread returned by `t3 thread list --json`.
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct T3CodeThreadInfo {
    pub thread_id: String,
    pub project_id: Option<String>,
    pub title: String,
    pub link: Option<String>,
    pub status: Option<String>,
    pub updated_at: Option<String>,
}

/// Live connection status & recent threads for the T3 Code settings screen.
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct T3CodeStatus {
    pub available: bool,
    pub cli_path: Option<String>,
    pub version: Option<String>,
    pub project_resolved: String,
    pub default_scratch_path: String,
    pub project_error: Option<String>,
    pub recent_threads: Vec<T3CodeThreadInfo>,
}

/// Result returned after sending a voice capture to T3 Code.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct T3CodeSendResult {
    pub thread_id: String,
    pub title: String,
    pub link: Option<String>,
    pub created_new: bool,
    pub screenshot_count: usize,
}

/// Event emitted whenever Handy updates the tracked last T3 Code thread.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct T3CodeThreadUpdatedEvent {
    pub thread_id: String,
    pub title: String,
    pub link: String,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

pub fn expand_home_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = home_dir() {
            return home.to_string_lossy().into_owned();
        }
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    trimmed.to_string()
}

/// Default T3 Code Scratch ("No project") directory.
pub fn default_scratch_project_path() -> String {
    t3_home_dir()
        .map(|home| home.join("scratch"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "~/.t3/scratch".to_string())
}

fn t3_home_dir() -> Option<PathBuf> {
    std::env::var_os("T3CODE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".t3")))
}

fn t3_state_db_path() -> Option<PathBuf> {
    t3_home_dir().map(|dir| dir.join("userdata").join("statev2.sqlite"))
}

/// Read non-deleted, non-archived T3 Code projects ordered by most recent usage
/// (matching T3 Code's sidebar ordering).
pub fn load_projects_from_db(
    db_path: &Path,
    scratch_path: &str,
) -> Result<Vec<T3CodeProjectInfo>, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open T3 Code database: {e}"))?;
    let _ = conn.busy_timeout(Duration::from_millis(200));

    let mut stmt = conn
        .prepare(
            "SELECT p.project_id,
                    p.title,
                    p.workspace_root,
                    COALESCE(MAX(t.updated_at), p.updated_at) AS last_used_at
             FROM projection_projects p
             LEFT JOIN orchestration_v2_projection_threads t
               ON t.project_id = p.project_id AND t.deleted_at IS NULL
             WHERE p.deleted_at IS NULL AND p.archived_at IS NULL
             GROUP BY p.project_id
             ORDER BY last_used_at DESC, p.title COLLATE NOCASE ASC",
        )
        .map_err(|e| format!("Failed to query T3 Code projects: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            let project_id: String = row.get(0)?;
            let title: String = row.get(1)?;
            let workspace_root: String = row.get(2)?;
            let last_used_at: String = row.get(3)?;
            let is_scratch = workspace_root == scratch_path;
            Ok(T3CodeProjectInfo {
                project_id,
                title,
                workspace_root,
                last_used_at,
                is_scratch,
            })
        })
        .map_err(|e| format!("Failed to iterate T3 Code projects: {e}"))?;

    let mut projects = Vec::new();
    for row in rows {
        match row {
            Ok(project) => projects.push(project),
            Err(err) => warn!("Skipping unreadable T3 Code project row: {err}"),
        }
    }
    Ok(projects)
}

/// Discover T3 Code projects ordered by most recently used.
pub fn discover_t3_code_projects() -> Vec<T3CodeProjectInfo> {
    let scratch = default_scratch_project_path();
    let Some(db_path) = t3_state_db_path() else {
        return Vec::new();
    };
    if !db_path.is_file() {
        return Vec::new();
    }
    match load_projects_from_db(&db_path, &scratch) {
        Ok(projects) => projects,
        Err(err) => {
            warn!(
                "Could not load T3 Code projects from {}: {err}",
                db_path.display()
            );
            Vec::new()
        }
    }
}

/// Human-readable short label for the currently selected T3 Code project.
pub fn resolve_project_display_name(configured: &str) -> String {
    let resolved = resolve_project_arg(configured);
    let scratch = default_scratch_project_path();
    let projects = discover_t3_code_projects();
    if let Some(found) = projects
        .iter()
        .find(|p| p.workspace_root == resolved || p.project_id == configured.trim())
    {
        return found.title.clone();
    }
    if configured.trim().is_empty() || resolved == scratch {
        return "No project".to_string();
    }
    Path::new(&resolved)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or(resolved)
}

/// Resolve the configured project (falling back to Scratch when empty).
pub fn resolve_project_arg(configured: &str) -> String {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        default_scratch_project_path()
    } else {
        expand_home_dir(trimmed)
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locate the `t3` CLI executable.
pub fn resolve_cli_path(configured: &str) -> Option<PathBuf> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let candidate = PathBuf::from(expand_home_dir(trimmed));
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    if let Some(home) = home_dir() {
        let bundled = home.join(".t3").join("bin").join("t3");
        if is_executable_file(&bundled) {
            return Some(bundled);
        }
    }

    for candidate in ["/opt/homebrew/bin/t3", "/usr/local/bin/t3"] {
        let path = PathBuf::from(candidate);
        if is_executable_file(&path) {
            return Some(path);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("t3");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// Write per-monitor JPEGs for a capture set and prune old folders.
pub fn save_screenshots_for_t3(
    base_dir: &Path,
    screenshot: &CapturedScreenshot,
) -> Result<Vec<PathBuf>, String> {
    let captures_root = base_dir.join("t3-captures");
    std::fs::create_dir_all(&captures_root)
        .map_err(|e| format!("failed to create T3 captures directory: {e}"))?;

    let seq = CAPTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let capture_dir = captures_root.join(format!("{stamp}-{seq:04}"));
    std::fs::create_dir_all(&capture_dir)
        .map_err(|e| format!("failed to create capture directory: {e}"))?;

    let jpegs = screenshot.llm_jpegs();
    let mut paths = Vec::with_capacity(jpegs.len());
    for (index, bytes) in jpegs.iter().enumerate() {
        let path = capture_dir.join(format!("screen-{}.jpg", index + 1));
        std::fs::write(&path, bytes)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        paths.push(path);
    }

    prune_old_capture_dirs(&captures_root, MAX_CAPTURE_SETS);
    Ok(paths)
}

fn prune_old_capture_dirs(captures_root: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(captures_root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    if dirs.len() <= keep {
        return;
    }
    // Directory names start with YYYYMMDD-HHMMSS-SSSS so lexical order matches age.
    dirs.sort();
    let excess = dirs.len().saturating_sub(keep);
    for old_dir in dirs.into_iter().take(excess) {
        if let Err(err) = std::fs::remove_dir_all(&old_dir) {
            warn!(
                "Failed to prune old T3 capture dir {}: {}",
                old_dir.display(),
                err
            );
        }
    }
}

/// Build the prompt message sent to T3 Code.
///
/// The spoken transcript comes first so T3 Code's auto-title and first-line
/// preview reflect what the user actually asked.
pub fn build_t3_message(transcript: &str, screenshot_paths: &[PathBuf]) -> String {
    let spoken = transcript.trim();
    if screenshot_paths.is_empty() {
        return spoken.to_string();
    }

    let mut message = String::from(spoken);
    message.push_str("\n\n[Handy screen captures at recording start]\n");
    for (idx, path) in screenshot_paths.iter().enumerate() {
        message.push_str(&format!("- Screen {}: {}\n", idx + 1, path.display()));
    }
    message.trim_end().to_string()
}

fn fallback_title_from_transcript(transcript: &str) -> String {
    let first_line = transcript
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Voice capture");
    const MAX_CHARS: usize = 72;
    let mut chars = first_line.chars();
    let prefix: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{}…", prefix.trim_end())
    } else {
        prefix
    }
}

/// Extract `(thread_id, title, link)` from `t3 thread start/send --json` output.
pub fn parse_thread_response(
    stdout: &str,
    fallback_title: &str,
) -> Result<(String, String, Option<String>), String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("t3 CLI returned empty output".to_string());
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let obj = value.get("thread").unwrap_or(&value);
        let thread_id = obj
            .get("threadId")
            .or_else(|| obj.get("id"))
            .or_else(|| value.get("threadId"))
            .or_else(|| value.get("id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        if let Some(thread_id) = thread_id {
            let title = obj
                .get("title")
                .or_else(|| value.get("title"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| fallback_title.to_string());
            let link = obj
                .get("link")
                .or_else(|| value.get("link"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            return Ok((thread_id, title, link));
        }
    }

    // Fallback: plain-text output (e.g. a single thread ID line).
    let first_token = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "t3 CLI returned no thread ID".to_string())?;
    if !first_token.contains(char::is_whitespace) {
        return Ok((first_token.to_string(), fallback_title.to_string(), None));
    }

    Err(format!(
        "Unexpected t3 CLI response: {}",
        trimmed.chars().take(200).collect::<String>()
    ))
}

fn is_thread_not_found_error(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("not found")
        || lower.contains("unknown thread")
        || lower.contains("no such thread")
        || lower.contains("does not exist")
}

async fn run_t3_command(
    cli_path: &Path,
    args: &[String],
    stdin_payload: Option<&str>,
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = Command::new(cli_path);
    cmd.args(args)
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start {}: {e}", cli_path.display()))?;

    let output = if let Some(payload) = stdin_payload {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "t3 CLI stdin was not piped".to_string())?;
        let bytes = payload.as_bytes().to_vec();
        let write_fut = async move {
            let _ = stdin.write_all(&bytes).await;
            let _ = stdin.shutdown().await;
        };
        let (_, result) = tokio::time::timeout(timeout, async {
            tokio::join!(write_fut, child.wait_with_output())
        })
        .await
        .map_err(|_| format!("t3 CLI timed out after {}s", timeout.as_secs()))?;
        result.map_err(|e| format!("Failed to wait for t3 CLI: {e}"))?
    } else {
        tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| format!("t3 CLI timed out after {}s", timeout.as_secs()))?
            .map_err(|e| format!("Failed to wait for t3 CLI: {e}"))?
    };

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("exited with {}", output.status)
        };
        return Err(detail);
    }

    Ok(stdout)
}

fn persist_last_thread(app: &AppHandle, thread_id: &str, title: &str, link: Option<&str>) {
    let mut current = settings::get_settings(app);
    current.t3_code_last_thread_id = thread_id.to_string();
    current.t3_code_last_thread_title = title.to_string();
    current.t3_code_last_thread_link = link.unwrap_or_default().to_string();
    settings::write_settings(app, current);

    let event = T3CodeThreadUpdatedEvent {
        thread_id: thread_id.to_string(),
        title: title.to_string(),
        link: link.unwrap_or_default().to_string(),
    };
    if let Err(err) = app.emit("t3-code-thread-updated", event) {
        warn!("Failed to emit t3-code-thread-updated event: {err}");
    }
}

/// Bring the T3 Code desktop app to the foreground (or open the thread link).
pub fn open_t3_desktop(link: Option<&str>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let candidates = [
            "/Applications/T3 Code (Nightly).app",
            "/Applications/T3 Code.app",
        ];
        for app_path in candidates {
            if Path::new(app_path).exists() {
                let status = std::process::Command::new("open")
                    .arg("-a")
                    .arg(app_path)
                    .status()
                    .map_err(|e| format!("Failed to launch T3 Code: {e}"))?;
                if status.success() {
                    return Ok(());
                }
            }
        }
        if let Some(url) = link.filter(|u| !u.trim().is_empty()) {
            let status = std::process::Command::new("open")
                .arg(url)
                .status()
                .map_err(|e| format!("Failed to open T3 Code link: {e}"))?;
            if status.success() {
                return Ok(());
            }
        }
        Err("T3 Code app not found in /Applications".to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(url) = link.filter(|u| !u.trim().is_empty()) {
            #[cfg(target_os = "windows")]
            let status = std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .status();
            #[cfg(target_os = "linux")]
            let status = std::process::Command::new("xdg-open").arg(url).status();
            return match status {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => Err(format!("Failed to open T3 Code link ({s})")),
                Err(e) => Err(format!("Failed to open T3 Code link: {e}")),
            };
        }
        Err("No T3 Code link available to open".to_string())
    }
}

/// Send a completed voice transcript (and optional multi-monitor screenshots)
/// to T3 Code as either a new thread or a reply to the last Handy thread.
pub async fn send_to_t3_code(
    app: &AppHandle,
    transcript: &str,
    screenshot: Option<&CapturedScreenshot>,
    continue_previous: bool,
) -> Result<T3CodeSendResult, String> {
    let current = settings::get_settings(app);
    let cli_path = resolve_cli_path(&current.t3_code_cli_path).ok_or_else(|| {
        "T3 Code CLI not found. Open T3 Code once or configure the CLI path in T3 Code settings."
            .to_string()
    })?;

    let screenshot_paths = if current.t3_code_include_screenshots {
        if let Some(captured) = screenshot {
            let base_dir = portable::app_data_dir(app)
                .map_err(|e| format!("Failed to locate app data dir: {e}"))?;
            match save_screenshots_for_t3(&base_dir, captured) {
                Ok(paths) => paths,
                Err(err) => {
                    warn!("Failed to persist screenshots for T3 Code: {err}");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let screenshot_count = screenshot_paths.len();
    let message = build_t3_message(transcript, &screenshot_paths);
    let fallback_title = fallback_title_from_transcript(transcript);

    let last_thread_id = current.t3_code_last_thread_id.trim().to_string();
    let previous_title = current.t3_code_last_thread_title.trim().to_string();
    let previous_link = current.t3_code_last_thread_link.trim().to_string();

    if continue_previous && !last_thread_id.is_empty() {
        let send_args = vec![
            "thread".to_string(),
            "send".to_string(),
            "--json".to_string(),
            last_thread_id.clone(),
            "-".to_string(),
        ];
        debug!(
            "Sending Handy capture ({screenshot_count} screenshot(s)) to T3 Code thread {last_thread_id}"
        );
        match run_t3_command(&cli_path, &send_args, Some(&message), T3_CLI_TIMEOUT).await {
            Ok(stdout) => {
                let (thread_id, parsed_title, parsed_link) =
                    parse_thread_response(&stdout, &fallback_title).unwrap_or_else(|_| {
                        (
                            last_thread_id.clone(),
                            if previous_title.is_empty() {
                                fallback_title.clone()
                            } else {
                                previous_title.clone()
                            },
                            (!previous_link.is_empty()).then(|| previous_link.clone()),
                        )
                    });
                let title = if !previous_title.is_empty() && parsed_title == fallback_title {
                    previous_title
                } else {
                    parsed_title
                };
                let link =
                    parsed_link.or_else(|| (!previous_link.is_empty()).then_some(previous_link));
                persist_last_thread(app, &thread_id, &title, link.as_deref());
                if current.t3_code_open_after_send {
                    if let Err(err) = open_t3_desktop(link.as_deref()) {
                        warn!("Could not open T3 Code after send: {err}");
                    }
                }
                info!("Sent voice capture to existing T3 Code thread {thread_id}");
                return Ok(T3CodeSendResult {
                    thread_id,
                    title,
                    link,
                    created_new: false,
                    screenshot_count,
                });
            }
            Err(err) if is_thread_not_found_error(&err) => {
                warn!(
                    "Previous T3 Code thread '{last_thread_id}' no longer exists ({err}); creating a new thread instead"
                );
            }
            Err(err) => return Err(err),
        }
    }

    let project_arg = resolve_project_arg(&current.t3_code_project);
    let mut start_args = vec![
        "thread".to_string(),
        "start".to_string(),
        "--generate-title".to_string(),
        "--json".to_string(),
    ];
    let provider = current.t3_code_provider.trim();
    let model = current.t3_code_model.trim();
    if !provider.is_empty() && !model.is_empty() {
        start_args.push("--provider".to_string());
        start_args.push(provider.to_string());
        start_args.push("--model".to_string());
        start_args.push(model.to_string());
    } else if !model.is_empty() {
        start_args.push("--model".to_string());
        start_args.push(model.to_string());
    }
    start_args.push(project_arg.clone());
    start_args.push("-".to_string());

    debug!(
        "Starting new T3 Code thread in project '{project_arg}' ({screenshot_count} screenshot(s))"
    );
    let stdout = run_t3_command(&cli_path, &start_args, Some(&message), T3_CLI_TIMEOUT).await?;
    let (thread_id, title, link) = parse_thread_response(&stdout, &fallback_title)?;
    persist_last_thread(app, &thread_id, &title, link.as_deref());

    if current.t3_code_open_after_send {
        if let Err(err) = open_t3_desktop(link.as_deref()) {
            warn!("Could not open T3 Code after creating thread: {err}");
        }
    }

    info!("Started new T3 Code thread {thread_id} in '{project_arg}'");
    Ok(T3CodeSendResult {
        thread_id,
        title,
        link,
        created_new: true,
        screenshot_count,
    })
}

fn parse_thread_list(stdout: &str) -> Result<Vec<T3CodeThreadInfo>, String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("Invalid thread list JSON: {e}"))?;
    let items = value
        .as_array()
        .or_else(|| value.get("threads").and_then(|v| v.as_array()))
        .ok_or_else(|| "Unexpected thread list format".to_string())?;

    let mut threads = Vec::new();
    for item in items.iter().take(12) {
        let Some(thread_id) = item
            .get("threadId")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled thread")
            .to_string();
        let project_id = item
            .get("projectId")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let link = item
            .get("link")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let status = item
            .get("status")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let updated_at = item
            .get("updatedAt")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        threads.push(T3CodeThreadInfo {
            thread_id: thread_id.to_string(),
            project_id,
            title,
            link,
            status,
            updated_at,
        });
    }
    Ok(threads)
}

#[tauri::command]
#[specta::specta]
pub async fn get_t3_code_status(app: AppHandle) -> T3CodeStatus {
    let current = settings::get_settings(&app);
    let default_scratch_path = default_scratch_project_path();
    let project_resolved = resolve_project_arg(&current.t3_code_project);

    let Some(cli_path) = resolve_cli_path(&current.t3_code_cli_path) else {
        return T3CodeStatus {
            available: false,
            cli_path: None,
            version: None,
            project_resolved,
            default_scratch_path,
            project_error: None,
            recent_threads: Vec::new(),
        };
    };

    let version = run_t3_command(
        &cli_path,
        &["--version".to_string()],
        None,
        T3_STATUS_TIMEOUT,
    )
    .await
    .ok()
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty());

    let list_args = vec![
        "thread".to_string(),
        "list".to_string(),
        "--project".to_string(),
        project_resolved.clone(),
        "--json".to_string(),
    ];
    let (recent_threads, project_error) =
        match run_t3_command(&cli_path, &list_args, None, T3_STATUS_TIMEOUT).await {
            Ok(stdout) => match parse_thread_list(&stdout) {
                Ok(threads) => (threads, None),
                Err(err) => (Vec::new(), Some(err)),
            },
            Err(err) => (Vec::new(), Some(err)),
        };

    T3CodeStatus {
        available: true,
        cli_path: Some(cli_path.to_string_lossy().into_owned()),
        version,
        project_resolved,
        default_scratch_path,
        project_error,
        recent_threads,
    }
}

#[tauri::command]
#[specta::specta]
pub fn select_t3_code_thread(
    app: AppHandle,
    thread_id: String,
    title: String,
    link: Option<String>,
) -> Result<(), String> {
    persist_last_thread(&app, thread_id.trim(), title.trim(), link.as_deref());
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn clear_t3_code_last_thread(app: AppHandle) -> Result<(), String> {
    persist_last_thread(&app, "", "", None);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn open_t3_code_app(link: Option<String>) -> Result<(), String> {
    open_t3_desktop(link.as_deref())
}

#[tauri::command]
#[specta::specta]
pub fn change_post_process_action_mode_setting(
    app: AppHandle,
    mode: settings::PostProcessActionMode,
) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.post_process_action_mode = mode;
    settings::write_settings(&app, current);
    let _ = app.emit("post-process-action-mode-changed", mode);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn list_t3_code_projects() -> Vec<T3CodeProjectInfo> {
    discover_t3_code_projects()
}

#[tauri::command]
#[specta::specta]
pub fn select_t3_code_project(app: AppHandle, project: String) -> Result<String, String> {
    let trimmed = project.trim();
    let scratch = default_scratch_project_path();
    let stored = if trimmed.is_empty() || expand_home_dir(trimmed) == scratch {
        String::new()
    } else {
        trimmed.to_string()
    };
    let mut current = settings::get_settings(&app);
    current.t3_code_project = stored.clone();
    settings::write_settings(&app, current);
    crate::actions::refresh_active_overlay_mode(&app);
    let _ = app.emit("t3-code-project-changed", &stored);
    Ok(resolve_project_display_name(&stored))
}

#[tauri::command]
#[specta::specta]
pub fn change_t3_code_project_setting(app: AppHandle, project: String) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.t3_code_project = project.trim().to_string();
    settings::write_settings(&app, current);
    crate::actions::refresh_active_overlay_mode(&app);
    let _ = app.emit("t3-code-project-changed", project.trim());
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_t3_code_include_screenshots_setting(
    app: AppHandle,
    enabled: bool,
) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.t3_code_include_screenshots = enabled;
    settings::write_settings(&app, current);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_t3_code_open_after_send_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.t3_code_open_after_send = enabled;
    settings::write_settings(&app, current);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_t3_code_cli_path_setting(app: AppHandle, cli_path: String) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.t3_code_cli_path = cli_path.trim().to_string();
    settings::write_settings(&app, current);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_t3_code_provider_setting(app: AppHandle, provider: String) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.t3_code_provider = provider.trim().to_string();
    settings::write_settings(&app, current);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_t3_code_model_setting(app: AppHandle, model: String) -> Result<(), String> {
    let mut current = settings::get_settings(&app);
    current.t3_code_model = model.trim().to_string();
    settings::write_settings(&app, current);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screenshot::encode_screenshot;
    use image::{Rgba, RgbaImage};
    use tempfile::tempdir;

    #[test]
    fn build_t3_message_without_screenshots_keeps_trimmed_transcript() {
        assert_eq!(
            build_t3_message("  Fix the navbar bug  \n", &[]),
            "Fix the navbar bug"
        );
    }

    #[test]
    fn build_t3_message_appends_monitor_paths_after_transcript() {
        let paths = vec![
            PathBuf::from("/tmp/screen-1.jpg"),
            PathBuf::from("/tmp/screen-2.jpg"),
            PathBuf::from("/tmp/screen-3.jpg"),
        ];
        let message = build_t3_message("Regarde l'erreur sur mon écran de droite", &paths);
        assert!(message.starts_with("Regarde l'erreur sur mon écran de droite\n\n"));
        assert!(message.contains("- Screen 1: /tmp/screen-1.jpg"));
        assert!(message.contains("- Screen 2: /tmp/screen-2.jpg"));
        assert!(message.contains("- Screen 3: /tmp/screen-3.jpg"));
    }

    #[test]
    fn parse_thread_response_handles_flat_nested_and_plain_outputs() {
        let flat = r#"{"threadId":"abc-123","title":"Fix bug","link":"https://app.t3.codes/threads/e/abc-123"}"#;
        assert_eq!(
            parse_thread_response(flat, "Fallback").unwrap(),
            (
                "abc-123".to_string(),
                "Fix bug".to_string(),
                Some("https://app.t3.codes/threads/e/abc-123".to_string()),
            )
        );

        let nested = r#"{"thread":{"threadId":"def-456","title":"","link":null}}"#;
        assert_eq!(
            parse_thread_response(nested, "Fallback title").unwrap(),
            ("def-456".to_string(), "Fallback title".to_string(), None)
        );

        assert_eq!(
            parse_thread_response("plain-uuid-789\n", "Fallback").unwrap(),
            ("plain-uuid-789".to_string(), "Fallback".to_string(), None)
        );
    }

    #[test]
    fn save_screenshots_writes_jpegs_and_prunes_excess_capture_dirs() {
        let dir = tempdir().unwrap();
        let img = RgbaImage::from_pixel(32, 32, Rgba([120, 180, 240, 255]));
        let mut captured = encode_screenshot(img.clone()).unwrap();
        captured.append_capture(encode_screenshot(img).unwrap());

        let paths = save_screenshots_for_t3(dir.path(), &captured).unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].ends_with("screen-1.jpg"));
        assert!(paths[1].ends_with("screen-2.jpg"));
        assert!(paths.iter().all(|p| p.is_file()));

        let root = dir.path().join("t3-captures");
        for i in 0..5 {
            std::fs::create_dir_all(root.join(format!("20200101-00000{i}-0000"))).unwrap();
        }
        prune_old_capture_dirs(&root, 3);
        let remaining: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(remaining.len(), 3);
    }

    #[test]
    fn detects_thread_not_found_errors_for_fallback() {
        assert!(is_thread_not_found_error("Error: Thread abc not found"));
        assert!(is_thread_not_found_error("unknown thread id"));
        assert!(!is_thread_not_found_error("connection refused"));
    }

    #[test]
    fn resolve_project_arg_falls_back_to_scratch() {
        let resolved = resolve_project_arg("   ");
        assert!(resolved.ends_with(".t3/scratch") || resolved.ends_with("scratch"));
    }

    #[test]
    fn load_projects_from_db_sorts_by_most_recent_thread_activity_and_skips_archived() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("statev2.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                deleted_at TEXT,
                archived_at TEXT
            );
            CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                deleted_at TEXT
            );
            INSERT INTO projection_projects VALUES
                ('p-old', 'OldProj', '/tmp/old', '2026-01-01T00:00:00Z', NULL, NULL),
                ('p-scratch', 'No project', '/tmp/scratch', '2026-01-02T00:00:00Z', NULL, NULL),
                ('p-archived', 'Archived', '/tmp/arch', '2026-12-01T00:00:00Z', NULL, '2026-12-01T00:00:00Z'),
                ('p-deleted', 'Deleted', '/tmp/del', '2026-12-02T00:00:00Z', '2026-12-02T00:00:00Z', NULL);
            INSERT INTO orchestration_v2_projection_threads VALUES
                ('t-1', 'p-old', '2026-12-16T10:00:00Z', NULL),
                ('t-2', 'p-scratch', '2026-12-15T10:00:00Z', NULL),
                ('t-3', 'p-scratch', '2026-12-17T10:00:00Z', '2026-12-17T11:00:00Z');",
        )
        .unwrap();
        drop(conn);

        let projects = load_projects_from_db(&db_path, "/tmp/scratch").unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].project_id, "p-old");
        assert!(!projects[0].is_scratch);
        assert_eq!(projects[1].project_id, "p-scratch");
        assert!(projects[1].is_scratch);
    }
}
