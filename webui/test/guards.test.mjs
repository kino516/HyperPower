import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

import {
  buildShellCommand,
  parseConfigArgs,
  parseCtlOutput,
  parseLocalOutput,
  quoteShellArg,
  validateConfigPairs,
} from "../src/command.ts";
import { stripCrossoriginAttributes } from "../src/crossorigin.ts";
import { mockRecords } from "../src/mock-records.ts";
import { shouldShowTightenPower, usesCurveLaw } from "../src/thermal-law.ts";
import {
  compareStyleDefinitions,
  extractStyleBlocks,
  findVueFiles as findStyleVueFiles,
} from "../check-style-dup.mjs";
import {
  analyzeComponentImports,
  findVueFiles as findComponentVueFiles,
  usedComponents,
} from "../check-component-import.mjs";
import {
  analyzeHtmlComments,
  countDashes,
  scanComments,
} from "../check-html-comment.mjs";

test("shell command quotes executable and each argv independently", () => {
  assert.equal(quoteShellArg("simple"), "'simple'");
  assert.equal(quoteShellArg("two words"), "'two words'");
  assert.equal(quoteShellArg("it's"), "'it'\\''s'");
  assert.equal(
    buildShellCommand("/data/adb/modules/hyper power/bin/ctl", [
      "set",
      "--batch",
      "night.start=22:30",
      "name=it's data; echo unsafe",
    ]),
    "'/data/adb/modules/hyper power/bin/ctl' 'set' '--batch' 'night.start=22:30' 'name=it'\\''s data; echo unsafe'",
  );
  assert.throws(() => buildShellCommand("relative/ctl", []), TypeError);
  assert.throws(() => quoteShellArg("bad\0arg"), TypeError);
});

test("config writes are allowlisted, validated, and kept as separate argv", () => {
  assert.deepEqual(
    validateConfigPairs([
      ["thermal.tighten_temp", "44"],
      ["thermal.relax_temp", "42"],
      ["night.mode", "turbo"],
    ]),
    {
      ok: true,
      args: [
        "thermal.tighten_temp=44",
        "thermal.relax_temp=42",
        "night.mode=turbo",
      ],
    },
  );
  assert.equal(validateConfigPairs([["admin.shell", "true"]]).ok, false);
  assert.equal(validateConfigPairs([["toString", "x"]]).ok, false);
  assert.equal(validateConfigPairs([["night.start", "25:00"]]).ok, false);
  assert.equal(
    validateConfigPairs([
      ["thermal.tighten_temp", "44"],
      ["thermal.tighten_temp", "45"],
    ]).ok,
    false,
  );
  assert.deepEqual(
    parseConfigArgs([
      "set",
      "--batch",
      "night.start=22:30",
      "night.mode=custom",
      "some.value=a=b",
    ]),
    [
      ["night.start", "22:30"],
      ["night.mode", "custom"],
      ["some.value", "a=b"],
    ],
  );
});

test("ctl parser reads structured stderr failures and reports plain stderr", () => {
  assert.deepEqual(
    parseCtlOutput('{"ok":true,"data":{"value":7}}', "", 0),
    { ok: true, data: { value: 7 } },
  );
  assert.deepEqual(
    parseCtlOutput(
      "",
      '{"ok":false,"code":"E_RANGE","msg":"limit is out of range"}',
      2,
    ),
    { ok: false, code: "E_RANGE", message: "limit is out of range" },
  );
  const plain = parseCtlOutput("", "permission denied by fixture", 1);
  assert.equal(plain.ok, false);
  if (!plain.ok) assert.match(plain.message, /permission denied by fixture/);
  const empty = parseCtlOutput("", "", 127);
  assert.equal(empty.ok, false);
  if (!empty.ok) assert.match(empty.message, /找不到 ctl/);
  const malformed = parseCtlOutput("not-json", "", 0);
  assert.equal(malformed.ok, false);
  if (!malformed.ok) assert.match(malformed.message, /合法 JSON/);
});

test("local command parser preserves bare JSON and nonzero exit failures", () => {
  assert.deepEqual(parseLocalOutput('{"detected":true}', "", 0), {
    ok: true,
    data: { detected: true },
  });
  const result = parseLocalOutput("", "probe failed", 1);
  assert.equal(result.ok, false);
  if (!result.ok) assert.equal(result.message, "probe failed");
});

test("curve law hides tighten-power setting without changing other laws", () => {
  assert.equal(usesCurveLaw("curve"), true);
  assert.equal(shouldShowTightenPower("curve"), false);
  assert.equal(shouldShowTightenPower("ramp"), true);
  assert.equal(shouldShowTightenPower(undefined), true);
});

test("records mock uses the backend list and clear response shapes", () => {
  const list = mockRecords("list");
  assert.deepEqual(Object.keys(list).sort(), ["kept", "scope"]);
  const cleared = mockRecords("clear");
  assert.deepEqual(Object.keys(cleared).sort(), [
    "cleared",
    "kept",
    "note",
    "scope",
  ]);
  assert.equal(cleared.cleared, true);
  assert.ok(cleared.note.length > 0);
  assert.deepEqual(list.scope, cleared.scope);
  assert.deepEqual(list.kept, cleared.kept);
});

test("crossorigin plugin strips bare and valued attributes only", () => {
  const html =
    '<script type="module" crossorigin="anonymous" src="app.js"></script>' +
    '<link rel="modulepreload" crossorigin=use-credentials href="dep.js">' +
    '<script crossorigin src="bare.js"></script>' +
    '<i data-crossorigin="keep"></i>';
  const stripped = stripCrossoriginAttributes(html);
  assert.doesNotMatch(stripped, /\s+crossorigin(?:\s|=|\/|>)/i);
  assert.match(stripped, /data-crossorigin="keep"/);
  assert.match(stripped, /src="app\.js"/);
  assert.match(stripped, /href="dep\.js"/);
});

test("style checker parses compound selectors, nested at-rules, and scoped blocks", () => {
  const theme = `
    .panel > .field, .panel:has(.focus) { color: red; }
    @media (min-width: 700px) { .grid__cell:hover { margin: 0; } }
    [data-label=".not-a-class"] { color: blue; }
  `;
  const page = `
    @media (min-width: 700px) { .grid__cell:hover { margin:0; } }
    .panel>.field, .panel:has(.focus) { color:red }
  `;
  const compared = compareStyleDefinitions(theme, page);
  assert.deepEqual(compared.identical.sort(), [
    ".grid__cell:hover",
    ".panel>.field,.panel:has(.focus)",
  ]);
  assert.deepEqual(compared.different, []);
  assert.equal(compared.theme.has('[data-label=".not-a-class"]'), false);
  const different = compareStyleDefinitions(".card { color:red; }", ".card{color:blue}");
  assert.deepEqual(different.different, [".card"]);
  const contextual = compareStyleDefinitions(".card { color:red; }", ".list .card{color:red}");
  assert.deepEqual(contextual.different, [".list .card"]);
  assert.deepEqual(
    extractStyleBlocks('<template></template><style scoped>.a { color:red }</style><style lang="css">.b{}</style>'),
    [".a { color:red }", ".b{}"],
  );
});

test("style and component checkers recurse into nested Vue directories", () => {
  const root = mkdtempSync(join(tmpdir(), "hyperpower-checker-"));
  const pages = join(root, "src", "pages");
  mkdirSync(join(pages, "nested"), { recursive: true });
  writeFileSync(join(pages, "One.vue"), "<template></template>");
  writeFileSync(join(pages, "nested", "Two.vue"), "<template></template>");
  try {
    assert.equal(findStyleVueFiles(pages).length, 2);
    assert.equal(findComponentVueFiles(join(root, "src")).length, 2);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("component checker parses attributed roots, slots, aliases, and comments", () => {
  const source = `
    <template id="root" lang="html">
      <!-- <GhostComponent /> -->
      <section><TextAlias /><PanelCard><template #footer><MiuixButton /></template></PanelCard></section>
    </template>
    <script setup lang="ts">
      import { MiuixText as TextAlias, MiuixButton } from "miuix-vue";
      import PanelCard from "./PanelCard.vue";
    </script>
  `;
  assert.deepEqual(analyzeComponentImports(source).missing, []);
  assert.deepEqual(
    analyzeComponentImports(
      '<template id="root"><MiuixSwitch /></template><script setup>const ready = true;</script>',
    ).missing,
    ["MiuixSwitch"],
  );
  assert.deepEqual([...usedComponents("<!-- <Ghost /> --><MiuixText />")], [
    "MiuixText",
  ]);
});

test("HTML comment parser handles multiple, malformed, and unclosed comments", () => {
  assert.equal(countDashes("--"), 1);
  assert.equal(countDashes("---"), 2);
  assert.equal(scanComments("before -- text <!-- clean --> after").length, 1);
  const clean = analyzeHtmlComments("<p>-- outside comment</p><!-- clean -->");
  assert.equal(clean.violations.length, 0);
  const invalid = analyzeHtmlComments("<!-- one --- two --><!-- unclosed");
  assert.equal(invalid.comments.length, 2);
  assert.equal(invalid.violations[0].reason, "double-hyphen");
  assert.equal(invalid.violations[0].count, 2);
  assert.equal(invalid.violations[1].reason, "unterminated");
});
