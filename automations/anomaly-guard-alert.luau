--[[kotone
id = "anomaly-guard-alert"
name = "存档体积异常防覆盖告警"
description = "当检测到游戏存档体积骤降、变空或疑似坏档时，立即发出高优先级语音与红色警示，提醒先核对快照，避免平台同步覆盖正常存档。"
on = { event = ["save-vault.anomaly"] }
default_enabled = true

[[params]]
id = "urgent_speak"
type = "boolean"
label = "紧急语音提醒"
description = "开启后检测到存档异常时立即通过语音高优先级提醒；关闭则仅在悬浮窗展示红色警示行。"
default = true
tags = ["异常", "坏档", "语音"]
]]
local game_name = (type(args.game_name) == "string" and args.game_name ~= "") and args.game_name or tostring(args.game_id or "当前游戏")
local drop_pct = math.floor(tonumber(args.drop_percent) or 0)
local reason = (type(args.reason) == "string" and args.reason ~= "") and args.reason or "存档体积异常下降"

local line_msg = string.format("存档异常告警 · %s 体积骤降 %d%%，切勿直接平台同步覆盖！", game_name, drop_pct)
if args.urgent_speak ~= false then
  say(
    string.format("注意！%s 的存档体积异常变化，下降了百分之 %d，原因：%s。请先打开存档时间机检查，不要让平台同步覆盖正常存档！", game_name, drop_pct, reason),
    { urgency = 2, expires = 20 }
  )
end
line(line_msg, { tone = "bad" })
