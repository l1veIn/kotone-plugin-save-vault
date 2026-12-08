//! `kotone-plugin-save-vault.exe`：基于 MCP 2025-11-25 的纯用户态游戏存档时间机插件。

use std::sync::Arc;

use kotone_plugin_save_vault::bridge;
use kotone_plugin_save_vault::engine::SaveVaultEngine;
use kotone_plugin_save_vault::model::{PluginConfig, SysinfoProcessChecker};
use kotone_plugin_save_vault::vault;

const HELP: &str = "kotone-plugin-save-vault：存档时间机插件（MCP 2025-11-25）。
由 MCP 宿主（如 Kotone）经标准输入输出启动。
纯用户态管理游戏存档压缩快照、运行期 ReadDirectoryChangesW 监听、异常检测与 100% 可逆安全回滚。";

#[tokio::main]
async fn main() {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version" | "-V") => {
            println!("{} {}", bridge::NAME, bridge::VERSION);
            return;
        }
        Some("--help" | "-h") => {
            println!("{HELP}");
            return;
        }
        Some(other) => {
            eprintln!("不认识的参数：{other}\n\n{HELP}");
            std::process::exit(2);
        }
        None => {}
    }

    let vault_root = vault::resolve_vault_root();
    let checker = Arc::new(SysinfoProcessChecker);
    let engine = SaveVaultEngine::new(vault_root, PluginConfig::default(), checker);
    if let Err(err) = bridge::serve_stdio(engine).await {
        eprintln!("MCP 服务运行失败：{err}");
        std::process::exit(1);
    }
}
