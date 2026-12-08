//! MCP 端到端集成测试：
//! 1. 完整 MCP 2025-11-25 握手、settings.get、state.patch、tools/list、resources/read；
//! 2. bind_path -> snapshot v1 -> 修改存档 -> snapshot v2 -> 骤降 >50% 触发 save-vault.anomaly；
//! 3. 游戏运行中拒绝 restore -> 游戏退出后执行 restore，自动生成 pre_restore 保险快照并完整还原 v1；
//! 4. list 与 discover 工具以及 Win32 ReadDirectoryChangesW 运行期按需监听自动快照验证。

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use kotone_plugin_save_vault::bridge;
use kotone_plugin_save_vault::engine::SaveVaultEngine;
use kotone_plugin_save_vault::manifest;
use kotone_plugin_save_vault::model::{PluginConfig, ProcessChecker};

#[derive(Clone, Default)]
struct MockProcessChecker {
    running: Arc<AtomicBool>,
}

impl MockProcessChecker {
    fn set_running(&self, val: bool) {
        self.running.store(val, Ordering::SeqCst);
    }
}

impl ProcessChecker for MockProcessChecker {
    fn is_process_running(&self, _process_name: &str) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

async fn recv_rpc(rx: &mut mpsc::UnboundedReceiver<Value>, expected_id: i64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for rpc id {expected_id}");
        let msg = tokio::time::timeout(rem, rx.recv()).await.unwrap().unwrap();
        if msg["id"] == expected_id {
            return msg;
        }
    }
}

async fn wait_for_bridge_event<F>(
    bridge_rx: &mut mpsc::UnboundedReceiver<(String, Value)>,
    timeout: Duration,
    mut predicate: F,
) -> Option<Value>
where
    F: FnMut(&str, &Value) -> bool,
{
    let dl = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < dl {
        let rem = dl.saturating_duration_since(tokio::time::Instant::now());
        if let Ok(Some((method, params))) =
            tokio::time::timeout(rem.min(Duration::from_millis(250)), bridge_rx.recv()).await
        {
            if predicate(&method, &params) {
                return Some(params);
            }
        }
    }
    None
}

#[tokio::test]
async fn e2e_mcp_snapshot_anomaly_safe_restore_and_ui() {
    let tmp = tempfile::tempdir().unwrap();
    let vault_root = tmp.path().join("vault");
    let save_dir = tmp.path().join("elden-save");
    fs::create_dir_all(save_dir.join("76561198000000001")).unwrap();
    let save_file = save_dir.join("76561198000000001").join("ER0000.sl2");
    fs::write(&save_file, vec![0x41u8; 4096]).unwrap();

    let checker = Arc::new(MockProcessChecker::default());
    let cfg = PluginConfig {
        process_poll_seconds: 1,
        debounce_seconds: 1,
        ..PluginConfig::default()
    };
    let engine = SaveVaultEngine::new(vault_root, cfg, checker.clone());

    let (client_to_srv_read, mut client_to_srv_write) = tokio::io::duplex(64 * 1024);
    let (srv_to_client_read, srv_to_client_write) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(bridge::serve_streams(
        client_to_srv_read,
        srv_to_client_write,
        engine,
    ));

    let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel::<(String, Value)>();
    let (rpc_tx, mut rpc_rx) = mpsc::unbounded_channel::<Value>();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();

    tokio::spawn(async move {
        while let Some(v) = out_rx.recv().await {
            let mut s = serde_json::to_string(&v).unwrap();
            s.push('\n');
            if client_to_srv_write.write_all(s.as_bytes()).await.is_err() {
                break;
            }
            let _ = client_to_srv_write.flush().await;
        }
    });

    let out_tx_c = out_tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(srv_to_client_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                let id = msg["id"].clone();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let _ = bridge_tx.send((method.to_string(), params));
                let result = match method {
                    "kotone/settings.get" => json!({
                        "version": 1,
                        "values": {
                            "max_snapshots_per_game": 20,
                            "debounce_seconds": 1,
                            "anomaly_drop_percent": 50,
                            "watch_on_game_run": true,
                            "enable_ludusavi": false,
                            "ludusavi_path": ""
                        }
                    }),
                    "kotone/state.patch" => json!({}),
                    "kotone/event.emit" => json!({ "id": "evt_1", "seq": 1 }),
                    _ => json!({}),
                };
                let _ = out_tx_c.send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }));
            } else {
                let _ = rpc_tx.send(msg);
            }
        }
    });

    // 1. initialize
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {
                    "experimental": {
                        "kotone": {
                            "bridgeApi": 1,
                            "kotone": "0.2.0",
                            "plugin": "save-vault",
                            "dirs": { "data": "d", "cache": "c", "logs": "l" }
                        }
                    }
                },
                "clientInfo": { "name": "Kotone", "version": "0.2.0" }
            }
        }))
        .unwrap();
    let init_resp = recv_rpc(&mut rpc_rx, 1).await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "kotone-plugin-save-vault"
    );

    // 2. notifications/initialized -> settings.get & initial state.patch
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }))
        .unwrap();

    let saw_settings = wait_for_bridge_event(&mut bridge_rx, Duration::from_secs(3), |m, _| {
        m == "kotone/settings.get"
    })
    .await
    .is_some();
    assert!(saw_settings, "expected kotone/settings.get");

    let saw_init_state = wait_for_bridge_event(&mut bridge_rx, Duration::from_secs(3), |m, p| {
        m == "kotone/state.patch" && p.pointer("/patch/boundGamesCount") == Some(&json!(0))
    })
    .await
    .is_some();
    assert!(saw_init_state, "expected initial state.patch");

    // 3. tools/list & ui://save-vault/home
    out_tx
        .send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }))
        .unwrap();
    let tools_resp = recv_rpc(&mut rpc_rx, 2).await;
    assert_eq!(tools_resp["result"]["tools"].as_array().unwrap().len(), 5);

    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": { "uri": manifest::HOME_URI }
        }))
        .unwrap();
    let ui_resp = recv_rpc(&mut rpc_rx, 3).await;
    let html = ui_resp["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(html.contains("save-vault.snapshot"));
    assert!(html.contains("ui/open-link"));
    assert!(html.contains("Save Vault"));

    // 4. save-vault.bind_path
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "save-vault.bind_path",
                "arguments": {
                    "gameId": "elden-ring",
                    "name": "Elden Ring",
                    "savePath": save_dir.to_string_lossy(),
                    "processName": "eldenring.exe",
                    "watchEnabled": true
                }
            }
        }))
        .unwrap();
    let bind_resp = recv_rpc(&mut rpc_rx, 4).await;
    assert_eq!(bind_resp["result"]["isError"], false);

    // 5. save-vault.snapshot (healthy v1)
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "save-vault.snapshot",
                "arguments": { "gameId": "elden-ring", "label": "v1 healthy", "branch": "main" }
            }
        }))
        .unwrap();
    let snap1_resp = recv_rpc(&mut rpc_rx, 5).await;
    assert_eq!(snap1_resp["result"]["isError"], false);
    assert_eq!(snap1_resp["result"]["structuredContent"]["anomaly"], false);
    let snap1_id = snap1_resp["result"]["structuredContent"]["snapshot"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 6. Modify save -> snapshot (v2)
    fs::write(&save_file, vec![0x42u8; 4300]).unwrap();
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "save-vault.snapshot",
                "arguments": { "gameId": "elden-ring", "label": "v2 progressed", "branch": "main" }
            }
        }))
        .unwrap();
    let snap2_resp = recv_rpc(&mut rpc_rx, 6).await;
    assert_eq!(snap2_resp["result"]["isError"], false);
    assert_eq!(snap2_resp["result"]["structuredContent"]["anomaly"], false);

    // 7. Truncate save file >50% -> snapshot (v3) -> triggers save-vault.anomaly!
    fs::write(&save_file, vec![0x00u8; 128]).unwrap();
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "save-vault.snapshot",
                "arguments": { "gameId": "elden-ring", "label": "corrupted", "branch": "main" }
            }
        }))
        .unwrap();
    let snap3_resp = recv_rpc(&mut rpc_rx, 7).await;
    assert_eq!(snap3_resp["result"]["isError"], false);
    assert_eq!(snap3_resp["result"]["structuredContent"]["anomaly"], true);

    let anom_evt = wait_for_bridge_event(&mut bridge_rx, Duration::from_secs(3), |m, p| {
        m == "kotone/event.emit"
            && p["event"] == "save-vault.anomaly"
            && p["data"]["gameId"] == "elden-ring"
    })
    .await
    .expect("expected save-vault.anomaly bridge event");
    assert!(anom_evt["data"]["dropPercent"].as_u64().unwrap() > 50);

    // 8. Refuse restore while game process is running
    checker.set_running(true);
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "save-vault.restore",
                "arguments": { "gameId": "elden-ring", "snapshotId": snap1_id }
            }
        }))
        .unwrap();
    let refused_resp = recv_rpc(&mut rpc_rx, 8).await;
    assert_eq!(refused_resp["result"]["isError"], true);

    // 9. Game exited -> restore back to v1 -> creates pre_restore & restores v1 bytes
    checker.set_running(false);
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "save-vault.restore",
                "arguments": { "gameId": "elden-ring", "snapshotId": snap1_id }
            }
        }))
        .unwrap();
    let restore_resp = recv_rpc(&mut rpc_rx, 9).await;
    assert_eq!(restore_resp["result"]["isError"], false);
    let pre_id = restore_resp["result"]["structuredContent"]["preRestoreSnapshotId"]
        .as_str()
        .unwrap();
    assert!(pre_id.starts_with("prerest-"));
    assert_eq!(fs::read(&save_file).unwrap(), vec![0x41u8; 4096]);

    // 10. save-vault.list & save-vault.discover
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "save-vault.list", "arguments": { "gameId": "elden-ring" } }
        }))
        .unwrap();
    let list_resp = recv_rpc(&mut rpc_rx, 10).await;
    assert_eq!(list_resp["result"]["isError"], false);
    let snaps = list_resp["result"]["structuredContent"]["games"][0]["snapshots"]
        .as_array()
        .unwrap();
    assert_eq!(snaps.len(), 4); // v1, v2, v3(anomaly), pre_restore

    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "save-vault.discover", "arguments": {} }
        }))
        .unwrap();
    let disc_resp = recv_rpc(&mut rpc_rx, 11).await;
    assert_eq!(disc_resp["result"]["isError"], false);
    assert!(disc_resp["result"]["structuredContent"]["candidates"].is_array());

    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
}

#[cfg(windows)]
#[tokio::test]
async fn on_demand_windows_watcher_autosaves_when_game_running() {
    use kotone_plugin_save_vault::engine::BridgeSink;

    struct CaptureSink {
        events: mpsc::UnboundedSender<(String, Value)>,
    }

    impl BridgeSink for CaptureSink {
        fn patch_state(&self, _patch: Value) {}
        fn emit_event(&self, event: &str, data: Value) {
            let _ = self.events.send((event.to_string(), data));
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let vault_root = tmp.path().join("vault");
    let save_dir = tmp.path().join("hollow-save");
    fs::create_dir_all(&save_dir).unwrap();
    let save_file = save_dir.join("user1.dat");
    fs::write(&save_file, vec![1u8; 1024]).unwrap();

    let checker = Arc::new(MockProcessChecker::default());
    let cfg = PluginConfig {
        debounce_seconds: 1,
        process_poll_seconds: 1,
        ..PluginConfig::default()
    };
    let engine = SaveVaultEngine::new(vault_root, cfg, checker.clone());
    let (tx, mut rx) = mpsc::unbounded_channel();
    engine.set_sink(Arc::new(CaptureSink { events: tx }));

    engine
        .bind_path(
            "hollow-knight",
            Some("Hollow Knight"),
            save_dir.to_str().unwrap(),
            Some("hollow_knight.exe"),
            Some(true),
        )
        .await
        .unwrap();

    // 游戏未运行时：不挂载监听器
    checker.set_running(false);
    engine.reconcile_watchers().await;
    assert_eq!(engine.list(None).await.unwrap().watching_games, 0);

    // 游戏启动：按需挂载 ReadDirectoryChangesW 监听器
    checker.set_running(true);
    engine.reconcile_watchers().await;
    assert_eq!(engine.list(None).await.unwrap().watching_games, 1);

    // 等待监听器进入 ReadDirectoryChangesW 挂起状态后写入存档
    tokio::time::sleep(Duration::from_millis(150)).await;
    fs::write(&save_file, vec![2u8; 1200]).unwrap();

    let mut saw_autosaved = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < dl && !saw_autosaved {
        if let Ok(Some((evt, data))) =
            tokio::time::timeout(Duration::from_millis(400), rx.recv()).await
        {
            if evt == "save-vault.autosaved" && data["gameId"] == "hollow-knight" {
                saw_autosaved = true;
            }
        }
    }
    assert!(
        saw_autosaved,
        "expected save-vault.autosaved from ReadDirectoryChangesW"
    );

    // 游戏退出：立即卸载监听器
    checker.set_running(false);
    engine.reconcile_watchers().await;
    assert_eq!(engine.list(None).await.unwrap().watching_games, 0);
    engine.shutdown().await;
}
