/** 检查 WebUI 入口 HTML 注释中 HTML 规范禁止的连续连字符。 */

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const DASH = String.fromCharCode(45, 45);
const END = DASH + ">";

/** Count overlapping `--` pairs, so `---` is two violations. */
export function countDashes(value) {
  let count = 0;
  let offset = 0;
  for (;;) {
    const index = value.indexOf(DASH, offset);
    if (index < 0) return count;
    count += 1;
    offset = index + 1;
  }
}

/** Scan complete and unterminated HTML comments, preserving source offsets. */
export function scanComments(html) {
  const comments = [];
  let position = 0;
  for (;;) {
    const start = html.indexOf("<!--", position);
    if (start < 0) break;
    const end = html.indexOf(END, start + 4);
    if (end < 0) {
      comments.push({ index: start, inner: html.slice(start + 4), closed: false });
      break;
    }
    comments.push({
      index: start,
      inner: html.slice(start + 4, end),
      closed: true,
    });
    position = end + END.length;
  }
  return comments;
}

export function analyzeHtmlComments(html) {
  const comments = scanComments(html);
  const violations = [];
  comments.forEach((comment, index) => {
    if (!comment.closed) {
      violations.push({ index: index + 1, reason: "unterminated", comment });
      return;
    }
    const count = countDashes(comment.inner);
    if (count > 0) {
      violations.push({ index: index + 1, reason: "double-hyphen", count, comment });
    }
  });
  return { comments, violations };
}

export function runHtmlCommentCheck(
  target = join(HERE, "index.html"),
  log = console.log,
  error = console.error,
) {
  let html;
  try {
    html = readFileSync(target, "utf8");
  } catch (cause) {
    error(`✗ 读不到 ${target}：${cause instanceof Error ? cause.message : String(cause)}`);
    return { failed: true, comments: [], violations: [] };
  }

  const { comments, violations } = analyzeHtmlComments(html);
  log(`检查 ${target}`);
  log(`发现 ${comments.length} 个 HTML 注释\n`);
  for (const violation of violations) {
    const { comment, index } = violation;
    const label = `注释 #${index}（偏移 ${comment.index}）`;
    if (violation.reason === "unterminated") {
      error(`✗ ${label}：未闭合（缺少结束标记）`);
      continue;
    }
    const at = comment.inner.indexOf(DASH);
    const snippet = comment.inner
      .slice(Math.max(0, at - 30), Math.max(0, at - 30) + 70)
      .replace(/\r?\n/g, " / ");
    error(`✗ ${label}：含 ${violation.count} 处连续连字符（HTML 规范禁止）`);
    error(`    位置 ${at}：${snippet}`);
    error("    → 这会让解析器吞掉后续标签（如注入的 script），界面白屏");
    error("    → 把说明移到 docs/12-WebUI入口文件说明.md，源文件里不留注释");
  }
  if (comments.length === 0) log("（无注释 —— 这是推荐状态）");
  log();
  if (violations.length) error("✗ 检查未通过");
  else log("✓ 检查通过");
  return { failed: violations.length > 0, comments, violations };
}

const isMain =
  process.argv[1] !== undefined &&
  pathToFileURL(process.argv[1]).href === import.meta.url;
if (isMain && runHtmlCommentCheck().failed) process.exitCode = 1;
