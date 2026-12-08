# kotone-plugin-save-vault

[Kotone](https://github.com/l1veIn/kotone) 的游戏存档时间机插件，遵循 **Kotone 插件标准 0.2**（MCP `2025-11-25` + MCP Apps `2026-01-26`）。

- **纯用户态安全设计**：零内核驱动、不读取游戏内存、不注入任何进程；所有存档均以标准 ZIP（Deflate）压缩归档并计算 SHA-256 校验值；
- **按需运行期监听（`ReadDirectoryChangesW`）**：后台轻量轮询仅针对开启自动监听的已绑定游戏，检测到对应游戏进程启动时按需挂载目录写入监听，带可配置防抖冷却自动快照，游戏退出后自动卸载，零闲置开销；
- **坏档 / 空档 / 骤降异常检测**：每次快照自动对比最近一次健康快照的文件数与总字节数，出现目录变空或体积骤降超过阈值（默认 50%）时立即标红告警并触发 `save-vault.anomaly`，提示玩家切勿触发平台同步覆盖；
- **100% 可逆安全回滚防护**：`save-vault.restore` 强制校验游戏进程未在运行，且在恢复任何文件前自动先为当前存档制作一份 `pre_restore` 保险快照，任何回滚都可无损反悔；
- **候选存档路径探测（内置扫描 + 可选 Ludusavi）**：自带纯 Rust Windows 存档目录扫描器（`Saved Games`、`AppData`、`Documents\My Games`），同时支持隔离调用可选 MIT 开源工具 `ludusavi.exe`（`CREATE_NO_WINDOW`、10 秒超时）；
- **防闪烁时间线面板**：`ui://save-vault/home` 支持就地更新统计卡片与监听状态、表单编辑保护、可折叠使用引导、一键探测绑定、分支快照与安全回滚。

## 功能概览

### 工具（`[[tools]]`）

| 工具 | 影响分级 | 说明 | 参数 |
| --- | --- | --- | --- |
| `save-vault.discover` | `read` | 扫描常见 Windows 存档目录及可选 Ludusavi 候选存档 | `query?` |
| `save-vault.bind_path` | `local` | 绑定或更新游戏存档目录、关联进程名与监听开关 | `gameId`, `savePath`, `name?`, `processName?`, `watchEnabled?` |
| `save-vault.snapshot` | `local` | 创建带标签/分支的压缩快照并自动异常检测与旧自动快照清理 | `gameId`, `label?`, `branch?`, `maxKeep?` |
| `save-vault.list` | `read` | 查看已绑定游戏、监听状态与各游戏历史快照时间线 | `gameId?` |
| `save-vault.restore` | `local` | 校验游戏未运行并先建 `pre_restore` 保险快照后再执行回滚 | `gameId`, `snapshotId` |

### 事件（`[[events]]`）与共享状态（`[state]`）

- `save-vault.autosaved`：运行期 `ReadDirectoryChangesW` 防抖触发自动快照后发出；
- `save-vault.snapshot_created`：手动、自动或回滚前保险快照创建完成时发出；
- `save-vault.anomaly`：检测到存档变空或体积骤降超阈值时发出；
- `[state]`：`boundGamesCount`、`totalSnapshots`、`watchingGames`、`ludusaviAvailable`、`lastSnapshotAt`、`lastAnomaly`、`games`。

### 自带自动化（`automations/`）

- `auto-backup-on-exit.luau`（默认开启）：监听 `game-library.stopped`，游戏退出后立即为已绑定游戏备份一份快照；
- `anomaly-guard-alert.luau`（默认开启）：监听 `save-vault.anomaly`，高优先级语音与红色警示行提醒玩家切勿直接让平台同步覆盖正常存档。

## 许可与外部子进程边界说明

- 本仓库全部 Rust 代码与前端页面均采用 **MIT 许可证**。
- 可选支持的 [Ludusavi](https://github.com/mtkennerly/ludusavi) 采用 MIT 许可，仅在用户配置路径、插件 `bin/ludusavi.exe` 或系统 `PATH` 中存在时以隔离只读子进程（10 秒超时）执行；未安装时自动退化为内置纯 Rust 扫描器。

## 编译与测试

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test -j 4
cargo build --release -j 4
```

---

## English

Local game save time-machine plugin for [Kotone](https://github.com/l1veIn/kotone), built on **MCP 2025-11-25**, **MCP Apps 2026-01-26**, and **Kotone Plugin Standard 0.2**.

- **100% User-Mode Safety**: Zero kernel drivers, no game memory reading, no process injection; ZIP (Deflate) compressed snapshots with SHA-256 verification;
- **On-Demand `ReadDirectoryChangesW` Watcher**: Mounts a cancellable directory watcher only while a bound game's process is actively running, debounces rapid writes into automatic snapshots, and tears down cleanly when the game exits;
- **Corruption & Empty-Save Anomaly Guard**: Compares each snapshot against the latest healthy baseline; flags empty directories or sharp size drops (`> anomaly_drop_percent`, default 50%) and emits `save-vault.anomaly`;
- **100% Reversible Safe Restore**: Refuses to restore while the bound game process is running and automatically creates a `pre_restore` insurance snapshot before restoring any files;
- **Save Discovery (Built-In Scanner + Optional Ludusavi)**: Scans standard Windows save locations (`Saved Games`, `AppData`, `Documents\My Games`) and optionally invokes isolated `ludusavi.exe` (MIT, `CREATE_NO_WINDOW`, 10s timeout) when available;
- **Zero-Flicker MCP App Dashboard**: `ui://save-vault/home` with in-place telemetry updates, edit-safe polling, collapsible Quick Start Guide, and bilingual `zh-CN` / `en` support.
