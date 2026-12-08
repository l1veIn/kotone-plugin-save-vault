--[[kotone
id = "auto-backup-on-exit"
name = "游戏退出后自动备份存档"
description = "检测到游戏退出时，若该游戏已在存档时间机中绑定，自动生成一份带时间戳的归档快照并清理超出上限的旧自动快照。"
on = { event = ["game-library.stopped"] }
default_enabled = true

[[params]]
id = "keep_count"
type = "number"
label = "保留自动快照上限"
description = "游戏退出自动归档后，最多保留的快照数量上限（超出时优先清理最早的自动快照）。"
default = 15
min = 3
max = 100
tags = ["存档", "备份", "退出"]
]]
local game_id = args.game
if type(game_id) ~= "string" or game_id == "" then
  return
end

local games = state("save-vault.games")
if type(games) ~= "table" then
  return
end

local matched = nil
for _, g in ipairs(games) do
  if type(g) == "table" and g.gameId == game_id then
    matched = g
    break
  end
end

if matched == nil then
  return
end

local keep = math.floor(tonumber(args.keep_count) or 15)
local ok, res = pcall(function()
  return tool("save-vault.snapshot", {
    gameId = game_id,
    label = "退出游戏自动归档",
    branch = "main",
    maxKeep = keep
  })
end)

if not ok then
  return
end

local game_name = (type(matched.name) == "string" and matched.name ~= "") and matched.name or game_id
if type(res) == "table" and res.anomaly == true then
  line(string.format("存档时间机 · %s 备份异常，请勿直接触发平台同步覆盖", game_name), { tone = "bad" })
else
  line(string.format("存档时间机 · 已归档 %s 退出快照", game_name), { tone = "good" })
end
