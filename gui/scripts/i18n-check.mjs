#!/usr/bin/env node
// Checks Orca's translations against the code: `npm run i18n:check`.
//
// It reads every t(), tn() and msg() call in src/ and every src/lib/locales/*.json,
// and fails (exit 1) when:
//   - a call's text isn't a plain string ("t(`Started ${name}`)": use params);
//   - a call's params don't match the text's {placeholders};
//   - a translation drops, adds or renames a placeholder;
//   - a plural entry has forms the language doesn't have, or lacks "other";
//   - a language file has keys the code no longer uses. `--prune` removes them.
// It also reports how much of each language is translated.
//
//   npm run i18n:check
//   npm run i18n:check -- --prune            remove unused keys from the files
//   npm run i18n:check -- --missing de       print de's untranslated strings as JSON, to translate
//   npm run i18n:check -- --keys             print every key the code uses, as JSON

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const SRC = path.join(root, "src");
const LOCALES = path.join(SRC, "lib", "locales");
const args = process.argv.slice(2);
const prune = args.includes("--prune");
const missingFor = args.includes("--missing") ? args[args.indexOf("--missing") + 1] : null;
const printKeys = args.includes("--keys");

const errors = [];
const error = (where, text) => errors.push(`${where}: ${text}`);
const placeholders = (s) => new Set([...s.matchAll(/\{(\w+)\}/g)].map((m) => m[1]));
const same = (a, b) => a.size === b.size && [...a].every((x) => b.has(x));
const list = (set) => [...set].map((p) => `{${p}}`).join(", ") || "none";

/** key -> { plural: boolean, one?: string, where: string[] } */
const keys = new Map();

function addKey(key, where, plural, one) {
  const k = keys.get(key) ?? { plural: false, where: [] };
  if (keys.has(key) && k.plural !== plural) {
    error(where, `"${key}" is used both with t() and as tn()'s plural; give one of them other words`);
  }
  k.plural = plural;
  if (one !== undefined) k.one = one;
  k.where.push(where);
  keys.set(key, k);
}

function files(dir) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) return e.name === "locales" ? [] : files(p);
    return /\.tsx?$/.test(e.name) && !/\.d\.ts$/.test(e.name) ? [p] : [];
  });
}

/** Names this file imports from lib/i18n, as local name -> exported name; `<T>` as "T". */
function i18nImports(sf) {
  const out = new Map();
  for (const st of sf.statements) {
    if (!ts.isImportDeclaration(st) || !ts.isStringLiteral(st.moduleSpecifier)) continue;
    if (/(^|\/)components\/T$|^\.\/T$/.test(st.moduleSpecifier.text) && st.importClause?.name) {
      out.set(st.importClause.name.text, "T");
      continue;
    }
    if (!/(^|\/)i18n$/.test(st.moduleSpecifier.text)) continue;
    const named = st.importClause?.namedBindings;
    if (named && ts.isNamedImports(named)) {
      for (const el of named.elements) out.set(el.name.text, (el.propertyName ?? el.name).text);
    }
  }
  return out;
}

const literal = (node) =>
  node && (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) ? node.text : null;

function checkParams(where, text, extra, node) {
  if (!node) {
    const missing = [...placeholders(text)].filter((p) => !extra.has(p));
    if (missing.length) error(where, `"${text}" has ${list(new Set(missing))} but no params`);
    return;
  }
  if (!ts.isObjectLiteralExpression(node)) return; // A variable: can't check.
  const given = new Set(extra);
  for (const prop of node.properties) {
    if (ts.isSpreadAssignment(prop)) return; // Can't tell what a spread brings.
    const name = prop.name && (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name)) ? prop.name.text : null;
    if (name) given.add(name);
  }
  const want = placeholders(text);
  for (const p of want) if (!given.has(p)) error(where, `"${text}" needs {${p}}, which the params don't give`);
  for (const p of given) if (!want.has(p) && !extra.has(p)) error(where, `"${text}" has no {${p}}, which the params give`);
}

for (const file of files(SRC)) {
  if (file === path.join(SRC, "lib", "i18n.ts")) continue;
  const source = fs.readFileSync(file, "utf8");
  const sf = ts.createSourceFile(file, source, ts.ScriptTarget.Latest, true, file.endsWith("x") ? ts.ScriptKind.TSX : ts.ScriptKind.TS);
  const imports = i18nImports(sf);
  if (!imports.size) continue;
  const rel = path.relative(root, file);
  const visit = (node) => {
    if ((ts.isJsxSelfClosingElement(node) || ts.isJsxOpeningElement(node)) && ts.isIdentifier(node.tagName) &&
        imports.get(node.tagName.text) === "T") {
      const where = `${rel}:${sf.getLineAndCharacterOfPosition(node.getStart()).line + 1}`;
      const attrs = node.attributes.properties;
      const textAttr = attrs.find((a) => ts.isJsxAttribute(a) && a.name.getText() === "text");
      const init = textAttr && ts.isJsxAttribute(textAttr) ? textAttr.initializer : undefined;
      const text = init && ts.isStringLiteral(init) ? init.text
        : init && ts.isJsxExpression(init) ? literal(init.expression) : null;
      if (text === null) error(where, '<T> needs text="…" as a plain string');
      else {
        addKey(text, where, false);
        if (!attrs.some((a) => ts.isJsxSpreadAttribute(a))) {
          const given = new Set(attrs.filter(ts.isJsxAttribute).map((a) => a.name.getText()).filter((n) => n !== "text"));
          const want = placeholders(text);
          for (const p of want) if (!given.has(p)) error(where, `"${text}" needs {${p}}, which <T> doesn't give`);
          for (const p of given) if (!want.has(p)) error(where, `"${text}" has no {${p}}, which <T> gives`);
        }
      }
    }
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && imports.has(node.expression.text)) {
      const fn = imports.get(node.expression.text);
      const where = `${rel}:${sf.getLineAndCharacterOfPosition(node.getStart()).line + 1}`;
      const [a0, a1, a2, a3] = node.arguments;
      if (fn === "t" || fn === "msg") {
        const text = literal(a0);
        if (text !== null) {
          if (!text.trim()) error(where, `${fn}() of an empty string`);
          else addKey(text, where, false);
          if (fn === "t") checkParams(where, text, new Set(), a1);
        } else if (a0 && (ts.isTemplateExpression(a0) || ts.isBinaryExpression(a0))) {
          error(where, `${fn}() of a built string: write the whole text with {placeholders} and pass params`);
        }
        // Anything else is text from data, which msg() marked where it was written.
      } else if (fn === "tn") {
        const one = literal(a1);
        const other = literal(a2);
        if (one === null || other === null) {
          error(where, "tn() takes the count, then both texts as plain strings");
        } else {
          addKey(other, where, true, one);
          checkParams(where, other, new Set(["count"]), a3);
          const extra = [...placeholders(one)].filter((p) => p !== "count" && !placeholders(other).has(p));
          if (extra.length) error(where, `tn()'s one form has ${list(new Set(extra))}, which the other form lacks`);
        }
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
}

if (printKeys) {
  const out = {};
  for (const [k, v] of [...keys].sort(([a], [b]) => a.localeCompare(b))) out[k] = v.plural ? { one: v.one, other: k } : k;
  process.stdout.write(JSON.stringify(out, null, 2) + "\n");
  process.exit(0);
}

const report = [];
for (const name of fs.existsSync(LOCALES) ? fs.readdirSync(LOCALES).filter((f) => f.endsWith(".json")).sort() : []) {
  const code = name.slice(0, -5);
  const file = path.join(LOCALES, name);
  const rel = path.relative(root, file);
  let data;
  try {
    data = JSON.parse(fs.readFileSync(file, "utf8"));
  } catch (e) {
    error(rel, `not valid JSON: ${e.message}`);
    continue;
  }
  let categories;
  try {
    categories = new Set(new Intl.PluralRules(code).resolvedOptions().pluralCategories);
    if (Intl.getCanonicalLocales(code)[0] !== code) error(rel, `the file name should be ${Intl.getCanonicalLocales(code)[0]}.json`);
  } catch {
    error(rel, `"${code}" isn't a language code`);
    continue;
  }
  const meta = data.$meta;
  if (!meta || typeof meta.name !== "string" || typeof meta.english !== "string") {
    error(rel, `needs "$meta": { "name": …, "english": … } (the language's name in itself and in English)`);
  }

  const unused = [];
  let translated = 0;
  for (const [key, value] of Object.entries(data)) {
    if (key === "$meta") continue;
    const k = keys.get(key);
    if (!k) {
      unused.push(key);
      continue;
    }
    const where = `${rel} "${key}"`;
    const want = placeholders(key);
    if (typeof value === "string") {
      if (!value) continue;
      if (k.plural && categories.size > 1) {
        error(where, `is a plural: give each form (${[...categories].join(", ")}) as { "one": …, "other": … }`);
        continue;
      }
      const got = placeholders(value);
      const allowed = k.plural ? new Set([...want, "count"]) : want;
      if (k.plural ? ![...got].every((p) => allowed.has(p)) : !same(got, want)) {
        error(where, `has ${list(got)}, the English has ${list(want)}`);
        continue;
      }
      translated++;
    } else if (value && typeof value === "object" && !Array.isArray(value)) {
      if (!k.plural) {
        error(where, "has plural forms, but the code uses it with t(), not tn()");
        continue;
      }
      let ok = true;
      for (const [form, text] of Object.entries(value)) {
        if (!categories.has(form)) {
          error(where, `"${form}" isn't a plural form in ${code} (it has ${[...categories].join(", ")})`);
          ok = false;
        } else if (typeof text !== "string") {
          error(where, `"${form}" should be a string`);
          ok = false;
        } else {
          const bad = [...placeholders(text)].filter((p) => p !== "count" && !want.has(p));
          if (bad.length) {
            error(where, `"${form}" has ${list(new Set(bad))}, which the English lacks`);
            ok = false;
          }
        }
      }
      if (!value.other) {
        error(where, `needs an "other" form`);
        ok = false;
      }
      if (ok) translated++;
    } else {
      error(where, "should be a string, or plural forms");
    }
  }

  if (unused.length) {
    if (prune) {
      for (const k of unused) delete data[k];
      fs.writeFileSync(file, JSON.stringify(data, null, 2) + "\n");
      report.push(`${rel}: removed ${unused.length} unused`);
    } else {
      error(rel, `${unused.length} key${unused.length === 1 ? "" : "s"} the code doesn't use (npm run i18n:check -- --prune removes them): ` +
        unused.slice(0, 5).map((k) => JSON.stringify(k)).join(", ") + (unused.length > 5 ? ", …" : ""));
    }
  }

  const missing = [...keys.keys()].filter((k) => data[k] === undefined || data[k] === "");
  const pct = keys.size ? Math.floor((100 * translated) / keys.size) : 100;
  report.push(`${code}: ${translated} of ${keys.size} translated (${pct}%)${meta?.reviewed ? ", reviewed" : ""}`);

  if (missingFor === code) {
    const out = {};
    for (const k of missing) {
      const info = keys.get(k);
      out[k] = info.plural ? Object.fromEntries([...categories].map((c) => [c, ""])) : "";
    }
    process.stdout.write(JSON.stringify(out, null, 2) + "\n");
    process.exit(0);
  }
}

if (missingFor) {
  console.error(`No locales/${missingFor}.json`);
  process.exit(1);
}

console.log(`${keys.size} strings in the code`);
for (const line of report) console.log(line);
if (errors.length) {
  console.error(`\n${errors.length} problem${errors.length === 1 ? "" : "s"}:`);
  for (const e of errors) console.error(`  ${e}`);
  process.exit(1);
}
