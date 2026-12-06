import type { RecordsClearResult, RecordsScopeResult } from "./types";

const SCOPE = [
  "最近事件（含轮转归档）",
  "充电历史（已完成会话）",
  "诊断报告",
  "界面打点日志",
  "开机记录",
  "主日志",
  "守护输出",
];

const KEPT = [
  "config.json（你的全部设置）",
  "device.json（设备档案 —— 清了模块会停止控制充电）",
  "presets.json（预设模板）",
];

/** Browser demo counterpart of `records list` / `records clear`. */
export function mockRecords(sub: string | undefined):
  | RecordsScopeResult
  | RecordsClearResult {
  const scope: RecordsScopeResult = {
    scope: [...SCOPE],
    kept: [...KEPT],
  };
  if ((sub ?? "clear") === "list") return scope;
  return {
    ...scope,
    cleared: true,
    note: "已清空全部记录；正在充电的这一次会继续记录。配置与设备档案未受影响。",
  };
}
