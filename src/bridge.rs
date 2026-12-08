//! MCP 2025-11-25 Stdio 服务端与 Kotone Bridge 双向 JSON-RPC 2.0 客户端。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::engine::{BridgeSink, SaveVaultEngine};
use crate::manifest;
use crate::tools;

pub const NAME: &str = "kotone-plugin-save-vault";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: &str = "2025-11-25";
const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);

const INSTRUCTIONS: &str = "存档时间机插件：纯用户态管理单机游戏本地存档快照、游戏运行期按需写入监听、坏档/空档/体积骤降异常告警与 100% 可逆安全回滚。支持 save-vault.discover、save-vault.bind_path、save-vault.snapshot、save-vault.list 与 save-vault.restore。";

/// 原创矢量图标（保险库护盾与时间指针）。
const ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="14" fill="#162033"/><circle cx="32" cy="32" r="18" fill="none" stroke="#5b8def" stroke-width="4"/><path d="M32 20v12l8 5" fill="none" stroke="#5fd08f" stroke-width="4" stroke-linecap="round" stroke-linejoin="round"/><path d="M14 22a20 20 0 0 1 6-8" fill="none" stroke="#f4b740" stroke-width="3" stroke-linecap="round"/></svg>"##;

fn icon_data_uri() -> String {
    format!(
        "data:image/svg+xml;base64,{}",
        STANDARD.encode(ICON_SVG.as_bytes())
    )
}

#[derive(Debug, Clone)]
pub struct BridgeError {
    pub code: i64,
    pub message: String,
}

type PendingMap = Mutex<HashMap<String, oneshot::Sender<Result<Value, BridgeError>>>>;

/// 双向 JSON-RPC 出站通道：负责发给宿主请求与响应。
#[derive(Clone)]
pub struct BridgeClient {
    out_tx: mpsc::UnboundedSender<Value>,
    pending: Arc<PendingMap>,
    next_id: Arc<AtomicU64>,
    kotone_enabled: Arc<AtomicBool>,
}

impl BridgeClient {
    fn new(out_tx: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            out_tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            kotone_enabled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn enable_kotone(&self) {
        self.kotone_enabled.store(true, Ordering::SeqCst);
    }

    pub fn is_kotone(&self) -> bool {
        self.kotone_enabled.load(Ordering::SeqCst)
    }

    fn send_raw(&self, msg: Value) {
        let _ = self.out_tx.send(msg);
    }

    fn respond(&self, id: Value, result: Value) {
        self.send_raw(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    fn respond_error(&self, id: Value, code: i64, message: impl Into<String>) {
        self.send_raw(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            }
        }));
    }

    fn handle_response(&self, id: &Value, msg: &Value) {
        let key = id_key(id);
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
        let Some(tx) = tx else {
            return;
        };
        if let Some(err) = msg.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("bridge error")
                .to_string();
            let _ = tx.send(Err(BridgeError { code, message }));
        } else {
            let result = msg.get("result").cloned().unwrap_or(Value::Null);
            let _ = tx.send(Ok(result));
        }
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, BridgeError> {
        if !self.is_kotone() {
            return Err(BridgeError {
                code: -32056,
                message: "not connected to Kotone bridge".to_string(),
            });
        }
        let id_str = format!("sv-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let key = id_key(&Value::String(id_str.clone()));
        let (tx, rx) = oneshot::channel();
        {
            self.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key.clone(), tx);
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id_str,
            "method": method,
            "params": params,
        });
        if self.out_tx.send(payload).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
            return Err(BridgeError {
                code: -32060,
                message: "stdout closed".to_string(),
            });
        }
        match tokio::time::timeout(BRIDGE_TIMEOUT, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(BridgeError {
                code: -32060,
                message: "bridge response dropped".to_string(),
            }),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&key);
                Err(BridgeError {
                    code: -32058,
                    message: format!("bridge request {method} timed out"),
                })
            }
        }
    }

    pub async fn settings_get(&self) -> Result<Map<String, Value>, BridgeError> {
        let res = self.request("kotone/settings.get", json!({})).await?;
        Ok(res
            .get("values")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default())
    }
}

impl BridgeSink for BridgeClient {
    fn patch_state(&self, patch: Value) {
        if !self.is_kotone() {
            return;
        }
        let client = self.clone();
        tokio::spawn(async move {
            let _ = client
                .request("kotone/state.patch", json!({ "patch": patch }))
                .await;
        });
    }

    fn emit_event(&self, event: &str, data: Value) {
        if !self.is_kotone() {
            return;
        }
        let client = self.clone();
        let event_name = event.to_string();
        tokio::spawn(async move {
            let _ = client
                .request(
                    "kotone/event.emit",
                    json!({ "event": event_name, "data": data }),
                )
                .await;
        });
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => other.to_string(),
    }
}

/// 通过标准输入输出启动 MCP 服务器。
pub async fn serve_stdio(engine: SaveVaultEngine) -> Result<(), String> {
    serve_streams(tokio::io::stdin(), tokio::io::stdout(), engine).await
}

/// 在任意异步字节流上运行 MCP 2025-11-25 服务端 + Kotone Bridge。
pub async fn serve_streams<R, W>(
    reader: R,
    mut writer: W,
    engine: SaveVaultEngine,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let bridge = Arc::new(BridgeClient::new(out_tx));
    engine.set_sink(bridge.clone());

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&msg) else {
                continue;
            };
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    let initialized_sync = Arc::new(AtomicBool::new(false));
    let log_level = Arc::new(Mutex::new("warning".to_string()));
    let supervisor_handle: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(Mutex::new(None));

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();

        match (method, id) {
            (None, Some(resp_id)) => {
                bridge.handle_response(&resp_id, &msg);
            }
            (Some(method), None) => {
                handle_notification(
                    method,
                    msg.get("params").cloned().unwrap_or(Value::Null),
                    &bridge,
                    &engine,
                    &initialized_sync,
                    &supervisor_handle,
                );
            }
            (Some(method), Some(req_id)) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let bridge_c = bridge.clone();
                let engine_c = engine.clone();
                let log_level_c = log_level.clone();
                let method_s = method.to_string();
                tokio::spawn(async move {
                    handle_request(
                        &method_s,
                        req_id,
                        params,
                        &bridge_c,
                        &engine_c,
                        &log_level_c,
                    )
                    .await;
                });
            }
            (None, None) => {}
        }
    }

    let sup = supervisor_handle
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(handle) = sup {
        handle.abort();
        let _ = handle.await;
    }
    engine.shutdown().await;
    engine.clear_sink();
    drop(bridge);
    let _ = writer_task.await;
    Ok(())
}

fn handle_notification(
    method: &str,
    _params: Value,
    bridge: &Arc<BridgeClient>,
    engine: &SaveVaultEngine,
    initialized_sync: &Arc<AtomicBool>,
    supervisor_handle: &Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
) {
    match method {
        "notifications/initialized" => {
            if !initialized_sync.swap(true, Ordering::SeqCst) {
                let bridge_c = bridge.clone();
                let engine_c = engine.clone();
                let sup_c = supervisor_handle.clone();
                tokio::spawn(async move {
                    if bridge_c.is_kotone() {
                        sync_kotone_settings(&bridge_c, &engine_c).await;
                    }
                    engine_c.reconcile_watchers().await;
                    engine_c.sync_state().await;
                    let handle = engine_c.spawn_supervisor();
                    *sup_c.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
                });
            }
        }
        "notifications/kotone/settings_changed" => {
            if bridge.is_kotone() {
                let bridge_c = bridge.clone();
                let engine_c = engine.clone();
                tokio::spawn(async move {
                    sync_kotone_settings(&bridge_c, &engine_c).await;
                    engine_c.reconcile_watchers().await;
                    engine_c.sync_state().await;
                });
            }
        }
        "notifications/kotone/stop" => {}
        _ => {}
    }
}

async fn sync_kotone_settings(bridge: &BridgeClient, engine: &SaveVaultEngine) {
    let mut cfg = engine.config();
    if let Ok(values) = bridge.settings_get().await {
        cfg.apply_kotone_settings(Some(&values));
        engine.update_config(cfg);
    }
}

async fn handle_request(
    method: &str,
    id: Value,
    params: Value,
    bridge: &BridgeClient,
    engine: &SaveVaultEngine,
    log_level: &Mutex<String>,
) {
    match method {
        "initialize" => {
            let has_kotone_cap = params
                .pointer("/capabilities/experimental/kotone")
                .is_some();
            let has_kotone_env = std::env::var("KOTONE_BRIDGE_API").is_ok()
                || std::env::var("KOTONE_PLUGIN_ID").is_ok()
                || std::env::var("KOTONE_PLUGIN_DATA").is_ok();
            if has_kotone_cap || has_kotone_env {
                bridge.enable_kotone();
            }

            bridge.respond(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "logging": {},
                        "extensions": {
                            UI_EXTENSION: {
                                "mimeTypes": [manifest::APP_MIME]
                            }
                        }
                    },
                    "serverInfo": {
                        "name": NAME,
                        "title": "存档时间机",
                        "version": VERSION,
                        "description": "单机游戏存档自动快照、运行期监听、坏档/空档异常检测与 100% 可逆安全回滚",
                        "websiteUrl": "https://github.com/l1veIn/kotone-plugin-save-vault",
                        "icons": [{"src": icon_data_uri(), "mimeType": "image/svg+xml"}]
                    },
                    "instructions": INSTRUCTIONS
                }),
            );
        }
        "ping" => {
            bridge.respond(id, json!({}));
        }
        "logging/setLevel" => {
            if let Some(lvl) = params.get("level").and_then(Value::as_str) {
                *log_level.lock().unwrap_or_else(|p| p.into_inner()) = lvl.to_string();
            }
            bridge.respond(id, json!({}));
        }
        "tools/list" => {
            bridge.respond(id, json!({ "tools": manifest::tools_list() }));
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                bridge.respond_error(id, -32602, "missing tool name");
                return;
            };
            let args = params
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            match tools::call(engine, name, &args).await {
                Some(outcome) => bridge.respond(id, tools::result_to_mcp_json(outcome)),
                None => bridge.respond_error(id, -32602, format!("unknown tool: {name}")),
            }
        }
        "resources/list" => {
            bridge.respond(
                id,
                json!({
                    "resources": [
                        {
                            "uri": manifest::HOME_URI,
                            "name": "save-vault-home",
                            "title": "存档时间机",
                            "description": "存档时间机仪表盘：绑定存档目录、快照时间线、运行期监听状态与安全回滚",
                            "mimeType": manifest::APP_MIME
                        },
                        {
                            "uri": manifest::URI,
                            "name": "kotone-manifest",
                            "title": "Kotone 清单",
                            "description": "Kotone 插件标准 0.2 清单：工具、事件、状态、页面与设置",
                            "mimeType": manifest::MIME
                        }
                    ]
                }),
            );
        }
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                bridge.respond_error(id, -32602, "missing resource uri");
                return;
            };
            match uri {
                manifest::HOME_URI => {
                    bridge.respond(
                        id,
                        json!({
                            "contents": [{
                                "uri": manifest::HOME_URI,
                                "mimeType": manifest::APP_MIME,
                                "text": manifest::home_html(VERSION),
                                "_meta": { "ui": { "prefersBorder": true } }
                            }]
                        }),
                    );
                }
                manifest::URI => {
                    bridge.respond(
                        id,
                        json!({
                            "contents": [{
                                "uri": manifest::URI,
                                "mimeType": manifest::MIME,
                                "text": manifest::text()
                            }]
                        }),
                    );
                }
                other => {
                    bridge.respond_error(id, -32002, format!("resource not found: {other}"));
                }
            }
        }
        other => {
            bridge.respond_error(id, -32601, format!("method not found: {other}"));
        }
    }
}
