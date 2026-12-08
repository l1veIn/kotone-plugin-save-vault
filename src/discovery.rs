//! 存档路径探测：内置纯 Rust Windows 存档扫描器 + 可选隔离 Ludusavi (MIT) 子进程集成。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::model::{slugify_game_id, DiscoverCandidate, GameBinding};

const LUDUSAVI_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const IGNORED_DIRS: &[&str] = &[
    "microsoft",
    "google",
    "mozilla",
    "adobe",
    "nvidia",
    "amd",
    "intel",
    "temp",
    "cache",
    "crashdumps",
    "kotone",
    "packages",
    "programs",
    "npm",
    "npm-cache",
    "pip",
    "cargo",
    "rustup",
    "roaming",
    "local",
    "locallow",
    "desktop",
    "downloads",
    "onedrive",
    "discord",
    "steam",
    "valve",
    "electron",
    "vscode",
    "code",
    "jetbrains",
    "python",
    "node",
    "uv",
    "squirreltemp",
    "d3dscache",
    "iconcache",
];

const SAVE_EXT_HINTS: &[&str] = &[
    "sav", "save", "sl2", "dat", "bin", "json", "xml", "db", "sqlite", "bak", "slot", "rpgsave",
    "vdf", "ini", "cfg", "profile",
];

/// 查找可选的 `ludusavi.exe` 可执行路径（配置路径 -> `<exe_dir>/bin/ludusavi.exe` -> `PATH`）。
pub fn find_ludusavi_exe(configured_path: &str) -> Option<PathBuf> {
    let trimmed = configured_path.trim();
    if !trimmed.is_empty() {
        let p = PathBuf::from(trimmed);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join("bin").join("ludusavi.exe");
            if bundled.is_file() {
                return Some(bundled);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("ludusavi.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 以隔离只读子进程执行 `ludusavi` 并解析 JSON 候选存档。
pub async fn run_ludusavi_discover(exe: &Path, query: Option<&str>) -> Vec<DiscoverCandidate> {
    let mut cmd = tokio::process::Command::new(exe);
    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.args(["find", "--api", q]);
    } else {
        cmd.args(["backup", "--preview", "--api"]);
    }
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(Ok(output)) = tokio::time::timeout(LUDUSAVI_TIMEOUT, cmd.output()).await else {
        return Vec::new();
    };
    if !output.status.success() && output.stdout.is_empty() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_ludusavi_json(&stdout, query)
}

/// 解析 Ludusavi `--api` JSON 输出（支持 `backup --preview --api` 与 `find --api` 两种格式）。
pub fn parse_ludusavi_json(json_str: &str, query: Option<&str>) -> Vec<DiscoverCandidate> {
    let Ok(val) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };
    let Some(games) = val.get("games").and_then(Value::as_object) else {
        return Vec::new();
    };

    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut out = Vec::new();
    for (game_name, entry) in games {
        let mut dir_stats: HashMap<String, (usize, u64)> = HashMap::new();

        if let Some(files) = entry.get("files").and_then(Value::as_object) {
            for (file_path, meta) in files {
                let bytes = meta.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let p = Path::new(file_path);
                let dir = p
                    .parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file_path.clone());
                let stat = dir_stats.entry(dir).or_insert((0, 0));
                stat.0 += 1;
                stat.1 = stat.1.saturating_add(bytes);
            }
        }

        // 若 `files` 为空，尝试读取 `roots` 或 `save` 字段
        if dir_stats.is_empty() {
            if let Some(roots) = entry.get("roots").and_then(Value::as_array) {
                for r in roots {
                    if let Some(path_str) = r.get("path").and_then(Value::as_str) {
                        dir_stats.entry(path_str.to_string()).or_insert((0, 0));
                    } else if let Some(path_str) = r.as_str() {
                        dir_stats.entry(path_str.to_string()).or_insert((0, 0));
                    }
                }
            }
        }

        if let Some((best_dir, (file_count, total_bytes))) = compute_common_root_or_best(&dir_stats)
        {
            if let Some(ref q) = q_lower {
                let name_hit = game_name.to_ascii_lowercase().contains(q);
                let path_hit = best_dir.to_ascii_lowercase().contains(q);
                if !name_hit && !path_hit {
                    continue;
                }
            }
            out.push(DiscoverCandidate {
                game_id: slugify_game_id(game_name),
                name: game_name.clone(),
                save_path: best_dir,
                source: "ludusavi".to_string(),
                file_count,
                total_bytes,
                already_bound: false,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn compute_common_root_or_best(
    dir_stats: &HashMap<String, (usize, u64)>,
) -> Option<(String, (usize, u64))> {
    if dir_stats.is_empty() {
        return None;
    }
    if dir_stats.len() == 1 {
        let (k, v) = dir_stats.iter().next()?;
        return Some((k.clone(), *v));
    }
    let total_files: usize = dir_stats.values().map(|v| v.0).sum();
    let total_bytes: u64 = dir_stats.values().map(|v| v.1).sum();

    let paths: Vec<PathBuf> = dir_stats.keys().map(PathBuf::from).collect();
    let mut common: Vec<_> = paths[0].components().collect();
    for p in &paths[1..] {
        let comps: Vec<_> = p.components().collect();
        let len = common
            .iter()
            .zip(comps.iter())
            .take_while(|(a, b)| a == b)
            .count();
        common.truncate(len);
    }
    if common.len() >= 3 {
        let mut root = PathBuf::new();
        for c in common {
            root.push(c.as_os_str());
        }
        return Some((
            root.to_string_lossy().into_owned(),
            (total_files, total_bytes),
        ));
    }

    dir_stats
        .iter()
        .max_by_key(|(_, (fc, tb))| (*tb, *fc))
        .map(|(k, v)| (k.clone(), *v))
}

/// 纯 Rust 本地 Windows 存档目录扫描器（无任何外部工具依赖）。
pub fn scan_windows_save_dirs(query: Option<&str>) -> Vec<DiscoverCandidate> {
    let mut roots: Vec<(PathBuf, bool)> = Vec::new();

    if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        roots.push((profile.join("Saved Games"), true));
        roots.push((profile.join("Documents").join("My Games"), true));
        roots.push((profile.join("AppData").join("LocalLow"), false));
    }
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        roots.push((appdata, false));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        roots.push((local, false));
    }

    scan_candidate_roots(&roots, query, 50)
}

/// 在给定的一组根目录下扫描候选游戏存档目录（供本地扫描与单元测试共用）。
pub fn scan_candidate_roots(
    roots: &[(PathBuf, bool)],
    query: Option<&str>,
    max_results: usize,
) -> Vec<DiscoverCandidate> {
    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut seen_paths = HashSet::new();
    let mut results = Vec::new();
    let mut visited_entries = 0usize;
    const MAX_VISITED: usize = 2000;

    for (root, dedicated_save_root) in roots {
        if !root.is_dir() || results.len() >= max_results || visited_entries >= MAX_VISITED {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            visited_entries += 1;
            if visited_entries > MAX_VISITED || results.len() >= max_results {
                break;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let folder_name = entry.file_name().to_string_lossy().into_owned();
            if should_ignore_dir(&folder_name) {
                continue;
            }

            let (file_count, total_bytes, has_save_hint) = inspect_dir_shallow(&path, 2);
            if file_count == 0 {
                continue;
            }
            if !dedicated_save_root && !has_save_hint {
                continue;
            }

            let path_str = path.to_string_lossy().into_owned();
            let norm_key = path_str.to_ascii_lowercase();
            if !seen_paths.insert(norm_key) {
                continue;
            }

            if let Some(ref q) = q_lower {
                if !folder_name.to_ascii_lowercase().contains(q)
                    && !path_str.to_ascii_lowercase().contains(q)
                {
                    continue;
                }
            }

            results.push(DiscoverCandidate {
                game_id: slugify_game_id(&folder_name),
                name: folder_name,
                save_path: path_str,
                source: "scanner".to_string(),
                file_count,
                total_bytes,
                already_bound: false,
            });
        }
    }

    results.sort_by(|a, b| a.name.cmp(&b.name));
    results
}

fn should_ignore_dir(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.starts_with('.') || lower.starts_with('{') {
        return true;
    }
    IGNORED_DIRS.iter().any(|ignored| lower == *ignored)
}

fn inspect_dir_shallow(dir: &Path, max_depth: usize) -> (usize, u64, bool) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut hint = false;
    inspect_recursive(dir, 0, max_depth, &mut files, &mut bytes, &mut hint);
    (files, bytes, hint)
}

fn inspect_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    files: &mut usize,
    bytes: &mut u64,
    hint: &mut bool,
) {
    if depth > max_depth || *files >= 256 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.contains("save") || name.contains("slot") || name.contains("profile") {
                *hint = true;
            }
            inspect_recursive(&p, depth + 1, max_depth, files, bytes, hint);
        } else if meta.is_file() {
            *files += 1;
            *bytes = bytes.saturating_add(meta.len());
            if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                let ext_lower = ext.to_ascii_lowercase();
                if SAVE_EXT_HINTS.contains(&ext_lower.as_str()) {
                    *hint = true;
                }
            }
            let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if fname.contains("save") || fname.contains("slot") || fname.contains("profile") {
                *hint = true;
            }
        }
    }
}

/// 合并 Ludusavi 与内置本地扫描候选结果，去重并标注是否已绑定。
pub async fn discover_candidates(
    enable_ludusavi: bool,
    ludusavi_path: &str,
    query: Option<&str>,
    bound_games: &[GameBinding],
) -> (Vec<DiscoverCandidate>, bool) {
    let ludusavi_exe = if enable_ludusavi {
        find_ludusavi_exe(ludusavi_path)
    } else {
        None
    };
    let ludusavi_available = ludusavi_exe.is_some();

    let mut combined = Vec::new();
    if let Some(ref exe) = ludusavi_exe {
        combined.extend(run_ludusavi_discover(exe, query).await);
    }
    let q_owned = query.map(str::to_string);
    let local_scanned =
        tokio::task::spawn_blocking(move || scan_windows_save_dirs(q_owned.as_deref()))
            .await
            .unwrap_or_default();
    combined.extend(local_scanned);

    let bound_paths: HashSet<String> = bound_games
        .iter()
        .map(|g| g.save_path.trim().to_ascii_lowercase())
        .collect();
    let bound_ids: HashSet<String> = bound_games
        .iter()
        .map(|g| g.game_id.to_ascii_lowercase())
        .collect();

    let mut seen_paths = HashSet::new();
    let mut deduped = Vec::new();
    for mut item in combined {
        let key = item.save_path.trim().to_ascii_lowercase();
        if !seen_paths.insert(key.clone()) {
            continue;
        }
        item.already_bound =
            bound_paths.contains(&key) || bound_ids.contains(&item.game_id.to_ascii_lowercase());
        deduped.push(item);
    }
    (deduped, ludusavi_available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ludusavi_backup_preview_json() {
        let raw = r#"{
          "games": {
            "Hades II": {
              "decision": "Processed",
              "files": {
                "C:\\Users\\Player\\Saved Games\\Hades II\\Profile1.sav": { "bytes": 40960 },
                "C:\\Users\\Player\\Saved Games\\Hades II\\Profile1.sav.bak": { "bytes": 40960 }
              }
            },
            "Celeste": {
              "decision": "Processed",
              "files": {
                "C:\\Games\\Celeste\\Saves\\0.celeste": { "bytes": 2048 }
              }
            }
          }
        }"#;

        let all = parse_ludusavi_json(raw, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].game_id, "celeste");
        assert_eq!(all[0].source, "ludusavi");
        assert_eq!(all[1].game_id, "hades-ii");
        assert_eq!(all[1].file_count, 2);
        assert_eq!(all[1].total_bytes, 81920);

        let filtered = parse_ludusavi_json(raw, Some("hades"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "Hades II");
    }

    #[test]
    fn scanner_finds_save_dirs_and_skips_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let saved_games = tmp.path().join("Saved Games");
        fs::create_dir_all(saved_games.join("Hollow Knight")).unwrap();
        fs::write(saved_games.join("Hollow Knight/user1.dat"), b"save1").unwrap();

        let appdata = tmp.path().join("AppData");
        fs::create_dir_all(appdata.join("Microsoft/Edge")).unwrap();
        fs::write(appdata.join("Microsoft/Edge/pref.sav"), b"ignored").unwrap();
        fs::create_dir_all(appdata.join("Balatro")).unwrap();
        fs::write(appdata.join("Balatro/save.jkr.sav"), b"balatro").unwrap();

        let roots = vec![(saved_games, true), (appdata, false)];
        let found = scan_candidate_roots(&roots, None, 20);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|c| c.game_id == "hollow-knight"));
        assert!(found.iter().any(|c| c.game_id == "balatro"));
    }
}
