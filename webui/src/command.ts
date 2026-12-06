export type ConfigPair = readonly [key: string, value: string];

export type CommandResult =
  | { ok: true; data: unknown }
  | { ok: false; code: string; message: string };

export type ConfigPairValidation =
  | { ok: true; args: string[] }
  | { ok: false; code: string; message: string };

const CONFIG_VALUE_RULES: Readonly<Record<string, RegExp>> = {
  "thermal.tighten_temp": /^\d+(?:\.\d+)?$/,
  "thermal.relax_temp": /^\d+(?:\.\d+)?$/,
  "thermal.ramp_span": /^\d+(?:\.\d+)?$/,
  "thermal.tighten_power_w": /^\d+(?:\.\d+)?$/,
  "control.target_power_w": /^\d+(?:\.\d+)?$/,
  "limit.full_enabled": /^(?:true|false)$/,
  "limit.full_after_cycles": /^\d+$/,
  "limit.full_interval_days": /^\d+$/,
  "limit.sync_display": /^(?:true|false)$/,
  "limit.follow_soc": /^(?:true|false)$/,
  "night.enabled": /^(?:true|false)$/,
  "night.start": /^(?:[01]\d|2[0-3]):[0-5]\d$/,
  "night.end": /^(?:[01]\d|2[0-3]):[0-5]\d$/,
  "night.mode": /^(?:conservative|official|turbo|custom)$/,
};

/**
 * Validate WebUI-writable settings and preserve each key/value as one CLI argv.
 * Adding a new WebUI write requires an explicit key and value rule here.
 */
export function validateConfigPairs(
  pairs: readonly ConfigPair[],
): ConfigPairValidation {
  if (!Array.isArray(pairs)) {
    return { ok: false, code: "E_TYPE", message: "配置必须是键值对数组" };
  }

  const seen = new Set<string>();
  const args: string[] = [];
  for (const pair of pairs) {
    if (!Array.isArray(pair) || pair.length !== 2) {
      return { ok: false, code: "E_TYPE", message: "配置项必须是一个键值对" };
    }
    const [key, value] = pair;
    if (typeof key !== "string" || typeof value !== "string") {
      return { ok: false, code: "E_TYPE", message: "配置键和值必须是字符串" };
    }
    const rule = Object.prototype.hasOwnProperty.call(CONFIG_VALUE_RULES, key)
      ? CONFIG_VALUE_RULES[key]
      : undefined;
    if (!rule) {
      return {
        ok: false,
        code: "E_TYPE",
        message: `WebUI 未开放配置键：${key.slice(0, 80)}`,
      };
    }
    if (!rule.test(value)) {
      return {
        ok: false,
        code: "E_RANGE",
        message: `配置值格式不符合 WebUI 规则：${key}`,
      };
    }
    if (seen.has(key)) {
      return {
        ok: false,
        code: "E_TYPE",
        message: `批量配置含重复键：${key}`,
      };
    }
    seen.add(key);
    args.push(`${key}=${value}`);
  }

  return { ok: true, args };
}

/** POSIX-shell quote one argument; NUL cannot be represented in an exec string. */
export function quoteShellArg(value: string): string {
  if (typeof value !== "string" || value.includes("\0")) {
    throw new TypeError("shell 参数必须是无 NUL 的字符串");
  }
  return `'${value.replace(/'/g, "'\\''")}'`;
}

/** Quote the executable and every argument independently for `sh -c`. */
export function buildShellCommand(
  executable: string,
  args: readonly string[],
): string {
  if (!executable.startsWith("/") || executable.includes("\0")) {
    throw new TypeError("shell 可执行文件必须是绝对路径");
  }
  return [executable, ...args].map(quoteShellArg).join(" ");
}

/** Parse the default ctl JSON envelope without treating arbitrary stderr as JSON. */
export function parseCtlOutput(
  stdout: string,
  stderr: string,
  errno: number,
): CommandResult {
  const out = stdout.trim();
  const err = stderr.trim();

  if (errno === 0) {
    if (!out) {
      return {
        ok: false,
        code: "E_INTERNAL",
        message: err || "后端无输出（退出码 0）",
      };
    }
    return parseEnvelope(out);
  }

  for (const candidate of [err, out]) {
    if (!candidate) continue;
    const parsed = parseErrorEnvelope(candidate);
    if (parsed) return parsed;
  }

  const detail = err || out;
  if (detail) {
    return {
      ok: false,
      code: "E_INTERNAL",
      message: `后端命令失败（退出码 ${errno}）：${detail.slice(0, 160)}`,
    };
  }
  return {
    ok: false,
    code: "E_INTERNAL",
    message:
      errno === 127
        ? "找不到 ctl 入口（模块是否安装完整？）"
        : `后端无输出（退出码 ${errno}）`,
  };
}

/** Local hyperpower commands return bare JSON rather than the ctl envelope. */
export function parseLocalOutput(
  stdout: string,
  stderr: string,
  errno: number,
): CommandResult {
  const out = stdout.trim();
  const err = stderr.trim();
  if (errno !== 0) {
    return {
      ok: false,
      code: "E_INTERNAL",
      message:
        err || out || `本地命令失败（退出码 ${errno}）`,
    };
  }
  if (!out) {
    return {
      ok: false,
      code: "E_INTERNAL",
      message: err || "本地命令无输出（退出码 0）",
    };
  }
  try {
    return { ok: true, data: JSON.parse(out) as unknown };
  } catch {
    return {
      ok: false,
      code: "E_INTERNAL",
      message: `响应不是合法 JSON：${out.slice(0, 120)}`,
    };
  }
}

function parseErrorEnvelope(raw: string): CommandResult | null {
  let value: unknown;
  try {
    value = JSON.parse(raw) as unknown;
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return null;
  }
  const record = value as Record<string, unknown>;
  if (record.ok !== false) return null;
  return {
    ok: false,
    code: typeof record.code === "string" ? record.code : "E_INTERNAL",
    message: typeof record.msg === "string" ? record.msg : "未知错误",
  };
}

function parseEnvelope(raw: string): CommandResult {
  let value: unknown;
  try {
    value = JSON.parse(raw) as unknown;
  } catch {
    return {
      ok: false,
      code: "E_INTERNAL",
      message: `响应不是合法 JSON：${raw.slice(0, 120)}`,
    };
  }

  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return { ok: false, code: "E_INTERNAL", message: "响应缺少 ok 字段" };
  }
  const record = value as Record<string, unknown>;
  if (record.ok === true) {
    return { ok: true, data: record.data ?? {} };
  }
  if (record.ok === false) {
    return {
      ok: false,
      code: typeof record.code === "string" ? record.code : "E_INTERNAL",
      message: typeof record.msg === "string" ? record.msg : "未知错误",
    };
  }
  return { ok: false, code: "E_INTERNAL", message: "响应缺少 ok 字段" };
}

/** Decode CLI `set` arguments for the browser-only mock implementation. */
export function parseConfigArgs(parts: readonly string[]): [string, string][] {
  if (parts[0] !== "set") return [];
  const encoded =
    parts[1] === "--batch"
      ? parts.slice(2)
      : [`${parts[1] ?? ""}=${parts[2] ?? ""}`];
  const pairs: [string, string][] = [];
  for (const pair of encoded) {
    const delimiter = pair.indexOf("=");
    if (delimiter <= 0) continue;
    pairs.push([pair.slice(0, delimiter), pair.slice(delimiter + 1)]);
  }
  return pairs;
}
