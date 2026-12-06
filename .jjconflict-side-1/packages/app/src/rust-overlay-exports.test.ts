// Rust builds resolve "<name>.rust.<ext>" before "<name>.<ext>" (metro.config.cjs), so a `.rust`
// sibling must export exactly what its base file exports: a missing export breaks only the Rust
// build, and only at runtime on the import that needs it. Extra exports (test seams) are fine.
// Types are not compared: the type checker resolves the base file, and Babel drops type-only
// imports. For the same reason a sibling may import its base only for types: in a Rust build a
// value import of "./<name>" resolves to the sibling itself.

import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { describe, expect, it } from "vitest";

const srcDir = fileURLToPath(new URL(".", import.meta.url));
const RUST_SIBLING = /^(.*)\.rust\.(tsx?)$/;
const BASE_VARIANTS = ["", ".web", ".native", ".ios", ".android", ".electron"];

function walk(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) return entry.name === "node_modules" ? [] : walk(full);
    return [full];
  });
}

function hasExportModifier(node: ts.Node): boolean {
  return (
    ts.canHaveModifiers(node) &&
    (ts.getModifiers(node) ?? []).some((m) => m.kind === ts.SyntaxKind.ExportKeyword)
  );
}

/** The values a module exports, read from its syntax; `export *` shows as `* from "<spec>"`. */
function exportedNames(file: string): string[] {
  const text = readFileSync(file, "utf8");
  const source = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, false);
  const names = new Set<string>();
  for (const statement of source.statements) {
    if (ts.isExportDeclaration(statement)) {
      if (statement.isTypeOnly) continue;
      if (!statement.exportClause) {
        names.add(`* from ${(statement.moduleSpecifier as ts.StringLiteral).text}`);
      } else if (ts.isNamedExports(statement.exportClause)) {
        statement.exportClause.elements
          .filter((element) => !element.isTypeOnly)
          .forEach((element) => names.add(element.name.text));
      } else {
        names.add(statement.exportClause.name.text);
      }
      continue;
    }
    if (ts.isExportAssignment(statement)) {
      names.add("default");
      continue;
    }
    if (!hasExportModifier(statement)) continue;
    const isDefault = (ts.getModifiers(statement as ts.HasModifiers) ?? []).some(
      (m) => m.kind === ts.SyntaxKind.DefaultKeyword,
    );
    if (isDefault) {
      names.add("default");
    } else if (ts.isVariableStatement(statement)) {
      for (const declaration of statement.declarationList.declarations) {
        if (ts.isIdentifier(declaration.name)) names.add(declaration.name.text);
      }
    } else if (
      (ts.isFunctionDeclaration(statement) ||
        ts.isClassDeclaration(statement) ||
        ts.isEnumDeclaration(statement)) &&
      statement.name
    ) {
      names.add(statement.name.text);
    }
  }
  return [...names].sort();
}

/** Value imports and re-exports of `./<stem>`, which a Rust build resolves to the sibling itself. */
function valueImportsOfBase(file: string, stem: string): string[] {
  const text = readFileSync(file, "utf8");
  const source = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, false);
  const found: string[] = [];
  for (const statement of source.statements) {
    let specifier: ts.Expression | undefined;
    let typeOnly = false;
    if (ts.isImportDeclaration(statement)) {
      specifier = statement.moduleSpecifier;
      const clause = statement.importClause;
      typeOnly =
        clause !== undefined &&
        (clause.isTypeOnly ||
          (!clause.name &&
            clause.namedBindings !== undefined &&
            ts.isNamedImports(clause.namedBindings) &&
            clause.namedBindings.elements.every((element) => element.isTypeOnly)));
    } else if (ts.isExportDeclaration(statement)) {
      specifier = statement.moduleSpecifier;
      typeOnly =
        statement.isTypeOnly ||
        (statement.exportClause !== undefined &&
          ts.isNamedExports(statement.exportClause) &&
          statement.exportClause.elements.every((element) => element.isTypeOnly));
    }
    if (specifier && ts.isStringLiteral(specifier) && specifier.text === `./${stem}` && !typeOnly) {
      found.push(statement.getText(source));
    }
  }
  return found;
}

function rustSiblings(): { rust: string; stem: string; bases: string[] }[] {
  return walk(srcDir)
    .filter((file) => RUST_SIBLING.test(path.basename(file)) && !file.includes(".test."))
    .map((rust) => {
      const [, stem = ""] = RUST_SIBLING.exec(path.basename(rust)) ?? [];
      const dir = path.dirname(rust);
      const bases = BASE_VARIANTS.flatMap((variant) =>
        ["ts", "tsx"].map((e) => path.join(dir, `${stem}${variant}.${e}`)),
      ).filter((candidate) => walk(dir).includes(candidate));
      return { rust, stem, bases };
    });
}

describe("Rust overlay siblings", () => {
  const siblings = rustSiblings();

  it("finds the .rust siblings", () => {
    expect(siblings.length).toBeGreaterThan(0);
  });

  for (const { rust, stem, bases } of siblings) {
    const name = path.relative(srcDir, rust);
    it(`${name} has a base file`, () => {
      expect(bases.map((b) => path.relative(srcDir, b))).not.toEqual([]);
    });
    it(`${name} imports only types from ./${stem}`, () => {
      expect(valueImportsOfBase(rust, stem)).toEqual([]);
    });
    for (const base of bases) {
      it(`${name} exports what ${path.basename(base)} exports`, () => {
        const exported = new Set(exportedNames(rust));
        expect(exportedNames(base).filter((n) => !exported.has(n))).toEqual([]);
      });
    }
  }
});
