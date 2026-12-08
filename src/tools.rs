//! MCP 工具分发：`save-vault.snapshot`、`save-vault.list`、`save-vault.restore`、`save-vault.bind_path`、`save-vault.discover`。

use serde_json::{json, Map, Value};

use crate::engine::SaveVaultEngine;
use crate::model::SnapshotKind;

pub struct ToolOutcome {
    pub text: String,
    pub structured_content: Value,
    pub is_error: bool,
}

pub fn result_to_mcp_json(outcome: ToolOutcome) -> Value {
    json!({
        "content": [{ "type": "text", "text": outcome.text }],
        "structuredContent": outcome.structured_content,
        "isError": outcome.is_error
    })
}

fn ok_outcome(text: impl Into<String>, structured: Value) -> ToolOutcome {
    ToolOutcome {
        text: text.into(),
        structured_content: structured,
        is_error: false,
    }
}

fn err_outcome(msg: impl Into<String>) -> ToolOutcome {
    let message = msg.into();
    ToolOutcome {
        text: message.clone(),
        structured_content: json!({ "error": message }),
        is_error: true,
    }
}

pub async fn call(
    engine: &SaveVaultEngine,
    name: &str,
    args: &Map<String, Value>,
) -> Option<ToolOutcome> {
    match name {
        "save-vault.snapshot" => Some(handle_snapshot(engine, args).await),
        "save-vault.list" => Some(handle_list(engine, args).await),
        "save-vault.restore" => Some(handle_restore(engine, args).await),
        "save-vault.bind_path" => Some(handle_bind_path(engine, args).await),
        "save-vault.discover" => Some(handle_discover(engine, args).await),
        _ => None,
    }
}

async fn handle_bind_path(engine: &SaveVaultEngine, args: &Map<String, Value>) -> ToolOutcome {
    let Some(game_id) = args.get("gameId").and_then(Value::as_str) else {
        return err_outcome("缺少必填参数 gameId");
    };
    let Some(save_path) = args.get("savePath").and_then(Value::as_str) else {
        return err_outcome("缺少必填参数 savePath");
    };
    let name = args.get("name").and_then(Value::as_str);
    let process_name = args.get("processName").and_then(Value::as_str);
    let watch_enabled = args.get("watchEnabled").and_then(Value::as_bool);

    match engine
        .bind_path(game_id, name, save_path, process_name, watch_enabled)
        .await
    {
        Ok(binding) => ok_outcome(
            format!(
                "已绑定游戏 {}（{}）的存档目录：{}",
                binding.name, binding.game_id, binding.save_path
            ),
            json!({ "binding": binding }),
        ),
        Err(err) => err_outcome(err),
    }
}

async fn handle_snapshot(engine: &SaveVaultEngine, args: &Map<String, Value>) -> ToolOutcome {
    let Some(game_id) = args.get("gameId").and_then(Value::as_str) else {
        return err_outcome("缺少必填参数 gameId");
    };
    let label = args.get("label").and_then(Value::as_str);
    let branch = args.get("branch").and_then(Value::as_str);
    let max_keep = args
        .get("maxKeep")
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    match engine
        .snapshot(game_id, label, branch, SnapshotKind::Manual, max_keep)
        .await
    {
        Ok(outcome) => {
            let s = &outcome.snapshot;
            let text = if let Some(ref anom) = outcome.anomaly {
                format!("已创建快照 {}，但检测到存档异常：{}", s.id, anom.reason)
            } else {
                format!(
                    "已创建快照 {}（分支 {}，{} 个文件，{} 字节）",
                    s.id, s.branch, s.file_count, s.total_bytes
                )
            };
            ok_outcome(
                text,
                json!({
                    "snapshot": outcome.snapshot,
                    "anomaly": s.anomaly,
                    "anomalySummary": outcome.anomaly,
                    "prunedCount": outcome.pruned_count
                }),
            )
        }
        Err(err) => err_outcome(err),
    }
}

async fn handle_list(engine: &SaveVaultEngine, args: &Map<String, Value>) -> ToolOutcome {
    let game_id = args.get("gameId").and_then(Value::as_str);
    match engine.list(game_id).await {
        Ok(view) => {
            let text = format!(
                "已绑定 {} 款游戏，共 {} 份快照（{} 款正在运行期监听）",
                view.bound_games_count, view.total_snapshots, view.watching_games
            );
            ok_outcome(
                text,
                serde_json::to_value(&view).unwrap_or_else(|_| json!({})),
            )
        }
        Err(err) => err_outcome(err),
    }
}

async fn handle_restore(engine: &SaveVaultEngine, args: &Map<String, Value>) -> ToolOutcome {
    let Some(game_id) = args.get("gameId").and_then(Value::as_str) else {
        return err_outcome("缺少必填参数 gameId");
    };
    let Some(snapshot_id) = args.get("snapshotId").and_then(Value::as_str) else {
        return err_outcome("缺少必填参数 snapshotId");
    };

    match engine.restore(game_id, snapshot_id).await {
        Ok(res) => {
            let text = format!(
                "已安全回滚至快照 {}（{} 个文件，{} 字节），回滚前已自动保存保险快照 {}",
                res.restored_snapshot_id,
                res.file_count,
                res.total_bytes,
                res.pre_restore_snapshot.id
            );
            ok_outcome(
                text,
                json!({
                    "restoredSnapshotId": res.restored_snapshot_id,
                    "preRestoreSnapshotId": res.pre_restore_snapshot.id,
                    "preRestoreSnapshot": res.pre_restore_snapshot,
                    "fileCount": res.file_count,
                    "totalBytes": res.total_bytes
                }),
            )
        }
        Err(err) => err_outcome(err),
    }
}

async fn handle_discover(engine: &SaveVaultEngine, args: &Map<String, Value>) -> ToolOutcome {
    let query = args.get("query").and_then(Value::as_str);
    match engine.discover(query).await {
        Ok((candidates, ludusavi_available)) => {
            let text = format!(
                "探测到 {} 个候选游戏存档目录（Ludusavi：{}）",
                candidates.len(),
                if ludusavi_available {
                    "可用"
                } else {
                    "未安装，使用内置扫描器"
                }
            );
            ok_outcome(
                text,
                json!({
                    "count": candidates.len(),
                    "ludusaviAvailable": ludusavi_available,
                    "candidates": candidates
                }),
            )
        }
        Err(err) => err_outcome(err),
    }
}
