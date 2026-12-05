use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::cache::{DiskCache, normalize_project_key, now_unix};

pub use flutter_debugger_protocol::{
    ActiveSessionRecord, DebugLibraryScope, ExceptionPauseMode, IpcRequest, IpcResponse,
    OverlayState, ServiceOverlay, is_pid_alive, list_active_sessions_in,
};

pub fn generate_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("s-{}-{}-{seq}", std::process::id(), now_unix())
}

pub fn sessions_dir(cache: &DiskCache) -> PathBuf {
    cache.root_dir().join("sessions")
}

pub fn session_file_path_by_id(cache: &DiskCache, session_id: &str) -> PathBuf {
    sessions_dir(cache).join(format!("{session_id}.json"))
}

pub fn write_session_record(
    cache: &DiskCache,
    record: &ActiveSessionRecord,
) -> std::io::Result<PathBuf> {
    let dir = sessions_dir(cache);
    fs::create_dir_all(&dir)?;
    let path = session_file_path_by_id(cache, &record.session_id);
    let data = serde_json::to_vec_pretty(record)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn remove_session_record_by_id(cache: &DiskCache, session_id: &str) {
    let path = session_file_path_by_id(cache, session_id);
    let _ = fs::remove_file(path);
}

/// Lists all live active sessions across all projects, automatically pruning dead PIDs
/// and corrupt/legacy session files. Sorted newest-first (`started_at` descending).
pub fn list_active_sessions(cache: &DiskCache) -> Vec<ActiveSessionRecord> {
    list_active_sessions_in(&sessions_dir(cache))
}

/// Returns all live sessions matching `project_root` (newest first).
pub fn find_sessions_for_project(
    cache: &DiskCache,
    project_root: &Path,
) -> Vec<ActiveSessionRecord> {
    let key = normalize_project_key(project_root);
    list_active_sessions(cache)
        .into_iter()
        .filter(|s| s.project_root == key)
        .collect()
}

/// Finds all live active sessions related to `file_project_root`, ordered by priority:
/// 1. Exact match (`session.project_root == file_project_root`).
/// 2. Ancestor match (`file_project_root` is an ancestor of `session.project_root`, e.g.,
///    editing `my_plugin/lib/*.dart` while `my_plugin/example` is running).
/// 3. Monorepo / Federated Plugin path dependency match (an active session references
///    `file_project_root` via its `pubspec.yaml` / `pubspec_overrides.yaml` `path:` dependency
///    or `.dart_tool/package_config.json`, including workspace-root `package_config.json`).
pub fn find_related_sessions_for_project(
    cache: &DiskCache,
    file_project_root: &Path,
    _workspace_roots: &[PathBuf],
) -> Vec<ActiveSessionRecord> {
    let all = list_active_sessions(cache);
    if all.is_empty() {
        return Vec::new();
    }

    let file_key = normalize_project_key(file_project_root);
    let file_key_path = Path::new(&file_key);
    let mut matched: Vec<ActiveSessionRecord> = Vec::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Tier 1: Exact match
    for rec in &all {
        if normalize_project_key(Path::new(&rec.project_root)) == file_key
            && seen_ids.insert(rec.session_id.clone())
        {
            matched.push(rec.clone());
        }
    }

    // Tier 2: Ancestor match (e.g. plugin root -> `example/` or workspace root -> sub-app)
    let example_key = normalize_project_key(&file_key_path.join("example"));
    for rec in &all {
        if normalize_project_key(Path::new(&rec.project_root)) == example_key
            && seen_ids.insert(rec.session_id.clone())
        {
            matched.push(rec.clone());
        }
    }
    for rec in &all {
        let rec_key = normalize_project_key(Path::new(&rec.project_root));
        if Path::new(&rec_key).starts_with(file_key_path)
            && seen_ids.insert(rec.session_id.clone())
        {
            matched.push(rec.clone());
        }
    }

    // Tier 3: Monorepo path dependency match (`package_config.json` or `pubspec.yaml` `path:`)
    for rec in &all {
        if seen_ids.contains(&rec.session_id) {
            continue;
        }
        let session_root = Path::new(&rec.project_root);
        if session_references_package(session_root, &file_key)
            && seen_ids.insert(rec.session_id.clone())
        {
            matched.push(rec.clone());
        }
    }

    matched
}

fn session_references_package(session_root: &Path, target_pkg_key: &str) -> bool {
    // 1. Check `.dart_tool/package_config.json` (walks up to Pub Workspace root if needed)
    for pkg_root in flutter_debugger_protocol::list_package_config_roots(session_root) {
        if normalize_project_key(&pkg_root) == target_pkg_key {
            return true;
        }
    }

    // 2. Check `path:` entries in `pubspec.yaml` and `pubspec_overrides.yaml`
    // (supports both block YAML `path: ../foo` and inline flow-map `foo: { path: ../foo }`).
    for file_name in ["pubspec.yaml", "pubspec_overrides.yaml"] {
        let Ok(content) = fs::read_to_string(session_root.join(file_name)) else {
            continue;
        };
        for rel in extract_yaml_path_values(&content) {
            let candidate =
                flutter_debugger_protocol::clean_relative_segments(&session_root.join(&rel));
            if normalize_project_key(&candidate) == target_pkg_key {
                return true;
            }
        }
    }

    false
}

fn extract_yaml_path_values(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in content.lines() {
        let no_comment = raw_line.split('#').next().unwrap_or_default();
        let trimmed = no_comment.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Case 1: Block YAML line starting with `path:`
        if let Some(rest) = trimmed.strip_prefix("path:") {
            let val = rest.trim().trim_matches(|c| c == '"' || c == '\'');
            if !val.is_empty() {
                out.push(val.to_string());
            }
            continue;
        }

        // Case 2: Inline flow-map e.g. `core: { path: ../../packages/core, version: any }`
        let mut search = trimmed;
        while let Some(idx) = search.find("path:") {
            let valid_boundary = idx == 0
                || search[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '{' | ','));
            let after = &search[idx + "path:".len()..];
            if valid_boundary {
                let raw_val = after
                    .split([',', '}'])
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'');
                if !raw_val.is_empty() {
                    out.push(raw_val.to_string());
                }
            }
            search = after;
        }
    }
    out
}

/// Returns the newest live session for `project_root` (exact match).
#[allow(dead_code)]
pub fn read_session_record(cache: &DiskCache, project_root: &Path) -> Option<ActiveSessionRecord> {
    find_sessions_for_project(cache, project_root)
        .into_iter()
        .next()
}

/// Returns the highest-priority live session related to `file_project_root`
/// (exact -> plugin/example ancestor -> monorepo path dependency).
pub fn read_related_session_record(
    cache: &DiskCache,
    file_project_root: &Path,
    workspace_roots: &[PathBuf],
) -> Option<ActiveSessionRecord> {
    find_related_sessions_for_project(cache, file_project_root, workspace_roots)
        .into_iter()
        .next()
}

/// Returns the newest live session for `project_root`, falling back to any live session
/// if `project_root` is `None`.
pub fn find_latest_session(
    cache: &DiskCache,
    project_root: Option<&Path>,
) -> Option<ActiveSessionRecord> {
    match project_root {
        Some(root) => read_related_session_record(cache, root, &[]),
        None => list_active_sessions(cache).into_iter().next(),
    }
}

/// Sends an IPC command to a specific active session over loopback TCP.
/// Checks PID liveness first and prunes stale session files immediately.
pub async fn send_ipc_to_session(
    cache: &DiskCache,
    record: &ActiveSessionRecord,
    request: &IpcRequest,
) -> Option<IpcResponse> {
    if !is_pid_alive(record.pid) {
        remove_session_record_by_id(cache, &record.session_id);
        return None;
    }

    let addr = format!("127.0.0.1:{}", record.ipc_port);
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(&addr)).await
    else {
        remove_session_record_by_id(cache, &record.session_id);
        return None;
    };

    let mut payload = serde_json::to_string(request).ok()?;
    payload.push('\n');
    if stream.write_all(payload.as_bytes()).await.is_err() {
        return None;
    }

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut line)).await {
        Ok(Ok(n)) if n > 0 => serde_json::from_str::<IpcResponse>(line.trim()).ok(),
        _ => None,
    }
}

/// Sends an IPC command to the newest live session for `project_root` (exact match).
#[allow(dead_code)]
pub async fn send_ipc_request(
    cache: &DiskCache,
    project_root: &Path,
    request: &IpcRequest,
) -> Option<IpcResponse> {
    let sessions = find_sessions_for_project(cache, project_root);
    for record in sessions {
        if let Some(resp) = send_ipc_to_session(cache, &record, request).await {
            return Some(resp);
        }
    }
    None
}

/// Sends an IPC command to the highest-priority live session related to `file_project_root`
/// (exact -> plugin/example ancestor -> monorepo path dependency).
pub async fn send_ipc_to_related_session(
    cache: &DiskCache,
    file_project_root: &Path,
    workspace_roots: &[PathBuf],
    request: &IpcRequest,
) -> Option<IpcResponse> {
    let sessions = find_related_sessions_for_project(cache, file_project_root, workspace_roots);
    for record in sessions {
        if let Some(resp) = send_ipc_to_session(cache, &record, request).await {
            return Some(resp);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_session_registry_and_dead_pid_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = DiskCache::with_root(dir.path().to_path_buf());
        let project_a = dir.path().join("app_a");
        let project_b = dir.path().join("app_b");
        fs::create_dir_all(&project_a).expect("mkdir a");
        fs::create_dir_all(&project_b).expect("mkdir b");

        let alive_pid = std::process::id();
        let dead_pid = 999_999_999u32;

        let rec_a1 = ActiveSessionRecord {
            session_id: "sess-a1".into(),
            project_root: normalize_project_key(&project_a),
            device_id: Some("macos".into()),
            mode: "debug".into(),
            pid: alive_pid,
            ipc_port: 40001,
            vm_service_uri: Some("ws://127.0.0.1:50001/ws".into()),
            devtools_uri: None,
            started_at: 100,
            is_test: false,
            kind: "dap".into(),
        };
        let rec_a2 = ActiveSessionRecord {
            session_id: "sess-a2".into(),
            project_root: normalize_project_key(&project_a),
            device_id: Some("ios".into()),
            mode: "profile".into(),
            pid: alive_pid,
            ipc_port: 40002,
            vm_service_uri: None,
            devtools_uri: None,
            started_at: 200,
            is_test: false,
            kind: "run".into(),
        };
        let rec_dead = ActiveSessionRecord {
            session_id: "sess-dead".into(),
            project_root: normalize_project_key(&project_b),
            device_id: None,
            mode: "debug".into(),
            pid: dead_pid,
            ipc_port: 40003,
            vm_service_uri: None,
            devtools_uri: None,
            started_at: 300,
            is_test: false,
            kind: "dap".into(),
        };

        write_session_record(&cache, &rec_a1).expect("write a1");
        write_session_record(&cache, &rec_a2).expect("write a2");
        write_session_record(&cache, &rec_dead).expect("write dead");

        let all = list_active_sessions(&cache);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].session_id, "sess-a2");
        assert_eq!(all[1].session_id, "sess-a1");
        assert!(!session_file_path_by_id(&cache, "sess-dead").exists());

        let latest_a = read_session_record(&cache, &project_a).expect("latest a");
        assert_eq!(latest_a.session_id, "sess-a2");
    }

    #[test]
    fn overlay_state_toggles_all_extensions() {
        let mut state = OverlayState::default();
        let (method, params, label) = state.toggle(ServiceOverlay::Inspector);
        assert_eq!(method, "ext.flutter.inspector.show");
        assert_eq!(params["enabled"], "true");
        assert!(label.contains("ON"));

        let (method, params, label) = state.toggle(ServiceOverlay::BrightnessOverride);
        assert_eq!(method, "ext.flutter.brightnessOverride");
        assert_eq!(params["value"], "Brightness.dark");
        assert!(label.contains("Dark"));

        let (_, params2, label2) = state.toggle(ServiceOverlay::BrightnessOverride);
        assert_eq!(params2["value"], "Brightness.light");
        assert!(label2.contains("Light"));
    }

    #[test]
    fn overlay_state_preview_does_not_mutate_until_committed() {
        let mut state = OverlayState::default();
        assert!(!state.inspector);

        let (method, params, label) = state.preview_toggle(ServiceOverlay::Inspector);
        assert_eq!(method, "ext.flutter.inspector.show");
        assert_eq!(params["enabled"], "true");
        assert!(label.contains("ON"));
        assert!(!state.inspector);

        let (m2, p2, l2) = state.toggle(ServiceOverlay::Inspector);
        assert_eq!(m2, method);
        assert_eq!(p2, params);
        assert_eq!(l2, label);
        assert!(state.inspector);
    }

    #[test]
    fn parses_service_overlay_aliases() {
        assert_eq!(
            ServiceOverlay::parse("inspector"),
            Some(ServiceOverlay::Inspector)
        );
        assert_eq!(
            ServiceOverlay::parse("debug-paint"),
            Some(ServiceOverlay::DebugPaint)
        );
        assert_eq!(
            ServiceOverlay::parse("slow-anim"),
            Some(ServiceOverlay::SlowAnimations)
        );
        assert_eq!(
            ServiceOverlay::parse("brightness"),
            Some(ServiceOverlay::BrightnessOverride)
        );
        assert_eq!(
            ServiceOverlay::parse("oversized"),
            Some(ServiceOverlay::OversizedImages)
        );
        assert_eq!(ServiceOverlay::parse("unknown"), None);
    }

    #[test]
    fn finds_related_sessions_for_plugin_root_and_monorepo_path_dependencies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = DiskCache::with_root(dir.path().join(".cache"));
        let alive_pid = std::process::id();

        // 1. Plugin root -> `example/` active session
        let plugin_root = dir.path().join("my_plugin");
        let example_root = plugin_root.join("example");
        fs::create_dir_all(&example_root).expect("mkdir example");

        // 2. Monorepo `apps/mobile` depending on `packages/core` via `path:`
        let mobile_app = dir.path().join("apps").join("mobile");
        let core_pkg = dir.path().join("packages").join("core");
        fs::create_dir_all(&mobile_app).expect("mkdir mobile");
        fs::create_dir_all(&core_pkg).expect("mkdir core");
        fs::write(
            mobile_app.join("pubspec.yaml"),
            "name: mobile\ndependencies:\n  core:\n    path: ../../packages/core\n",
        )
        .expect("write mobile pubspec");

        write_session_record(
            &cache,
            &ActiveSessionRecord {
                session_id: "sess-example".into(),
                project_root: normalize_project_key(&example_root),
                device_id: Some("macos".into()),
                mode: "debug".into(),
                pid: alive_pid,
                ipc_port: 41010,
                vm_service_uri: None,
                devtools_uri: None,
                started_at: 100,
                is_test: false,
                kind: "dap".into(),
            },
        )
        .unwrap();

        write_session_record(
            &cache,
            &ActiveSessionRecord {
                session_id: "sess-mobile".into(),
                project_root: normalize_project_key(&mobile_app),
                device_id: Some("macos".into()),
                mode: "debug".into(),
                pid: alive_pid,
                ipc_port: 41011,
                vm_service_uri: None,
                devtools_uri: None,
                started_at: 200,
                is_test: false,
                kind: "dap".into(),
            },
        )
        .unwrap();

        let plugin_sessions = find_related_sessions_for_project(&cache, &plugin_root, &[]);
        assert_eq!(plugin_sessions.len(), 1);
        assert_eq!(plugin_sessions[0].session_id, "sess-example");

        let core_sessions = find_related_sessions_for_project(&cache, &core_pkg, &[]);
        assert_eq!(core_sessions.len(), 1);
        assert_eq!(core_sessions[0].session_id, "sess-mobile");

        // 3. Inline flow-map syntax: `core: { path: ../../packages/core }`
        let flow_app = dir.path().join("apps").join("flow_app");
        fs::create_dir_all(&flow_app).expect("mkdir flow_app");
        fs::write(
            flow_app.join("pubspec.yaml"),
            "name: flow_app\ndependencies:\n  core: { path: ../../packages/core, version: any }\n",
        )
        .expect("write flow_app pubspec");
        write_session_record(
            &cache,
            &ActiveSessionRecord {
                session_id: "sess-flow".into(),
                project_root: normalize_project_key(&flow_app),
                device_id: Some("macos".into()),
                mode: "debug".into(),
                pid: alive_pid,
                ipc_port: 41012,
                vm_service_uri: None,
                devtools_uri: None,
                started_at: 300,
                is_test: false,
                kind: "dap".into(),
            },
        )
        .unwrap();

        let core_sessions_after = find_related_sessions_for_project(&cache, &core_pkg, &[]);
        let ids: Vec<&str> = core_sessions_after
            .iter()
            .map(|s| s.session_id.as_str())
            .collect();
        assert!(ids.contains(&"sess-flow"));
        assert!(ids.contains(&"sess-mobile"));
    }
}
