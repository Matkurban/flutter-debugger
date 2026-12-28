use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};

use crate::project::{
    PackageRole, ProjectInfo, ProjectKind, detect_dart_example_entrypoints,
    detect_flutter_entrypoints, discover_workspace_projects, find_project_for_path,
    find_workspace_root, inspect_project_dir, primary_entrypoint, strip_prefix_normalized,
};

/// CLI entrypoint for `flutter-debugger-server init-zed [--project <dir>] [--workspace] [--force]`.
pub fn run_init_zed(args: &[String]) -> Result<(), String> {
    let mut project_dir: Option<PathBuf> = None;
    let mut force = false;
    let mut use_workspace = false;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--force" | "-f" => force = true,
            "--workspace" | "-w" => use_workspace = true,
            "--project" | "-p" => {
                if let Some(p) = iter.next() {
                    project_dir = Some(PathBuf::from(p));
                }
            }
            other if other.starts_with("--project=") => {
                project_dir = Some(PathBuf::from(other.trim_start_matches("--project=")));
            }
            _ => {}
        }
    }

    let base = project_dir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let config_root = resolve_init_config_root(&base, use_workspace)?;

    if !use_workspace
        && is_example_subdir_of_package(&config_root)
        && let Some(parent) = config_root.parent()
    {
        println!(
            "Note: `{}` is an example/ subproject of `{}`. If you open the parent folder in Zed, re-run with `--workspace` (or run `init-zed` from `{}`).",
            config_root.display(),
            parent.display(),
            parent.display()
        );
    }

    let (debug_path, debug_added) = sync_zed_debug_json_for_root(&config_root, force)
        .map_err(|e| format!("Failed to update .zed/debug.json: {e}"))?;
    let (tasks_path, tasks_added) = sync_zed_tasks_json_for_root(&config_root, force)
        .map_err(|e| format!("Failed to update .zed/tasks.json: {e}"))?;
    let (settings_path, settings_added) = sync_zed_settings_json_for_root(&config_root, force)
        .map_err(|e| format!("Failed to update .zed/settings.json: {e}"))?;

    println!(
        "Updated {} ({debug_added} preset(s) added/updated)",
        debug_path.display()
    );
    println!(
        "Updated {} ({tasks_added} task(s) added/updated)",
        tasks_path.display()
    );
    println!(
        "Updated {} ({settings_added} setting(s) added/updated)",
        settings_path.display()
    );
    Ok(())
}

fn resolve_init_config_root(base: &Path, use_workspace: bool) -> Result<PathBuf, String> {
    if use_workspace && let Some(ws_root) = find_workspace_root(base) {
        return Ok(ws_root);
    }

    if base.join("pubspec.yaml").is_file() || base.join("melos.yaml").is_file() {
        return Ok(base.to_path_buf());
    }

    // Monorepo root without root pubspec.yaml or melos.yaml: accept if it contains Dart/Flutter projects
    let discovered = discover_workspace_projects(base);
    if !discovered.is_empty() {
        return Ok(base.to_path_buf());
    }

    if let Some(proj) = find_project_for_path(base) {
        return Ok(proj.root);
    }

    Err(format!(
        "No Dart/Flutter project (pubspec.yaml or workspace) found in or beneath `{}`",
        base.display()
    ))
}

fn is_example_subdir_of_package(dir: &Path) -> bool {
    dir.file_name().and_then(|n| n.to_str()) == Some("example")
        && dir
            .parent()
            .is_some_and(|p| p.join("pubspec.yaml").is_file())
}

/// Losslessly creates or merges `.zed/debug.json` at `config_root` preserving custom entries by `label`.
pub fn sync_zed_debug_json_for_root(config_root: &Path, force: bool) -> io::Result<(PathBuf, usize)> {
    let zed_dir = config_root.join(".zed");
    fs::create_dir_all(&zed_dir)?;
    let path = zed_dir.join("debug.json");
    let presets = build_debug_presets_for_root(config_root);
    let added = merge_json_array_file(&path, &presets, force)?;
    Ok((path, added))
}

/// Losslessly creates or merges `.zed/tasks.json` at `config_root` preserving custom tasks by `label`.
pub fn sync_zed_tasks_json_for_root(config_root: &Path, force: bool) -> io::Result<(PathBuf, usize)> {
    let zed_dir = config_root.join(".zed");
    fs::create_dir_all(&zed_dir)?;
    let path = zed_dir.join("tasks.json");
    let tasks = build_tasks_presets_for_root(config_root);
    let added = merge_json_array_file(&path, &tasks, force)?;
    Ok((path, added))
}

/// Losslessly creates or merges `.zed/settings.json` at `config_root` so Dart Closing Labels
/// and `pubspec.yaml` Inlay Hints work out of the box in Zed 1.33+ (where global `inlay_hints.enabled`
/// defaults to `false`), while preserving comments and existing user settings.
pub fn sync_zed_settings_json_for_root(config_root: &Path, force: bool) -> io::Result<(PathBuf, usize)> {
    let zed_dir = config_root.join(".zed");
    fs::create_dir_all(&zed_dir)?;
    let path = zed_dir.join("settings.json");
    let changed = sync_zed_settings_file(&path, false, force)?;
    Ok((path, changed))
}

/// Ensures `.zed/debug.json`, `.zed/tasks.json`, and `.zed/settings.json` exist at `config_root` (used by LSP).
pub fn ensure_zed_debug_config_for_root(config_root: &Path) -> io::Result<(PathBuf, bool)> {
    let (debug_path, added) = sync_zed_debug_json_for_root(config_root, false)?;
    let _ = sync_zed_tasks_json_for_root(config_root, false);
    let _ = sync_zed_settings_json_for_root(config_root, false);
    Ok((debug_path, added > 0))
}

/// Losslessly creates or merges `.zed/debug.json` preserving custom user entries by `label`.
#[allow(dead_code)]
pub fn sync_zed_debug_json(project: &ProjectInfo, force: bool) -> io::Result<(PathBuf, usize)> {
    sync_zed_debug_json_for_root(&project.root, force)
}

/// Losslessly creates or merges `.zed/tasks.json` preserving custom user tasks by `label`.
#[allow(dead_code)]
pub fn sync_zed_tasks_json(project: &ProjectInfo, force: bool) -> io::Result<(PathBuf, usize)> {
    sync_zed_tasks_json_for_root(&project.root, force)
}

/// Ensures `.zed/debug.json` and `.zed/tasks.json` exist for the LSP command.
#[allow(dead_code)]
pub fn ensure_zed_debug_config(project: &ProjectInfo) -> io::Result<(PathBuf, bool)> {
    ensure_zed_debug_config_for_root(&project.root)
}

/// Scans `android/app/build.gradle(.kts)` and `ios/Runner.xcodeproj/xcshareddata/xcschemes`
/// to discover configured Flutter build flavors.
pub fn detect_flavors(project_root: &Path) -> Vec<String> {
    let mut flavors = BTreeSet::new();

    for gradle_rel in ["android/app/build.gradle", "android/app/build.gradle.kts"] {
        let gradle_path = project_root.join(gradle_rel);
        if let Ok(text) = fs::read_to_string(&gradle_path) {
            extract_gradle_flavors(&text, &mut flavors);
        }
    }

    let schemes_dir = project_root.join("ios/Runner.xcodeproj/xcshareddata/xcschemes");
    if let Ok(entries) = fs::read_dir(&schemes_dir) {
        for entry in entries.flatten() {
            if let Some(stem) = entry.path().file_stem().and_then(|s| s.to_str())
                && !stem.eq_ignore_ascii_case("Runner")
                && !stem.is_empty()
            {
                flavors.insert(stem.to_string());
            }
        }
    }

    flavors.into_iter().collect()
}

fn extract_gradle_flavors(text: &str, out: &mut BTreeSet<String>) {
    let Some(start_idx) = text.find("productFlavors") else {
        return;
    };
    let rest = &text[start_idx..];
    let Some(brace_start) = rest.find('{') else {
        return;
    };

    let mut depth = 0i32;
    let mut block = String::new();
    for ch in rest[brace_start..].chars() {
        match ch {
            '{' => {
                depth += 1;
                if depth > 1 {
                    block.push(ch);
                }
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                block.push(ch);
            }
            _ => {
                if depth >= 1 {
                    block.push(ch);
                }
            }
        }
    }

    let kts_re = Regex::new(r#"create\s*\(\s*["']([A-Za-z0-9_-]+)["']\s*\)"#).expect("valid regex");
    let groovy_re = Regex::new(r"(?m)^\s*([A-Za-z][A-Za-z0-9_-]*)\s*\{").expect("valid regex");

    for cap in kts_re.captures_iter(&block) {
        if let Some(m) = cap.get(1) {
            out.insert(m.as_str().to_string());
        }
    }
    for cap in groovy_re.captures_iter(&block) {
        if let Some(m) = cap.get(1) {
            let name = m.as_str();
            if !matches!(
                name,
                "create" | "register" | "named" | "resValue" | "manifestPlaceholders"
            ) {
                out.insert(name.to_string());
            }
        }
    }
}

/// Scans `lib/main*.dart` for real Flutter entrypoints.
#[allow(dead_code)]
pub fn detect_main_entrypoints(project_root: &Path) -> Vec<String> {
    detect_flutter_entrypoints(project_root)
}

fn relative_subpath(config_root: &Path, target_root: &Path) -> Option<String> {
    let rel = strip_prefix_normalized(target_root, config_root)?;
    let s = rel.to_string_lossy().replace('\\', "/");
    let trimmed = s.trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn append_flutter_app_presets(
    entries: &mut Vec<Value>,
    target: &ProjectInfo,
    explicit_cwd: Option<&str>,
    label_suffix: Option<&str>,
) {
    let main_files = detect_flutter_entrypoints(&target.root);
    let flavors = detect_flavors(&target.root);

    let primary_entry = if main_files.iter().any(|f| f == "lib/main.dart") {
        "lib/main.dart".to_string()
    } else {
        main_files
            .first()
            .cloned()
            .unwrap_or_else(|| "lib/main.dart".to_string())
    };

    let format_label = |base: &str| match label_suffix {
        Some(sfx) => format!("{base} ({sfx})"),
        None => base.to_string(),
    };

    let make_app = |label: &str, mode: &str, program: &str, flavor: Option<&str>| {
        let mut obj = json!({
            "adapter": "Flutter",
            "label": label,
            "request": "launch",
            "program": program,
            "flutterMode": mode
        });
        if let Some(cwd) = explicit_cwd {
            obj["cwd"] = json!(cwd);
        }
        if let Some(f) = flavor {
            obj["flavor"] = json!(f);
        }
        obj
    };

    entries.push(make_app(
        &format_label("Flutter: Debug"),
        "debug",
        &primary_entry,
        None,
    ));
    let mut run_no_debug = make_app(
        &format_label("Flutter: Run (No Debug)"),
        "debug",
        &primary_entry,
        None,
    );
    run_no_debug["noDebug"] = json!(true);
    entries.push(run_no_debug);
    entries.push(make_app(
        &format_label("Flutter: Profile"),
        "profile",
        &primary_entry,
        None,
    ));
    entries.push(make_app(
        &format_label("Flutter: Release"),
        "release",
        &primary_entry,
        None,
    ));

    let mut paired_entries: HashSet<String> = HashSet::new();

    for flavor in &flavors {
        let matching_entry = format!("lib/main_{flavor}.dart");
        let flavor_label = match label_suffix {
            Some(sfx) => format!("Flutter: Debug ({sfx} · flavor: {flavor})"),
            None => format!("Flutter: Debug (flavor: {flavor})"),
        };
        if main_files.iter().any(|e| e == &matching_entry) {
            paired_entries.insert(matching_entry.clone());
            entries.push(make_app(&flavor_label, "debug", &matching_entry, Some(flavor)));
        } else {
            entries.push(make_app(&flavor_label, "debug", &primary_entry, Some(flavor)));
        }
    }

    for entry in &main_files {
        if entry != &primary_entry && !paired_entries.contains(entry) {
            let stem = entry.trim_start_matches("lib/").trim_end_matches(".dart");
            let entry_label = match label_suffix {
                Some(sfx) => format!("Flutter: Debug ({sfx} · {stem})"),
                None => format!("Flutter: Debug ({stem})"),
            };
            entries.push(make_app(&entry_label, "debug", entry, None));
        }
    }

    let mut attach = json!({
        "adapter": "Flutter",
        "label": format_label("Flutter: Attach"),
        "request": "attach"
    });
    if let Some(cwd) = explicit_cwd {
        attach["cwd"] = json!(cwd);
    }
    entries.push(attach);
}

fn append_dart_cli_presets(
    entries: &mut Vec<Value>,
    target: &ProjectInfo,
    explicit_cwd: Option<&str>,
    label_suffix: Option<&str>,
) {
    let Some(primary) = primary_entrypoint(target) else {
        return;
    };
    let primary_label = match label_suffix {
        Some(sfx) => format!("Dart: Debug ({sfx})"),
        None => "Dart: Debug".to_string(),
    };
    let mut obj = json!({
        "adapter": "Flutter",
        "label": primary_label,
        "request": "launch",
        "program": primary
    });
    if let Some(cwd) = explicit_cwd {
        obj["cwd"] = json!(cwd);
    }
    entries.push(obj);

    for extra in target.executables.iter().skip(1) {
        let stem = extra.trim_start_matches("bin/").trim_end_matches(".dart");
        let label = match label_suffix {
            Some(sfx) => format!("Dart: Debug ({sfx} · {stem})"),
            None => format!("Dart: Debug ({stem})"),
        };
        let mut extra_obj = json!({
            "adapter": "Flutter",
            "label": label,
            "request": "launch",
            "program": extra
        });
        if let Some(cwd) = explicit_cwd {
            extra_obj["cwd"] = json!(cwd);
        }
        entries.push(extra_obj);
    }
}

/// Builds default `.zed/debug.json` presets for `config_root` (single app, plugin+example,
/// Dart CLI, Dart/Flutter library, Pub Workspace, or multi-app Monorepo).
///
/// Never hardcodes `deviceId` and never fabricates nonexistent `lib/main.dart` / `bin/main.dart`.
pub fn build_debug_presets_for_root(config_root: &Path) -> Vec<Value> {
    let discovered = discover_workspace_projects(config_root);
    let root_proj = inspect_project_dir(config_root);
    let runnable: Vec<&ProjectInfo> = discovered.iter().filter(|p| p.role.is_runnable()).collect();
    let has_any_flutter = discovered.iter().any(|p| p.kind == ProjectKind::Flutter)
        || root_proj
            .as_ref()
            .is_some_and(|p| p.kind == ProjectKind::Flutter);
    let test_prefix = if has_any_flutter { "Flutter" } else { "Dart" };
    let is_example_subdir = is_example_subdir_of_package(config_root);

    let mut entries: Vec<Value> = Vec::new();

    match runnable.len() {
        1 => {
            let target = runnable[0];
            let rel_cwd = relative_subpath(config_root, &target.root);
            let explicit_cwd = rel_cwd
                .as_deref()
                .or(if is_example_subdir { Some(".") } else { None });

            if target.role.is_flutter_runnable() {
                append_flutter_app_presets(&mut entries, target, explicit_cwd, None);
            } else {
                append_dart_cli_presets(&mut entries, target, explicit_cwd, None);
            }

            entries.push(json!({
                "adapter": "Flutter",
                "label": format!("{test_prefix}: Current Test (Breakpoints)"),
                "request": "launch",
                "program": "$ZED_RELATIVE_FILE",
                "isTest": true
            }));
            let mut all_tests = json!({
                "adapter": "Flutter",
                "label": format!("{test_prefix}: All Tests (Breakpoints)"),
                "request": "launch",
                "program": "test",
                "isTest": true
            });
            // When `config_root` has no root `pubspec.yaml` (single-app Monorepo), scope All Tests
            // to the sole subproject. When `root_proj` exists (e.g. plugin root + example/), keep
            // All Tests targeting the root package itself.
            if root_proj.is_none()
                && let Some(cwd) = explicit_cwd
            {
                all_tests["cwd"] = json!(cwd);
            }
            entries.push(all_tests);
        }
        n if n > 1 => {
            for target in &runnable {
                let rel_dir = relative_subpath(config_root, &target.root)
                    .unwrap_or_else(|| ".".to_string());
                if target.role.is_flutter_runnable() {
                    append_flutter_app_presets(
                        &mut entries,
                        target,
                        Some(&rel_dir),
                        Some(&rel_dir),
                    );
                } else {
                    append_dart_cli_presets(&mut entries, target, Some(&rel_dir), Some(&rel_dir));
                }
            }

            entries.push(json!({
                "adapter": "Flutter",
                "label": format!("{test_prefix}: Current Test (Breakpoints)"),
                "request": "launch",
                "program": "$ZED_RELATIVE_FILE",
                "isTest": true
            }));
        }
        _ => {
            // Library-only package (FlutterPlugin/FlutterPackage/DartPackage without runnable example/)
            if root_proj
                .as_ref()
                .is_some_and(|p| p.role == PackageRole::DartPackage)
            {
                for ex in detect_dart_example_entrypoints(config_root) {
                    let stem = ex.trim_start_matches("example/").trim_end_matches(".dart");
                    entries.push(json!({
                        "adapter": "Flutter",
                        "label": format!("Dart: Debug (example/{stem})"),
                        "request": "launch",
                        "program": ex
                    }));
                }
            }

            entries.push(json!({
                "adapter": "Flutter",
                "label": format!("{test_prefix}: Current Test (Breakpoints)"),
                "request": "launch",
                "program": "$ZED_RELATIVE_FILE",
                "isTest": true
            }));
            entries.push(json!({
                "adapter": "Flutter",
                "label": format!("{test_prefix}: All Tests (Breakpoints)"),
                "request": "launch",
                "program": "test",
                "isTest": true
            }));
        }
    }

    entries
}

/// Builds default `.zed/debug.json` presets for a resolved `ProjectInfo`.
#[allow(dead_code)]
pub fn build_debug_presets(project: &ProjectInfo) -> Vec<Value> {
    build_debug_presets_for_root(&project.root)
}

/// Builds default `.zed/tasks.json` presets for `config_root`.
pub fn build_tasks_presets_for_root(config_root: &Path) -> Vec<Value> {
    let ctl = "flutter-debugger-server";
    let discovered = discover_workspace_projects(config_root);
    let root_proj = inspect_project_dir(config_root);
    let runnable: Vec<&ProjectInfo> = discovered.iter().filter(|p| p.role.is_runnable()).collect();
    let has_any_flutter = discovered.iter().any(|p| p.kind == ProjectKind::Flutter)
        || root_proj
            .as_ref()
            .is_some_and(|p| p.kind == ProjectKind::Flutter);

    let with_project = |base_args: &[&str], proj_rel: Option<&str>| -> Vec<String> {
        let mut out: Vec<String> = base_args.iter().map(|s| (*s).to_string()).collect();
        if let Some(rel) = proj_rel {
            out.push("--project".to_string());
            out.push(rel.to_string());
        }
        out
    };

    if runnable.len() == 1 {
        let target = runnable[0];
        let proj_rel = relative_subpath(config_root, &target.root);
        let proj_opt = proj_rel.as_deref();
        // Package-level tasks (`pub-*`, `build-runner`, `clean`) target the sole subproject when
        // `config_root` has no root `pubspec.yaml`, while remaining at root for plugins with `example/`.
        let pkg_proj_opt = if root_proj.is_none() { proj_opt } else { None };

        if !target.role.is_flutter_runnable() {
            return vec![
                task_item_owned(
                    "Dart: Run",
                    ctl,
                    with_project(&["ctl", "run"], proj_opt),
                    "always",
                    false,
                ),
                task_item_owned(
                    "Dart: Pub Get",
                    ctl,
                    with_project(&["ctl", "pub-get"], pkg_proj_opt),
                    "always",
                    false,
                ),
                task_item_owned(
                    "Dart: Pub Upgrade",
                    ctl,
                    with_project(&["ctl", "pub-upgrade"], pkg_proj_opt),
                    "always",
                    false,
                ),
                task_item_owned(
                    "Dart: Pub Outdated",
                    ctl,
                    with_project(&["ctl", "pub-outdated"], pkg_proj_opt),
                    "always",
                    false,
                ),
                task_item_owned(
                    "Dart: Build Runner Build",
                    ctl,
                    with_project(&["ctl", "build-runner", "build"], pkg_proj_opt),
                    "always",
                    false,
                ),
                task_item_owned(
                    "Dart: Build Runner Watch",
                    ctl,
                    with_project(&["ctl", "build-runner", "watch"], pkg_proj_opt),
                    "always",
                    false,
                ),
            ];
        }

        return vec![
            task_item_owned(
                "Flutter: Run (Debug)",
                ctl,
                with_project(&["ctl", "run", "--mode", "debug"], proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Run (Profile)",
                ctl,
                with_project(&["ctl", "run", "--mode", "profile"], proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Run (Release)",
                ctl,
                with_project(&["ctl", "run", "--mode", "release"], proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Hot Reload",
                ctl,
                with_project(&["ctl", "hot-reload"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Hot Restart",
                ctl,
                with_project(&["ctl", "hot-restart"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Stop App",
                ctl,
                with_project(&["ctl", "stop"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Select Device",
                ctl,
                with_project(&["ctl", "select-device"], proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Launch Emulator",
                ctl,
                with_project(&["ctl", "launch-emulator"], proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Open DevTools (Native GPUI)",
                ctl,
                with_project(&["ctl", "devtools-ui"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Open Network Inspector (GPUI)",
                ctl,
                with_project(&["ctl", "devtools-ui", "--page", "network"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Open Widget Inspector (GPUI)",
                ctl,
                with_project(&["ctl", "devtools-ui", "--page", "inspector"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Open DevTools (Inspector)",
                ctl,
                with_project(&["ctl", "devtools", "--page", "inspector"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Open DevTools (Performance)",
                ctl,
                with_project(&["ctl", "devtools", "--page", "performance"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Open DevTools (Network)",
                ctl,
                with_project(&["ctl", "devtools", "--page", "network"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Toggle Widget Inspector",
                ctl,
                with_project(&["ctl", "overlay", "inspector"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Toggle Performance Overlay",
                ctl,
                with_project(&["ctl", "overlay", "performance"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Toggle Debug Paint",
                ctl,
                with_project(&["ctl", "overlay", "debug-paint"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Toggle Brightness",
                ctl,
                with_project(&["ctl", "overlay", "brightness"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Screenshot",
                ctl,
                with_project(&["ctl", "screenshot"], proj_opt),
                "no_focus",
                true,
            ),
            task_item_owned(
                "Flutter: Build Runner Watch",
                ctl,
                with_project(&["ctl", "build-runner", "watch"], pkg_proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Build Runner Build",
                ctl,
                with_project(&["ctl", "build-runner", "build"], pkg_proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Pub Get",
                ctl,
                with_project(&["ctl", "pub-get"], pkg_proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Pub Upgrade",
                ctl,
                with_project(&["ctl", "pub-upgrade"], pkg_proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Pub Outdated",
                ctl,
                with_project(&["ctl", "pub-outdated"], pkg_proj_opt),
                "always",
                false,
            ),
            task_item_owned(
                "Flutter: Clean",
                ctl,
                with_project(&["ctl", "clean"], pkg_proj_opt),
                "always",
                false,
            ),
            task_item("Flutter: Doctor", ctl, &["ctl", "doctor"], "always", false),
        ];
    }

    if runnable.len() > 1 {
        let mut tasks: Vec<Value> = Vec::new();
        for target in &runnable {
            let rel = relative_subpath(config_root, &target.root).unwrap_or_else(|| ".".into());
            if target.role.is_flutter_runnable() {
                tasks.push(task_item_owned(
                    &format!("Flutter: Run (Debug) ({rel})"),
                    ctl,
                    with_project(&["ctl", "run", "--mode", "debug"], Some(&rel)),
                    "always",
                    false,
                ));
                tasks.push(task_item_owned(
                    &format!("Flutter: Select Device ({rel})"),
                    ctl,
                    with_project(&["ctl", "select-device"], Some(&rel)),
                    "always",
                    false,
                ));
            } else {
                tasks.push(task_item_owned(
                    &format!("Dart: Run ({rel})"),
                    ctl,
                    with_project(&["ctl", "run"], Some(&rel)),
                    "always",
                    false,
                ));
            }
        }
        if has_any_flutter {
            tasks.extend([
                task_item("Flutter: Hot Reload", ctl, &["ctl", "hot-reload"], "no_focus", true),
                task_item("Flutter: Hot Restart", ctl, &["ctl", "hot-restart"], "no_focus", true),
                task_item("Flutter: Stop App", ctl, &["ctl", "stop"], "no_focus", true),
                task_item(
                    "Flutter: Open DevTools (Native GPUI)",
                    ctl,
                    &["ctl", "devtools-ui"],
                    "no_focus",
                    true,
                ),
                task_item("Flutter: Doctor", ctl, &["ctl", "doctor"], "always", false),
            ]);
        }
        return tasks;
    }

    // Library-only package (no runnable apps)
    let prefix = if has_any_flutter { "Flutter" } else { "Dart" };
    let mut tasks = vec![
        task_item(&format!("{prefix}: Pub Get"), ctl, &["ctl", "pub-get"], "always", false),
        task_item(
            &format!("{prefix}: Pub Upgrade"),
            ctl,
            &["ctl", "pub-upgrade"],
            "always",
            false,
        ),
        task_item(
            &format!("{prefix}: Pub Outdated"),
            ctl,
            &["ctl", "pub-outdated"],
            "always",
            false,
        ),
        task_item(
            &format!("{prefix}: Build Runner Build"),
            ctl,
            &["ctl", "build-runner", "build"],
            "always",
            false,
        ),
        task_item(
            &format!("{prefix}: Build Runner Watch"),
            ctl,
            &["ctl", "build-runner", "watch"],
            "always",
            false,
        ),
    ];
    if has_any_flutter {
        tasks.push(task_item("Flutter: Clean", ctl, &["ctl", "clean"], "always", false));
        tasks.push(task_item("Flutter: Doctor", ctl, &["ctl", "doctor"], "always", false));
    }
    tasks
}

#[allow(dead_code)]
pub fn build_tasks_presets(project: &ProjectInfo) -> Vec<Value> {
    build_tasks_presets_for_root(&project.root)
}

fn task_item(
    label: &str,
    command: &str,
    args: &[&str],
    reveal: &str,
    hide_on_success: bool,
) -> Value {
    json!({
        "label": label,
        "command": command,
        "args": args,
        "use_new_terminal": false,
        "allow_concurrent_runs": false,
        "reveal": reveal,
        "hide": if hide_on_success { "on_success" } else { "never" }
    })
}

fn task_item_owned(
    label: &str,
    command: &str,
    args: Vec<String>,
    reveal: &str,
    hide_on_success: bool,
) -> Value {
    json!({
        "label": label,
        "command": command,
        "args": args,
        "use_new_terminal": false,
        "allow_concurrent_runs": false,
        "reveal": reveal,
        "hide": if hide_on_success { "on_success" } else { "never" }
    })
}

/// Strips JSONC comments (`// ...`, `/* ... */`) and trailing commas (`,}` / `,]`)
/// while strictly preserving string literals.
pub fn strip_jsonc(raw: &str) -> String {
    // Pass 1: Strip comments outside string literals
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut no_comments = String::with_capacity(len);
    let mut i = 0usize;
    let mut in_string = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < len {
                no_comments.push('\\');
                let ch = raw[i + 1..].chars().next().unwrap();
                no_comments.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = raw[i..].chars().next().unwrap();
            no_comments.push(ch);
            i += ch.len_utf8();
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
            continue;
        }

        // Line comment `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            }
            continue;
        }

        let ch = raw[i..].chars().next().unwrap();
        no_comments.push(ch);
        i += ch.len_utf8();
    }

    // Pass 2: Strip trailing commas before `}` or `]` outside string literals
    let nc_bytes = no_comments.as_bytes();
    let nc_len = nc_bytes.len();
    let mut out = String::with_capacity(nc_len);
    let mut j = 0usize;
    in_string = false;

    while j < nc_len {
        let b = nc_bytes[j];
        if in_string {
            if b == b'\\' && j + 1 < nc_len {
                out.push('\\');
                let ch = no_comments[j + 1..].chars().next().unwrap();
                out.push(ch);
                j += 1 + ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            let ch = no_comments[j..].chars().next().unwrap();
            out.push(ch);
            j += ch.len_utf8();
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push('"');
            j += 1;
            continue;
        }

        if b == b',' {
            // Look ahead past whitespace for `}` or `]`
            let mut k = j + 1;
            while k < nc_len && nc_bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < nc_len && (nc_bytes[k] == b'}' || nc_bytes[k] == b']') {
                j += 1;
                continue;
            }
        }

        let ch = no_comments[j..].chars().next().unwrap();
        out.push(ch);
        j += ch.len_utf8();
    }

    out
}

/// Losslessly merges `desired` objects into a JSON/JSONC array file keyed by `"label"`.
/// Refuses to overwrite if the existing file cannot be parsed as a valid JSON array.
pub fn merge_json_array_file(
    path: &Path,
    desired: &[Value],
    force: bool,
) -> io::Result<usize> {
    let mut existing: Vec<Value> = if path.is_file() {
        let raw = fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            Vec::new()
        } else {
            let cleaned = strip_jsonc(&raw);
            serde_json::from_str::<Vec<Value>>(&cleaned).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Refusing to overwrite `{}` because it is not a valid JSON/JSONC array ({err}). Please fix syntax manually.",
                        path.display()
                    ),
                )
            })?
        }
    } else {
        Vec::new()
    };

    let mut changed = 0usize;
    for item in desired {
        let Some(label) = item.get("label").and_then(Value::as_str) else {
            continue;
        };
        if let Some(pos) = existing
            .iter()
            .position(|e| e.get("label").and_then(Value::as_str) == Some(label))
        {
            if force {
                existing[pos] = item.clone();
                changed += 1;
            }
        } else {
            existing.push(item.clone());
            changed += 1;
        }
    }

    let content = serde_json::to_string_pretty(&existing).unwrap_or_else(|_| "[]".to_string());
    fs::write(path, format!("{content}\n"))?;
    Ok(changed)
}

/// Summary of whether Zed 1.33+ global & project settings have explicit configurations
/// for CodeLens and Dart/YAML Inlay Hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZedAssistSettingsStatus {
    pub code_lens_configured: bool,
    pub dart_inlay_hints_configured: bool,
    pub yaml_inlay_hints_configured: bool,
}

impl ZedAssistSettingsStatus {
    #[must_use]
    pub fn all_configured(self) -> bool {
        self.code_lens_configured
            && self.dart_inlay_hints_configured
            && self.yaml_inlay_hints_configured
    }
}

/// Resolves Zed's global user `settings.json` path (`$ZED_CONFIG_DIR/settings.json`,
/// `~/.config/zed/settings.json` on macOS/Linux, `%APPDATA%\Zed\settings.json` on Windows).
#[must_use]
pub fn default_zed_user_settings_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ZED_CONFIG_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir).join("settings.json"));
    }
    #[cfg(target_os = "windows")]
    {
        dirs::config_dir().map(|d| d.join("Zed").join("settings.json"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        dirs::home_dir().map(|h| h.join(".config").join("zed").join("settings.json"))
    }
}

/// Inspects global `settings.json` and workspace `.zed/settings.json` files without modifying them.
#[must_use]
pub fn check_zed_editor_assist_status(
    global_settings_path: Option<&Path>,
    workspace_roots: &[PathBuf],
) -> ZedAssistSettingsStatus {
    let mut status = ZedAssistSettingsStatus {
        code_lens_configured: false,
        dart_inlay_hints_configured: false,
        yaml_inlay_hints_configured: false,
    };

    if let Some(global_path) = global_settings_path
        && let Some(obj) = read_jsonc_object_lossy(global_path)
    {
        if obj.contains_key("code_lens") {
            status.code_lens_configured = true;
        }
        apply_inlay_status_from_object(&obj, &mut status);
    }

    for root in workspace_roots {
        let proj_settings = root.join(".zed").join("settings.json");
        if let Some(obj) = read_jsonc_object_lossy(&proj_settings) {
            apply_inlay_status_from_object(&obj, &mut status);
        }
    }

    status
}

fn read_jsonc_object_lossy(path: &Path) -> Option<serde_json::Map<String, Value>> {
    let raw = fs::read_to_string(path).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let cleaned = strip_jsonc(&raw);
    match serde_json::from_str::<Value>(&cleaned).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn apply_inlay_status_from_object(
    obj: &serde_json::Map<String, Value>,
    status: &mut ZedAssistSettingsStatus,
) {
    if obj
        .get("inlay_hints")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("enabled"))
    {
        status.dart_inlay_hints_configured = true;
        status.yaml_inlay_hints_configured = true;
    }
    if let Some(langs) = obj.get("languages").and_then(Value::as_object) {
        if langs
            .get("Dart")
            .and_then(Value::as_object)
            .and_then(|d| d.get("inlay_hints"))
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key("enabled"))
        {
            status.dart_inlay_hints_configured = true;
        }
        if langs
            .get("YAML")
            .and_then(Value::as_object)
            .and_then(|y| y.get("inlay_hints"))
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key("enabled"))
        {
            status.yaml_inlay_hints_configured = true;
        }
    }
}

/// Losslessly ensures Zed's global user `settings.json` enables `code_lens`, `lsp_document_colors`,
/// and `Dart`/`YAML` `inlay_hints` (required in Zed 1.33+, where `code_lens` is global-only and
/// defaults to `"off"` and `inlay_hints.enabled` defaults to `false`), while preserving all existing
/// JSONC comments and user preferences.
pub fn sync_global_zed_user_settings(force: bool) -> io::Result<(PathBuf, usize)> {
    let path = default_zed_user_settings_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Could not determine Zed user configuration directory",
        )
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let changed = sync_zed_settings_file(&path, true, force)?;
    Ok((path, changed))
}

/// Losslessly updates a JSON/JSONC settings object file (`include_global_editor_keys` adds
/// `"code_lens": "on"` and `"lsp_document_colors": "inlay"` for global `~/.config/zed/settings.json`).
pub fn sync_zed_settings_file(
    path: &Path,
    include_global_editor_keys: bool,
    force: bool,
) -> io::Result<usize> {
    let raw = if path.is_file() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };

    if raw.trim().is_empty() {
        let mut root = serde_json::Map::new();
        let mut count = 2usize;
        if include_global_editor_keys {
            root.insert("code_lens".to_string(), json!("on"));
            root.insert("lsp_document_colors".to_string(), json!("inlay"));
            count += 2;
        }
        root.insert(
            "languages".to_string(),
            json!({
                "Dart": { "inlay_hints": { "enabled": true } },
                "YAML": { "inlay_hints": { "enabled": true } }
            }),
        );
        let serialized =
            serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_else(|_| "{}".to_string());
        fs::write(path, format!("{serialized}\n"))?;
        return Ok(count);
    }

    let cleaned = strip_jsonc(&raw);
    let parsed: Value = serde_json::from_str(&cleaned).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Refusing to modify `{}` because it is not valid JSON/JSONC ({err}).",
                path.display()
            ),
        )
    })?;
    let Some(mut obj) = parsed.as_object().cloned() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Refusing to modify `{}` because its root is not a JSON object.",
                path.display()
            ),
        ));
    };

    let global_inlay_configured = obj
        .get("inlay_hints")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("enabled"));
    let dart_inlay_configured = global_inlay_configured
        || obj
            .get("languages")
            .and_then(Value::as_object)
            .and_then(|l| l.get("Dart"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("inlay_hints"))
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key("enabled"));
    let yaml_inlay_configured = global_inlay_configured
        || obj
            .get("languages")
            .and_then(Value::as_object)
            .and_then(|l| l.get("YAML"))
            .and_then(Value::as_object)
            .and_then(|y| y.get("inlay_hints"))
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key("enabled"));

    let need_code_lens = include_global_editor_keys && (force || !obj.contains_key("code_lens"));
    let need_doc_colors =
        include_global_editor_keys && (force || !obj.contains_key("lsp_document_colors"));
    let need_dart = force || !dart_inlay_configured;
    let need_yaml = force || !yaml_inlay_configured;

    if !need_code_lens && !need_doc_colors && !need_dart && !need_yaml {
        return Ok(0);
    }

    // Fast path when `force` is false: surgically insert ONLY missing keys into the raw JSONC text
    // so 100% of existing comments, key order, and formatting remain untouched byte-for-byte.
    if !force
        && let Some((updated, count)) = try_surgical_jsonc_settings_insert(
            &raw,
            &obj,
            need_code_lens,
            need_doc_colors,
            need_dart,
            need_yaml,
        )
        && serde_json::from_str::<Value>(&strip_jsonc(&updated))
            .is_ok_and(|v| v.is_object())
    {
        fs::write(path, updated)?;
        return Ok(count);
    }

    // Fallback (used when `--force` overwrites existing keys or for unusual object layouts).
    let mut changed = 0usize;
    if need_code_lens {
        obj.insert("code_lens".to_string(), json!("on"));
        changed += 1;
    }
    if need_doc_colors {
        obj.insert("lsp_document_colors".to_string(), json!("inlay"));
        changed += 1;
    }
    if need_dart || need_yaml {
        let langs = obj
            .entry("languages".to_string())
            .or_insert_with(|| json!({}));
        if !langs.is_object() {
            *langs = json!({});
        }
        let langs_map = langs.as_object_mut().expect("object");
        for (lang_name, needed) in [("Dart", need_dart), ("YAML", need_yaml)] {
            if !needed {
                continue;
            }
            let lang_entry = langs_map
                .entry(lang_name.to_string())
                .or_insert_with(|| json!({}));
            if !lang_entry.is_object() {
                *lang_entry = json!({});
            }
            let ih = lang_entry
                .as_object_mut()
                .expect("object")
                .entry("inlay_hints".to_string())
                .or_insert_with(|| json!({}));
            if !ih.is_object() {
                *ih = json!({});
            }
            ih.as_object_mut()
                .expect("object")
                .insert("enabled".to_string(), json!(true));
            changed += 1;
        }
    }

    let serialized =
        serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_else(|_| "{}".to_string());
    fs::write(path, format!("{serialized}\n"))?;
    Ok(changed)
}

fn try_surgical_jsonc_settings_insert(
    raw: &str,
    obj: &serde_json::Map<String, Value>,
    need_code_lens: bool,
    need_doc_colors: bool,
    need_dart: bool,
    need_yaml: bool,
) -> Option<(String, usize)> {
    let mut text = raw.to_string();
    let mut changed = 0usize;

    // 1. Handle nested `"languages"` insertions first if `"languages"` already exists as an object.
    let has_languages_obj = obj.get("languages").is_some_and(Value::is_object);
    let mut need_root_languages_block = false;

    if need_dart || need_yaml {
        if has_languages_obj {
            for (lang_name, needed) in [("Dart", need_dart), ("YAML", need_yaml)] {
                if !needed {
                    continue;
                }
                let root_open = find_jsonc_root_object_open(&text)?;
                let langs_open = find_jsonc_child_object_open(&text, root_open, "languages")?;
                let lang_val = obj.get("languages").and_then(|l| l.get(lang_name));
                match lang_val {
                    None => {
                        let entry = format!(
                            "    \"{lang_name}\": {{\n      \"inlay_hints\": {{\n        \"enabled\": true\n      }}\n    }}"
                        );
                        text = insert_entries_into_jsonc_object(&text, langs_open, "  ", &[entry])?;
                        changed += 1;
                    }
                    Some(v) if v.is_object() => {
                        let lang_open =
                            find_jsonc_child_object_open(&text, langs_open, lang_name)?;
                        let ih_val = v.get("inlay_hints");
                        match ih_val {
                            None => {
                                let entry =
                                    "      \"inlay_hints\": {\n        \"enabled\": true\n      }"
                                        .to_string();
                                text = insert_entries_into_jsonc_object(
                                    &text,
                                    lang_open,
                                    "    ",
                                    &[entry],
                                )?;
                                changed += 1;
                            }
                            Some(ih) if ih.is_object() => {
                                let ih_open = find_jsonc_child_object_open(
                                    &text,
                                    lang_open,
                                    "inlay_hints",
                                )?;
                                let entry = "        \"enabled\": true".to_string();
                                text = insert_entries_into_jsonc_object(
                                    &text,
                                    ih_open,
                                    "      ",
                                    &[entry],
                                )?;
                                changed += 1;
                            }
                            _ => return None,
                        }
                    }
                    _ => return None,
                }
            }
        } else if !obj.contains_key("languages") {
            need_root_languages_block = true;
        } else {
            return None;
        }
    }

    // 2. Insert any missing top-level keys right before the root closing `}`.
    let mut root_entries: Vec<String> = Vec::new();
    if need_code_lens {
        root_entries.push("  \"code_lens\": \"on\"".to_string());
        changed += 1;
    }
    if need_doc_colors {
        root_entries.push("  \"lsp_document_colors\": \"inlay\"".to_string());
        changed += 1;
    }
    if need_root_languages_block {
        let mut lang_blocks = Vec::new();
        if need_dart {
            lang_blocks.push(
                "    \"Dart\": {\n      \"inlay_hints\": {\n        \"enabled\": true\n      }\n    }",
            );
            changed += 1;
        }
        if need_yaml {
            lang_blocks.push(
                "    \"YAML\": {\n      \"inlay_hints\": {\n        \"enabled\": true\n      }\n    }",
            );
            changed += 1;
        }
        root_entries.push(format!(
            "  \"languages\": {{\n{}\n  }}",
            lang_blocks.join(",\n")
        ));
    }

    if !root_entries.is_empty() {
        let root_open = find_jsonc_root_object_open(&text)?;
        text = insert_entries_into_jsonc_object(&text, root_open, "", &root_entries)?;
    }

    Some((text, changed))
}

fn find_jsonc_root_object_open(raw: &str) -> Option<usize> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
        } else if b == b'{' {
            return Some(i);
        } else {
            return None;
        }
    }
    None
}

fn find_jsonc_object_close_and_last_token(
    raw: &str,
    open_brace_idx: usize,
) -> Option<(usize, Option<(usize, u8)>)> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    if open_brace_idx >= len || bytes[open_brace_idx] != b'{' {
        return None;
    }

    let mut depth = 0usize;
    let mut in_string = false;
    let mut last_depth1_token: Option<(usize, u8)> = None;
    let mut i = open_brace_idx;

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < len {
                let ch = raw[i + 1..].chars().next()?;
                i += 1 + ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_string = false;
                if depth == 1 {
                    last_depth1_token = Some((i, b'"'));
                }
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            if depth == 1 {
                return Some((i, last_depth1_token));
            }
            depth = depth.saturating_sub(1);
            if depth == 1 {
                last_depth1_token = Some((i, b'}'));
            }
            i += 1;
            continue;
        }

        if depth == 1 {
            last_depth1_token = Some((i, b));
        }
        let ch = raw[i..].chars().next()?;
        i += ch.len_utf8();
    }

    None
}

fn find_jsonc_child_object_open(
    raw: &str,
    parent_open_idx: usize,
    target_key: &str,
) -> Option<usize> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    if parent_open_idx >= len || bytes[parent_open_idx] != b'{' {
        return None;
    }

    let skip_ws_and_comments = |mut idx: usize| -> usize {
        while idx < len {
            let b = bytes[idx];
            if b.is_ascii_whitespace() {
                idx += 1;
            } else if b == b'/' && idx + 1 < len && bytes[idx + 1] == b'/' {
                idx += 2;
                while idx < len && bytes[idx] != b'\n' {
                    idx += 1;
                }
            } else if b == b'/' && idx + 1 < len && bytes[idx + 1] == b'*' {
                idx += 2;
                while idx + 1 < len && !(bytes[idx] == b'*' && bytes[idx + 1] == b'/') {
                    idx += 1;
                }
                idx = (idx + 2).min(len);
            } else {
                break;
            }
        }
        idx
    };

    let mut depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut i = parent_open_idx;

    while i < len {
        i = skip_ws_and_comments(i);
        if i >= len {
            break;
        }
        let b = bytes[i];
        if b == b'"' {
            let str_start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    let ch = raw[i + 1..].chars().next()?;
                    i += 1 + ch.len_utf8();
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    let ch = raw[i..].chars().next()?;
                    i += ch.len_utf8();
                }
            }
            let str_end = i;
            if depth == 1 && bracket_depth == 0 {
                let after_key = skip_ws_and_comments(str_end);
                if after_key < len && bytes[after_key] == b':' {
                    let val_start = skip_ws_and_comments(after_key + 1);
                    if let Ok(parsed_key) = serde_json::from_str::<String>(&raw[str_start..str_end])
                        && parsed_key == target_key
                    {
                        return (val_start < len && bytes[val_start] == b'{').then_some(val_start);
                    }
                }
            }
            continue;
        }
        match b {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                if depth == 1 {
                    return None;
                }
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            _ => {
                let ch = raw[i..].chars().next()?;
                i += ch.len_utf8();
            }
        }
    }

    None
}

fn insert_entries_into_jsonc_object(
    raw: &str,
    open_brace_idx: usize,
    close_indent: &str,
    formatted_entries: &[String],
) -> Option<String> {
    if formatted_entries.is_empty() {
        return Some(raw.to_string());
    }
    let (close_idx, last_tok) = find_jsonc_object_close_and_last_token(raw, open_brace_idx)?;
    let entries_joined = formatted_entries.join(",\n");

    match last_tok {
        None => {
            let inside = raw[open_brace_idx + 1..close_idx].trim_end_matches([' ', '\t']);
            let leading_nl = if inside.ends_with('\n') { "" } else { "\n" };
            Some(format!(
                "{}{}{}{}\n{}{}",
                &raw[..=open_brace_idx],
                inside,
                leading_nl,
                entries_joined,
                close_indent,
                &raw[close_idx..]
            ))
        }
        Some((tok_idx, tok_byte)) => {
            let before_close = raw[tok_idx + 1..close_idx].trim_end_matches([' ', '\t']);
            let leading_nl = if before_close.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            Some(format!(
                "{}{}{}{}{}\n{}{}",
                &raw[..=tok_idx],
                if tok_byte == b',' { "" } else { "," },
                before_close,
                leading_nl,
                entries_joined,
                close_indent,
                &raw[close_idx..]
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_jsonc_comments_and_trailing_commas_preserving_strings() {
        let raw = r#"
        // top comment
        [
          {
            "label": "Custom // keep http://url",
            /* block comment */
            "adapter": "Flutter",
          },
        ]
        "#;
        let cleaned = strip_jsonc(raw);
        let parsed: Vec<Value> = serde_json::from_str(&cleaned).expect("valid json");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["label"], "Custom // keep http://url");
    }

    #[test]
    fn refuses_to_overwrite_invalid_json_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("debug.json");
        let broken = "[ { \"label\": \"Broken\" ";
        fs::write(&path, broken).expect("write broken");

        let res = merge_json_array_file(&path, &[json!({"label": "New"})], false);
        assert!(res.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn does_not_hardcode_device_id_and_deduplicates_main_dev_with_flavor_dev() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("lib")).expect("mkdir lib");
        fs::create_dir_all(dir.path().join("android/app")).expect("mkdir android");
        fs::write(
            dir.path().join("pubspec.yaml"),
            "name: demo\nflutter:\n  uses-material-design: true\n",
        )
        .expect("pubspec");
        fs::write(dir.path().join("lib/main.dart"), "void main() {}").expect("main");
        fs::write(dir.path().join("lib/main_dev.dart"), "void main() {}").expect("main_dev");
        fs::write(dir.path().join("lib/main_storybook.dart"), "void main() {}").expect("sb");
        fs::write(
            dir.path().join("android/app/build.gradle.kts"),
            r#"android { productFlavors { create("dev") {} create("prod") {} } }"#,
        )
        .expect("gradle");

        let project = inspect_project_dir(dir.path()).expect("project");
        let presets = build_debug_presets(&project);
        // No preset should hardcode deviceId
        assert!(presets.iter().all(|p| p.get("deviceId").is_none()));

        // All labels must be unique
        let labels: Vec<&str> = presets
            .iter()
            .filter_map(|p| p.get("label").and_then(Value::as_str))
            .collect();
        let unique: HashSet<&str> = labels.iter().copied().collect();
        assert_eq!(labels.len(), unique.len());

        // `dev` flavor should be smartly paired with `lib/main_dev.dart`
        let dev_preset = presets
            .iter()
            .find(|p| p["label"] == "Flutter: Debug (flavor: dev)")
            .expect("dev preset");
        assert_eq!(dev_preset["program"], "lib/main_dev.dart");
        assert_eq!(dev_preset["flavor"], "dev");

        // Unpaired `main_storybook.dart` should have its own label
        assert!(presets
            .iter()
            .any(|p| p["label"] == "Flutter: Debug (main_storybook)"));
    }

    #[test]
    fn losslessly_merges_jsonc_debug_and_tasks_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("lib")).expect("mkdir lib");
        fs::write(dir.path().join("lib/main.dart"), "void main() {}").expect("main");
        fs::write(
            dir.path().join("pubspec.yaml"),
            "name: app\nflutter:\n  uses-material-design: true\n",
        )
        .expect("pubspec");
        let project = inspect_project_dir(dir.path()).expect("project");

        let zed_dir = dir.path().join(".zed");
        fs::create_dir_all(&zed_dir).expect("mkdir .zed");
        fs::write(
            zed_dir.join("debug.json"),
            r#"[
              // user custom preset
              {
                "label": "My Custom Entry",
                "adapter": "Flutter",
                "request": "launch",
              },
            ]"#,
        )
        .expect("write custom jsonc");

        let (debug_path, added) = sync_zed_debug_json(&project, false).expect("sync debug");
        assert!(added >= 5);
        let parsed: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&debug_path).unwrap()).unwrap();
        assert!(parsed.iter().any(|v| v["label"] == "My Custom Entry"));
        assert!(parsed
            .iter()
            .any(|v| v["label"] == "Flutter: Current Test (Breakpoints)" && v["isTest"] == true));

        let tasks = build_tasks_presets(&project);
        assert!(tasks.iter().any(|t| t["label"] == "Flutter: Pub Get"));
        assert!(tasks.iter().any(|t| t["label"] == "Flutter: Pub Upgrade"));
        assert!(tasks.iter().any(|t| t["label"] == "Flutter: Pub Outdated"));

        let dart_dir = tempfile::tempdir().expect("dart tempdir");
        fs::create_dir_all(dart_dir.path().join("bin")).unwrap();
        fs::write(dart_dir.path().join("bin/my_cli.dart"), "void main() {}").unwrap();
        fs::write(
            dart_dir.path().join("pubspec.yaml"),
            "name: my_cli\nenvironment:\n  sdk: ^3.7.0\n",
        )
        .unwrap();
        let dart_project = inspect_project_dir(dart_dir.path()).expect("dart project");
        let dart_presets = build_debug_presets(&dart_project);
        let dart_debug = dart_presets
            .iter()
            .find(|p| p["label"] == "Dart: Debug")
            .expect("dart debug");
        assert_eq!(dart_debug["program"], "bin/my_cli.dart");

        let dart_tasks = build_tasks_presets(&dart_project);
        assert!(dart_tasks.iter().any(|t| t["label"] == "Dart: Run"));
        assert!(dart_tasks.iter().any(|t| t["label"] == "Dart: Pub Upgrade"));
        assert!(dart_tasks.iter().any(|t| t["label"] == "Dart: Pub Outdated"));
    }

    #[test]
    fn plugin_root_init_zed_targets_example_with_explicit_cwd_flavors_and_project_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugin = dir.path().join("my_plugin");
        let example = plugin.join("example");
        fs::create_dir_all(plugin.join("ios")).unwrap();
        fs::create_dir_all(plugin.join("android")).unwrap();
        fs::create_dir_all(example.join("lib")).unwrap();
        fs::create_dir_all(example.join("macos")).unwrap();
        fs::create_dir_all(example.join("android/app")).unwrap();
        fs::write(
            plugin.join("pubspec.yaml"),
            "name: my_plugin\nflutter:\n  plugin:\n    platforms:\n      ios:\n        pluginClass: MyPlugin\n",
        )
        .unwrap();
        fs::write(
            example.join("pubspec.yaml"),
            "name: my_plugin_example\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(example.join("lib/main.dart"), "void main() {}").unwrap();
        fs::write(
            example.join("android/app/build.gradle.kts"),
            r#"android { productFlavors { create("staging") {} } }"#,
        )
        .unwrap();

        let (debug_path, _) = sync_zed_debug_json_for_root(&plugin, false).expect("debug");
        let (tasks_path, _) = sync_zed_tasks_json_for_root(&plugin, false).expect("tasks");

        let debug_presets: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&debug_path).unwrap()).unwrap();
        let debug = debug_presets
            .iter()
            .find(|p| p["label"] == "Flutter: Debug")
            .expect("debug preset");
        assert_eq!(debug["cwd"], "example");
        assert_eq!(debug["program"], "lib/main.dart");

        let flavor = debug_presets
            .iter()
            .find(|p| p["label"] == "Flutter: Debug (flavor: staging)")
            .expect("staging flavor from example");
        assert_eq!(flavor["cwd"], "example");

        // Plugin's own test preset stays at plugin root (no `cwd: "example"`)
        let all_tests = debug_presets
            .iter()
            .find(|p| p["label"] == "Flutter: All Tests (Breakpoints)")
            .expect("all tests");
        assert!(all_tests.get("cwd").is_none());

        let tasks: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&tasks_path).unwrap()).unwrap();
        let run_task = tasks
            .iter()
            .find(|t| t["label"] == "Flutter: Run (Debug)")
            .expect("run task");
        assert_eq!(
            run_task["args"],
            json!(["ctl", "run", "--mode", "debug", "--project", "example"])
        );
        let select_task = tasks
            .iter()
            .find(|t| t["label"] == "Flutter: Select Device")
            .expect("select device task");
        assert_eq!(
            select_task["args"],
            json!(["ctl", "select-device", "--project", "example"])
        );
    }

    #[test]
    fn monorepo_without_root_pubspec_generates_per_app_presets_and_library_never_fabricates_main() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("monorepo");
        let mobile = repo.join("apps/mobile");
        let cli = repo.join("packages/cli");
        fs::create_dir_all(mobile.join("lib")).unwrap();
        fs::create_dir_all(mobile.join("macos")).unwrap();
        fs::create_dir_all(cli.join("bin")).unwrap();
        fs::write(
            mobile.join("pubspec.yaml"),
            "name: mobile\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(mobile.join("lib/main.dart"), "void main() {}").unwrap();
        fs::write(
            cli.join("pubspec.yaml"),
            "name: cli\nenvironment:\n  sdk: ^3.7.0\n",
        )
        .unwrap();
        fs::write(cli.join("bin/cli.dart"), "void main() {}").unwrap();

        run_init_zed(&["--project".into(), repo.to_string_lossy().into_owned()])
            .expect("init-zed in monorepo root succeeds");

        let debug_presets: Vec<Value> = serde_json::from_str(
            &fs::read_to_string(repo.join(".zed/debug.json")).unwrap(),
        )
        .unwrap();
        let mobile_debug = debug_presets
            .iter()
            .find(|p| p["label"] == "Flutter: Debug (apps/mobile)")
            .expect("mobile debug");
        assert_eq!(mobile_debug["cwd"], "apps/mobile");
        assert_eq!(mobile_debug["program"], "lib/main.dart");

        let cli_debug = debug_presets
            .iter()
            .find(|p| p["label"] == "Dart: Debug (packages/cli)")
            .expect("cli debug");
        assert_eq!(cli_debug["cwd"], "packages/cli");
        assert_eq!(cli_debug["program"], "bin/cli.dart");

        // Pure library without example/ or bin/ must NOT fabricate lib/main.dart or bin/main.dart
        let lib_dir = dir.path().join("pure_lib");
        fs::create_dir_all(lib_dir.join("lib")).unwrap();
        fs::write(
            lib_dir.join("pubspec.yaml"),
            "name: pure_lib\nenvironment:\n  sdk: ^3.7.0\n",
        )
        .unwrap();
        let lib_presets = build_debug_presets_for_root(&lib_dir);
        assert!(lib_presets.iter().all(|p| p["program"] != "lib/main.dart"));
        assert!(lib_presets.iter().all(|p| p["program"] != "bin/main.dart"));
    }

    #[test]
    fn flutter_package_with_uses_material_design_generates_only_example_run_presets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pkg = dir.path().join("design_kit");
        let example = pkg.join("example");
        fs::create_dir_all(pkg.join("lib")).unwrap();
        fs::create_dir_all(example.join("lib")).unwrap();
        fs::create_dir_all(example.join("macos")).unwrap();
        fs::write(
            pkg.join("pubspec.yaml"),
            "name: design_kit\ndependencies:\n  flutter:\n    sdk: flutter\nflutter:\n  uses-material-design: true\n",
        )
        .unwrap();
        fs::write(
            example.join("pubspec.yaml"),
            "name: design_kit_example\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(example.join("lib/main.dart"), "void main() {}").unwrap();

        let presets = build_debug_presets_for_root(&pkg);
        let debug = presets
            .iter()
            .find(|p| p["label"] == "Flutter: Debug")
            .expect("single Flutter: Debug preset targeting example");
        assert_eq!(debug["cwd"], "example");
        assert_eq!(debug["program"], "lib/main.dart");
        assert!(
            presets
                .iter()
                .all(|p| p["label"] != "Flutter: Debug (.)"),
            "Must not treat package root as a second runnable app"
        );
    }

    #[test]
    fn single_app_monorepo_without_root_pubspec_scopes_all_tests_and_package_tasks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path().join("single_app_mono");
        let mobile = repo.join("apps/mobile");
        fs::create_dir_all(mobile.join("lib")).unwrap();
        fs::create_dir_all(mobile.join("macos")).unwrap();
        fs::write(
            mobile.join("pubspec.yaml"),
            "name: mobile\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(mobile.join("lib/main.dart"), "void main() {}").unwrap();

        let debug_presets = build_debug_presets_for_root(&repo);
        let all_tests = debug_presets
            .iter()
            .find(|p| p["label"] == "Flutter: All Tests (Breakpoints)")
            .expect("all tests");
        assert_eq!(all_tests["cwd"], "apps/mobile");

        let tasks = build_tasks_presets_for_root(&repo);
        let pub_get = tasks
            .iter()
            .find(|t| t["label"] == "Flutter: Pub Get")
            .expect("pub get");
        assert_eq!(
            pub_get["args"],
            json!(["ctl", "pub-get", "--project", "apps/mobile"])
        );
        let clean = tasks
            .iter()
            .find(|t| t["label"] == "Flutter: Clean")
            .expect("clean");
        assert_eq!(
            clean["args"],
            json!(["ctl", "clean", "--project", "apps/mobile"])
        );
    }

    #[test]
    fn losslessly_inserts_zed_1_33_settings_into_jsonc_preserving_all_comments_and_user_choices() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings_path = dir.path().join("settings.json");

        // 1. User settings.json with header comments, inline comments, and trailing commas
        let initial = r#"// Zed settings
// Custom user comments must stay intact!
{
  "project_panel": {
    "dock": "left"
  },
  "disable_ai": true,
  "theme": {
    "mode": "system",
    "light": "One Light",
    "dark": "One Dark",
  },
  // Trailing comment right before root closing brace
}
"#;
        fs::write(&settings_path, initial).expect("write initial");

        let status_before = check_zed_editor_assist_status(Some(&settings_path), &[]);
        assert!(!status_before.code_lens_configured);
        assert!(!status_before.dart_inlay_hints_configured);
        assert!(!status_before.yaml_inlay_hints_configured);

        let changed = sync_zed_settings_file(&settings_path, true, false).expect("sync global");
        assert_eq!(changed, 4);

        let updated = fs::read_to_string(&settings_path).expect("read updated");
        assert!(updated.contains("// Custom user comments must stay intact!"));
        assert!(updated.contains("// Trailing comment right before root closing brace"));

        let parsed: Value = serde_json::from_str(&strip_jsonc(&updated)).expect("valid jsonc");
        assert_eq!(parsed["code_lens"], "on");
        assert_eq!(parsed["lsp_document_colors"], "inlay");
        assert_eq!(parsed["languages"]["Dart"]["inlay_hints"]["enabled"], true);
        assert_eq!(parsed["languages"]["YAML"]["inlay_hints"]["enabled"], true);
        assert_eq!(parsed["disable_ai"], true);

        // Idempotent second run changes 0 keys
        assert_eq!(
            sync_zed_settings_file(&settings_path, true, false).expect("idempotent"),
            0
        );

        // 2. Existing `"languages"` object with comments & explicit user `"code_lens": "off"` is respected
        let custom_langs = r#"{
  "code_lens": "off",
  "languages": {
    // Keep Rust custom config
    "Rust": {
      "tab_size": 4
    },
    "Dart": {
      "tab_size": 2
    }
  }
}
"#;
        fs::write(&settings_path, custom_langs).expect("write custom langs");
        let changed_nested =
            sync_zed_settings_file(&settings_path, true, false).expect("sync nested");
        // Only lsp_document_colors + Dart.inlay_hints + YAML.inlay_hints added; code_lens: "off" respected!
        assert_eq!(changed_nested, 3);
        let nested_raw = fs::read_to_string(&settings_path).expect("read nested");
        assert!(nested_raw.contains("// Keep Rust custom config"));
        let nested_parsed: Value =
            serde_json::from_str(&strip_jsonc(&nested_raw)).expect("valid nested jsonc");
        assert_eq!(nested_parsed["code_lens"], "off");
        assert_eq!(nested_parsed["languages"]["Dart"]["tab_size"], 2);
        assert_eq!(
            nested_parsed["languages"]["Dart"]["inlay_hints"]["enabled"],
            true
        );
        assert_eq!(
            nested_parsed["languages"]["YAML"]["inlay_hints"]["enabled"],
            true
        );
    }
}
