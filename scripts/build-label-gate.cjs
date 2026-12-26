/*
 * build-label-gate.cjs — a test build's label must never reach a release.
 *
 * WHY THIS EXISTS
 *   The build-hash environment variable that stamps a test build lives for as long as the
 *   PowerShell window stays open, and every test build sets it. Build a release installer in the
 *   same window without clearing it first, and the label ships silently: the build does not fail,
 *   every other gate stays green, and only an eye on «О программе» would catch it.
 *
 * WHY THE ANCHOR IS THE `buildHash:` PROPERTY LITERAL, NOT THE ENVIRONMENT VARIABLE
 *   Reading the variable that produced the build proves nothing about what the build actually
 *   embedded — the variable can change, or be unset, after the bundle was written. The only fact
 *   that matters is what the compiled call site carries. A minifier renames every function and
 *   local it is free to rename, but it must keep an object literal's PROPERTY KEY intact (renaming
 *   `buildHash` would change what property the reader destructures) — so `buildHash:` followed by a
 *   string literal is the one anchor a minification pass cannot remove without breaking the code it
 *   minifies. A bare 6-character token search would also match unrelated strings; this gate never
 *   does that.
 *
 * WHY THE EXE IS SEARCHED FOR THE ASSET KEY, NOT GREPPED FOR THE LABEL
 *   Tauri Brotli-compresses each asset's BODY before embedding it, so the label text inside a
 *   compressed chunk cannot be found by a byte search of the executable at all. The asset's KEY —
 *   its path, `assets/<chunk file name>` — is stored uncompressed, so searching for the key proves
 *   whether a given dist/ chunk is the one the executable actually embeds. `dist/` can be rebuilt
 *   after the executable without anyone rebuilding the installer; reading a chunk the exe does not
 *   embed would be reading a bundle that does not ship, so that case reports STALE rather than a
 *   verdict about the wrong file.
 *
 * WHY THE GATE STILL LOOKS FOR THE HOTSPOT DIAGNOSTIC (Phase 41, D-22)
 *   The test builds of the hotspot sharing could be built with a diagnostic that wrote about the
 *   network of the computer. Its code is gone from the source, but an executable of those days can
 *   still lie in a target folder, and it must not be published. Such a build carries one marker
 *   string, stored uncompressed (unlike the Brotli-compressed assets), so a plain byte search finds
 *   it. A test checks that no source file brings the marker back.
 *
 * WHICH EXECUTABLE IS JUDGED
 *   An explicit `--exe <path>` always wins. Without it the gate judges the executable the build
 *   shipped: `$CARGO_TARGET_DIR/release/trusttunnel.exe` when that variable is set (a build with
 *   CARGO_TARGET_DIR leaves nothing in the default folder, and an old executable left there would
 *   be judged instead — the same rule as scripts/build-test-installer.ps1), else
 *   `gui-pro/src-tauri/target/release/trusttunnel.exe` next to this script's repository.
 *
 * Usage: node scripts/build-label-gate.cjs --dist <dir> [--exe <path>]
 *        node scripts/build-label-gate.cjs --diag-only [--exe <path>]   (the marker check alone)
 * Exit:  0 clean, 1 label or diagnostic marker compiled in, 2 cannot measure / stale.
 *        With both checks any 1 wins, else any 2, else 0.
 */
"use strict";

const fs = require("fs");
const path = require("path");

/** The marker of the test builds that had the hotspot diagnostic switched on. In two halves, so that no file spells it. */
const DIAG_MARKER = "TT-HOTSPOT-" + "DIAG-ON";

/**
 * All `buildHash:` property-literal occurrences in `text`.
 * Matches a `"`, `'` or plain backtick string literal following the `buildHash:` key, handling
 * backslash escapes so an escaped quote inside the value does not end the literal early. A
 * backtick literal containing `${` (an actual template interpolation, not a plain string) is
 * skipped — it is not a literal build label. A non-literal value (an identifier, e.g. the
 * destructuring form `{buildHash:t}`) is ignored: this is exactly what happens when the label call
 * site has moved to a form this gate cannot read, and is reported as CANNOT MEASURE by the caller.
 * Returns `{ value, offset }[]`, in the order found (findings across files are sorted by the caller).
 */
function findLabelLiterals(text) {
  const results = [];
  const keyRe = /buildHash\s*:/g;
  let m;
  while ((m = keyRe.exec(text)) !== null) {
    const keyEnd = m.index + m[0].length;
    let i = keyEnd;
    while (i < text.length && /\s/.test(text[i])) i++;
    const quote = text[i];
    if (quote !== '"' && quote !== "'" && quote !== "`") {
      // Not a literal (identifier, function call, etc.) — nothing to read here.
      keyRe.lastIndex = keyEnd;
      continue;
    }
    let j = i + 1;
    let raw = "";
    let sawInterpolation = false;
    let closed = false;
    while (j < text.length) {
      const ch = text[j];
      if (ch === "\\" && j + 1 < text.length) {
        raw += ch + text[j + 1];
        j += 2;
        continue;
      }
      if (quote === "`" && ch === "$" && text[j + 1] === "{") {
        sawInterpolation = true;
        break;
      }
      if (ch === quote) {
        closed = true;
        j++;
        break;
      }
      raw += ch;
      j++;
    }
    if (!closed || sawInterpolation) {
      // An actual template literal with interpolation, or an unterminated string — not a plain
      // compiled-in literal. Resume scanning right after the key so we do not re-match inside it.
      keyRe.lastIndex = keyEnd;
      continue;
    }
    const value = raw.replace(/\\(.)/g, "$1");
    results.push({ value, offset: m.index });
    keyRe.lastIndex = j;
  }
  return results;
}

/**
 * Whether `chunkFileName` is embedded in the executable at `exeBuffer` — i.e. whether its asset
 * key appears in the exe's bytes. Asset keys are stored uncompressed even though Tauri
 * Brotli-compresses each asset's body, so this is a plain byte search, never a decompression.
 */
function isChunkEmbedded(exeBuffer, chunkFileName) {
  return exeBuffer.indexOf(Buffer.from(`assets/${chunkFileName}`, "latin1")) !== -1;
}

/**
 * Reads every `.js` chunk in `distDir`/assets, finds any compiled-in `buildHash:` literal, proves
 * each chunk that carries one is embedded in the executable at `exePath`, and judges the result.
 * Returns `{ code, lines }`. Reads no environment variable at all — its only inputs are the two
 * paths given on the command line.
 */
function judge({ distDir, exePath }) {
  const assetsDir = path.join(distDir, "assets");
  let entries;
  try {
    entries = fs.readdirSync(assetsDir);
  } catch {
    return {
      code: 2,
      lines: [`CANNOT MEASURE: no dist/assets directory in ${distDir} — build the frontend first (npm run build)`],
    };
  }
  const jsFiles = entries.filter((n) => n.endsWith(".js")).sort();
  if (jsFiles.length === 0) {
    return {
      code: 2,
      lines: [`CANNOT MEASURE: no .js files in ${assetsDir} — build the frontend first (npm run build)`],
    };
  }

  // Collect every buildHash: literal across every chunk, sorted by chunk file name then offset
  // (the ordering edge: with labels in several chunks, every one is reported in a stable order).
  const findings = [];
  for (const file of jsFiles) {
    const text = fs.readFileSync(path.join(assetsDir, file), "utf8");
    for (const lit of findLabelLiterals(text)) {
      findings.push({ chunk: file, value: lit.value, offset: lit.offset });
    }
  }
  findings.sort((a, b) => (a.chunk === b.chunk ? a.offset - b.offset : a.chunk < b.chunk ? -1 : 1));

  if (findings.length === 0) {
    return {
      code: 2,
      lines: [`CANNOT MEASURE: no string-literal buildHash in ${assetsDir} — the call site moved or nothing was built`],
    };
  }

  let exeBuffer;
  try {
    exeBuffer = fs.readFileSync(exePath);
  } catch {
    return {
      code: 2,
      lines: [`CANNOT MEASURE: cannot read ${exePath} — build the installer first (npx tauri build --bundles nsis)`],
    };
  }

  const chunksWithFindings = [...new Set(findings.map((f) => f.chunk))].sort();
  const staleChunks = chunksWithFindings.filter((c) => !isChunkEmbedded(exeBuffer, c));
  if (staleChunks.length > 0) {
    const lines = staleChunks.map(
      (chunk) =>
        `STALE: ${chunk} is not the bundle ${path.basename(exePath)} embeds — dist/ was rebuilt after ` +
        "the executable; rebuild the installer (npx tauri build --bundles nsis) and re-run",
    );
    // Labels seen are informational only here — the STALE verdict does not vouch for them either way.
    for (const f of findings) lines.push(`  (seen: buildHash="${f.value}" in ${f.chunk})`);
    return { code: 2, lines };
  }

  const nonEmpty = findings.filter((f) => f.value !== "");
  if (nonEmpty.length > 0) {
    const lines = nonEmpty.map(
      (f) =>
        `RESULT: FAIL — build label "${f.value}" is compiled into ${f.chunk}; unset VITE_BUILD_HASH ` +
        "(Remove-Item Env:VITE_BUILD_HASH) and rebuild",
    );
    return { code: 1, lines };
  }

  const lines = chunksWithFindings.map(
    (chunk) => `RESULT: PASS — no build label in ${chunk} (embedded in ${path.basename(exePath)})`,
  );
  return { code: 0, lines };
}

/**
 * Whether the executable at `exePath` carries the hotspot diagnostic marker.
 * Returns `{ code, lines }`: 2 when the file cannot be read, 1 with the marker, 0 without it. The
 * pass line is not `RESULT: PASS`, so a stale-label verdict cannot be mistaken for it.
 */
function judgeDiag({ exePath }) {
  const name = path.basename(exePath);
  let exeBuffer;
  try {
    exeBuffer = fs.readFileSync(exePath);
  } catch {
    return {
      code: 2,
      lines: [`CANNOT MEASURE: cannot read ${exePath} — build the installer first (npx tauri build --bundles nsis)`],
    };
  }
  if (exeBuffer.indexOf(Buffer.from(DIAG_MARKER, "latin1")) !== -1) {
    return {
      code: 1,
      lines: [`RESULT: FAIL — ${name} is an old test build with the hotspot diagnostic switched on; build the installer again`],
    };
  }
  return { code: 0, lines: [`OK: no hotspot diagnostic in ${name}`] };
}

/** Any 1 gives 1, else any 2 gives 2, else 0: a failure is never hidden by an unmeasurable check. */
function combineCodes(...codes) {
  if (codes.includes(1)) return 1;
  if (codes.includes(2)) return 2;
  return 0;
}

/**
 * The executable to judge: the explicit argument, else the one under `CARGO_TARGET_DIR` when that is
 * set, else the default target folder of the app crate.
 */
function resolveExe({ exeArg, env = process.env, cwd = process.cwd() }) {
  if (exeArg) return path.resolve(cwd, exeArg);
  const targetDir = env.CARGO_TARGET_DIR;
  if (targetDir) return path.resolve(cwd, targetDir, "release", "trusttunnel.exe");
  return path.resolve(__dirname, "..", "gui-pro", "src-tauri", "target", "release", "trusttunnel.exe");
}

function main(argv) {
  const args = argv.slice(2);
  const distIdx = args.indexOf("--dist");
  const exeIdx = args.indexOf("--exe");
  const distArg = distIdx !== -1 ? args[distIdx + 1] : undefined;
  const exeArg = exeIdx !== -1 ? args[exeIdx + 1] : undefined;
  const diagOnly = args.includes("--diag-only");
  // A flag that is given but has no value (`--exe` last) is a usage error, not "use the default".
  if ((exeIdx !== -1 && !exeArg) || (!distArg && !diagOnly)) {
    console.error("build-label-gate: usage:");
    console.error("  node scripts/build-label-gate.cjs --dist <dir> [--exe <path>]");
    console.error("  node scripts/build-label-gate.cjs --diag-only [--exe <path>]");
    return 2;
  }
  const exePath = resolveExe({ exeArg });
  const results = [];
  if (!diagOnly) results.push(judge({ distDir: path.resolve(distArg), exePath }));
  results.push(judgeDiag({ exePath }));
  for (const result of results) for (const line of result.lines) console.log(line);
  return combineCodes(...results.map((r) => r.code));
}

module.exports = {
  DIAG_MARKER,
  combineCodes,
  findLabelLiterals,
  isChunkEmbedded,
  judge,
  judgeDiag,
  resolveExe,
};

if (require.main === module) process.exit(main(process.argv));
