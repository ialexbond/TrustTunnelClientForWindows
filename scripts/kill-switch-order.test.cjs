"use strict";

// Source-order guard for VpnWinTunnel::init (Phase 40, R-01, D-03).
//
// The untunneled-traffic block must exist before the WinTUN adapter, the DNS
// settings and the routes: otherwise a new connection can leave directly while
// the tunnel is still being set up. The block needs only constants and the
// settings (the TUN addresses are fixed defaults, the routed set is a pure
// function of the route arrays), so it can be the first step. Native code
// cannot be unit-tested without touching WFP, so this guard reads the source.
//
// The share guard (Phase 41, D-17, D-20) has places of its own. Started later than
// right after the block, it lets hotspot devices past the tunnel while the adapter
// is set up. Without the tunnel index it keeps them blocked for good. Stopped in
// deinit(), it ends before the library's block does. The app waits for its three
// log lines, so each of them stands exactly once.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");

const SOURCE = path.join(__dirname, "..", "net", "src", "os_tunnel_win.cpp");
const INIT_SIGNATURE = "ag::VpnError ag::VpnWinTunnel::init(";
const INSTALLED_LINE = "Kill switch block installed";
const CLIENT_SOURCE = path.join(__dirname, "..", "trusttunnel", "src", "client.cpp");
const GUARD_SOURCE = path.join(__dirname, "..", "net", "src", "win_share_guard.cpp");
const GUARD_LINES = ["Share guard armed", "Share guard released", "Share guard failed: code="];

// The source without its comments, because a call in a comment does nothing. Texts in quotes stay as they are.
function codeOf(source) {
  const token = /"(?:[^"\\\r\n]|\\.)*"|'(?:[^'\\\r\n]|\\.)'|\/\/[^\r\n]*|\/\*[\s\S]*?\*\//g;
  return source.replace(token, (found) => (found.startsWith("/") ? "" : found));
}

// A call counts only when no identifier character precedes the name, so
// `get_setup_routes(` is never read as `setup_routes(`.
function callIndex(body, name) {
  const pattern = new RegExp(`(^|[^A-Za-z0-9_])${name}\\(`);
  const match = pattern.exec(body);
  return match ? match.index + match[1].length : -1;
}

// Body of init: from its signature to the next top-level function, i.e. the
// first line that starts a definition at column 0 after the signature.
function extractInitBody(source) {
  const start = source.indexOf(INIT_SIGNATURE);
  if (start < 0) {
    return null;
  }
  const rest = source.slice(start + INIT_SIGNATURE.length);
  const next = /\r?\n(?:bool|void|int|static|ag::|[A-Za-z_:<>]+ ag::)[^\r\n]*\(/.exec(rest.slice(rest.indexOf("{")));
  const open = rest.indexOf("{");
  return next ? rest.slice(open, open + next.index) : rest.slice(open);
}

// True when the code closes the branch it begins in, as it does before an `else`.
function leavesItsBranch(code) {
  let depth = 0;
  for (const c of code.replace(/"(?:[^"\\\r\n]|\\.)*"/g, "")) {
    depth += c === "{" ? 1 : c === "}" ? -1 : 0;
    if (depth < 0) {
      return true;
    }
  }
  return false;
}

function checkInitOrder(source) {
  const violations = [];
  const body = extractInitBody(codeOf(source));
  if (body === null) {
    return ["VpnWinTunnel::init was not found"];
  }
  const block = callIndex(body, "block_untunneled");
  if (block < 0) {
    return ["init never calls block_untunneled("];
  }
  for (const later of ["initialize_wintun", "setup_dns", "setup_routes"]) {
    const at = callIndex(body, later);
    if (at >= 0 && block > at) {
      violations.push(`block_untunneled( comes after ${later}(`);
    }
  }
  const line = body.indexOf(INSTALLED_LINE);
  const wintun = callIndex(body, "initialize_wintun");
  // The app raises "held" on the first marker line, so a second one would let a
  // later step (adapter, DNS, routes) announce a hold that is not new (EC-65).
  const lineCount = body.split(INSTALLED_LINE).length - 1;
  if (line < 0) {
    violations.push(`the log line "${INSTALLED_LINE}" is missing`);
  } else if (lineCount !== 1) {
    violations.push(`the log line "${INSTALLED_LINE}" must appear exactly once, found ${lineCount}`);
  } else if (line < block || (wintun >= 0 && line > wintun)) {
    violations.push(`the log line "${INSTALLED_LINE}" must sit between block_untunneled( and initialize_wintun(`);
  } else if (leavesItsBranch(body.slice(block, line))) {
    violations.push(`the log line "${INSTALLED_LINE}" must sit in the same branch as block_untunneled(`);
  }
  return violations;
}

function countOf(text, part) {
  return text.split(part).length - 1;
}

function checkShareGuard(tunnelSource, guardSource) {
  const violations = [];
  const tunnel = codeOf(tunnelSource);
  const guard = codeOf(guardSource);
  const body = extractInitBody(tunnel);
  if (body === null) {
    return ["VpnWinTunnel::init was not found"];
  }

  // As the very next statement it is inside the Kill Switch branch, on no condition of its own, and before the adapter:
  // checkInitOrder holds the line itself in its place.
  const started = new RegExp(`"${INSTALLED_LINE}"\\);\\s*m_share_guard\\.start\\(\\);`).test(body);
  if (countOf(tunnel, "m_share_guard.start(") !== 1 || !started) {
    violations.push(`m_share_guard.start(); must stand exactly once, right after the line "${INSTALLED_LINE}"`);
  }

  const index = body.search(/m_if_index = get_wintun_adapter_index\(m_wintun_adapter\);\s*m_share_guard\.set_tun_index\(m_if_index\);/);
  const early = ["create_wintun_session", "setup_routes"].every((later) => {
    const at = callIndex(body, later);
    return at < 0 || index < at;
  });
  if (countOf(tunnel, "m_share_guard.set_tun_index(") !== 1 || index < 0 || !early) {
    violations.push(
      "m_share_guard.set_tun_index(m_if_index); must stand exactly once, right after m_if_index gets the index of the adapter and before the session and the routes",
    );
  }

  // The destructor's own body: up to the first brace at column 0 behind its definition.
  const definition = tunnel.indexOf("ag::VpnWinTunnel::~VpnWinTunnel()");
  const rest = definition < 0 ? "" : tunnel.slice(definition);
  const destructor = rest.slice(0, rest.search(/\r?\n\}/) + 1);
  if (countOf(tunnel, "m_share_guard.stop(") !== 1 || !/m_share_guard\.stop\(\);\s*$/.test(destructor)) {
    violations.push("m_share_guard.stop(); must stand exactly once, as the last statement of the destructor");
  }

  for (const line of GUARD_LINES) {
    const found = countOf(guard, line);
    if (found !== 1) {
      violations.push(`the guard line "${line}" must appear exactly once, found ${found}`);
    }
  }
  return violations;
}

test("VpnWinTunnel::init installs the block before the adapter, DNS and routes", () => {
  const source = fs.readFileSync(SOURCE, "utf8");
  assert.deepEqual(checkInitOrder(source), []);
});

test("get_setup_routes( is never counted as setup_routes(", () => {
  const body = "{ get_setup_routes(a); block_untunneled(x); setup_routes(a); }";
  assert.equal(callIndex(body, "setup_routes"), body.indexOf(" setup_routes(") + 1);
});

test("mutation self-check: today's order (block last) reports a violation", () => {
  const legacy = [
    "ag::VpnError ag::VpnWinTunnel::init(const A *a, const B *b) {",
    "    initialize_wintun(b->lib);",
    "    setup_dns();",
    "    get_setup_routes(r4, r6);",
    "    setup_routes(r4, r6);",
    "    if (b->block_untunneled) {",
    "        m_firewall.block_untunneled(a4, a6, r4, r6, ports);",
    "    }",
    "    return {};",
    "}",
    "",
    "bool ag::VpnWinTunnel::setup_interface() {",
    "    return true;",
    "}",
  ].join("\n");
  const violations = checkInitOrder(legacy);
  assert.ok(violations.some((v) => v.includes("after initialize_wintun(")), violations.join("; "));
  assert.ok(violations.some((v) => v.includes("after setup_routes(")), violations.join("; "));
});

test("a body with the block first and the line in place passes", () => {
  const good = [
    "ag::VpnError ag::VpnWinTunnel::init(const A *a, const B *b) {",
    "    m_firewall.block_untunneled(a4, a6, r4, r6, ports);",
    "    infolog(logger, \"Kill switch block installed\");",
    "    initialize_wintun(b->lib);",
    "    setup_dns();",
    "    setup_routes(r4, r6);",
    "    return {};",
    "}",
    "",
    "bool ag::VpnWinTunnel::setup_interface() {",
    "    block_untunneled(unrelated);",
    "}",
  ].join("\n");
  assert.deepEqual(checkInitOrder(good), []);
});

test("a block or a marker line in a comment does not count", () => {
  const init = (block, line) =>
    ["ag::VpnError ag::VpnWinTunnel::init(const A *a) {", block, line, "    initialize_wintun(b->lib);", "}"].join("\n");
  const block = "    m_firewall.block_untunneled(a4, a6, r4, r6, ports);";
  const line = '    infolog(logger, "Kill switch block installed");';
  assert.deepEqual(checkInitOrder(init(block, line)), []);
  assert.ok(checkInitOrder(init(`    //${block}`, line)).some((v) => v.includes("never calls")));
  assert.ok(checkInitOrder(init(block, `    /*${line} */`)).some((v) => v.includes("is missing")));
});

test("a marker line outside the branch of the block is reported", () => {
  const init = (between) =>
    [
      "ag::VpnError ag::VpnWinTunnel::init(const A *a) {",
      "    if (a->block_untunneled) {",
      "        if (auto err = m_firewall.block_untunneled(a4, a6, r4, r6, ports)) {",
      '            return {-1, AG_FMT("{}", err->str())};',
      "        }",
      between,
      '        infolog(logger, "Kill switch block installed");',
      "    }",
      "    initialize_wintun(b->lib);",
      "}",
    ].join("\n");
  assert.deepEqual(checkInitOrder(init("")), []);
  for (const between of ["    }\n    {", "    } else {"]) {
    assert.ok(checkInitOrder(init(between)).some((v) => v.includes("same branch")), between);
  }
});

test("a text in quotes is never read as a comment", () => {
  const source = 'log("see https://example.org"); start(); // stop();\nchar q = \'"\'; /* a\nb */ next();';
  assert.equal(codeOf(source), 'log("see https://example.org"); start(); \nchar q = \'"\';  next();');
});

test("a second marker line is reported (exactly one is allowed)", () => {
  const twice = [
    "ag::VpnError ag::VpnWinTunnel::init(const A *a) {",
    "    m_firewall.block_untunneled(a4, a6, r4, r6, ports);",
    "    infolog(logger, \"Kill switch block installed\");",
    "    initialize_wintun(b->lib);",
    "    infolog(logger, \"Kill switch block installed\");",
    "}",
  ].join("\n");
  assert.ok(checkInitOrder(twice).some((v) => v.includes("exactly once")));
});

test("the log line outside the block-to-adapter window is reported", () => {
  const bad = [
    "ag::VpnError ag::VpnWinTunnel::init(const A *a) {",
    "    m_firewall.block_untunneled(a4, a6, r4, r6, ports);",
    "    initialize_wintun(b->lib);",
    "    infolog(logger, \"Kill switch block installed\");",
    "}",
  ].join("\n");
  assert.ok(checkInitOrder(bad).some((v) => v.includes("must sit between")));
});

const GUARD_CALLS = {
  start: "        m_share_guard.start();",
  index: "    m_share_guard.set_tun_index(m_if_index);",
  stop: "    m_share_guard.stop();",
};

// A small tunnel source with every call in its place; `edit` moves or drops lines of it.
function tunnelWithGuard(edit = (lines) => lines) {
  return edit([
    "ag::VpnError ag::VpnWinTunnel::init(const A *a, const B *b) {",
    "    if (b->block_untunneled) {",
    "        m_firewall.block_untunneled(a4, a6, r4, r6, ports);",
    '        infolog(logger, "Kill switch block installed");',
    GUARD_CALLS.start,
    "    }",
    "    initialize_wintun(b->lib);",
    "    m_if_index = get_wintun_adapter_index(m_wintun_adapter);",
    GUARD_CALLS.index,
    "    m_wintun_session = create_wintun_session(t4, t6, m_wintun_adapter, 1);",
    "    setup_routes(r4, r6);",
    "    return {};",
    "}",
    "",
    "void ag::VpnWinTunnel::deinit() {",
    "    close_wintun(m_wintun_session, m_wintun_adapter);",
    "}",
    "",
    "ag::VpnWinTunnel::~VpnWinTunnel() {",
    "    CloseHandle(m_wintun_quit_event);",
    GUARD_CALLS.stop,
    "}",
  ]).join("\n");
}

// Takes the line out and, with `behind`, puts it back after the line that contains that text.
function moved(line, behind) {
  return (lines) => {
    const without = lines.filter((l) => l !== line);
    assert.equal(without.length, lines.length - 1);
    if (behind !== undefined) {
      const at = without.findIndex((l) => l.includes(behind));
      assert.ok(at >= 0, behind);
      without.splice(at + 1, 0, line);
    }
    return without;
  };
}

function replaced(line, by) {
  return (lines) => lines.map((l) => (l === line ? by : l));
}

const START_RULE = "m_share_guard.start(); must stand exactly once";
const INDEX_RULE = "m_share_guard.set_tun_index(m_if_index); must stand exactly once";
const STOP_RULE = "m_share_guard.stop(); must stand exactly once";

const GOOD_GUARD = GUARD_LINES.map((line) => `infolog(logger, "${line}");`).join("\n");

test("the share guard starts right after the block and learns the tunnel index", () => {
  assert.deepEqual(
    checkShareGuard(fs.readFileSync(SOURCE, "utf8"), fs.readFileSync(GUARD_SOURCE, "utf8")),
    [],
  );
  assert.deepEqual(checkShareGuard(tunnelWithGuard(), GOOD_GUARD), []);
});

test("a share guard in the wrong place is reported", () => {
  const cases = [
    ["start after the adapter", moved(GUARD_CALLS.start, "initialize_wintun("), START_RULE],
    [
      "start behind the Kill Switch branch",
      (lines) => {
        const out = lines.filter((l) => l !== GUARD_CALLS.start);
        out.splice(out.indexOf("    }") + 1, 0, GUARD_CALLS.start);
        return out;
      },
      START_RULE,
    ],
    ["no start", moved(GUARD_CALLS.start), START_RULE],
    ["start in a comment", replaced(GUARD_CALLS.start, "        // m_share_guard.start();"), START_RULE],
    ["start on a condition", replaced(GUARD_CALLS.start, "        if (x) { m_share_guard.start(); }"), START_RULE],
    ["index before it is known", moved(GUARD_CALLS.index, "initialize_wintun("), INDEX_RULE],
    ["index after the routes", moved(GUARD_CALLS.index, "setup_routes("), INDEX_RULE],
    ["no index", moved(GUARD_CALLS.index), INDEX_RULE],
    ["another index", replaced(GUARD_CALLS.index, "    m_share_guard.set_tun_index(0);"), INDEX_RULE],
    [
      "a zero index of its own",
      replaced(GUARD_CALLS.index, `    m_if_index = 0;\n${GUARD_CALLS.index}`),
      INDEX_RULE,
    ],
    ["index in a comment", replaced(GUARD_CALLS.index, "    /* m_share_guard.set_tun_index(m_if_index); */"), INDEX_RULE],
    ["stop in deinit", moved(GUARD_CALLS.stop, "close_wintun("), STOP_RULE],
    ["stop first in the destructor", moved(GUARD_CALLS.stop, "::~VpnWinTunnel()"), STOP_RULE],
    ["no stop", moved(GUARD_CALLS.stop), STOP_RULE],
  ];
  for (const [name, edit, expected] of cases) {
    const violations = checkShareGuard(tunnelWithGuard(edit), GOOD_GUARD);
    assert.ok(violations.some((v) => v.includes(expected)), `${name}: ${violations.join("; ")}`);
  }
});

test("a second or missing share guard line is reported", () => {
  for (const line of GUARD_LINES) {
    const own = `infolog(logger, "${line}");`;
    const missing = GOOD_GUARD.replace(own, "");
    const twice = `${GOOD_GUARD}\n${own}`;
    const inComment = GOOD_GUARD.replace(own, `// ${own}`);
    for (const [guard, found] of [[missing, 0], [inComment, 0], [twice, 2]]) {
      assert.deepEqual(checkShareGuard(tunnelWithGuard(), guard), [
        `the guard line "${line}" must appear exactly once, found ${found}`,
      ]);
    }
  }
});

// The block is only as good as the switch that asks for it, and the library's own default is off. A merge that drops
// this one line would leave a Kill Switch that is on in the profile and does nothing.
function checkSwitchReachesTunnel(source) {
  const code = codeOf(source);
  const start = code.indexOf("vpn_win_tunnel_settings_defaults()");
  const init = code.indexOf("m_tunnel->init(&tunnel_settings, &win_settings)");
  if (start < 0 || init < start) {
    return ["the settings of the Windows tunnel were not found"];
  }
  const set = code.slice(start, init).match(/win_settings\.block_untunneled\s*=[^;]*;/g) ?? [];
  if (set.length === 1 && /=\s*m_config\.killswitch_enabled\s*;$/.test(set[0])) {
    return [];
  }
  return [`block_untunneled must be set once, from the profile's Kill Switch, found ${set.length}: ${set.join(" ")}`];
}

test("the Kill Switch of the profile reaches the tunnel", () => {
  const source = fs.readFileSync(CLIENT_SOURCE, "utf8");
  assert.deepEqual(checkSwitchReachesTunnel(source), []);

  const line = "win_settings.block_untunneled = m_config.killswitch_enabled;";
  assert.equal(source.split(line).length, 2);
  for (const broken of ["", `// ${line}`, line.replace("m_config.killswitch_enabled", "false"), `${line} ${line}`]) {
    assert.equal(checkSwitchReachesTunnel(source.replace(line, broken)).length, 1, broken);
  }
  assert.equal(checkSwitchReachesTunnel("").length, 1);
});

module.exports = { checkInitOrder, checkShareGuard, checkSwitchReachesTunnel };
