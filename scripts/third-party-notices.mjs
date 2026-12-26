#!/usr/bin/env node
// THIRD-PARTY-NOTICES.txt: the licenses of everything from elsewhere that goes into the program.
// The program carries it (compressed by src-tauri/build.rs, shown under 开源组件) and every
// release attaches it.
//
//   node scripts/third-party-notices.mjs          write it again
//   node scripts/third-party-notices.mjs --check  only compare: exits 1 if it would change
//
// What goes in:
// - Rust crates that are compiled into the program for macOS (aarch64-apple-darwin) or Windows
//   (x86_64-pc-windows-gnu): normal dependencies, procedural macros included (the code they
//   write is in the program); build scripts' and tests' dependencies are not.
// - JavaScript packages that end up in the interface: a production build of it is made in
//   memory and its modules are looked at; what is only needed to build isn't listed.
// - WebView2Loader.dll, which the Windows installer carries (scripts/third-party/).
// - What the compiler links into the program and what the Windows installer is made of, which
//   aren't packages of this repository: the Rust standard library, the mingw-w64 runtime and
//   libgcc (Windows), NSIS and Tauri's NSIS plugin (scripts/third-party/built-in.json).
// Each package's own license files are copied as they are; the same text (spaces and line breaks
// aside) is written once. Of a package that may be used under MIT or something else, only its MIT
// file is copied.
// Source files with a comment anywhere in them that names a license the package itself isn't
// under (code taken from elsewhere, a bundled C library), or with a copyright notice after the code
// has started (code taken from elsewhere under the same license), are found here too. Each has to be in
// scripts/third-party/inside.json, looked at: its notice copied ("copy": lines, or a license file
// next to it) or why it needs none ("skip"). A new one, a changed one, or one that is gone stops
// the script until that file is brought up to date.
//
// Run it after changing dependencies: `cargo test` compares the fingerprint of Cargo.lock and
// package-lock.json written at the top with the lock files (src-tauri/src/licenses.rs). Needs
// `npm ci` and the crates cargo has downloaded already (it doesn't use the network).

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const OUT = path.join(ROOT, "THIRD-PARTY-NOTICES.txt");
const EXTRA = path.join(ROOT, "scripts/third-party");
const TARGETS = [
  ["aarch64-apple-darwin", "macOS"],
  ["x86_64-pc-windows-gnu", "Windows"],
];
const LICENSE_FILE = /^(licen[cs]e|copying|notice|copyright|unlicense|patents)([-_.][\w.-]*)?$/i;

function stop(message) {
  console.error(`错误：${message}`);
  process.exit(1);
}

/** The same as `fingerprint` in src-tauri/src/licenses.rs: every package of both lock files but
 *  the program itself, whose version changes with every release. */
export function fingerprint(cargoLock, packageLock) {
  const crates = [];
  let one = null;
  for (const line of cargoLock.split("\n")) {
    if (line.trim() === "[[package]]") {
      one = {};
      crates.push(one);
      continue;
    }
    const m = /^(name|version|source) = "(.*)"\s*$/.exec(line);
    if (one && m) one[m[1]] = m[2];
  }
  const rust = crates.filter((c) => !(c.name === "db-client" && !c.source)).map((c) => `${c.name} ${c.version} ${c.source ?? ""}`);
  const npm = Object.entries(JSON.parse(packageLock).packages ?? {})
    .filter(([k]) => k !== "")
    .map(([k, v]) => `${k} ${v.version ?? ""}`);
  const text = [...rust.sort(bytewise), "", ...npm.sort(bytewise)].join("\n");
  return createHash("sha256").update(text).digest("hex").slice(0, 16);
}

function bytewise(a, b) {
  return Buffer.compare(Buffer.from(a), Buffer.from(b));
}

/** A license file as it is, with the ends of lines and of the file made the same. */
function readText(file) {
  return fs
    .readFileSync(file, "utf8")
    .replace(/^\uFEFF/, "")
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .map((l) => l.replace(/\s+$/, ""))
    .join("\n")
    .replace(/^\n+|\n+$/g, "");
}

function licenseFiles(dir, also = []) {
  const names = fs
    .readdirSync(dir, { withFileTypes: true })
    .filter((e) => e.isFile() && LICENSE_FILE.test(e.name))
    .map((e) => e.name);
  for (const a of also) if (a && !names.includes(a)) names.push(a);
  return names.sort(bytewise).map((n) => ({ name: n, text: readText(path.join(dir, n)) }));
}

// ---- Rust ----

function cargo(args, what) {
  try {
    return execFileSync("cargo", [...args, "--locked", "--offline", "--manifest-path", path.join(ROOT, "src-tauri/Cargo.toml")], {
      cwd: ROOT,
      maxBuffer: 1 << 30,
      stdio: ["ignore", "pipe", "pipe"],
      encoding: "utf8",
    });
  } catch (e) {
    stop(`${what}没有成功。先在 src-tauri 里运行一次 cargo fetch：\n${e.stderr ?? e}`);
  }
}

function rustCrates() {
  // Which ones: `cargo tree` resolves features as a build does (`cargo metadata` lists optional
  // dependencies no feature turns on). What they are: `cargo metadata`.
  const meta = JSON.parse(cargo(["metadata", "--format-version", "1"], "cargo metadata "));
  const packages = new Map(meta.packages.map((p) => [`${p.name} v${p.version}`, p]));
  const found = new Map();
  for (const [triple, system] of TARGETS) {
    const tree = cargo(["tree", "--target", triple, "--edges", "normal", "--prefix", "none", "--format", "{p}"], `cargo tree（${triple}）`);
    for (const l of tree.split("\n")) {
      const key = l.replace(/ \(.*$/, "").trim();
      if (!key || key.startsWith("db-client ")) continue;
      const p = packages.get(key);
      if (!p) stop(`cargo metadata 里没有 ${key}`);
      if (!found.has(key)) found.set(key, { package: p, systems: new Set() });
      found.get(key).systems.add(system);
    }
  }
  return [...found.values()].map(({ package: p, systems }) => {
    const dir = path.dirname(p.manifest_path);
    const license = p.license ?? (p.license_file ? `see ${p.license_file}` : "not stated");
    return {
      name: p.name,
      version: p.version,
      license,
      url: p.repository ?? p.homepage ?? "",
      systems,
      dir,
      files: chosen(license, licenseFiles(dir, p.license_file ? [p.license_file] : [])),
    };
  });
}

/** "MIT OR Apache-2.0" and the like: the MIT file, and notices that aren't another license. */
function chosen(license, files) {
  const either = license.split(/\s+OR\s+|\//).map((l) => l.trim());
  if (license.includes("(") || /\sAND\s/.test(license) || either.length < 2 || !either.includes("MIT")) return files;
  const mit = files.filter((f) => /mit/i.test(f.name));
  if (mit.length !== 1) return files;
  return files.filter((f) => f === mit[0] || /^(notice|copyright|copying)/i.test(f.name));
}

// ---- JavaScript ----

/** The packages whose code is in the production build of the interface. */
async function npmPackages() {
  const { build } = await import("vite");
  const dirs = new Set();
  const add = (id) => {
    const file = id.replace(/^\0/, "").split("?")[0];
    const at = file.lastIndexOf("/node_modules/");
    if (at < 0) return;
    const rest = file.slice(at + "/node_modules/".length).split("/");
    const name = rest[0].startsWith("@") ? `${rest[0]}/${rest[1]}` : rest[0];
    dirs.add(file.slice(0, at + "/node_modules/".length) + name);
  };
  const collect = {
    name: "third-party-notices",
    generateBundle(_, bundle) {
      for (const out of Object.values(bundle)) {
        if (out.type !== "chunk") continue;
        for (const [id, m] of Object.entries(out.modules)) if (m.renderedLength > 0) add(id);
      }
      // Style sheets aren't modules of a chunk once they are taken out.
      for (const id of this.getModuleIds()) if (/\.css($|\?)/.test(id)) add(id);
    },
  };
  await build({ root: ROOT, configFile: path.join(ROOT, "vite.config.ts"), mode: "production", logLevel: "error", plugins: [collect], build: { write: false } });
  return [...dirs].map((dir) => {
    const pkg = JSON.parse(fs.readFileSync(path.join(dir, "package.json"), "utf8"));
    const license = typeof pkg.license === "string" ? pkg.license : (pkg.license?.type ?? (pkg.licenses ?? []).map((l) => l.type ?? l).join(" OR ")) || "not stated";
    const repo = typeof pkg.repository === "string" ? pkg.repository : (pkg.repository?.url ?? pkg.homepage ?? "");
    return {
      name: pkg.name,
      version: pkg.version,
      license,
      url: repo.replace(/^git\+/, "").replace(/\.git$/, ""),
      systems: new Set(["macOS", "Windows"]),
      dir,
      files: chosen(license, licenseFiles(dir)),
    };
  });
}

// ---- Notices inside source files ----

const INSIDE = path.join(EXTRA, "inside.json");
const NOT_IN_THE_PROGRAM = new Set(["tests", "test", "testdata", "benches", "examples", "fuzz", "target", ".git", "doc", "docs"]);
const SOURCE = /\.(rs|c|h|cc|cpp|S|s|asm|inc|pl)$/;
/** Licenses a header may name; a package's own license expression is read the same way. */
const FAMILIES = {
  MIT: /\bMIT\b/,
  Apache: /\bApache\b/,
  BSD: /\bBSD\b/,
  ISC: /\bISC\b/,
  Zlib: /\bzlib\b(?! crate)/i,
  MPL: /Mozilla Public|\bMPL\b/,
  GPL: /\bL?GPL\b|General Public License/,
  Unicode: /Unicode, Inc|Unicode License|UNICODE LICENSE|\bUnicode-/,
  CC0: /\bCC0\b|Creative Commons/,
  Boost: /Boost Software|\bBSL-1\.0\b/,
  "public domain": /public domain/i,
  OpenSSL: /OpenSSL License|SSLeay/,
  Unlicense: /\bUnlicense\b/,
  W3C: /\bW3C\b/,
};
const families = (text) => Object.keys(FAMILIES).filter((f) => FAMILIES[f].test(text));

const SPEAKS = /licen[cs]e|copyright|SPDX/i;
/** A copyright notice: "Copyright (c) 2017 …", "(C) 2015 …", "© 2017 …". */
const COPYRIGHT = /copyright\s*(?:\(c\)|©)?\s*\d{4}|\(c\)\s*\d{4}|©\s*\d{4}/i;
const COMMENT_LINE = /^\s*(\/\/|\/\*|\*|#|;|--)/;

/** The comment blocks of a whole file (runs of comment and blank lines), each with the line it
 *  starts on and whether code came before it. */
function commentBlocks(file) {
  let text;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch {
    return [];
  }
  const blocks = [];
  let block = null;
  let code = false;
  text.split("\n").forEach((l, i) => {
    if (COMMENT_LINE.test(l) || (block && !l.trim())) {
      if (!block) block = { start: i + 1, lines: [], afterCode: code };
      block.lines.push(l);
    } else {
      if (block) blocks.push(block);
      block = null;
      if (l.trim()) code = true;
    }
  });
  if (block) blocks.push(block);
  return blocks.map((b) => ({ start: b.start, afterCode: b.afterCode, text: b.lines.join("\n") }));
}

/** Source files of a crate with a comment, anywhere in the file, that names a license the crate
 *  isn't under; or a copyright notice after the code has started (code taken from elsewhere, under
 *  the same license but someone else's copyright). */
function insideFindings(c) {
  const own = new Set(families(c.license));
  const found = [];
  const walk = (dir) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => bytewise(a.name, b.name))) {
      const at = path.join(dir, e.name);
      if (e.isDirectory()) {
        if (!NOT_IN_THE_PROGRAM.has(e.name)) walk(at);
      } else if (e.isFile() && SOURCE.test(e.name)) {
        const other = new Set();
        let copyright = 0;
        for (const b of commentBlocks(at)) {
          if (!SPEAKS.test(b.text)) continue;
          for (const f of families(b.text)) if (!own.has(f)) other.add(f);
          if (b.afterCode && !copyright && COPYRIGHT.test(b.text)) copyright = b.start;
        }
        if (other.size || copyright) found.push({ path: path.relative(c.dir, at).split(path.sep).join("/"), other: [...other], copyright });
      }
    }
  };
  walk(c.dir);
  return found;
}

const sha256 = (text) => createHash("sha256").update(text).digest("hex");
const RANGES = /^\d+-\d+(,\d+-\d+)*$/;

/** Lines `a-b` (or several such, with commas) of a file, without the comment marks. */
function lines(file, ranges) {
  const all = fs.readFileSync(file, "utf8").split("\n");
  return ranges
    .split(",")
    .flatMap((r) => {
      const [a, b] = r.split("-").map(Number);
      return all.slice(a - 1, b);
    })
    .map((l) => l.replace(/\s+$/, "").replace(/^\s*(\/\/[!/]?|\/\*+|\*\/|\*(?!\*)|#|;)\s?/, "").replace(/\s*\*\/$/, ""))
    .join("\n")
    .replace(/^\n+|\n+$/g, "");
}

/** The notices of inside.json, after checking that it covers exactly what is found. An entry is for
 *  every version of its crate in the program, or only for "version" when it has one. */
function inside(rust) {
  const list = JSON.parse(fs.readFileSync(INSIDE, "utf8")).files;
  const covers = (e, c, p) =>
    e.crate === c.name && (!e.version || e.version === c.version) && (e.path.endsWith("/") ? p.startsWith(e.path) : p === e.path);
  const problems = [];
  // The crates each entry covered something in.
  const used = new Map(list.map((e) => [e, []]));
  for (const c of rust) {
    for (const f of insideFindings(c)) {
      const e = list.find((x) => covers(x, c, f.path));
      if (e) {
        if (!used.get(e).includes(c)) used.get(e).push(c);
      } else {
        const said = [
          ...(f.other.length ? [`写着 ${f.other.join("、")} 的许可，和包本身的（${c.license}）不一样`] : []),
          ...(f.copyright ? [`第 ${f.copyright} 行在代码中间有一段版权声明，可能是从别处抄来的`] : []),
        ];
        problems.push(`${c.name} ${c.version} 的 ${f.path} ${said.join("；")}`);
      }
    }
  }
  const notices = [];
  for (const e of list) {
    const all = rust.filter((x) => x.name === e.crate && (!e.version || e.version === x.version));
    if (!all.length) {
      problems.push(`inside.json 里的 ${e.crate}${e.version ? ` ${e.version}` : ""} 已经不在程序里了，删掉这一条`);
      continue;
    }
    // Found ones; a notice written in by hand is in every version that has the file.
    const where = RANGES.test(e.copy ?? "") ? e.path : e.copy;
    const crates = e.by_hand ? all.filter((c) => fs.existsSync(path.join(c.dir, where ?? e.path))) : used.get(e);
    if (!crates.length) {
      problems.push(`inside.json 里 ${e.crate} 的 ${e.path} 现在查不到了（文件没了，或者里面改了），删掉或者改这一条`);
      continue;
    }
    if (!e.copy) continue;
    for (const c of crates) {
      const file = path.join(c.dir, where);
      let text;
      try {
        text = RANGES.test(e.copy) ? lines(file, e.copy) : readText(file);
      } catch {
        problems.push(`${c.name} ${c.version} 里没有 ${where}，抄不到：改 inside.json 这一条（可以用 "version" 只写一个版本）`);
        continue;
      }
      if (sha256(text) !== e.sha256) {
        problems.push(`${c.name} ${c.version} 的 ${where} 抄进说明的那段变了（sha256 ${sha256(text)}）：重新看过，再改 inside.json`);
        continue;
      }
      notices.push({ who: `${c.name} ${c.version}: ${where}${e.note ? ` (${e.note})` : ""}`, text });
    }
  }
  if (problems.length) {
    stop(`scripts/third-party/inside.json 要先看一遍：\n  ${problems.join("\n  ")}\n看过以后：要抄进说明的写 "copy"（行号 a-b，或者旁边的许可文件）和 "sha256"，不用抄的写 "skip" 和原因`);
  }
  // The same notice in several files is written once.
  const once = new Map();
  for (const n of notices) {
    const same = n.text.replace(/\s+/g, " ");
    if (!once.has(same)) once.set(same, { text: n.text, who: [] });
    once.get(same).who.push(n.who);
  }
  return [...once.values()];
}

// ---- What the compiler and the installer bring in ----

function builtIn() {
  return JSON.parse(fs.readFileSync(path.join(EXTRA, "built-in.json"), "utf8")).items.map((i) => ({
    name: i.name,
    version: i.version ?? "",
    license: i.license,
    url: i.url,
    how: i.how,
    systems: new Set(i.systems),
    files: i.files.map((f) => ({ name: f, text: readText(path.join(EXTRA, f)) })),
  }));
}

// ---- WebView2Loader ----

function webview2(rust) {
  const w = JSON.parse(fs.readFileSync(path.join(EXTRA, "webview2-loader.json"), "utf8"));
  const crate = rust.find((c) => c.name === w.crate);
  if (!crate) stop(`没有找到 ${w.crate}：Windows 版不再用 WebView2 了？那就把 scripts/third-party/webview2-loader.json 去掉`);
  const dll = path.join(crate.dir, w.dll);
  const sha = createHash("sha256").update(fs.readFileSync(dll)).digest("hex");
  if (sha !== w.sha256) {
    stop(`${w.crate} ${crate.version} 带的 WebView2Loader.dll 和上次核对的不一样（sha256 ${sha}）。核对它是 WebView2 SDK 的哪个版本、许可有没有变，再改 scripts/third-party/webview2-loader.json`);
  }
  return {
    name: w.name,
    version: w.version,
    license: w.license,
    url: w.url,
    systems: new Set(["Windows"]),
    files: w.files.map((f) => ({ name: f, text: readText(path.join(EXTRA, f)) })),
  };
}

// ---- The file ----

function line(c) {
  const only = c.systems.size === 1 ? ` (${[...c.systems][0]} only)` : "";
  return `  ${c.name}${c.version ? ` ${c.version}` : ""}: ${c.license}${only}${c.how ? `\n      ${c.how}` : ""}${c.url ? `\n      ${c.url}` : ""}`;
}

function write(groups, print, notices) {
  const all = groups.flatMap((g) => g.items);
  // One text, all who use it, in the order they come in the list.
  const texts = new Map();
  for (const c of all) {
    for (const f of c.files) {
      const same = f.text.replace(/\s+/g, " ");
      if (!texts.has(same)) texts.set(same, { text: f.text, who: [] });
      texts.get(same).who.push(`${c.name}${c.version ? ` ${c.version}` : ""} (${f.name})`);
    }
  }
  const out = [];
  out.push(
    "DBCubby: third-party software",
    "",
    "DBCubby includes the open-source components listed below. Each is under its own license; the license",
    "files of each package follow the list, each text once with every package that has it.",
    "The source code of each Rust crate listed is at https://crates.io/crates/<name>/<version>, of each",
    "JavaScript package at https://www.npmjs.com/package/<name>/v/<version>.",
    "",
    "DBCubby 包含下面这些开源组件，各自遵循自己的许可。清单后面是每个组件自带的许可文件，相同的文字只写一次，",
    "并列出用它的组件。每个 Rust 组件的源码在 https://crates.io/crates/<名字>/<版本>，每个 JavaScript 组件的源码在",
    "https://www.npmjs.com/package/<名字>/v/<版本>。",
    "",
    "DBCubby itself is under GPL-3.0-only: see LICENSE, TRADEMARKS.md and LICENSE-WEBVIEW2.md in its source.",
    "Made by scripts/third-party-notices.mjs; don't change it by hand.",
    `Lock files: ${print}`,
    "",
  );
  for (const g of groups) {
    out.push(`== ${g.title} (${g.items.length}) ==`, "");
    if (g.intro) out.push(...g.intro, "");
    for (const c of g.items) out.push(line(c));
    out.push("");
  }
  const none = all.filter((c) => c.files.length === 0 || c.from);
  if (none.length) {
    out.push("== Packages without a license file of their own ==", "");
    out.push("They state their license only by name (above). Where another package from the same repository has", "the file, that file is listed for them too; otherwise the standard text is among the texts below.", "");
    for (const c of none) out.push(`  ${c.name} ${c.version}: ${c.license}${c.from ? `; the file of ${c.from}` : ""}`);
    out.push("");
  }
  out.push("== Notices inside source files ==", "");
  out.push("Some source files of the packages above carry a notice of their own, for code that was taken from", "elsewhere. Each is copied here as it is written there, without the comment marks.", "");
  for (const { text, who } of notices) out.push(`---- ${who.join("; ")} ----`, "", text, "");
  out.push("== License texts ==", "");
  let n = 0;
  for (const { text, who } of texts.values()) {
    n += 1;
    out.push(`---- ${n}. ${who.join(", ")} ----`, "", text, "");
  }
  return out.join("\n");
}

/** How each license's standard text begins, for packages that name it but have no file. */
const STANDARD = {
  MIT: "Permission is hereby granted, free of charge",
  "Apache-2.0": "Apache License",
  "MPL-2.0": "Mozilla Public License Version 2.0",
  "BSL-1.0": "Boost Software License - Version 1.0",
  Zlib: "This software is provided 'as-is'",
};

/** A package without a file names licenses whose standard text is in the file anyway. */
function covered(c, text) {
  const either = c.license.replace(/[()]/g, "").split(/\s+OR\s+|\//);
  return either.some((one) => one.split(/\s+AND\s+/).every((id) => STANDARD[id.trim()] && text.includes(STANDARD[id.trim()])));
}

const byName = (a, b) => bytewise(a.name, b.name) || bytewise(a.version, b.version);

async function main() {
  const check = process.argv.includes("--check");
  const print = fingerprint(fs.readFileSync(path.join(ROOT, "src-tauri/Cargo.lock"), "utf8"), fs.readFileSync(path.join(ROOT, "package-lock.json"), "utf8"));
  const rust = rustCrates().sort(byName);
  const npm = (await npmPackages()).sort(byName);
  // A package without a license file takes that of another from the same repository, under the
  // same license.
  for (const list of [rust, npm]) {
    for (const c of list.filter((c) => c.files.length === 0 && c.url)) {
      const same = list.find((d) => d.files.length > 0 && !d.from && d.url === c.url && d.license === c.license);
      if (same) {
        c.from = `${same.name} ${same.version}`;
        c.files = same.files.map((f) => ({ name: `${f.name} of ${same.name}`, text: f.text }));
      }
    }
  }
  const groups = [
    { title: "Rust crates (the program)", items: rust },
    { title: "JavaScript packages (the interface)", items: npm },
    { title: "Windows installer", items: [webview2(rust)] },
    {
      title: "Brought in when building and installing",
      intro: ["Not packages of this repository: the Rust compiler and the linker put these into the program, and", "the Windows installer and uninstaller are NSIS programs."],
      items: builtIn(),
    },
  ];
  const text = `${write(groups, print, inside(rust))}\n`;
  const bare = groups.flatMap((g) => g.items).filter((c) => c.files.length === 0 && !c.from && !covered(c, text));
  if (bare.length) stop(`这些包没有许可文件，它们写的许可在说明里也找不到原文：${bare.map((c) => `${c.name}（${c.license}）`).join("、")}`);
  for (const local of [ROOT, process.env.HOME].filter(Boolean)) {
    if (text.includes(local)) stop(`生成的文字里有这台电脑上的路径（${local}），没有写出`);
  }
  if (check) {
    const now = fs.existsSync(OUT) ? fs.readFileSync(OUT, "utf8") : "";
    if (now !== text) stop("THIRD-PARTY-NOTICES.txt 不是最新的。运行 node scripts/third-party-notices.mjs，再提交");
    console.log("THIRD-PARTY-NOTICES.txt 是最新的");
    return;
  }
  fs.writeFileSync(OUT, text);
  const none = groups.flatMap((g) => g.items).filter((c) => c.files.length === 0);
  console.log(`THIRD-PARTY-NOTICES.txt：Rust ${rust.length} 个，JavaScript ${npm.length} 个，${text.length} 字节${none.length ? `；没有许可文件的 ${none.length} 个：${none.map((c) => c.name).join("、")}` : ""}`);
}

await main();
