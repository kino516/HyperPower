/**
 * 重复样式检测器
 *
 * 用法：node check-style-dup.mjs
 *
 * 用 PostCSS 解析 `src/theme.css` 与页面 Vue SFC 中的样式块：
 * 完全相同的完整选择器和声明体属于冗余；同名类在不同范围或声明下出现时提示人工复核。
 */

import { readFileSync, readdirSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import postcss from "postcss";
import { parse as parseSfc } from "vue/compiler-sfc";

const HERE = dirname(fileURLToPath(import.meta.url));

function normalizeSelector(selector) {
  return selector
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/\s+/g, " ")
    .replace(/\s*([,>+~])\s*/g, "$1")
    .trim();
}

function classesInSelector(selector) {
  const classes = new Set();
  let squareDepth = 0;
  let quote = "";
  let escaped = false;
  for (let i = 0; i < selector.length; i += 1) {
    const char = selector[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (char === "\\") {
      escaped = true;
      continue;
    }
    if (quote) {
      if (char === quote) quote = "";
      continue;
    }
    if (char === "'" || char === '"') {
      quote = char;
      continue;
    }
    if (char === "[") {
      squareDepth += 1;
      continue;
    }
    if (char === "]") {
      squareDepth = Math.max(0, squareDepth - 1);
      continue;
    }
    if (char !== "." || squareDepth !== 0) continue;

    let index = i + 1;
    let name = "";
    while (index < selector.length) {
      const next = selector[index];
      if (next === "\\" && index + 1 < selector.length) {
        name += selector[index + 1];
        index += 2;
      } else if (/[A-Za-z0-9_-]/.test(next)) {
        name += next;
        index += 1;
      } else {
        break;
      }
    }
    if (name && /^[A-Za-z_-]/.test(name)) classes.add(name);
  }
  return classes;
}

function hasClassSelector(selector) {
  return classesInSelector(selector).size > 0;
}

function normalizeDeclarations(rule) {
  return (rule.nodes ?? [])
    .filter((node) => node.type === "decl")
    .map((node) => `${node.prop}:${node.value}${node.important ? "!important" : ""}`)
    .join(";");
}

/** Parse complete selectors and their direct declaration bodies, including nested at-rules. */
export function styleMap(css, from = "<css>") {
  const root = postcss.parse(css, { from });
  const map = new Map();
  root.walkRules((rule) => {
    const selector = normalizeSelector(rule.selector);
    if (!hasClassSelector(selector)) return;
    const body = normalizeDeclarations(rule);
    if (body && !map.has(selector)) map.set(selector, body);
  });
  return map;
}

export function compareStyleMaps(theme, page) {
  const themeClasses = new Set(
    [...theme.keys()].flatMap((selector) => [...classesInSelector(selector)]),
  );
  const identical = [];
  const different = [];
  const matchingTheme = new Map();
  for (const [selector, body] of page) {
    const pageClasses = classesInSelector(selector);
    if (![...pageClasses].some((name) => themeClasses.has(name))) continue;
    if (theme.has(selector) && theme.get(selector) === body) {
      identical.push(selector);
      continue;
    }
    different.push(selector);
    matchingTheme.set(
      selector,
      [...theme.keys()].filter((themeSelector) =>
        [...classesInSelector(themeSelector)].some((name) => pageClasses.has(name)),
      ),
    );
  }
  return { identical, different, matchingTheme, theme, page };
}

export function compareStyleDefinitions(themeCss, pageCss) {
  return compareStyleMaps(
    styleMap(themeCss, "<theme.css>"),
    styleMap(pageCss, "<page-style>"),
  );
}

export function extractStyleBlocks(sfc, filename = "<component.vue>") {
  const { descriptor, errors } = parseSfc(sfc, { filename });
  if (errors.length) {
    throw new Error(errors.map((error) => String(error)).join("; "));
  }
  return descriptor.styles.map((style) => style.content);
}

/** Recursively collect Vue page files rather than scanning only the first directory level. */
export function findVueFiles(directory) {
  const out = [];
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) out.push(...findVueFiles(path));
    else if (entry.isFile() && entry.name.endsWith(".vue")) out.push(path);
  }
  return out.sort();
}

export function runStyleCheck(rootDir = HERE, log = console.log) {
  const themeCss = readFileSync(join(rootDir, "src/theme.css"), "utf8");
  const theme = styleMap(themeCss, "src/theme.css");
  let duplicateCount = 0;
  let differenceCount = 0;
  log(`共享层（theme.css）定义了 ${theme.size} 个选择器\n`);

  for (const file of findVueFiles(join(rootDir, "src/pages"))) {
    const source = readFileSync(file, "utf8");
    const pageMap = new Map();
    for (const css of extractStyleBlocks(source, file)) {
      for (const [selector, body] of styleMap(css, file)) {
        if (!pageMap.has(selector)) pageMap.set(selector, body);
      }
    }

    const { identical, different, matchingTheme } = compareStyleMaps(theme, pageMap);
    if (!identical.length && !different.length) continue;

    log(`== ${relative(rootDir, file).replaceAll("\\", "/")}`);
    if (identical.length) {
      log("   🔴 与共享层完全相同（应删除，纯冗余）：");
      for (const selector of identical) log(`      ${selector}`);
      duplicateCount += identical.length;
    }
    if (different.length) {
      log("   ⚠️ 同名类定义不同或选择器范围不同（需人工确认是否覆盖）：");
      for (const selector of different) {
        log(`      page ${selector} : ${pageMap.get(selector).slice(0, 90)}`);
        for (const themeSelector of matchingTheme.get(selector) ?? []) {
          log(`      theme ${themeSelector} : ${theme.get(themeSelector).slice(0, 90)}`);
        }
      }
      differenceCount += different.length;
    }
    log("");
  }

  log(`小结：纯重复 ${duplicateCount} 处，潜在同名类重叠 ${differenceCount} 处`);
  if (duplicateCount > 0) {
    log(
      `\n✗ 有 ${duplicateCount} 处定义与共享层完全重复。\n` +
        `  请删掉页面里那一份 —— scoped 样式优先级更高，会覆盖共享层，\n` +
        `  造成"改了 theme.css 却没生效"的假象。`,
    );
  } else {
    log("✓ 无重复定义");
  }
  return { duplicateCount, differenceCount };
}

const isMain =
  process.argv[1] !== undefined &&
  pathToFileURL(process.argv[1]).href === import.meta.url;
if (isMain) {
  const { duplicateCount } = runStyleCheck();
  if (duplicateCount > 0) process.exitCode = 1;
}
