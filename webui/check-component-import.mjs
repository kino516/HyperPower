/** 检查 Vue SFC 模板中使用的大驼峰组件是否有本地绑定。 */

import { readFileSync, readdirSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { NodeTypes, parse as parseTemplate } from "@vue/compiler-dom";
import { parse as parseSfc } from "vue/compiler-sfc";

const HERE = dirname(fileURLToPath(import.meta.url));
const BUILTIN = new Set([
  "Transition",
  "TransitionGroup",
  "KeepAlive",
  "Teleport",
  "Suspense",
  "component",
  "slot",
  "template",
]);

export function findVueFiles(directory) {
  const out = [];
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) out.push(...findVueFiles(path));
    else if (entry.isFile() && entry.name.endsWith(".vue")) out.push(path);
  }
  return out.sort();
}

/** Parse complete SFC blocks, including `<template lang="html">` or other attrs. */
export function parseSfcBlocks(source, filename = "<component.vue>") {
  const result = parseSfc(source, { filename });
  return {
    descriptor: result.descriptor,
    errors: result.errors.map((error) =>
      error instanceof Error ? error.message : String(error),
    ),
  };
}

function collectPascalCaseTags(nodes, out) {
  for (const node of nodes) {
    if (node.type === NodeTypes.ELEMENT) {
      if (/^[A-Z]/.test(node.tag) && !BUILTIN.has(node.tag)) out.add(node.tag);
      collectPascalCaseTags(node.children ?? [], out);
    } else if (node.type === NodeTypes.IF) {
      for (const branch of node.branches) {
        collectPascalCaseTags(branch.children ?? [], out);
      }
    } else if (node.type === NodeTypes.FOR) {
      collectPascalCaseTags(node.children ?? [], out);
    }
  }
}

/** Component tags in the parsed Vue template; comments and text are ignored. */
export function usedComponents(template) {
  const ast = parseTemplate(template, { comments: true });
  const out = new Set();
  collectPascalCaseTags(ast.children, out);
  return out;
}

export function hasBinding(script, name) {
  const escapedName = name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const namedImports = script.matchAll(
    /import\s*(?:type\s*)?\{([^}]*)\}\s*from\s*["'][^"']+["']/g,
  );
  for (const match of namedImports) {
    for (const part of match[1].split(",")) {
      const alias = part.trim().split(/\s+as\s+/);
      if ((alias[1] ?? alias[0]).trim() === name) return true;
    }
  }
  if (
    new RegExp(`\\bimport\\s+${escapedName}\\s*(?:,|\\s+from\\b)`).test(script)
  ) {
    return true;
  }
  return (
    new RegExp(`\\b(?:const|let|function|class)\\s+${escapedName}\\b`).test(
      script,
    ) || new RegExp(`\\b${escapedName}\\s*=`).test(script)
  );
}

export function analyzeComponentImports(source, filename = "<component.vue>") {
  const { descriptor, errors } = parseSfcBlocks(source, filename);
  if (errors.length) return { errors, missing: [] };
  const template = descriptor.template?.content ?? "";
  const script = [descriptor.script?.content, descriptor.scriptSetup?.content]
    .filter(Boolean)
    .join("\n");
  const missing = [...usedComponents(template)].filter(
    (name) => !hasBinding(script, name),
  );
  return { errors: [], missing };
}

export function runComponentCheck(rootDir = HERE, log = console.log) {
  const problems = [];
  for (const file of findVueFiles(join(rootDir, "src"))) {
    const source = readFileSync(file, "utf8");
    const result = analyzeComponentImports(source, file);
    for (const error of result.errors) problems.push({ file, error });
    for (const name of result.missing) problems.push({ file, name });
  }

  if (problems.length) {
    log("✗ Vue 组件检查未通过：\n");
    for (const problem of problems) {
      log(`  ${relative(rootDir, problem.file).replaceAll("\\", "/")}`);
      if (problem.error) log(`    SFC 解析错误：${problem.error}`);
      else log(`    <${problem.name}> —— 没有 import，也没有本地定义`);
    }
    log("\n未导入组件会渲染成未识别的自定义元素。");
  } else {
    log("✓ 组件导入检查通过");
  }
  return { problems };
}

const isMain =
  process.argv[1] !== undefined &&
  pathToFileURL(process.argv[1]).href === import.meta.url;
if (isMain) {
  const { problems } = runComponentCheck();
  if (problems.length) process.exitCode = 1;
}
