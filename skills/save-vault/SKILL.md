---
name: save-vault
description: 玩家要备份游戏存档、回滚坏档/死档、建存档分支、自动查找某个游戏的存档位置，或询问最近有没有自动备份、是否安全防覆盖时先读这个技能。
---

# 存档时间机（save-vault）

通过 `save-vault.*` 工具与共享状态表管理单机游戏本地存档快照、按需目录监听、异常检测与 100% 可逆回滚。

## 工具清单

- `save-vault.discover`（只读）：扫描 Windows 常见存档目录（`Saved Games`、`AppData`、`Documents/My Games`）并结合可选外部 `ludusavi.exe` 探测候选游戏存档路径，支持 `query` 关键词过滤。
- `save-vault.bind_path`（本地修改）：绑定或更新游戏的 `gameId`、`name`、`savePath`、`processName` 与 `watchEnabled`，绑定后即可纳入时间机管理。
- `save-vault.snapshot`（本地修改）：立即对指定 `gameId` 打包一份 ZIP 压缩快照，支持 `label`（如“Boss 战前”）、`branch`（如 `main`、`bad-end`）与 `maxKeep`；会自动校验体积骤降或空档异常。
- `save-vault.list`（只读）：查看已绑定游戏、实时监听状态、Ludusavi 可用性、最近异常摘要以及各游戏的完整快照时间线（含 `snapshotId`、`kind`、`branch`、`totalBytes`、`sha256`、`anomaly`）。
- `save-vault.restore`（本地修改）：将指定游戏恢复到目标 `snapshotId`。**强制拒绝在游戏进程运行中执行回滚**，并在覆盖原存档前**自动生成一份 `pre_restore` 保险快照**，保证任何回滚 100% 可逆。

## 共享状态字段（`state("save-vault.*")`）

- `boundGamesCount`：已绑定游戏数量；
- `totalSnapshots`：全部快照总数；
- `watchingGames`：当前处于运行期监听中的游戏数量；
- `ludusaviAvailable`：外部 `ludusavi.exe` 是否可用；
- `lastSnapshotAt`：最近快照时间；
- `lastAnomaly`：最近一次坏档/空档/体积骤降异常摘要；
- `games`：已绑定游戏概况列表。

## 交互原则

1. 玩家不知道存档在哪时，先调用 `save-vault.discover` 帮助定位，再经玩家确认后调用 `save-vault.bind_path` 绑定。
2. 当 `save-vault.restore` 因“游戏进程仍在运行”拒绝回滚时，直接提示玩家先彻底关闭游戏，切勿绕过校验。
3. 发现 `save-vault.anomaly` 或 `anomaly = true` 时，务必提醒玩家**先在时间机面板核对快照，不要直接触发平台同步覆盖远端正常存档**。
