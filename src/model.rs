//! 数据模型、配置结构、进程检测抽象与共享状态视图。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sysinfo::{ProcessRefreshKind, RefreshKind, System};

/// 插件运行时配置（与 `plugin.toml` 的 `[settings]` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfig {
    pub max_snapshots_per_game: usize,
    pub debounce_seconds: u64,
    pub anomaly_drop_percent: u8,
    pub watch_on_game_run: bool,
    pub enable_ludusavi: bool,
    pub ludusavi_path: String,
    pub process_poll_seconds: u64,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            max_snapshots_per_game: 20,
            debounce_seconds: 4,
            anomaly_drop_percent: 50,
            watch_on_game_run: true,
            enable_ludusavi: true,
            ludusavi_path: String::new(),
            process_poll_seconds: 5,
        }
    }
}

impl PluginConfig {
    /// 从 Kotone `kotone/settings.get` 返回的键值表应用设置。
    pub fn apply_kotone_settings(&mut self, values: Option<&Map<String, Value>>) {
        let Some(map) = values else {
            return;
        };
        if let Some(n) = map.get("max_snapshots_per_game").and_then(Value::as_u64) {
            self.max_snapshots_per_game = (n as usize).clamp(3, 200);
        }
        if let Some(n) = map.get("debounce_seconds").and_then(Value::as_u64) {
            self.debounce_seconds = n.clamp(1, 60);
        }
        if let Some(n) = map.get("anomaly_drop_percent").and_then(Value::as_u64) {
            self.anomaly_drop_percent = (n as u8).clamp(10, 95);
        }
        if let Some(b) = map.get("watch_on_game_run").and_then(Value::as_bool) {
            self.watch_on_game_run = b;
        }
        if let Some(b) = map.get("enable_ludusavi").and_then(Value::as_bool) {
            self.enable_ludusavi = b;
        }
        if let Some(s) = map.get("ludusavi_path").and_then(Value::as_str) {
            self.ludusavi_path = s.trim().to_string();
        }
    }
}

/// 绑定的一条游戏存档配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameBinding {
    pub game_id: String,
    pub name: String,
    pub save_path: String,
    pub process_name: String,
    pub watch_enabled: bool,
    pub created_at: String,
}

/// 快照触发类型。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    Manual,
    Auto,
    PreRestore,
}

impl SnapshotKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::PreRestore => "pre_restore",
        }
    }
}

/// 单份存档快照元数据。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMeta {
    pub id: String,
    pub game_id: String,
    pub label: String,
    pub branch: String,
    pub kind: SnapshotKind,
    pub file_count: usize,
    pub total_bytes: u64,
    pub zip_bytes: u64,
    pub sha256: String,
    pub anomaly: bool,
    pub anomaly_reason: Option<String>,
    pub created_at: String,
}

/// 存档异常告警摘要。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AnomalySummary {
    pub game_id: String,
    pub game_name: String,
    pub snapshot_id: String,
    pub previous_bytes: u64,
    pub current_bytes: u64,
    pub drop_percent: u8,
    pub reason: String,
    pub detected_at: String,
}

/// 候选取样探测结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverCandidate {
    pub game_id: String,
    pub name: String,
    pub save_path: String,
    pub source: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub already_bound: bool,
}

/// 用于共享状态表的单游戏摘要（精简结构，防止状态快照膨胀）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedGameState {
    pub game_id: String,
    pub name: String,
    pub save_path: String,
    pub process_name: String,
    pub watch_enabled: bool,
    pub watching: bool,
    pub process_running: bool,
    pub snapshot_count: usize,
    pub latest_snapshot_id: Option<String>,
    pub latest_snapshot_at: Option<String>,
    pub latest_bytes: u64,
    pub has_anomaly: bool,
}

/// `save-vault.list` 工具返回的详细游戏视角（包含完整快照时间线）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameTimelineView {
    pub game_id: String,
    pub name: String,
    pub save_path: String,
    pub process_name: String,
    pub watch_enabled: bool,
    pub watching: bool,
    pub process_running: bool,
    pub snapshot_count: usize,
    pub latest_snapshot_id: Option<String>,
    pub latest_snapshot_at: Option<String>,
    pub latest_bytes: u64,
    pub has_anomaly: bool,
    pub snapshots: Vec<SnapshotMeta>,
}

/// `save-vault.list` 的完整返回体。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VaultListView {
    pub bound_games_count: usize,
    pub total_snapshots: usize,
    pub watching_games: usize,
    pub ludusavi_available: bool,
    pub last_snapshot_at: Option<String>,
    pub last_anomaly: Option<AnomalySummary>,
    pub games: Vec<GameTimelineView>,
}

/// 进程运行状态检查抽象（便于在单元测试与集成测试中注入 Mock）。
pub trait ProcessChecker: Send + Sync {
    fn is_process_running(&self, process_name: &str) -> bool;
}

/// 基于 `sysinfo` 的纯用户态进程检测实现。
#[derive(Debug, Default)]
pub struct SysinfoProcessChecker;

impl ProcessChecker for SysinfoProcessChecker {
    fn is_process_running(&self, process_name: &str) -> bool {
        let target = normalize_process_name(process_name);
        if target.is_empty() {
            return false;
        }
        let mut sys = System::new_with_specifics(
            RefreshKind::new().with_processes(ProcessRefreshKind::new()),
        );
        sys.refresh_processes();
        sys.processes().values().any(|proc_| {
            let pname = normalize_process_name(proc_.name());
            pname == target
        })
    }
}

/// 规范化进程文件名（仅取文件名部分并转为小写）。
pub fn normalize_process_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let file_part = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    file_part.to_ascii_lowercase()
}

/// 规范化或生成安全的 `gameId`（小写字母、数字、连字符、下划线）。
pub fn sanitize_game_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("gameId 不能为空".to_string());
    }
    if trimmed.len() > 64 {
        return Err("gameId 长度不能超过 64 个字符".to_string());
    }
    let valid = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        return Err("gameId 只能包含英文字母、数字、连字符(-)与下划线(_)".to_string());
    }
    Ok(trimmed.to_string())
}

/// 将任意目录名派生为 slug 形式候选 `gameId`。
pub fn slugify_game_id(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "game-save".to_string()
    } else if out.len() > 48 {
        out[..48].trim_end_matches('-').to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_clamps_kotone_settings() {
        let mut cfg = PluginConfig::default();
        let vals = json!({
            "max_snapshots_per_game": 999,
            "debounce_seconds": 0,
            "anomaly_drop_percent": 5,
            "watch_on_game_run": false,
            "enable_ludusavi": false,
            "ludusavi_path": "  C:\\tools\\ludusavi.exe  "
        });
        cfg.apply_kotone_settings(vals.as_object());
        assert_eq!(cfg.max_snapshots_per_game, 200);
        assert_eq!(cfg.debounce_seconds, 1);
        assert_eq!(cfg.anomaly_drop_percent, 10);
        assert!(!cfg.watch_on_game_run);
        assert!(!cfg.enable_ludusavi);
        assert_eq!(cfg.ludusavi_path, "C:\\tools\\ludusavi.exe");
    }

    #[test]
    fn sanitize_and_slugify_work() {
        assert_eq!(sanitize_game_id("elden-ring").unwrap(), "elden-ring");
        assert!(sanitize_game_id("../bad").is_err());
        assert!(sanitize_game_id("").is_err());
        assert_eq!(
            slugify_game_id("Hollow Knight: Silksong"),
            "hollow-knight-silksong"
        );
        assert_eq!(
            normalize_process_name(r"C:\Games\EldenRing.exe"),
            "eldenring.exe"
        );
    }
}
