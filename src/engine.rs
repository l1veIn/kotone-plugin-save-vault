//! 存档时间机核心引擎：状态同步、绑定管理、快照与异常事件发射、安全回滚及运行期监听调度。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde_json::{json, Value};

use crate::discovery;
use crate::model::{
    normalize_process_name, sanitize_game_id, AnomalySummary, DiscoverCandidate, GameBinding,
    GameTimelineView, PluginConfig, ProcessChecker, SharedGameState, SnapshotKind, VaultListView,
};
use crate::vault::{self, CreateSnapshotOutcome, RestoreOutcome};
use crate::watcher::WatcherManager;

/// 向 Kotone 宿主桥发送状态补丁与事件的抽象（便于测试 Mock）。
pub trait BridgeSink: Send + Sync {
    fn patch_state(&self, patch: Value);
    fn emit_event(&self, event: &str, data: Value);
}

struct RuntimeMeta {
    last_snapshot_at: Option<String>,
    last_anomaly: Option<AnomalySummary>,
    ludusavi_available: bool,
    last_state_json: Option<Value>,
}

/// 线程安全的存档时间机核心引擎。
#[derive(Clone)]
pub struct SaveVaultEngine {
    vault_root: PathBuf,
    config: Arc<RwLock<PluginConfig>>,
    process_checker: Arc<dyn ProcessChecker>,
    sink: Arc<Mutex<Option<Arc<dyn BridgeSink>>>>,
    runtime: Arc<Mutex<RuntimeMeta>>,
    vault_op_lock: Arc<tokio::sync::Mutex<()>>,
    watchers: Arc<WatcherManager>,
}

impl SaveVaultEngine {
    pub fn new(
        vault_root: PathBuf,
        config: PluginConfig,
        process_checker: Arc<dyn ProcessChecker>,
    ) -> Self {
        let ludusavi_available = if config.enable_ludusavi {
            discovery::find_ludusavi_exe(&config.ludusavi_path).is_some()
        } else {
            false
        };

        let weak_slot: Arc<Mutex<Option<SaveVaultEngine>>> = Arc::new(Mutex::new(None));
        let weak_slot_c = weak_slot.clone();
        let watchers = Arc::new(WatcherManager::new(Arc::new(move |game_id: String| {
            let maybe_engine = weak_slot_c
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if let Some(eng) = maybe_engine {
                tokio::spawn(async move {
                    if eng.watchers.is_restoring(&game_id).await {
                        return;
                    }
                    let _ = eng.create_autosave(&game_id).await;
                });
            }
        })));

        let engine = Self {
            vault_root,
            config: Arc::new(RwLock::new(config)),
            process_checker,
            sink: Arc::new(Mutex::new(None)),
            runtime: Arc::new(Mutex::new(RuntimeMeta {
                last_snapshot_at: None,
                last_anomaly: None,
                ludusavi_available,
                last_state_json: None,
            })),
            vault_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            watchers,
        };
        *weak_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(engine.clone());
        engine
    }

    pub fn set_sink(&self, sink: Arc<dyn BridgeSink>) {
        *self.sink.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
    }

    pub fn clear_sink(&self) {
        *self.sink.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub fn config(&self) -> PluginConfig {
        self.config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn update_config(&self, next: PluginConfig) {
        let ludusavi_available = if next.enable_ludusavi {
            discovery::find_ludusavi_exe(&next.ludusavi_path).is_some()
        } else {
            false
        };
        *self.config.write().unwrap_or_else(|p| p.into_inner()) = next;
        self.runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ludusavi_available = ludusavi_available;
    }

    /// 绑定或更新一款游戏的存档目录与监听配置。
    pub async fn bind_path(
        &self,
        game_id_raw: &str,
        name: Option<&str>,
        save_path_raw: &str,
        process_name: Option<&str>,
        watch_enabled: Option<bool>,
    ) -> Result<GameBinding, String> {
        let game_id = sanitize_game_id(game_id_raw)?;
        let save_path = save_path_raw.trim();
        if save_path.is_empty() {
            return Err("savePath 不能为空".to_string());
        }
        let save_dir = Path::new(save_path);
        if !save_dir.exists() || !save_dir.is_dir() {
            return Err(format!("存档目录不存在或不是文件夹：{save_path}"));
        }

        let _guard = self.vault_op_lock.lock().await;
        let mut bindings = vault::load_bindings(&self.vault_root)?;
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&game_id)
            .to_string();
        let clean_proc = process_name.map(normalize_process_name).unwrap_or_default();

        let binding = if let Some(existing) = bindings.iter_mut().find(|b| b.game_id == game_id) {
            existing.name = clean_name;
            existing.save_path = save_path.to_string();
            if process_name.is_some() {
                existing.process_name = clean_proc;
            }
            if let Some(we) = watch_enabled {
                existing.watch_enabled = we;
            }
            existing.clone()
        } else {
            let item = GameBinding {
                game_id,
                name: clean_name,
                save_path: save_path.to_string(),
                process_name: clean_proc,
                watch_enabled: watch_enabled.unwrap_or(true),
                created_at: chrono::Utc::now().to_rfc3339(),
            };
            bindings.push(item.clone());
            item
        };

        vault::save_bindings(&self.vault_root, &bindings)?;
        drop(_guard);

        self.reconcile_watchers().await;
        self.sync_state().await;
        Ok(binding)
    }

    /// 创建一次手动或自动快照，并发射对应 Kotone 事件及更新共享状态。
    pub async fn snapshot(
        &self,
        game_id_raw: &str,
        label: Option<&str>,
        branch: Option<&str>,
        kind: SnapshotKind,
        max_keep_override: Option<usize>,
    ) -> Result<CreateSnapshotOutcome, String> {
        let game_id = sanitize_game_id(game_id_raw)?;
        let cfg = self.config();
        let max_keep = max_keep_override
            .unwrap_or(cfg.max_snapshots_per_game)
            .clamp(1, 200);

        let _guard = self.vault_op_lock.lock().await;
        let bindings = vault::load_bindings(&self.vault_root)?;
        let game = bindings
            .into_iter()
            .find(|b| b.game_id == game_id)
            .ok_or_else(|| format!("游戏 {game_id} 尚未绑定，请先调用 save-vault.bind_path"))?;

        let vault_root = self.vault_root.clone();
        let label_own = label.map(str::to_string);
        let branch_own = branch.map(str::to_string);
        let drop_pct = cfg.anomaly_drop_percent;
        let game_c = game.clone();

        let outcome = tokio::task::spawn_blocking(move || {
            vault::create_snapshot(
                &vault_root,
                &game_c,
                label_own.as_deref(),
                branch_own.as_deref(),
                kind,
                max_keep,
                drop_pct,
            )
        })
        .await
        .map_err(|e| format!("快照任务异常中止：{e}"))??;
        drop(_guard);

        {
            let mut rt = self.runtime.lock().unwrap_or_else(|p| p.into_inner());
            rt.last_snapshot_at = Some(outcome.snapshot.created_at.clone());
            if let Some(ref anom) = outcome.anomaly {
                rt.last_anomaly = Some(anom.clone());
            }
        }

        // 发射 Kotone 事件
        if kind == SnapshotKind::Auto {
            self.emit(
                "save-vault.autosaved",
                json!({
                    "gameId": game.game_id,
                    "gameName": game.name,
                    "snapshotId": outcome.snapshot.id,
                    "fileCount": outcome.snapshot.file_count,
                    "totalBytes": outcome.snapshot.total_bytes,
                    "anomaly": outcome.snapshot.anomaly
                }),
            );
        }
        self.emit(
            "save-vault.snapshot_created",
            json!({
                "gameId": game.game_id,
                "gameName": game.name,
                "snapshotId": outcome.snapshot.id,
                "kind": outcome.snapshot.kind.as_str(),
                "label": outcome.snapshot.label,
                "branch": outcome.snapshot.branch,
                "fileCount": outcome.snapshot.file_count,
                "totalBytes": outcome.snapshot.total_bytes
            }),
        );
        if let Some(ref anom) = outcome.anomaly {
            self.emit(
                "save-vault.anomaly",
                json!({
                    "gameId": anom.game_id,
                    "gameName": anom.game_name,
                    "snapshotId": anom.snapshot_id,
                    "previousBytes": anom.previous_bytes,
                    "currentBytes": anom.current_bytes,
                    "dropPercent": anom.drop_percent,
                    "reason": anom.reason
                }),
            );
        }

        self.sync_state().await;
        Ok(outcome)
    }

    /// 运行期目录写入触发的自动快照入口。
    pub async fn create_autosave(&self, game_id: &str) -> Result<CreateSnapshotOutcome, String> {
        self.snapshot(
            game_id,
            Some("运行期自动快照"),
            Some("main"),
            SnapshotKind::Auto,
            None,
        )
        .await
    }

    /// 100% 可逆安全回滚：校验游戏未运行 -> 先创建 pre_restore 保险快照 -> 恢复目标快照。
    pub async fn restore(
        &self,
        game_id_raw: &str,
        snapshot_id_raw: &str,
    ) -> Result<RestoreOutcome, String> {
        let game_id = sanitize_game_id(game_id_raw)?;
        let snapshot_id = snapshot_id_raw.trim().to_string();
        if snapshot_id.is_empty() {
            return Err("snapshotId 不能为空".to_string());
        }

        let cfg = self.config();
        self.watchers.set_restoring(&game_id, true).await;
        let _guard = self.vault_op_lock.lock().await;

        let res = async {
            let bindings = vault::load_bindings(&self.vault_root)?;
            let game = bindings
                .into_iter()
                .find(|b| b.game_id == game_id)
                .ok_or_else(|| format!("游戏 {game_id} 尚未绑定"))?;

            let vault_root = self.vault_root.clone();
            let checker = self.process_checker.clone();
            let drop_pct = cfg.anomaly_drop_percent;
            let sid = snapshot_id.clone();

            tokio::task::spawn_blocking(move || {
                vault::restore_snapshot(&vault_root, &game, &sid, checker.as_ref(), drop_pct)
            })
            .await
            .map_err(|e| format!("回滚任务异常中止：{e}"))?
        }
        .await;

        drop(_guard);
        self.watchers.set_restoring(&game_id, false).await;

        let outcome = res?;

        self.emit(
            "save-vault.snapshot_created",
            json!({
                "gameId": game_id,
                "gameName": self.game_display_name(&game_id),
                "snapshotId": outcome.pre_restore_snapshot.id,
                "kind": outcome.pre_restore_snapshot.kind.as_str(),
                "label": outcome.pre_restore_snapshot.label,
                "branch": outcome.pre_restore_snapshot.branch,
                "fileCount": outcome.pre_restore_snapshot.file_count,
                "totalBytes": outcome.pre_restore_snapshot.total_bytes
            }),
        );

        self.sync_state().await;
        Ok(outcome)
    }

    fn game_display_name(&self, game_id: &str) -> String {
        vault::load_bindings(&self.vault_root)
            .ok()
            .and_then(|list| list.into_iter().find(|g| g.game_id == game_id))
            .map(|g| g.name)
            .unwrap_or_else(|| game_id.to_string())
    }

    /// 列出已绑定游戏与完整快照时间线。
    pub async fn list(&self, game_id_filter: Option<&str>) -> Result<VaultListView, String> {
        let bindings = vault::load_bindings(&self.vault_root)?;
        let active_watchers = self.watchers.active_game_ids().await;
        let rt = self.runtime.lock().unwrap_or_else(|p| p.into_inner());
        let last_snapshot_at = rt.last_snapshot_at.clone();
        let last_anomaly = rt.last_anomaly.clone();
        let ludusavi_available = rt.ludusavi_available;
        drop(rt);

        let filter = game_id_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut games = Vec::new();
        let mut total_snapshots = 0usize;
        let mut derived_last_snap = last_snapshot_at;

        for b in &bindings {
            let mut snaps = vault::load_snapshot_index(&self.vault_root, &b.game_id)?;
            total_snapshots += snaps.len();
            snaps.reverse(); // 最新排在最前

            if let Some(latest) = snaps.first() {
                if derived_last_snap
                    .as_ref()
                    .is_none_or(|cur| latest.created_at > *cur)
                {
                    derived_last_snap = Some(latest.created_at.clone());
                }
            }

            if let Some(ref f) = filter {
                if &b.game_id != f {
                    continue;
                }
            }

            let proc_running = !b.process_name.trim().is_empty()
                && self.process_checker.is_process_running(&b.process_name);
            let watching = active_watchers.contains(&b.game_id);
            let latest = snaps.first();
            let has_anomaly = latest.is_some_and(|s| s.anomaly);

            games.push(GameTimelineView {
                game_id: b.game_id.clone(),
                name: b.name.clone(),
                save_path: b.save_path.clone(),
                process_name: b.process_name.clone(),
                watch_enabled: b.watch_enabled,
                watching,
                process_running: proc_running,
                snapshot_count: snaps.len(),
                latest_snapshot_id: latest.map(|s| s.id.clone()),
                latest_snapshot_at: latest.map(|s| s.created_at.clone()),
                latest_bytes: latest.map(|s| s.total_bytes).unwrap_or(0),
                has_anomaly,
                snapshots: snaps,
            });
        }

        Ok(VaultListView {
            bound_games_count: bindings.len(),
            total_snapshots,
            watching_games: active_watchers.len(),
            ludusavi_available,
            last_snapshot_at: derived_last_snap,
            last_anomaly,
            games,
        })
    }

    /// 探测候选游戏存档路径（Ludusavi + 内置 Windows 扫描器）。
    pub async fn discover(
        &self,
        query: Option<&str>,
    ) -> Result<(Vec<DiscoverCandidate>, bool), String> {
        let cfg = self.config();
        let bindings = vault::load_bindings(&self.vault_root)?;
        let (candidates, ludusavi_available) = discovery::discover_candidates(
            cfg.enable_ludusavi,
            &cfg.ludusavi_path,
            query,
            &bindings,
        )
        .await;
        self.runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ludusavi_available = ludusavi_available;
        Ok((candidates, ludusavi_available))
    }

    /// 对齐运行期按需目录监听：仅对开启监听且关联进程正在运行的游戏挂载 `ReadDirectoryChangesW`。
    pub async fn reconcile_watchers(&self) {
        let cfg = self.config();
        let Ok(bindings) = vault::load_bindings(&self.vault_root) else {
            return;
        };

        let mut desired = HashMap::new();
        if cfg.watch_on_game_run {
            for b in bindings {
                if b.watch_enabled
                    && !b.process_name.trim().is_empty()
                    && self.process_checker.is_process_running(&b.process_name)
                {
                    desired.insert(b.game_id, b.save_path);
                }
            }
        }
        self.watchers.reconcile(desired, cfg.debounce_seconds).await;
    }

    /// 将当前共享状态表写入 Kotone（仅当与上次状态不同时发送）。
    pub async fn sync_state(&self) {
        let Ok(list) = self.list(None).await else {
            return;
        };
        let shared_games: Vec<SharedGameState> = list
            .games
            .into_iter()
            .map(|g| SharedGameState {
                game_id: g.game_id,
                name: g.name,
                save_path: g.save_path,
                process_name: g.process_name,
                watch_enabled: g.watch_enabled,
                watching: g.watching,
                process_running: g.process_running,
                snapshot_count: g.snapshot_count,
                latest_snapshot_id: g.latest_snapshot_id,
                latest_snapshot_at: g.latest_snapshot_at,
                latest_bytes: g.latest_bytes,
                has_anomaly: g.has_anomaly,
            })
            .collect();

        let state_val = json!({
            "boundGamesCount": list.bound_games_count,
            "totalSnapshots": list.total_snapshots,
            "watchingGames": list.watching_games,
            "ludusaviAvailable": list.ludusavi_available,
            "lastSnapshotAt": list.last_snapshot_at,
            "lastAnomaly": list.last_anomaly,
            "games": shared_games
        });

        let should_send = {
            let mut rt = self.runtime.lock().unwrap_or_else(|p| p.into_inner());
            if rt.last_state_json.as_ref() == Some(&state_val) {
                false
            } else {
                rt.last_state_json = Some(state_val.clone());
                true
            }
        };

        if should_send {
            let sink = self.sink.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(s) = sink {
                s.patch_state(state_val);
            }
        }
    }

    /// 启动后台轻量进程监控循环（按 `process_poll_seconds` 轮询绑定游戏进程）。
    pub fn spawn_supervisor(&self) -> tokio::task::JoinHandle<()> {
        let eng = self.clone();
        tokio::spawn(async move {
            loop {
                eng.reconcile_watchers().await;
                eng.sync_state().await;
                let secs = eng.config().process_poll_seconds.max(1);
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
        })
    }

    pub async fn shutdown(&self) {
        self.watchers.shutdown_all().await;
    }

    fn emit(&self, event: &str, data: Value) {
        let sink = self.sink.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(s) = sink {
            s.emit_event(event, data);
        }
    }
}
