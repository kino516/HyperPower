# WebUI 与 CLI 输出约定

WebUI 的 `ctl` 客户端仅使用默认机器输出：成功响应为单行 JSON；失败响应使用 stderr 中的结构化 `{ "ok": false, "code": ..., "msg": ... }`，stdout 为空。客户端解析器见 `src/command.ts`。

CLI 的 `--plain` 与 `--pretty` 是独立的人类展示模式，不属于 WebUI 的机器协议：

- `--plain`：多行 `key=value`。
- `--pretty`：多行缩进 JSON。

因此，单行 JSON 约定只适用于默认输出模式；调用 WebUI / IPC 的程序不得附加 `--plain` 或 `--pretty`。