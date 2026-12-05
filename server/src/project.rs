use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Distinguishes the CLI toolchain (`flutter` vs `dart`) for a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectKind {
    Flutter,
    Dart,
}

impl ProjectKind {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Flutter => "flutter",
            Self::Dart => "dart",
        }
    }
}

/// Architectural role of a Dart/Flutter package or workspace root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageRole {
    FlutterApp,
    FlutterModule,
    FlutterPlugin,
    FlutterPackage,
    DartCli,
    DartPackage,
    PubWorkspaceRoot,
    MonorepoRoot,
}

impl PackageRole {
    pub fn is_runnable(self) -> bool {
        matches!(self, Self::FlutterApp | Self::FlutterModule | Self::DartCli)
    }

    pub fn is_flutter_runnable(self) -> bool {
        matches!(self, Self::FlutterApp | Self::FlutterModule)
    }
}

/// Resolved metadata for a Flutter or pure Dart package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub root: PathBuf,
    pub pubspec_path: PathBuf,
    pub kind: ProjectKind,
    pub role: PackageRole,
    pub package_name: Option<String>,
    pub is_workspace_member: bool,
    pub workspace_members: Vec<String>,
    pub executables: Vec<String>,
    pub enabled_platforms: Vec<&'static str>,
}

/// Outcome of resolving a runnable target from a directory (which may be an app,
/// a plugin/library root, a Dart 3.5+ Pub Workspace root, or a Melos/general Monorepo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnableTargetResolution {
    /// Exactly one runnable target was resolved.
    Unique {
        project: ProjectInfo,
        redirected: bool,
    },
    /// Multiple runnable targets exist under the base directory; caller must disambiguate.
    Ambiguous { candidates: Vec<ProjectInfo> },
    /// No runnable target exists (e.g., a pure library package without `example/` or `bin/`).
    None { base_project: Option<ProjectInfo> },
}

#[derive(Debug, Default)]
struct PubspecMeta {
    package_name: Option<String>,
    is_flutter: bool,
    has_flutter_plugin: bool,
    has_flutter_module: bool,
    resolution_workspace: bool,
    workspace_globs: Vec<String>,
    executables: Vec<(String, String)>,
}

/// Inspects a directory that directly contains a `pubspec.yaml`.
pub fn inspect_project_dir(dir: &Path) -> Option<ProjectInfo> {
    let pubspec_path = dir.join("pubspec.yaml");
    if !pubspec_path.is_file() {
        return None;
    }
    let content = fs::read_to_string(&pubspec_path).ok()?;
    let meta = parse_pubspec_meta(&content);
    let kind = if meta.is_flutter {
        ProjectKind::Flutter
    } else {
        ProjectKind::Dart
    };
    let executables = detect_dart_entrypoints(dir, meta.package_name.as_deref(), &meta.executables);
    let role = classify_package_role(dir, &meta, &executables);
    let enabled_platforms = detect_enabled_platforms_for_role(dir, role);

    Some(ProjectInfo {
        root: dir.to_path_buf(),
        pubspec_path,
        kind,
        role,
        package_name: meta.package_name,
        is_workspace_member: meta.resolution_workspace,
        workspace_members: meta.workspace_globs,
        executables,
        enabled_platforms,
    })
}

/// Walks upward from `file_or_dir` to find the nearest `pubspec.yaml`.
///
/// When editing `pubspec_overrides.yaml`, this resolves the sibling `pubspec.yaml`
/// in the same directory so Flutter vs. Dart classification remains accurate.
pub fn find_project_for_path(file_or_dir: &Path) -> Option<ProjectInfo> {
    let start_dir = if file_or_dir.is_dir() {
        file_or_dir
    } else {
        file_or_dir.parent()?
    };

    let mut current = Some(start_dir);
    while let Some(dir) = current {
        if let Some(info) = inspect_project_dir(dir) {
            return Some(info);
        }
        current = dir.parent();
    }

    None
}

/// Classifies a `pubspec.yaml` document as Flutter vs. pure Dart.
///
/// A project is classified as [`ProjectKind::Flutter`] if any of the following holds:
/// 1. A top-level `flutter:` section exists.
/// 2. `environment:` contains a `flutter:` SDK constraint.
/// 3. Any dependency declares `sdk: flutter`.
#[allow(dead_code)]
pub fn classify_pubspec(content: &str) -> ProjectKind {
    if parse_pubspec_meta(content).is_flutter {
        ProjectKind::Flutter
    } else {
        ProjectKind::Dart
    }
}

fn parse_pubspec_meta(content: &str) -> PubspecMeta {
    let mut meta = PubspecMeta::default();
    let mut current_section: Option<&str> = None;
    let mut flutter_subsection_indent: Option<usize> = None;

    for raw_line in content.lines() {
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();

        if indent == 0 {
            flutter_subsection_indent = None;
            if let Some(key) = extract_yaml_key(trimmed) {
                current_section = Some(key);
                match key {
                    "flutter" => meta.is_flutter = true,
                    "name" => {
                        if let Some((_, val)) = trimmed.split_once(':') {
                            let cleaned = val.trim().trim_matches(|c| c == '"' || c == '\'');
                            if !cleaned.is_empty() {
                                meta.package_name = Some(cleaned.to_string());
                            }
                        }
                    }
                    "resolution" => {
                        if let Some((_, val)) = trimmed.split_once(':') {
                            let cleaned = val.trim().trim_matches(|c| c == '"' || c == '\'');
                            if cleaned == "workspace" {
                                meta.resolution_workspace = true;
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                current_section = None;
            }
            continue;
        }

        match current_section {
            Some("environment") => {
                if let Some(key) = extract_yaml_key(trimmed)
                    && key == "flutter"
                {
                    meta.is_flutter = true;
                }
            }
            Some("dependencies" | "dev_dependencies" | "dependency_overrides")
                if is_sdk_flutter_line(trimmed) =>
            {
                meta.is_flutter = true;
            }
            Some("flutter") => {
                let sub_indent = *flutter_subsection_indent.get_or_insert(indent);
                if indent == sub_indent
                    && let Some(key) = extract_yaml_key(trimmed)
                {
                    if key == "plugin" {
                        meta.has_flutter_plugin = true;
                    } else if key == "module" {
                        meta.has_flutter_module = true;
                    }
                }
            }
            Some("workspace") => {
                if let Some(item) = trimmed.strip_prefix('-') {
                    let cleaned = item.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !cleaned.is_empty() {
                        meta.workspace_globs.push(cleaned.to_string());
                    }
                }
            }
            Some("executables") => {
                if let Some((raw_cmd, raw_script)) = trimmed.split_once(':') {
                    let cmd = raw_cmd.trim().trim_matches(|c| c == '"' || c == '\'');
                    let script = raw_script.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !cmd.is_empty() {
                        let target = if script.is_empty() { cmd } else { script };
                        meta.executables
                            .push((cmd.to_string(), target.to_string()));
                    }
                }
            }
            _ => {}
        }
    }

    meta
}

fn classify_package_role(
    root: &Path,
    meta: &PubspecMeta,
    dart_entrypoints: &[String],
) -> PackageRole {
    if meta.has_flutter_module {
        return PackageRole::FlutterModule;
    }
    if meta.has_flutter_plugin {
        return PackageRole::FlutterPlugin;
    }

    let has_flutter_main = !detect_flutter_entrypoints(root).is_empty();
    let has_app_platform_dir = ["macos", "ios", "android", "web", "linux", "windows"]
        .iter()
        .any(|d| root.join(d).is_dir());

    if !meta.workspace_globs.is_empty()
        && !(meta.is_flutter && (has_flutter_main || has_app_platform_dir))
    {
        return PackageRole::PubWorkspaceRoot;
    }

    if meta.is_flutter {
        if has_flutter_main || has_app_platform_dir {
            PackageRole::FlutterApp
        } else {
            PackageRole::FlutterPackage
        }
    } else if !dart_entrypoints.is_empty() {
        PackageRole::DartCli
    } else {
        PackageRole::DartPackage
    }
}

/// Detects enabled Flutter host platforms for a runnable project root.
///
/// - `FlutterPlugin`, `FlutterPackage`, `DartCli`, `DartPackage`, `PubWorkspaceRoot`,
///   and `MonorepoRoot` return an empty list so plugin-level `ios/`/`android/`/`darwin/`
///   directories are never mistaken for runnable host app platforms.
/// - `FlutterModule` additionally recognizes `.ios/` and `.android/`.
pub fn detect_enabled_platforms_for_role(
    project_root: &Path,
    role: PackageRole,
) -> Vec<&'static str> {
    if !role.is_flutter_runnable() {
        return Vec::new();
    }

    let mut platforms = Vec::new();
    let checks: [(&str, &[&str]); 6] = if role == PackageRole::FlutterModule {
        [
            ("macos", &["macos"]),
            ("ios", &["ios", ".ios"]),
            ("android", &["android", ".android"]),
            ("web", &["web"]),
            ("linux", &["linux"]),
            ("windows", &["windows"]),
        ]
    } else {
        [
            ("macos", &["macos"]),
            ("ios", &["ios"]),
            ("android", &["android"]),
            ("web", &["web"]),
            ("linux", &["linux"]),
            ("windows", &["windows"]),
        ]
    };

    for (plat, dirs) in checks {
        if dirs.iter().any(|d| project_root.join(d).is_dir()) {
            platforms.push(plat);
        }
    }
    platforms
}

/// Detects enabled runnable platforms for `project_root` by inspecting its `pubspec.yaml` role.
pub fn detect_enabled_platforms(project_root: &Path) -> Vec<&'static str> {
    if let Some(info) = inspect_project_dir(project_root) {
        return info.enabled_platforms;
    }
    const FALLBACK_DIRS: [(&str, &[&str]); 6] = [
        ("macos", &["macos"]),
        ("ios", &["ios", ".ios"]),
        ("android", &["android", ".android"]),
        ("web", &["web"]),
        ("linux", &["linux"]),
        ("windows", &["windows"]),
    ];
    FALLBACK_DIRS
        .iter()
        .filter_map(|(plat, dirs)| {
            dirs.iter()
                .any(|d| project_root.join(d).is_dir())
                .then_some(*plat)
        })
        .collect()
}

/// Scans `lib/main*.dart` for real Flutter entrypoints. Returns an empty `Vec` if none exist.
/// `lib/main.dart` is placed first when present.
pub fn detect_flutter_entrypoints(project_root: &Path) -> Vec<String> {
    let lib_dir = project_root.join("lib");
    let Ok(entries) = fs::read_dir(&lib_dir) else {
        return Vec::new();
    };
    let mut found = BTreeSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && let Some(name) = entry.file_name().to_str()
            && name.starts_with("main")
            && name.ends_with(".dart")
        {
            found.insert(format!("lib/{name}"));
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(found.len());
    if found.remove("lib/main.dart") {
        out.push("lib/main.dart".to_string());
    }
    out.extend(found);
    out
}

/// Detects real executable Dart entrypoints under `bin/` in priority order:
/// 1. `executables:` entries from `pubspec.yaml`
/// 2. `bin/<package_name>.dart`
/// 3. `bin/main.dart`
/// 4. Any other `bin/*.dart` files (sorted)
pub fn detect_dart_entrypoints(
    project_root: &Path,
    package_name: Option<&str>,
    executables: &[(String, String)],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_if_file = |rel: String| {
        if !seen.contains(&rel) && project_root.join(&rel).is_file() {
            seen.insert(rel.clone());
            out.push(rel);
        }
    };

    for (_, target) in executables {
        let script_name = if target.ends_with(".dart") {
            target.clone()
        } else {
            format!("{target}.dart")
        };
        push_if_file(format!("bin/{script_name}"));
    }

    if let Some(pkg) = package_name {
        push_if_file(format!("bin/{pkg}.dart"));
    }

    push_if_file("bin/main.dart".to_string());

    let bin_dir = project_root.join("bin");
    if let Ok(entries) = fs::read_dir(&bin_dir) {
        let mut extra = BTreeSet::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(name) = entry.file_name().to_str()
                && name.ends_with(".dart")
            {
                extra.insert(format!("bin/{name}"));
            }
        }
        for rel in extra {
            push_if_file(rel);
        }
    }

    out
}

/// Detects standalone Dart example scripts under `example/*.dart` (when `example/` is not
/// itself a separate package).
pub fn detect_dart_example_entrypoints(project_root: &Path) -> Vec<String> {
    let ex_dir = project_root.join("example");
    if ex_dir.join("pubspec.yaml").is_file() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&ex_dir) else {
        return Vec::new();
    };
    let mut found = BTreeSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && let Some(name) = entry.file_name().to_str()
            && name.ends_with(".dart")
        {
            found.insert(format!("example/{name}"));
        }
    }
    found.into_iter().collect()
}

/// Returns the primary runnable entrypoint for a runnable [`ProjectInfo`].
pub fn primary_entrypoint(project: &ProjectInfo) -> Option<String> {
    match project.role {
        PackageRole::FlutterApp | PackageRole::FlutterModule => {
            detect_flutter_entrypoints(&project.root).into_iter().next()
        }
        PackageRole::DartCli => project.executables.first().cloned(),
        _ => None,
    }
}

/// Parses `packages:` glob patterns from a `melos.yaml` file.
pub fn parse_melos_packages(melos_path: &Path) -> Vec<String> {
    let Ok(content) = fs::read_to_string(melos_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut in_packages = false;
    for raw_line in content.lines() {
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        if indent == 0 {
            in_packages = extract_yaml_key(trimmed) == Some("packages");
            continue;
        }
        if in_packages && let Some(item) = trimmed.strip_prefix('-') {
            let cleaned = item.trim().trim_matches(|c| c == '"' || c == '\'');
            if !cleaned.is_empty() && !cleaned.starts_with('!') {
                out.push(cleaned.to_string());
            }
        }
    }
    out
}

/// Discovers all Dart/Flutter packages at and beneath `root`, combining:
/// 1. `root/pubspec.yaml` (if present)
/// 2. `workspace:` patterns from `root/pubspec.yaml`
/// 3. `packages:` patterns from `root/melos.yaml`
/// 4. Safe depth-limited recursive scan (max depth 4) that NEVER skips `<pkg>/example/`
///    after finding a parent `pubspec.yaml`.
pub fn discover_workspace_projects(root: &Path) -> Vec<ProjectInfo> {
    const MAX_SCAN_DEPTH: usize = 4;

    let mut projects: Vec<ProjectInfo> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    let mut register_dir = |dir: &Path, projects: &mut Vec<ProjectInfo>| {
        if !dir.join("pubspec.yaml").is_file() {
            return;
        }
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        if !seen.insert(canon) {
            return;
        }
        if let Some(info) = inspect_project_dir(dir) {
            projects.push(info);
        }
    };

    // 1. Root itself
    register_dir(root, &mut projects);

    // 2. Explicit `workspace:` members from root `pubspec.yaml`
    let mut explicit_patterns: Vec<String> = Vec::new();
    if let Some(root_info) = projects.first() {
        explicit_patterns.extend(root_info.workspace_members.clone());
    }

    // 3. Explicit `packages:` from `melos.yaml`
    let melos_path = root.join("melos.yaml");
    if melos_path.is_file() {
        explicit_patterns.extend(parse_melos_packages(&melos_path));
    }

    for pattern in &explicit_patterns {
        for matched_dir in expand_simple_dir_glob(root, pattern) {
            register_dir(&matched_dir, &mut projects);
            // Also check `<member>/example` if present
            let ex = matched_dir.join("example");
            if ex.is_dir() {
                register_dir(&ex, &mut projects);
            }
        }
    }

    // 4. Depth-limited recursive scan
    scan_projects_recursive(root, 0, MAX_SCAN_DEPTH, &mut |dir| {
        register_dir(dir, &mut projects);
    });

    // Sort deterministically: root first, then relative path lexicographically
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    projects.sort_by(|a, b| {
        let a_canon = a.root.canonicalize().unwrap_or_else(|_| a.root.clone());
        let b_canon = b.root.canonicalize().unwrap_or_else(|_| b.root.clone());
        let a_is_root = a_canon == root_canon;
        let b_is_root = b_canon == root_canon;
        b_is_root
            .cmp(&a_is_root)
            .then_with(|| a.root.cmp(&b.root))
    });

    projects
}

fn should_skip_scan_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "build"
                | "target"
                | "node_modules"
                | "Pods"
                | "ephemeral"
                | "ios"
                | "android"
                | "macos"
                | "linux"
                | "windows"
                | "web"
                | "darwin"
                | "lib"
                | "test"
                | "integration_test"
                | "assets"
                | "fonts"
        )
}

fn scan_projects_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    register: &mut impl FnMut(&Path),
) {
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_scan_dir(&name_str) {
            continue;
        }
        // Always register if it has pubspec.yaml AND keep descending (so `<pkg>/example/` is found).
        if path.join("pubspec.yaml").is_file() {
            register(&path);
        }
        scan_projects_recursive(&path, depth + 1, max_depth, register);
    }
}

fn expand_simple_dir_glob(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let cleaned = pattern
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/');
    if cleaned.is_empty() {
        return Vec::new();
    }
    let segments: Vec<&str> = cleaned.split('/').filter(|s| !s.is_empty()).collect();
    let mut current = vec![root.to_path_buf()];

    for seg in segments {
        let mut next = Vec::new();
        if seg == "**" {
            for base in &current {
                collect_dirs_bounded(base, 0, 4, &mut next);
            }
        } else if seg.contains('*') {
            for base in &current {
                let Ok(entries) = fs::read_dir(base) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let p = entry.path();
                    if !p.is_dir() {
                        continue;
                    }
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if should_skip_scan_dir(&name_str) {
                        continue;
                    }
                    if wildcard_match(seg, &name_str) {
                        next.push(p);
                    }
                }
            }
        } else {
            for base in &current {
                let candidate = base.join(seg);
                if candidate.is_dir() {
                    next.push(candidate);
                }
            }
        }
        current = next;
    }
    current
}

fn collect_dirs_bounded(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    out.push(dir.to_path_buf());
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_scan_dir(&name_str) {
            continue;
        }
        collect_dirs_bounded(&p, depth + 1, max_depth, out);
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut pos = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !text.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if idx == parts.len() - 1 {
            return text[pos..].ends_with(part);
        } else if let Some(found) = text[pos..].find(part) {
            pos += found + part.len();
        } else {
            return false;
        }
    }
    true
}

/// Finds the enclosing workspace root for `path` (e.g. a `melos.yaml` directory,
/// a `pubspec.yaml` with `workspace:`, or the parent plugin/package directory when
/// `path` is inside `<plugin>/example`).
pub fn find_workspace_root(path: &Path) -> Option<PathBuf> {
    let start = if path.is_dir() {
        path
    } else {
        path.parent()?
    };

    // Jump to the nearest enclosing package root first so deeply nested source files
    // (e.g. `packages/my_plugin/example/lib/src/features/auth/login_page.dart`) never
    // exhaust the ancestor hop limit inside `lib/src/...`.
    let anchor = find_project_for_path(start)
        .map(|p| p.root)
        .unwrap_or_else(|| start.to_path_buf());

    let mut found: Option<PathBuf> = None;
    for ancestor in anchor.ancestors().take(6) {
        if ancestor.join("melos.yaml").is_file() {
            found = Some(ancestor.to_path_buf());
            continue;
        }
        if let Some(info) = inspect_project_dir(ancestor) {
            if !info.workspace_members.is_empty() {
                found = Some(ancestor.to_path_buf());
                continue;
            }
            // If `ancestor` is `<parent>/example` and `<parent>/pubspec.yaml` exists, `<parent>` is the workspace root.
            if ancestor.file_name().and_then(|n| n.to_str()) == Some("example")
                && let Some(parent) = ancestor.parent()
                && parent.join("pubspec.yaml").is_file()
            {
                found = Some(parent.to_path_buf());
            }
        }
    }
    found
}

/// Resolves runnable target(s) starting from `base_dir`.
///
/// - If `base_dir` is itself runnable (`FlutterApp`, `FlutterModule`, `DartCli`), returns `Unique { redirected: false }`.
/// - If `base_dir` is a single-package library/plugin root (`FlutterPlugin`, `FlutterPackage`, `DartPackage`),
///   prefers direct `<base_dir>/example` when it is runnable.
/// - If `base_dir` is a `PubWorkspaceRoot` or `MonorepoRoot` (or has no direct runnable `example/`),
///   collects all runnable sub-projects beneath `base_dir`:
///   - 1 match -> `Unique { redirected: true }`
///   - >1 matches -> `Ambiguous { candidates }`
///   - 0 matches -> `None`
pub fn resolve_runnable_targets(base_dir: &Path) -> RunnableTargetResolution {
    if let Some(base_proj) = inspect_project_dir(base_dir) {
        if base_proj.role.is_runnable() {
            return RunnableTargetResolution::Unique {
                project: base_proj,
                redirected: false,
            };
        }

        // Direct `<root>/example` shortcut applies only to single-package plugin/library roots,
        // never to a `PubWorkspaceRoot` (which may also host `apps/*` alongside `example/`).
        if matches!(
            base_proj.role,
            PackageRole::FlutterPlugin | PackageRole::FlutterPackage | PackageRole::DartPackage
        ) {
            let direct_example = base_dir.join("example");
            if let Some(ex_proj) = inspect_project_dir(&direct_example)
                && ex_proj.role.is_runnable()
            {
                return RunnableTargetResolution::Unique {
                    project: ex_proj,
                    redirected: true,
                };
            }
        }

        // Priority 2: any runnable sub-projects under `base_dir`
        let runnable: Vec<ProjectInfo> = discover_workspace_projects(base_dir)
            .into_iter()
            .filter(|p| p.role.is_runnable())
            .collect();

        return match runnable.len() {
            0 => RunnableTargetResolution::None {
                base_project: Some(base_proj),
            },
            1 => RunnableTargetResolution::Unique {
                project: runnable.into_iter().next().expect("len == 1"),
                redirected: true,
            },
            _ => RunnableTargetResolution::Ambiguous {
                candidates: runnable,
            },
        };
    }

    // No `pubspec.yaml` directly in `base_dir`: check if this is a Monorepo/Melos root
    let discovered = discover_workspace_projects(base_dir);
    if !discovered.is_empty() {
        let runnable: Vec<ProjectInfo> = discovered
            .into_iter()
            .filter(|p| p.role.is_runnable())
            .collect();
        return match runnable.len() {
            0 => RunnableTargetResolution::None { base_project: None },
            1 => RunnableTargetResolution::Unique {
                project: runnable.into_iter().next().expect("len == 1"),
                redirected: true,
            },
            _ => RunnableTargetResolution::Ambiguous {
                candidates: runnable,
            },
        };
    }

    // Fallback: `base_dir` may be a nested folder inside an existing project (e.g. `my_app/lib`)
    if let Some(enclosing) = find_project_for_path(base_dir)
        && enclosing.root != base_dir
    {
        return resolve_runnable_targets(&enclosing.root);
    }

    RunnableTargetResolution::None { base_project: None }
}

/// Returns the canonical runnable project root for `base_dir` when a unique runnable target exists.
pub fn resolve_canonical_runnable_root(base_dir: &Path) -> Option<PathBuf> {
    match resolve_runnable_targets(base_dir) {
        RunnableTargetResolution::Unique { project, .. } => Some(project.root),
        _ => None,
    }
}

/// Returns `true` when `file_path` is a pure Dart CLI/tooling script inside a project
/// (located under `tool/` or `bin/` and NOT importing `package:flutter/` or `dart:ui`).
pub fn is_pure_dart_script_path(
    file_path: &Path,
    project_root: &Path,
    content_opt: Option<&str>,
) -> bool {
    let is_dart = file_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("dart"));
    if !is_dart {
        return false;
    }

    let Some(rel) = strip_prefix_normalized(file_path, project_root) else {
        return false;
    };
    let first_comp = rel
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or_default();
    if !matches!(first_comp, "tool" | "bin") {
        return false;
    }

    let owned_content;
    let content = match content_opt {
        Some(c) => c,
        None => {
            owned_content = fs::read_to_string(file_path).unwrap_or_default();
            &owned_content
        }
    };

    !content.contains("package:flutter/") && !content.contains("dart:ui")
}

/// Strips `base` from `path`, falling back to canonicalized paths (for macOS `/var` vs `/private/var`).
pub fn strip_prefix_normalized(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }
    let clean_path = flutter_debugger_protocol::clean_relative_segments(path);
    let clean_base = flutter_debugger_protocol::clean_relative_segments(base);
    if let Ok(rel) = clean_path.strip_prefix(&clean_base) {
        return Some(rel.to_path_buf());
    }
    if let (Ok(canon_path), Ok(canon_base)) = (path.canonicalize(), base.canonicalize())
        && let Ok(rel) = canon_path.strip_prefix(&canon_base)
    {
        return Some(rel.to_path_buf());
    }
    None
}

/// Rebases a relative file argument (such as `--dart-define-from-file`) from `raw_cwd`
/// to `target_root` when launching/running a redirected subproject.
pub fn rebase_relative_file_path(raw_file: &str, raw_cwd: &Path, target_root: &Path) -> String {
    let p = Path::new(raw_file);
    if p.is_absolute() || target_root.join(p).exists() {
        return raw_file.to_string();
    }
    let from_raw = flutter_debugger_protocol::clean_relative_segments(&raw_cwd.join(p));
    if from_raw.exists() {
        if let Some(rel) = strip_prefix_normalized(&from_raw, target_root) {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            from_raw.to_string_lossy().into_owned()
        }
    } else {
        raw_file.to_string()
    }
}

/// Resolves the executable path for `flutter` or `dart`.
///
/// Priority:
/// 1. FVM local SDK (`<project_root>/.fvm/flutter_sdk/bin/<tool>`, walking upward to
///    enclosing plugin/monorepo/workspace roots)
/// 2. User-configured SDK path (`custom_sdk_path/bin/<tool>`)
/// 3. Global executable on `PATH` (with `.bat` compatibility on Windows)
pub fn resolve_sdk_executable(
    project_root: &Path,
    kind: ProjectKind,
    custom_sdk_path: Option<&str>,
) -> String {
    let exe_name = platform_cli_filename(kind.cli_name());

    let start_dir = if project_root.is_file() {
        project_root.parent().unwrap_or(project_root)
    } else {
        project_root
    };
    for ancestor in start_dir.ancestors() {
        let fvm_candidate = ancestor
            .join(".fvm")
            .join("flutter_sdk")
            .join("bin")
            .join(exe_name);
        if fvm_candidate.is_file() {
            return fvm_candidate.to_string_lossy().into_owned();
        }
    }

    if let Some(sdk_dir) = custom_sdk_path
        && !sdk_dir.trim().is_empty()
    {
        let sdk_path = Path::new(sdk_dir.trim());
        let direct = sdk_path.join("bin").join(exe_name);
        if direct.is_file() {
            return direct.to_string_lossy().into_owned();
        }
        let nested = sdk_path.join(exe_name);
        if nested.is_file() {
            return nested.to_string_lossy().into_owned();
        }
    }

    exe_name.to_string()
}

/// Returns the platform-appropriate CLI filename (`flutter.bat` / `dart.bat` on Windows).
pub fn platform_cli_filename(base: &str) -> &'static str {
    #[cfg(windows)]
    {
        match base {
            "flutter" => "flutter.bat",
            "dart" => "dart.bat",
            _ => "flutter.bat",
        }
    }
    #[cfg(not(windows))]
    {
        match base {
            "flutter" => "flutter",
            "dart" => "dart",
            _ => "flutter",
        }
    }
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn extract_yaml_key(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with('-') {
        return None;
    }
    let colon = trimmed.find(':')?;
    let key = trimmed[..colon].trim();
    if key.is_empty() { None } else { Some(key) }
}

fn is_sdk_flutter_line(trimmed: &str) -> bool {
    let Some((key, value)) = trimmed.split_once(':') else {
        return false;
    };
    if key.trim() != "sdk" {
        return false;
    }
    let val = value.trim().trim_matches(|c| c == '"' || c == '\'');
    val == "flutter"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_flutter_app_with_top_level_flutter_section() {
        let yaml = r#"
name: my_app
environment:
  sdk: ^3.7.0
flutter:
  uses-material-design: true
"#;
        assert_eq!(classify_pubspec(yaml), ProjectKind::Flutter);
    }

    #[test]
    fn classifies_flutter_plugin_with_sdk_flutter_dependency() {
        let yaml = r#"
name: my_plugin
dependencies:
  flutter:
    sdk: flutter
"#;
        assert_eq!(classify_pubspec(yaml), ProjectKind::Flutter);
    }

    #[test]
    fn classifies_flutter_by_environment_constraint() {
        let yaml = r#"
name: my_widget_kit
environment:
  sdk: ^3.7.0
  flutter: ">=3.24.0"
"#;
        assert_eq!(classify_pubspec(yaml), ProjectKind::Flutter);
    }

    #[test]
    fn classifies_pure_dart_package_correctly() {
        let yaml = r#"
name: pure_dart_pkg
# flutter: commented out
environment:
  sdk: ^3.7.0
dependencies:
  http: ^1.3.0
dev_dependencies:
  test: ^1.25.0
"#;
        assert_eq!(classify_pubspec(yaml), ProjectKind::Dart);
    }

    #[test]
    fn pubspec_overrides_resolves_sibling_pubspec() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("pubspec.yaml"),
            "name: app\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .expect("write pubspec");
        let overrides = dir.path().join("pubspec_overrides.yaml");
        fs::write(&overrides, "dependency_overrides:\n  foo: ^1.0.0\n").expect("write overrides");

        let info = find_project_for_path(&overrides).expect("project found");
        assert_eq!(info.kind, ProjectKind::Flutter);
        assert_eq!(info.root, dir.path());
    }

    #[test]
    fn classifies_plugin_ffi_plugin_module_package_dart_cli_and_workspace_roles() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Flutter FFI Plugin with `darwin/` and `android/` (enabled_platforms must be empty!)
        let ffi_plugin = dir.path().join("my_ffi_plugin");
        fs::create_dir_all(ffi_plugin.join("darwin")).unwrap();
        fs::create_dir_all(ffi_plugin.join("android")).unwrap();
        fs::write(
            ffi_plugin.join("pubspec.yaml"),
            "name: my_ffi_plugin\nflutter:\n  plugin:\n    platforms:\n      macos:\n        ffiPlugin: true\n",
        )
        .unwrap();
        let ffi_info = inspect_project_dir(&ffi_plugin).expect("ffi plugin");
        assert_eq!(ffi_info.role, PackageRole::FlutterPlugin);
        assert!(ffi_info.enabled_platforms.is_empty());

        // 2. Flutter Module with `.ios/` and `.android/`
        let module = dir.path().join("my_module");
        fs::create_dir_all(module.join(".ios")).unwrap();
        fs::create_dir_all(module.join(".android")).unwrap();
        fs::create_dir_all(module.join("lib")).unwrap();
        fs::write(module.join("lib/main.dart"), "void main() {}").unwrap();
        fs::write(
            module.join("pubspec.yaml"),
            "name: my_module\nflutter:\n  module:\n    androidX: true\n",
        )
        .unwrap();
        let mod_info = inspect_project_dir(&module).expect("module");
        assert_eq!(mod_info.role, PackageRole::FlutterModule);
        assert_eq!(mod_info.enabled_platforms, vec!["ios", "android"]);

        // 3. Flutter Package (no main, no platforms)
        let fl_pkg = dir.path().join("my_widgets");
        fs::create_dir_all(fl_pkg.join("lib")).unwrap();
        fs::write(
            fl_pkg.join("pubspec.yaml"),
            "name: my_widgets\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        assert_eq!(
            inspect_project_dir(&fl_pkg).unwrap().role,
            PackageRole::FlutterPackage
        );

        // 4. Pure Dart CLI with `executables:` and `bin/<pkg>.dart`
        let cli = dir.path().join("my_cli");
        fs::create_dir_all(cli.join("bin")).unwrap();
        fs::write(cli.join("bin/my_cli.dart"), "void main() {}").unwrap();
        fs::write(
            cli.join("pubspec.yaml"),
            "name: my_cli\nenvironment:\n  sdk: ^3.7.0\nexecutables:\n  my_cli:\n",
        )
        .unwrap();
        let cli_info = inspect_project_dir(&cli).expect("cli");
        assert_eq!(cli_info.role, PackageRole::DartCli);
        assert_eq!(cli_info.executables, vec!["bin/my_cli.dart".to_string()]);
        assert_eq!(
            primary_entrypoint(&cli_info).as_deref(),
            Some("bin/my_cli.dart")
        );

        // 5. Pure Dart Library
        let lib = dir.path().join("my_lib");
        fs::create_dir_all(lib.join("lib")).unwrap();
        fs::write(
            lib.join("pubspec.yaml"),
            "name: my_lib\nenvironment:\n  sdk: ^3.7.0\n",
        )
        .unwrap();
        assert_eq!(
            inspect_project_dir(&lib).unwrap().role,
            PackageRole::DartPackage
        );

        // 6. Dart 3.5+ Pub Workspace Root
        let ws = dir.path().join("pub_ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("pubspec.yaml"),
            "name: _\npublish_to: none\nenvironment:\n  sdk: ^3.7.0\nworkspace:\n  - packages/a\n",
        )
        .unwrap();
        let ws_info = inspect_project_dir(&ws).expect("ws");
        assert_eq!(ws_info.role, PackageRole::PubWorkspaceRoot);
        assert_eq!(ws_info.workspace_members, vec!["packages/a".to_string()]);
    }

    #[test]
    fn discovers_federated_plugin_examples_and_resolves_ancestor_fvm_sdk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Ancestor FVM SDK at workspace root
        let fvm_flutter = root
            .join(".fvm")
            .join("flutter_sdk")
            .join("bin")
            .join(platform_cli_filename("flutter"));
        fs::create_dir_all(fvm_flutter.parent().unwrap()).unwrap();
        fs::write(&fvm_flutter, "#!/bin/sh\n").unwrap();

        // Federated plugin layout: packages/my_plugin/example/
        let plugin_dir = root.join("packages").join("my_plugin");
        let example_dir = plugin_dir.join("example");
        fs::create_dir_all(example_dir.join("lib")).unwrap();
        fs::create_dir_all(example_dir.join("macos")).unwrap();
        fs::write(
            plugin_dir.join("pubspec.yaml"),
            "name: my_plugin\nflutter:\n  plugin:\n    platforms:\n      macos:\n        default_package: my_plugin_macos\n",
        )
        .unwrap();
        fs::write(
            example_dir.join("pubspec.yaml"),
            "name: my_plugin_example\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(example_dir.join("lib/main.dart"), "void main() {}").unwrap();

        let discovered = discover_workspace_projects(root);
        let roots: Vec<PathBuf> = discovered.iter().map(|p| p.root.clone()).collect();
        assert!(roots.contains(&plugin_dir));
        assert!(roots.contains(&example_dir));

        // Ancestor FVM SDK resolved from deep `example/`
        let resolved_sdk = resolve_sdk_executable(&example_dir, ProjectKind::Flutter, None);
        assert_eq!(resolved_sdk, fvm_flutter.to_string_lossy());

        // Plugin root redirects uniquely to `example/`
        match resolve_runnable_targets(&plugin_dir) {
            RunnableTargetResolution::Unique {
                project,
                redirected,
            } => {
                assert!(redirected);
                assert_eq!(project.root, example_dir);
                assert_eq!(project.enabled_platforms, vec!["macos"]);
            }
            other => panic!("Expected Unique redirection to example, got {other:?}"),
        }
    }

    #[test]
    fn identifies_pure_dart_tool_scripts_inside_flutter_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tool_file = dir.path().join("tool/gen.dart");
        let lib_file = dir.path().join("lib/main.dart");
        fs::create_dir_all(tool_file.parent().unwrap()).unwrap();
        fs::create_dir_all(lib_file.parent().unwrap()).unwrap();
        fs::write(&tool_file, "import 'dart:io';\nvoid main() {}\n").unwrap();
        fs::write(&lib_file, "import 'package:flutter/material.dart';\nvoid main() {}\n").unwrap();

        assert!(is_pure_dart_script_path(&tool_file, dir.path(), None));
        assert!(!is_pure_dart_script_path(&lib_file, dir.path(), None));
    }

    #[test]
    fn flutter_package_with_uses_material_design_is_not_misclassified_as_app() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pkg = dir.path().join("design_system");
        let example = pkg.join("example");
        fs::create_dir_all(pkg.join("lib")).unwrap();
        fs::create_dir_all(example.join("lib")).unwrap();
        fs::create_dir_all(example.join("macos")).unwrap();
        fs::write(
            pkg.join("pubspec.yaml"),
            "name: design_system\ndependencies:\n  flutter:\n    sdk: flutter\nflutter:\n  uses-material-design: true\n",
        )
        .unwrap();
        fs::write(
            example.join("pubspec.yaml"),
            "name: design_system_example\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(example.join("lib/main.dart"), "void main() {}").unwrap();

        let info = inspect_project_dir(&pkg).expect("pkg");
        assert_eq!(info.role, PackageRole::FlutterPackage);

        match resolve_runnable_targets(&pkg) {
            RunnableTargetResolution::Unique {
                project,
                redirected,
            } => {
                assert!(redirected);
                assert_eq!(project.root, example);
            }
            other => panic!("Expected Unique redirection to example, got {other:?}"),
        }
    }

    #[test]
    fn pub_workspace_root_with_example_and_sub_app_reports_ambiguous() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        let example = ws.join("example");
        let mobile = ws.join("apps/mobile");
        fs::create_dir_all(example.join("lib")).unwrap();
        fs::create_dir_all(mobile.join("lib")).unwrap();
        fs::write(
            ws.join("pubspec.yaml"),
            "name: _\npublish_to: none\nenvironment:\n  sdk: ^3.7.0\nworkspace:\n  - example\n  - apps/mobile\n",
        )
        .unwrap();
        fs::write(
            example.join("pubspec.yaml"),
            "name: ws_example\nresolution: workspace\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(example.join("lib/main.dart"), "void main() {}").unwrap();
        fs::write(
            mobile.join("pubspec.yaml"),
            "name: mobile\nresolution: workspace\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(mobile.join("lib/main.dart"), "void main() {}").unwrap();

        match resolve_runnable_targets(&ws) {
            RunnableTargetResolution::Ambiguous { candidates } => {
                let roots: Vec<PathBuf> = candidates.into_iter().map(|c| c.root).collect();
                assert!(roots.contains(&example));
                assert!(roots.contains(&mobile));
            }
            other => panic!("Expected Ambiguous for PubWorkspaceRoot, got {other:?}"),
        }
    }

    #[test]
    fn find_workspace_root_reaches_outermost_melos_root_from_deep_source_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("melos_repo");
        let plugin = repo.join("packages/my_plugin");
        let example = plugin.join("example");
        let deep_file = example.join("lib/src/features/auth/login_page.dart");
        fs::create_dir_all(deep_file.parent().unwrap()).unwrap();
        fs::write(repo.join("melos.yaml"), "name: melos_repo\npackages:\n  - packages/**\n")
            .unwrap();
        fs::write(
            plugin.join("pubspec.yaml"),
            "name: my_plugin\nflutter:\n  plugin:\n    platforms: {}\n",
        )
        .unwrap();
        fs::write(
            example.join("pubspec.yaml"),
            "name: my_plugin_example\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(&deep_file, "void main() {}").unwrap();

        let ws_root = find_workspace_root(&deep_file).expect("workspace root found");
        assert_eq!(ws_root, repo);
    }
}
