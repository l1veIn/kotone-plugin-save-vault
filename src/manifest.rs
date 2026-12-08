//! Kotone 插件清单（标准 0.2）与工具/页面元数据。

use serde_json::{json, Value};

pub const URI: &str = "kotone://manifest";
pub const MIME: &str = "application/json";
pub const APP_MIME: &str = "text/html;profile=mcp-app";
pub const HOME_URI: &str = "ui://save-vault/home";

pub const TOML: &str = include_str!("../plugin.toml");
pub const EN_MESSAGES: &str = include_str!("../messages/en.json");
const HOME_HTML_TEMPLATE: &str = include_str!("../app/home.html");

/// 解析 `plugin.toml` 为 JSON 清单。
pub fn manifest() -> Value {
    let table: toml::Value = toml::from_str(TOML).expect("plugin.toml 应当是合法 TOML");
    serde_json::to_value(&table).expect("plugin.toml 应当能转成 JSON")
}

/// `kotone://manifest` 资源的格式化 JSON 文本。
pub fn text() -> String {
    serde_json::to_string_pretty(&manifest()).expect("清单应当能序列化为 JSON")
}

/// 从 `plugin.toml` 生成 MCP `tools/list` 工具数组，保证名称、说明、参数 Schema 完全一致。
pub fn tools_list() -> Vec<Value> {
    let m = manifest();
    let Some(tools) = m.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    tools
        .iter()
        .map(|t| {
            let name = t["name"].as_str().unwrap_or_default();
            let title = t["title"].as_str().unwrap_or(name);
            let description = t["description"].as_str().unwrap_or_default();
            let effect = t["effect"].as_str().unwrap_or("read");
            let read_only = effect == "read";
            let input_schema = t
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            json!({
                "name": name,
                "title": title,
                "description": description,
                "inputSchema": input_schema,
                "annotations": {
                    "title": title,
                    "readOnlyHint": read_only,
                    "destructiveHint": false,
                    "idempotentHint": read_only,
                    "openWorldHint": false
                }
            })
        })
        .collect()
}

/// 渲染 `ui://save-vault/home` HTML（注入版本号与内嵌 `messages/en.json`）。
pub fn home_html(version: &str) -> String {
    let escaped_en = EN_MESSAGES.trim().replace("</", "<\\/");
    HOME_HTML_TEMPLATE
        .replace("{{VERSION}}", version)
        .replace("{{EN_MESSAGES}}", &escaped_en)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_name(id: &str, s: &str) -> bool {
        let Some((prefix, rest)) = s.split_once('.') else {
            return false;
        };
        prefix == id
            && !rest.is_empty()
            && rest.split('.').all(|seg| {
                let mut chars = seg.chars();
                chars.next().is_some_and(|c| c.is_ascii_lowercase())
                    && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
    }

    fn camel(s: &str) -> bool {
        s.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && s.chars().all(|c| c.is_ascii_alphanumeric())
    }

    #[test]
    fn manifest_matches_kotone_standard_02() {
        let m = manifest();
        assert_eq!(m["manifest_version"], 2);
        assert_eq!(m["kotone"], ">=0.2");
        assert_eq!(m["bridge_api"], 1);
        assert_eq!(m["id"], "save-vault");
        assert_eq!(m["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(m["activation"], "always");

        let id = m["id"].as_str().unwrap();
        let tools = m["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert!(full_name(id, name), "工具名不合规：{name}");
        }
        let events = m["events"].as_array().unwrap();
        assert_eq!(events.len(), 3);
        for event in events {
            let name = event["name"].as_str().unwrap();
            assert!(full_name(id, name), "事件名不合规：{name}");
            let props = event["schema"]["properties"].as_object().unwrap();
            for (field, spec) in props {
                assert!(camel(field), "事件字段 {field} 不是 camelCase");
                assert!(spec["description"].is_string());
            }
        }
        let state_props = m["state"]["schema"]["properties"].as_object().unwrap();
        for key in [
            "boundGamesCount",
            "totalSnapshots",
            "watchingGames",
            "ludusaviAvailable",
            "lastSnapshotAt",
            "lastAnomaly",
            "games",
        ] {
            assert!(state_props.contains_key(key), "缺少状态字段 {key}");
        }
        assert_eq!(m["declares"]["spawn"], json!(["ludusavi.exe"]));
        assert_eq!(m["notices"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn home_html_embeds_version_and_en_messages_without_remote_urls() {
        let html = home_html(env!("CARGO_PKG_VERSION"));
        assert!(html.contains(env!("CARGO_PKG_VERSION")));
        assert!(!html.contains("{{VERSION}}"));
        assert!(!html.contains("{{EN_MESSAGES}}"));
        assert!(html.contains("Save Vault"));
        for bad in ["http://", "https://", "src=\"//", "<link"] {
            assert!(!html.contains(bad), "页面里不应包含外链 {bad}");
        }
    }

    #[test]
    fn no_banned_glossary_terms_in_user_facing_files() {
        let banned = [
            "授权",
            "密钥",
            "API Key",
            "API 密钥",
            "凭据",
            "脚本",
            "会话",
            "推送",
            "离线",
            "云端",
            "AI 助手",
            "TTS",
            "ASR",
            "快捷键",
        ];
        let files = [
            ("plugin.toml", TOML),
            ("messages/en.json", EN_MESSAGES),
            (
                "messages/zh-CN.json",
                include_str!("../messages/zh-CN.json"),
            ),
            (
                "skills/save-vault/SKILL.md",
                include_str!("../skills/save-vault/SKILL.md"),
            ),
            ("app/home.html", HOME_HTML_TEMPLATE),
            (
                "automations/auto-backup-on-exit.luau",
                include_str!("../automations/auto-backup-on-exit.luau"),
            ),
            (
                "automations/anomaly-guard-alert.luau",
                include_str!("../automations/anomaly-guard-alert.luau"),
            ),
            ("README.md", include_str!("../README.md")),
        ];
        for (name, content) in files {
            for word in banned {
                assert!(!content.contains(word), "{name} 包含禁用术语：{word}");
            }
        }
    }
}
