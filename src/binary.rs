use std::fs;
use std::path::Path;

use zed_extension_api::{
    self as zed, LanguageServerId, Result, process::Command as ProcessCommand,
    settings::LspSettings,
};

pub const SERVER_ID: &str = "flutter-debugger";
pub const BINARY_NAME: &str = "flutter-debugger-server";
pub const GITHUB_REPO: &str = "Matkurban/flutter-debugger";
pub const REQUIRED_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
pub struct BinaryResolver {
    cached_downloaded_binary_path: Option<String>,
}

enum BinaryProbe {
    Compatible,
    Outdated(String),
    CapabilityDenied,
    Unavailable,
}

impl BinaryResolver {
    pub fn resolve_for_lsp(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        if let Ok(settings) = LspSettings::for_worktree(SERVER_ID, worktree)
            && let Some(binary) = settings.binary
            && let Some(path) = binary.path
            && !path.trim().is_empty()
        {
            return Ok(path);
        }

        self.resolve_common(Some(language_server_id), worktree)
    }

    pub fn resolve_for_dap(
        &mut self,
        user_provided_path: Option<String>,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        if let Some(path) = user_provided_path
            && !path.trim().is_empty()
        {
            return Ok(path);
        }

        if let Ok(settings) = LspSettings::for_worktree(SERVER_ID, worktree)
            && let Some(binary) = settings.binary
            && let Some(path) = binary.path
            && !path.trim().is_empty()
        {
            return Ok(path);
        }

        self.resolve_common(None, worktree)
    }

    fn resolve_common(
        &mut self,
        language_server_id: Option<&LanguageServerId>,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        let (platform, arch) = zed::current_platform();
        let required_ver = parse_semver_triplet(REQUIRED_SERVER_VERSION).unwrap_or((0, 3, 0));
        let candidates = collect_local_binary_candidates(worktree, platform);

        let mut skipped_outdated: Vec<(String, String)> = Vec::new();
        let mut capability_denied = false;

        for candidate in &candidates {
            match probe_binary_version(candidate, required_ver) {
                BinaryProbe::Compatible => return Ok(candidate.clone()),
                BinaryProbe::Outdated(found_ver) => {
                    skipped_outdated.push((candidate.clone(), found_ver));
                }
                BinaryProbe::CapabilityDenied => {
                    capability_denied = true;
                    break;
                }
                BinaryProbe::Unavailable => {}
            }
        }

        // Graceful fallback if the user's Zed settings restrict `process:exec` capabilities
        // or before a dev extension rebuild refreshes its manifest in `index.json`.
        if capability_denied && let Some(path) = worktree.which(BINARY_NAME) {
            return Ok(path);
        }

        if let Some(path) = &self.cached_downloaded_binary_path
            && Path::new(path).is_file()
        {
            return Ok(path.clone());
        }

        if let Some(id) = language_server_id {
            zed::set_language_server_installation_status(
                id,
                &zed::LanguageServerInstallationStatus::CheckingForUpdate,
            );
        }

        let release = zed::latest_github_release(
            GITHUB_REPO,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )
        .map_err(|err| {
            let outdated_note = if skipped_outdated.is_empty() {
                String::new()
            } else {
                let items: Vec<String> = skipped_outdated
                    .iter()
                    .map(|(p, v)| format!("{p} (v{v})"))
                    .collect();
                format!(
                    " Skipped outdated local binary (< v{REQUIRED_SERVER_VERSION}): {}. Run `./scripts/install-local.sh` to update.",
                    items.join(", ")
                )
            };
            let msg = format!(
                "No downloadable release found in {GITHUB_REPO} ({err}).{outdated_note} \
                 Install `{BINARY_NAME}` >= v{REQUIRED_SERVER_VERSION} or configure `lsp.flutter-debugger.binary.path` in settings.json."
            );
            if let Some(id) = language_server_id {
                zed::set_language_server_installation_status(
                    id,
                    &zed::LanguageServerInstallationStatus::Failed(msg.clone()),
                );
            }
            msg
        })?;

        let (asset_name, file_type, exe_name) = asset_spec(platform, arch)?;

        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| {
                format!(
                    "No release asset named `{asset_name}` found in {GITHUB_REPO} release `{}`",
                    release.version
                )
            })?;

        let version_dir = format!("{BINARY_NAME}-{}", release.version);
        let binary_path = format!("{version_dir}/{exe_name}");

        if !Path::new(&binary_path).is_file() {
            if let Some(id) = language_server_id {
                zed::set_language_server_installation_status(
                    id,
                    &zed::LanguageServerInstallationStatus::Downloading,
                );
            }

            zed::download_file(&asset.download_url, &version_dir, file_type)
                .map_err(|err| format!("Failed to download `{asset_name}`: {err}"))?;

            zed::make_file_executable(&binary_path)?;

            cleanup_old_versions(&version_dir);
        }

        if let Some(id) = language_server_id {
            zed::set_language_server_installation_status(
                id,
                &zed::LanguageServerInstallationStatus::None,
            );
        }

        self.cached_downloaded_binary_path = Some(binary_path.clone());
        Ok(binary_path)
    }
}

fn collect_local_binary_candidates(worktree: &zed::Worktree, platform: zed::Os) -> Vec<String> {
    let (exe_name, sep) = match platform {
        zed::Os::Windows => ("flutter-debugger-server.exe", '\\'),
        zed::Os::Mac | zed::Os::Linux => (BINARY_NAME, '/'),
    };

    let env = worktree.shell_env();
    let home = env
        .iter()
        .find(|(k, _)| k == "HOME" || (platform == zed::Os::Windows && k.eq_ignore_ascii_case("USERPROFILE")))
        .map(|(_, v)| v.trim_end_matches(['/', '\\']).to_string());

    let mut candidates = Vec::new();
    let mut push_unique = |path: String| {
        if !path.is_empty() && !candidates.contains(&path) {
            candidates.push(path);
        }
    };

    // Prefer `~/.local/bin` (written by `scripts/install-local.sh`) before arbitrary `$PATH`
    // entries so macOS GUI launches and stale `~/.cargo/bin` binaries never shadow the latest build.
    if let Some(ref home_dir) = home {
        push_unique(format!("{home_dir}{sep}.local{sep}bin{sep}{exe_name}"));
    }
    if let Some(which_path) = worktree.which(BINARY_NAME) {
        push_unique(which_path);
    }
    if let Some(ref home_dir) = home {
        push_unique(format!("{home_dir}{sep}.cargo{sep}bin{sep}{exe_name}"));
    }

    candidates
}

fn probe_binary_version(candidate: &str, required: (u64, u64, u64)) -> BinaryProbe {
    let mut cmd = ProcessCommand::new(candidate).arg("--version");
    match cmd.output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = format!("{stdout}\n{stderr}");
            if let Some(found) = extract_server_semver(&combined) {
                if found >= required {
                    BinaryProbe::Compatible
                } else {
                    BinaryProbe::Outdated(format!("{}.{}.{}", found.0, found.1, found.2))
                }
            } else if output.status == Some(0) {
                BinaryProbe::Compatible
            } else {
                BinaryProbe::Unavailable
            }
        }
        Err(err) => {
            if err.contains("capability") {
                BinaryProbe::CapabilityDenied
            } else {
                BinaryProbe::Unavailable
            }
        }
    }
}

fn extract_server_semver(output: &str) -> Option<(u64, u64, u64)> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(BINARY_NAME) {
            for token in rest.split_whitespace() {
                if let Some(ver) = parse_semver_triplet(token) {
                    return Some(ver);
                }
            }
        }
    }
    output.split_whitespace().find_map(parse_semver_triplet)
}

fn parse_semver_triplet(raw: &str) -> Option<(u64, u64, u64)> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    let core = cleaned.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn asset_spec(
    platform: zed::Os,
    arch: zed::Architecture,
) -> Result<(String, zed::DownloadedFileType, &'static str)> {
    let os_str = match platform {
        zed::Os::Mac => "macos",
        zed::Os::Linux => "linux",
        zed::Os::Windows => "windows",
    };

    let arch_str = match arch {
        zed::Architecture::Aarch64 => "aarch64",
        zed::Architecture::X8664 => "x86_64",
        zed::Architecture::X86 => {
            return Err("32-bit x86 architecture is not supported".to_string());
        }
    };

    let (ext, file_type, exe_name) = match platform {
        zed::Os::Windows => (
            "zip",
            zed::DownloadedFileType::Zip,
            "flutter-debugger-server.exe",
        ),
        zed::Os::Mac | zed::Os::Linux => ("tar.gz", zed::DownloadedFileType::GzipTar, BINARY_NAME),
    };

    Ok((
        format!("{BINARY_NAME}-{os_str}-{arch_str}.{ext}"),
        file_type,
        exe_name,
    ))
}

fn cleanup_old_versions(current_version_dir: &str) {
    let Ok(entries) = fs::read_dir(".") else {
        return;
    };

    let prefix = format!("{BINARY_NAME}-");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(&prefix) && name_str != current_version_dir {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_compares_server_semver_outputs() {
        assert_eq!(
            extract_server_semver("flutter-debugger-server 0.3.0\n"),
            Some((0, 3, 0))
        );
        assert_eq!(
            extract_server_semver(
                "flutter-debugger-server 0.0.1\nUsage: flutter-debugger-server <lsp|dap|--version>"
            ),
            Some((0, 0, 1))
        );
        assert_eq!(parse_semver_triplet("v0.3.1-beta.1"), Some((0, 3, 1)));
        assert!(extract_server_semver("flutter-debugger-server 0.0.1").unwrap() < (0, 3, 0));
        assert!(extract_server_semver("flutter-debugger-server 0.3.0").unwrap() >= (0, 3, 0));
    }
}
