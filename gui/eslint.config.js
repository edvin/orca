import tseslint from "@typescript-eslint/eslint-plugin";
import tsparser from "@typescript-eslint/parser";
import solid from "eslint-plugin-solid/configs/typescript";
import noUntranslatedText from "./eslint-rules/no-untranslated-text.js";

// Files whose visible text has been put through t(). Here the lint rule is an
// error, so new English can't creep back in. Add a file once it's translated.
const TRANSLATED = ["src/**/*.tsx"];

export default [
  {
    files: ["src/**/*.{ts,tsx}"],
    languageOptions: {
      parser: tsparser,
      parserOptions: {
        ecmaVersion: "latest",
        sourceType: "module",
        ecmaFeatures: { jsx: true },
      },
    },
    plugins: {
      "@typescript-eslint": tseslint,
    },
    rules: {
      ...tseslint.configs.recommended.rules,
      // Relax rules that are too noisy for this codebase
      "@typescript-eslint/no-explicit-any": "off",
      "@typescript-eslint/no-unused-vars": ["warn", { argsIgnorePattern: "^_", varsIgnorePattern: "^_" }],
      "@typescript-eslint/no-empty-function": "off",
      "no-empty": ["warn", { allowEmptyCatch: true }],
      "prefer-const": "warn",
    },
  },
  {
    files: ["src/**/*.tsx"],
    ...solid,
  },
  {
    // Registered everywhere, so a disable comment for it works in any file.
    files: ["src/**/*.{ts,tsx}"],
    plugins: { orca: { rules: { "no-untranslated-text": noUntranslatedText } } },
  },
  {
    files: TRANSLATED.length ? TRANSLATED : ["__none__"],
    rules: { "orca/no-untranslated-text": "error" },
  },
];
