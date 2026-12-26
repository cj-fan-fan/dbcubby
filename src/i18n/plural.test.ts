// English chooses between singular and plural by the value of `{n, plural, …}`: it has to be a
// number (or a formatted one). trx() also takes React nodes, and a node there printed
// "[object Object] keys" (1.15.2). Chinese has no plural forms, so nothing showed there.
// The type checker knows what each call passes: every tr() / trx() whose English text has a
// plural is looked at.
import path from "node:path";

import ts from "typescript";
import { describe, expect, it } from "vitest";

import en from "./en";

const SRC = path.resolve(__dirname, "..");
const ROOT = path.resolve(SRC, "..");

const texts = en as unknown as Record<string, Record<string, string>>;
const textOf = (key: string) => texts[key.slice(0, key.indexOf("."))]?.[key.slice(key.indexOf(".") + 1)];
const pluralNames = (text: string) => [...text.matchAll(/\{([A-Za-z_]\w*)\s*,\s*plural\s*,/g)].map((m) => m[1]);

interface Use {
  at: string;
  key: string;
  name: string;
  value: string;
  ok: boolean;
}

/** Every plural parameter passed in `files`. */
function uses(program: ts.Program, files: readonly ts.SourceFile[]): Use[] {
  const checker = program.getTypeChecker();
  const out: Use[] = [];
  /** Text, a number, or nothing at all. */
  const plain = (t: ts.Type): boolean =>
    t.isUnion()
      ? t.types.every(plain)
      : (t.flags & (ts.TypeFlags.StringLike | ts.TypeFlags.NumberLike | ts.TypeFlags.Null | ts.TypeFlags.Undefined | ts.TypeFlags.BooleanLiteral | ts.TypeFlags.Never)) !== 0;
  for (const sf of files) {
    const visit = (n: ts.Node) => {
      if (ts.isCallExpression(n) && ts.isIdentifier(n.expression) && ["tr", "trx"].includes(n.expression.text) && n.arguments.length > 1) {
        const type = checker.getTypeAtLocation(n.arguments[0]);
        const keys = (type.isUnion() ? type.types : [type]).filter((t) => t.isStringLiteral()).map((t) => (t as ts.StringLiteralType).value);
        // (A key made at run time may be any of them: nothing to check it against.)
        if (keys.length < 50) {
          const params = checker.getTypeAtLocation(n.arguments[1]);
          for (const key of keys) {
            for (const name of pluralNames(textOf(key) ?? "")) {
              const prop = params.getProperty(name);
              if (!prop) continue;
              const value = checker.getTypeOfSymbolAtLocation(prop, n.arguments[1]);
              const { line } = sf.getLineAndCharacterOfPosition(n.getStart());
              out.push({ at: `${path.relative(ROOT, sf.fileName)}:${line + 1}`, key, name, value: checker.typeToString(value), ok: plain(value) });
            }
          }
        }
      }
      ts.forEachChild(n, visit);
    };
    visit(sf);
  }
  return out;
}

describe("plurals", () => {
  it("get a number, never a React node", () => {
    const config = ts.getParsedCommandLineOfConfigFile(path.join(ROOT, "tsconfig.app.json"), { noEmit: true }, { ...ts.sys, onUnRecoverableConfigFileDiagnostic: () => {} });
    const program = ts.createProgram(config?.fileNames ?? [], { ...config?.options, noEmit: true });
    const files = program.getSourceFiles().filter((f) => f.fileName.startsWith(SRC + path.sep) && !f.isDeclarationFile && !/\.test\.tsx?$/.test(f.fileName));
    const found = uses(program, files);
    expect(found.length, "the calls were found").toBeGreaterThan(100);
    expect(found.filter((u) => !u.ok).map((u) => `${u.at} ${u.key} {${u.name}}: ${u.value}`)).toEqual([]);
  }, 60_000);
});
