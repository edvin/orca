// Flags visible English in JSX that isn't passed through t():
//   <h2>Volumes</h2>, title="Remove", placeholder="Search…", {"Stopped"}
// Turned on per file in eslint.config.js, once the file is translated.
// Text that must stay as is (a command, a path, a product name) goes in
// {/* eslint-disable-next-line orca/no-untranslated-text */} or a constant.

const ATTRIBUTES = new Set(["title", "placeholder", "aria-label", "alt", "label"]);
const VERBATIM = new Set(["code", "pre", "kbd"]);
const WORDS = /[A-Za-z]{2,}/;

/** Text that reads as words, not a symbol, a number or an identifier. */
function isProse(text) {
  const s = text.trim();
  if (!WORDS.test(s)) return false;
  // One token with no spaces that looks like code: kebab-case, a path, a flag, a URL.
  if (!/\s/.test(s) && /[-_/.:=@]|^[a-z]+[A-Z]/.test(s)) return false;
  return true;
}

export default {
  meta: {
    type: "problem",
    docs: { description: "Visible text in JSX goes through t() (src/lib/i18n.ts)" },
    schema: [],
    messages: { text: 'Translate "{{text}}" with t() (see "Translations" in CLAUDE.md)' },
  },
  create(context) {
    const report = (node, text) =>
      context.report({ node, messageId: "text", data: { text: text.trim().slice(0, 40) } });
    return {
      JSXText(node) {
        // Commands and code in <code>, <pre> and <kbd> stay as written.
        const parent = node.parent?.type === "JSXElement" ? node.parent.openingElement.name : null;
        if (parent?.type === "JSXIdentifier" && VERBATIM.has(parent.name)) return;
        if (isProse(node.value)) report(node, node.value);
      },
      JSXAttribute(node) {
        const name = node.name.type === "JSXIdentifier" ? node.name.name : null;
        if (!name || !ATTRIBUTES.has(name) || !node.value) return;
        const v = node.value.type === "JSXExpressionContainer" ? node.value.expression : node.value;
        if (v.type === "Literal" && typeof v.value === "string" && isProse(v.value)) report(v, v.value);
        if (v.type === "TemplateLiteral" && v.quasis.some((q) => isProse(q.value.cooked ?? ""))) report(v, v.quasis[0].value.cooked ?? "");
      },
      JSXExpressionContainer(node) {
        if (node.parent.type !== "JSXElement" && node.parent.type !== "JSXFragment") return;
        const e = node.expression;
        if (e.type === "Literal" && typeof e.value === "string" && isProse(e.value)) report(e, e.value);
        if (e.type === "TemplateLiteral" && e.quasis.some((q) => isProse(q.value.cooked ?? ""))) report(e, e.quasis[0].value.cooked ?? "");
      },
    };
  },
};
