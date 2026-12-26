"use strict";

const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");
const { EXPECTED_VERSION, EXPECTED_POLICY_VERSION, DEFAULT_CORE, validateWindowsExecutable, verifyCore } = require("./core-compatibility-gate.cjs");

// Synthetic header fixtures never execute. Query results are injected, so this
// suite is safe on CI with no Windows core, network, or user settings.
const CORE_HELP = "  --routing-policy-version\r\n  --endpoint-probe-version\r\n  --probe-endpoint arg\r\n"
  + "--network-guard-cleanup-version\r\n--network-guard-release\r\n";

function executable() {
  const bytes = Buffer.alloc(1024);
  bytes.write("MZ");
  bytes.writeUInt32LE(0x80, 0x3c);
  bytes.write("PE\0\0", 0x80);
  bytes.writeUInt16LE(0x8664, 0x84);
  bytes.writeUInt16LE(1, 0x86);
  bytes.writeUInt16LE(240, 0x94);
  bytes.writeUInt16LE(0x22, 0x96);
  bytes.writeUInt16LE(0x20b, 0x98);
  return bytes;
}

function fixture(overrides = {}, bytes = executable()) {
  const calls = [];
  const results = {
    "--version": { status: 0, stdout: `trusttunnel_client ${EXPECTED_VERSION}\r\n` },
    "--help": { status: 1, stdout: CORE_HELP },
    "--routing-policy-version": { status: 0, stdout: `${EXPECTED_POLICY_VERSION}\r\n` },
    "--endpoint-probe-version": { status: 0, stdout: "1\r\n" },
    "--network-guard-cleanup-version": { status: 0, stdout: "1\r\n" },
    ...overrides,
  };
  return {
    calls,
    options: {
      platform: "win32",
      readFile: () => bytes,
      probe: (_file, flag) => { calls.push(flag); return results[flag]; },
    },
  };
}

test("matching Windows core reports its measured hash and only uses read-only queries", () => {
  const bytes = executable();
  const { calls, options } = fixture({}, bytes);
  const result = verifyCore(DEFAULT_CORE, options);
  assert.deepEqual(calls, ["--version", "--help", "--routing-policy-version", "--endpoint-probe-version", "--network-guard-cleanup-version"]);
  assert.equal(result.version, "1.3.0");
  assert.equal(result.policyVersion, "1");
  assert.equal(result.endpointProbeVersion, "1");
  assert.equal(result.cleanupVersion, "1");
  assert.equal(result.sha256, crypto.createHash("sha256").update(bytes).digest("hex"));
});

test("installed 1.1.7 is rejected before any fork-only flag is sent", () => {
  const { calls, options } = fixture({ "--version": { status: 0, stdout: "trusttunnel_client 1.1.7\n" } });
  assert.throws(() => verifyCore(DEFAULT_CORE, options), /must report trusttunnel_client 1\.3\.0/);
  assert.deepEqual(calls, ["--version"]);
});

test("fork core 1.1.12 is rejected after the 1.3.0 sync before any fork-only flag is sent", () => {
  const { calls, options } = fixture({ "--version": { status: 0, stdout: "trusttunnel_client 1.1.12\r\n" } });
  assert.throws(() => verifyCore(DEFAULT_CORE, options), /must report trusttunnel_client 1\.3\.0/);
  assert.deepEqual(calls, ["--version"]);
});

test("official 1.3.0 without the fork capability is rejected without querying an unknown flag", () => {
  const { calls, options } = fixture({ "--help": { status: 1, stdout: "--help\n--version\n" } });
  assert.throws(() => verifyCore(DEFAULT_CORE, options), /does not advertise/);
  assert.deepEqual(calls, ["--version", "--help"]);
});

test("older fork without endpoint probes never receives its unknown query flag", () => {
  const { calls, options } = fixture({ "--help": { status: 1, stdout: "--routing-policy-version\n" } });
  assert.throws(() => verifyCore(DEFAULT_CORE, options), /protected endpoint probe capability/);
  assert.deepEqual(calls, ["--version", "--help", "--routing-policy-version"]);
});

for (const version of ["0", "2", "1\nextra"]) {
  test(`malformed endpoint probe capability ${JSON.stringify(version)} fails`, () => {
    const { options } = fixture({ "--endpoint-probe-version": { status: 0, stdout: version } });
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /must support endpoint probe 1/);
  });
}

for (const policy of ["0", "2", "", "1\nunexpected text"]) {
  test(`unsupported or malformed policy response ${JSON.stringify(policy)} fails`, () => {
    const { options } = fixture({ "--routing-policy-version": { status: 0, stdout: policy } });
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /must support routing policy 1/);
  });
}

test("capability flag must be a complete advertised option", () => {
  const { calls, options } = fixture({ "--help": { status: 0, stdout: "--routing-policy-version-future" } });
  assert.throws(() => verifyCore(DEFAULT_CORE, options), /does not advertise/);
  assert.deepEqual(calls, ["--version", "--help"]);
});

for (const failure of [{ status: null, error: new Error("timeout") }, { status: null, signal: "SIGTERM" }, { status: 7, stdout: "1" }]) {
  test(`failed query is rejected (${failure.error ? "timeout" : failure.signal || failure.status})`, () => {
    const { options } = fixture({ "--version": failure });
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /did not complete successfully/);
  });
}

test("empty or invalid executable stubs fail before any process starts", () => {
  for (const bytes of [Buffer.alloc(0), Buffer.from("fixture"), Buffer.alloc(80)]) {
    const { calls, options } = fixture({}, bytes);
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /executable header/);
    assert.deepEqual(calls, []);
  }
});

test("truncated PE, wrong architecture, DLL, and missing executable sections fail", () => {
  const truncated = executable(); truncated.writeUInt32LE(truncated.length - 4, 0x3c);
  const x86 = executable(); x86.writeUInt16LE(0x14c, 0x84);
  const dll = executable(); dll.writeUInt16LE(0x2022, 0x96);
  const noSections = executable(); noSections.writeUInt16LE(0, 0x86);
  for (const bytes of [truncated, x86, dll, noSections]) {
    assert.throws(() => validateWindowsExecutable(bytes));
  }
});

test("missing binary and a non-Windows host cannot pass", () => {
  const { calls, options } = fixture();
  assert.throws(() => verifyCore(DEFAULT_CORE, { ...options, readFile: () => { throw new Error("ENOENT"); } }), /missing or unreadable/);
  assert.throws(() => verifyCore(DEFAULT_CORE, { ...options, platform: "linux" }), /must be measured on Windows/);
  assert.deepEqual(calls, []);
});

test("release and bundle hooks check the exact Tauri sidecar, and prerelease exercises the gate", () => {
  const root = path.join(__dirname, "..");
  const conf = JSON.parse(fs.readFileSync(path.join(root, "gui-pro", "src-tauri", "tauri.conf.json"), "utf8"));
  const pkg = JSON.parse(fs.readFileSync(path.join(root, "gui-pro", "package.json"), "utf8"));
  assert.deepEqual(conf.bundle.externalBin, ["trusttunnel_client"]);
  assert.equal(path.basename(DEFAULT_CORE), "trusttunnel_client-x86_64-pc-windows-msvc.exe");
  assert.equal(conf.build.beforeBuildCommand, "npm run core:check && npm run build");
  assert.equal(conf.build.beforeBundleCommand, "npm run core:check");
  assert.equal(pkg.scripts["core:check"], "node ../scripts/windows-build-inputs.cjs && node ../scripts/core-compatibility-gate.cjs");
  assert.equal(pkg.scripts["core:test"], "node ../scripts/windows-build-inputs.test.cjs && node ../scripts/core-compatibility-gate.test.cjs && node ../scripts/kill-switch-order.test.cjs");
  assert.ok(pkg.scripts.prerelease.startsWith("npm run core:test && npm run core:check &&"));
});


test("previous fork cannot ship without cleanup-only support", () => {
  const { calls, options } = fixture({ "--help": { status: 1, stdout:
    "--routing-policy-version\n--endpoint-probe-version\n--probe-endpoint arg\n" } });
  assert.throws(() => verifyCore(DEFAULT_CORE, options), /cleanup-only support/);
  assert.deepEqual(calls, ["--version", "--help", "--routing-policy-version", "--endpoint-probe-version"]);
});

for (const version of ["0", "2", "", "1\nextra"]) {
  test(`unsupported cleanup-only capability ${JSON.stringify(version)} fails`, () => {
    const { options } = fixture({ "--network-guard-cleanup-version": { status: 0, stdout: version } });
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /must support cleanup-only capability 1/);
  });
}

for (const flag of ["--network-guard-arm", "--network-guard-session", "--gui-session"]) {
  test(`an executable that can activate the withdrawn external guard is rejected (${flag})`, () => {
    const { calls, options } = fixture({ "--help": { status: 1, stdout:
      CORE_HELP + `${flag}\r\n` } });
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /must not advertise an external network guard/);
    assert.deepEqual(calls, ["--version", "--help", "--routing-policy-version", "--endpoint-probe-version"]);
  });
}

for (const flag of ["--network-guard-cleanup-version", "--network-guard-release"]) {
  test(`cleanup support must advertise the exact option (${flag})`, () => {
    const { calls, options } = fixture({ "--help": { status: 1, stdout:
      CORE_HELP.replace(`${flag}\r\n`, `${flag}-future\r\n`) } });
    assert.throws(() => verifyCore(DEFAULT_CORE, options), /cleanup-only support/);
    assert.ok(!calls.includes("--network-guard-release"));
    assert.ok(!calls.includes("--network-guard-cleanup-version"));
  });
}
