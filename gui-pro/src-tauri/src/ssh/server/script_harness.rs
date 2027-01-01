//! Test-only harness that runs generated server scripts with bash against a fresh temporary
//! root (Phase 39, R2-MTP-IN-03, R2-CAM-IN-02).
//!
//! Why it exists: text tests cannot tell whether a generated root script behaves right (a
//! restore that stops the proxy before it checks the copy passed every text test). The harness
//! runs the real script text, with the server's commands replaced by shell functions that
//! record their calls, and without any risk for the development machine:
//!
//! - Git Bash on Windows maps `/etc`, `/opt`, `/usr` and `/tmp` into real host folders, so a
//!   script that names such a path would write to the host. Every server path of a whitelist is
//!   rebased into the temporary root, the absolute path of a stubbed or allowed tool is rewritten
//!   to its bare name, and before anything runs the rebased text is scanned: any remaining
//!   absolute path outside the root refuses the run (fail closed).
//! - Stub tools are exported shell functions defined before the script body; `sudo` never
//!   reaches a real sudo. `PATH` holds only a folder of wrappers for a fixed list of plain
//!   coreutils, so a network tool or an unknown command is "not found".
//! - The script runs under `set -u`, also in the inner `bash <<'X'` shells.
//!
//! Environment switch: `TT_REQUIRE_BASH=1` turns "no usable bash" from a skip into a failure.
//! Nothing here is compiled into the product.

// The API is shared with the other Phase 39 plans; not every method is used by every test run.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Server paths that are rebased into the temporary root. Anything else absolute is refused.
const SERVER_PREFIXES: [&str; 24] = [
    "/etc/letsencrypt",
    "/etc/systemd/system",
    "/etc/sysctl.d",
    "/etc/telemt",
    "/etc/nginx",
    "/etc/cron.d",
    "/etc/fail2ban",
    "/etc/mtproxy.env",
    "/etc/tt-relay",
    "/var/lib/fail2ban",
    "/var/lib/tt-mtproto",
    "/var/log/auth.log",
    "/var/log/nginx",
    "/var/www",
    "/opt/trusttunnel",
    "/opt/telemt",
    "/opt/MTProxy",
    "/opt/mtpr-simple",
    "/proc",
    "/usr/sbin/policy-rc.d",
    "/usr/local/sbin/trusttunnel-cert-renew.sh",
    "/tmp/tt-telemt.",
    "/bin/telemt",
    "/run/tt-removal",
];

/// Folders whose plain tools are rewritten to their bare name.
const TOOL_DIRS: [&str; 6] = [
    "/usr/local/sbin/",
    "/usr/local/bin/",
    "/usr/sbin/",
    "/usr/bin/",
    "/sbin/",
    "/bin/",
];

/// Absolute paths that never leave the machine in a harmful way.
const ALLOWED_ABSOLUTE: [&str; 4] = ["/dev/null", "/dev/stdin", "/dev/stdout", "/dev/stderr"];

/// Stub tools that exist by default. `nginx` and `curl` are opt-in (`enable_stub`).
const DEFAULT_STUBS: [&str; 19] = [
    "certbot",
    "systemctl",
    "nft",
    "ss",
    "apt-get",
    "apt-mark",
    "dpkg",
    "flock",
    "useradd",
    "userdel",
    "getent",
    "pkill",
    "pgrep",
    "ufw",
    "sysctl",
    "systemd-run",
    "timeout",
    "sudo",
    "sleep",
];

/// Plain tools reachable through `PATH` wrappers. No network tool, no `sudo`.
const COREUTILS: [&str; 41] = [
    "bash",
    "sh",
    "cat",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "rmdir",
    "install",
    "mktemp",
    "cmp",
    "chmod",
    "chown",
    "touch",
    "tee",
    "grep",
    "awk",
    "sed",
    "tr",
    "cut",
    "head",
    "tail",
    "sort",
    "uniq",
    "wc",
    "find",
    "seq",
    "ls",
    "stat",
    "date",
    "env",
    "basename",
    "dirname",
    "readlink",
    "sha256sum",
    "true",
    "false",
    "xargs",
    "id",
    "gzip",
    "base64",
];

/// Wall-clock limit for one script run; a runaway loop fails the test instead of hanging it.
const RUN_LIMIT: Duration = Duration::from_secs(120);

/// First `bash` that is a real shell: skip the System32 launcher (it starts WSL) and every
/// `WindowsApps` entry. `bash.exe` on Windows, `bash` elsewhere.
pub(crate) fn find_bash(path_var: &OsStr, system_root: Option<&Path>) -> Option<PathBuf> {
    let file = if cfg!(windows) { "bash.exe" } else { "bash" };
    let root = system_root.map(|r| {
        r.to_string_lossy()
            .to_lowercase()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string()
    });
    for dir in std::env::split_paths(path_var) {
        let lower = dir.to_string_lossy().to_lowercase().replace('\\', "/");
        let lower = lower.trim_end_matches('/');
        if lower.contains("windowsapps") {
            continue;
        }
        if let Some(root) = root.as_deref() {
            if !root.is_empty() && (lower == root || lower.starts_with(&format!("{root}/"))) {
                continue;
            }
        }
        let candidate = dir.join(file);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// `C:\a\b` becomes `/c/a/b` on Windows (the form Git Bash understands); other paths only get
/// forward slashes.
fn to_posix(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let b = s.as_bytes();
    if cfg!(windows) && b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/' {
        return format!("/{}{}", (b[0] as char).to_ascii_lowercase(), &s[2..]);
    }
    s
}

/// A character that may precede the first `/` of a path word.
fn is_boundary(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '\'' | '"'
                        | '`'
                        | '='
                        | '('
                        | ')'
                        | '<'
                        | '>'
                        | '|'
                        | ';'
                        | ','
                        | ':'
                        | '-'
                        | '{'
                        | '['
                        | ']'
                        | '!'
                        | '$'
                        | '}'
                        | '&'
                )
        }
    }
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@' | '*' | '/' | '~')
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+')
}

fn allowed_tool_names() -> BTreeSet<&'static str> {
    DEFAULT_STUBS
        .iter()
        .chain(COREUTILS.iter())
        .copied()
        .chain(["nginx", "mktemp", "cmp"])
        .collect()
}

/// Pure step 1 of the rebase: every whitelisted server prefix gets `root` in front. One pass
/// over the original text, so a rebased path is never rebased again.
fn rebase_prefixes(root: &str, script: &str) -> String {
    let mut prefixes: Vec<&str> = SERVER_PREFIXES.to_vec();
    prefixes.sort_by_key(|p| std::cmp::Reverse(p.len()));
    let mut out = String::with_capacity(script.len() + 256);
    let mut prev: Option<char> = None;
    let mut i = 0;
    while i < script.len() {
        let rest = &script[i..];
        if rest.starts_with('/') && is_boundary(prev) {
            if let Some(p) = prefixes.iter().find(|p| rest.starts_with(**p)) {
                out.push_str(root);
                out.push_str(p);
                prev = p.chars().last();
                i += p.len();
                continue;
            }
        }
        let c = rest.chars().next().expect("non-empty rest");
        out.push(c);
        prev = Some(c);
        i += c.len_utf8();
    }
    out
}

/// Pure step 2 of the rebase: the absolute path of a stubbed or allowed tool becomes its bare
/// name (`/usr/sbin/nft` -> `nft`), so the stub function runs instead of a host binary.
fn rewrite_tool_paths(text: &str) -> String {
    let names = allowed_tool_names();
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with('/') && is_boundary(prev) {
            if let Some(dir) = TOOL_DIRS.iter().find(|d| rest.starts_with(**d)) {
                let after = &rest[dir.len()..];
                let n = after.find(|c| !is_name_char(c)).unwrap_or(after.len());
                let name = &after[..n];
                let next = after[n..].chars().next();
                if !name.is_empty() && names.contains(name) && next != Some('/') {
                    out.push_str(name);
                    prev = name.chars().last();
                    i += dir.len() + n;
                    continue;
                }
            }
        }
        let c = rest.chars().next().expect("non-empty rest");
        out.push(c);
        prev = Some(c);
        i += c.len_utf8();
    }
    out
}

/// Pure rebase (`root` is the posix form of the temporary root).
fn rebase_with(root: &str, script: &str) -> String {
    rewrite_tool_paths(&rebase_prefixes(root, script))
}

/// Pure scan: every absolute path that still points outside `root`. A path under the root that
/// climbs out with `..` is reported too.
fn scan_outside_root_with(root: &str, text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut push = |token: String| {
        if !found.contains(&token) {
            found.push(token);
        }
    };
    // 1. Take out every path that starts at the root.
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(root) {
        stripped.push_str(&rest[..at]);
        stripped.push(' ');
        let after = &rest[at + root.len()..];
        let n = after.find(|c| !is_path_char(c)).unwrap_or(after.len());
        let token = &after[..n];
        if token.split('/').any(|seg| seg == "..") {
            push(format!("{root}{token}"));
        }
        rest = &after[n..];
    }
    stripped.push_str(rest);
    // 2. Collect the words that start with an absolute path.
    // `https://name/…` is no path; without a network tool nothing can follow it either.
    let stripped = stripped.replace("https://", "https:");
    let chars: Vec<char> = stripped.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let prev = if i == 0 { None } else { Some(chars[i - 1]) };
        if chars[i] == '/'
            && is_boundary(prev)
            && chars
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == '/')
        {
            let mut j = i;
            while j < chars.len() && is_path_char(chars[j]) {
                j += 1;
            }
            let token: String = chars[i..j].iter().collect();
            if !ALLOWED_ABSOLUTE.contains(&token.as_str()) {
                push(token);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    found
}

/// What one script run produced. `calls` holds the recorded stub calls in order.
#[derive(Debug, Clone)]
pub(crate) struct HarnessRun {
    pub(crate) status: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) calls: Vec<String>,
}

impl HarnessRun {
    /// Did a recorded call start with `prefix` (for example `systemctl stop telemt`)?
    pub(crate) fn called(&self, prefix: &str) -> bool {
        self.calls.iter().any(|c| c.starts_with(prefix))
    }

    /// Does one whole stdout line equal `token`?
    pub(crate) fn printed(&self, token: &str) -> bool {
        self.stdout.lines().any(|l| l.trim() == token)
    }
}

/// A fresh temporary root plus the bash that runs scripts against it.
pub(crate) struct ScriptHarness {
    root: PathBuf,
    root_posix: String,
    bash: PathBuf,
    bash_posix: String,
    /// Real posix path of each wrapped tool, as seen by the found bash.
    stubs: RefCell<BTreeSet<String>>,
}

impl Drop for ScriptHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Bash on its own, with nothing but its own folder on `PATH`.
fn bare_bash(bash: &Path) -> Command {
    let mut cmd = Command::new(bash);
    cmd.env_clear();
    let dir = bash.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut paths = vec![dir];
    if !cfg!(windows) {
        paths.push(PathBuf::from("/usr/bin"));
        paths.push(PathBuf::from("/bin"));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
    if let Some(sys) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", sys);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// Where the host's own `/etc` really is (`cygpath -m /etc` on Windows), for the canary checks.
pub(crate) fn host_etc_dir(bash: &Path) -> Option<PathBuf> {
    if !cfg!(windows) {
        return Some(PathBuf::from("/etc"));
    }
    let mut cmd = bare_bash(bash);
    cmd.args(["-c", "cygpath -m /etc"]);
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

impl ScriptHarness {
    /// Find bash and build the root. `None` (with one `SKIP script harness:` line) when there is
    /// no usable bash or tool; a panic instead when `TT_REQUIRE_BASH=1`.
    pub(crate) fn new() -> Option<ScriptHarness> {
        let require = std::env::var("TT_REQUIRE_BASH").is_ok_and(|v| v == "1");
        let skip = |reason: String| -> Option<ScriptHarness> {
            let message = format!("SKIP script harness: {reason}");
            if require {
                panic!("{message}");
            }
            eprintln!("{message}");
            None
        };
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let system_root = std::env::var_os("SystemRoot").map(PathBuf::from);
        let Some(bash) = find_bash(&path_var, system_root.as_deref()) else {
            return skip("no bash on PATH (the System32 launcher is not Git Bash)".into());
        };
        let probe = bare_bash(&bash)
            .args(["-c", "echo \"$BASH_VERSION\""])
            .output();
        match probe {
            Ok(o)
                if o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty() => {}
            _ => return skip(format!("{} does not print a BASH_VERSION", bash.display())),
        }
        // Real path of every wrapped tool, asked from the found bash with its own folder only.
        let listing = bare_bash(&bash)
            .args([
                "-c",
                &format!(
                    "for t in {}; do printf '%s=%s\\n' \"$t\" \"$(type -P \"$t\")\"; done",
                    COREUTILS.join(" ")
                ),
            ])
            .output();
        let Ok(listing) = listing else {
            return skip("could not list the coreutils".into());
        };
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        let mut tools: Vec<(String, String)> = Vec::new();
        for line in listing.lines() {
            let Some((name, real)) = line.split_once('=') else {
                continue;
            };
            if real.trim().is_empty() {
                return skip(format!("coreutil {name} is missing"));
            }
            tools.push((name.to_string(), real.trim().to_string()));
        }
        let bash_posix = tools
            .iter()
            .find(|(n, _)| n == "bash")
            .map(|(_, p)| p.clone())
            .unwrap_or_default();
        if bash_posix.is_empty() {
            return skip("bash does not report its own path".into());
        }
        let root =
            std::env::temp_dir().join(format!("tt-harness-{}", uuid::Uuid::new_v4().simple()));
        let root_posix = to_posix(&root);
        if root_posix.chars().any(char::is_whitespace) {
            return skip(format!(
                "the temporary root {root_posix} contains whitespace"
            ));
        }
        if SERVER_PREFIXES.iter().any(|p| root_posix.contains(p)) {
            return skip(format!(
                "the temporary root {root_posix} contains a server path"
            ));
        }
        let harness = ScriptHarness {
            root,
            root_posix,
            bash,
            bash_posix: bash_posix.clone(),
            stubs: RefCell::new(DEFAULT_STUBS.iter().map(|s| s.to_string()).collect()),
        };
        for dir in [
            ".harness/bin",
            ".harness/units",
            ".harness/fail",
            "tmp",
            "home",
        ] {
            fs::create_dir_all(harness.root.join(dir)).expect("create harness folders");
        }
        for (name, real) in &tools {
            // `sh` runs as bash: the generated scripts are bash scripts.
            let target = if name == "sh" { &bash_posix } else { real };
            let wrapper = format!("#!{bash_posix}\nexec {target} \"$@\"\n");
            fs::write(harness.root.join(".harness/bin").join(name), wrapper)
                .expect("write the tool wrapper");
        }
        fs::write(harness.root.join(".harness/calls.log"), "").expect("create calls.log");
        Some(harness)
    }

    /// The root as a path on this machine.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The root in the form the scripts see.
    pub(crate) fn root_posix(&self) -> &str {
        &self.root_posix
    }

    /// The found bash.
    pub(crate) fn bash(&self) -> &Path {
        &self.bash
    }

    /// Rebase a script (or any server path) into the root.
    pub(crate) fn rebase(&self, script: &str) -> String {
        rebase_with(&self.root_posix, script)
    }

    /// Absolute paths in `text` that point outside the root (after the root's own are removed).
    pub(crate) fn scan_outside_root(&self, text: &str) -> Vec<String> {
        scan_outside_root_with(&self.root_posix, text)
    }

    /// Enable a stub that is off by default (`nginx`).
    pub(crate) fn enable_stub(&self, name: &str) {
        self.stubs.borrow_mut().insert(name.to_string());
    }

    /// Leave a stub out, so the tool is "not found" (for example `flock`).
    pub(crate) fn disable_stub(&self, name: &str) {
        self.stubs.borrow_mut().remove(name);
    }

    /// Make a stub or logged tool fail: always when `when_args_contain` is empty, otherwise only
    /// when the space-joined arguments contain that text.
    pub(crate) fn fail(&self, command: &str, when_args_contain: &str) {
        fs::write(
            self.root.join(".harness/fail").join(command),
            when_args_contain,
        )
        .expect("write the fail rule");
    }

    /// Make a stub or logged tool fail as long as there is a file at `server_path`.
    pub(crate) fn fail_while_exists(&self, command: &str, server_path: &str) {
        self.fail(command, &format!("\n{}{server_path}\n", self.root_posix));
    }

    /// From now on `pkill -f <pattern>` ends the running script when the pattern occurs in the
    /// script text, the way the real tool ends the shell whose command line holds its own
    /// pattern (an SSH exec runs `sh -c "<command>"`). Off by default: a script that reaches the
    /// server through a `bash <<'EOF'` heredoc has no such command line, and most scripts under
    /// test are of that kind.
    pub(crate) fn pkill_matches_own_command_line(&self) {
        fs::write(self.root.join(".harness/pkill.selfmatch"), "").expect("write pkill.selfmatch");
    }

    // ---- state helpers: server paths are mapped into the root ------------------------

    fn mapped(&self, server_path: &str) -> PathBuf {
        assert!(server_path.starts_with('/'), "server path: {server_path}");
        self.root.join(server_path.trim_start_matches('/'))
    }

    /// Write a file at a server path, making its folders.
    pub(crate) fn write(&self, server_path: &str, content: &str) {
        let at = self.mapped(server_path);
        fs::create_dir_all(at.parent().expect("parent")).expect("create folders");
        fs::write(at, content).expect("write file");
    }

    /// Read a file at a server path; panics when it is missing.
    pub(crate) fn read(&self, server_path: &str) -> String {
        self.try_read(server_path)
            .unwrap_or_else(|| panic!("{server_path} does not exist in the harness root"))
    }

    pub(crate) fn try_read(&self, server_path: &str) -> Option<String> {
        fs::read(self.mapped(server_path))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).to_string())
    }

    /// Raw bytes of a file at a server path.
    pub(crate) fn read_bytes(&self, server_path: &str) -> Option<Vec<u8>> {
        fs::read(self.mapped(server_path)).ok()
    }

    pub(crate) fn exists(&self, server_path: &str) -> bool {
        self.mapped(server_path).exists()
    }

    /// Make a folder (mode 0700 where the platform has modes).
    pub(crate) fn mkdir(&self, server_path: &str) {
        let at = self.mapped(server_path);
        fs::create_dir_all(&at).expect("create folder");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&at, fs::Permissions::from_mode(0o700));
        }
    }

    fn unit_file(&self, unit: &str, ext: &str) -> PathBuf {
        self.root
            .join(".harness/units")
            .join(format!("{unit}.{ext}"))
    }

    fn flag(&self, unit: &str, ext: &str, on: bool) {
        let at = self.unit_file(unit, ext);
        if on {
            fs::write(at, "").expect("write unit flag");
        } else {
            let _ = fs::remove_file(at);
        }
    }

    /// Set the active and enabled state of a unit (`.service` is dropped, `.timer` stays).
    pub(crate) fn set_unit(&self, unit: &str, active: bool, enabled: bool) {
        let unit = unit.strip_suffix(".service").unwrap_or(unit);
        self.flag(unit, "active", active);
        self.flag(unit, "enabled", enabled);
    }

    /// A unit that is not active because its program ended with an error, not because somebody
    /// stopped it.
    pub(crate) fn unit_failed(&self, unit: &str) {
        self.flag(unit, "failed", true);
    }

    pub(crate) fn unit_active(&self, unit: &str) -> bool {
        let unit = unit.strip_suffix(".service").unwrap_or(unit);
        self.unit_file(unit, "active").exists()
    }

    pub(crate) fn unit_enabled(&self, unit: &str) -> bool {
        let unit = unit.strip_suffix(".service").unwrap_or(unit);
        self.unit_file(unit, "enabled").exists()
    }

    /// What `systemctl show -p LoadState` reports; `loaded` as long as nothing is set.
    pub(crate) fn set_load_state(&self, unit: &str, state: &str) {
        fs::write(self.unit_file(unit, "loadstate"), format!("{state}\n"))
            .expect("write the load state");
    }

    /// The date `systemctl show -p ActiveEnterTimestamp` reports under `TZ=UTC`; empty before the
    /// first start. In the zone of the server the date is of no use to a script.
    pub(crate) fn set_active_since(&self, unit: &str, date: &str) {
        fs::write(self.unit_file(unit, "since"), format!("{date}\n")).expect("write the date");
    }

    /// The restart counter `systemctl show -p NRestarts` reports.
    pub(crate) fn set_restart_count(&self, unit: &str, count: u32) {
        fs::write(self.unit_file(unit, "nrestarts"), count.to_string()).expect("write counter");
    }

    /// From now on every read of the restart counter finds it one higher.
    pub(crate) fn crash_loop(&self, unit: &str) {
        self.flag(unit, "crashloop", true);
    }

    /// From now on a start of `unit` works only while the file at `server_path` contains `text`:
    /// a program that runs is told from one that does not.
    pub(crate) fn start_needs(&self, unit: &str, server_path: &str, text: &str) {
        let rule = format!("{}{server_path}\n{text}\n", self.root_posix);
        fs::write(self.unit_file(unit, "needs"), rule).expect("write the start rule");
    }

    /// Let `systemctl cat <unit>` succeed.
    pub(crate) fn set_unit_file(&self, unit: &str) {
        fs::write(self.unit_file(unit, "unitfile"), "[Unit]\n").expect("write unit file marker");
    }

    /// What `ss` prints (one string, lines joined by the caller).
    pub(crate) fn set_ss(&self, lines: &str) {
        fs::write(self.root.join(".harness/ss.out"), format!("{lines}\n")).expect("write ss.out");
    }

    /// The next `calls` runs of `ss` print nothing (a listener that binds late); later runs
    /// print what [`set_ss`] stored.
    pub(crate) fn set_ss_silent_calls(&self, calls: u32) {
        fs::write(self.root.join(".harness/ss.skip"), calls.to_string()).expect("write ss.skip");
    }

    /// Packages `apt-get -s ...` reports as removed: `Purg <name> [1]` for a purge simulation and
    /// `Remv <name> [1]` for a remove simulation, as real apt prints them.
    pub(crate) fn set_apt_removals(&self, names: &[&str]) {
        fs::write(self.root.join(".harness/apt-remv"), names.join("\n")).expect("write apt-remv");
    }

    /// Packages `apt-mark showauto <name>` reports as automatically installed.
    pub(crate) fn set_apt_auto(&self, names: &[&str]) {
        fs::write(self.root.join(".harness/apt-auto"), names.join("\n")).expect("write apt-auto");
    }

    /// Packages `dpkg -s <name>` reports as installed.
    pub(crate) fn set_dpkg_installed(&self, names: &[&str]) {
        fs::write(self.root.join(".harness/dpkg-installed"), names.join("\n"))
            .expect("write dpkg-installed");
    }

    /// A configuration file `dpkg --verify <name>` reports as changed since the installation.
    pub(crate) fn set_dpkg_changed(&self, name: &str, file: &str) {
        fs::write(
            self.root.join(".harness/dpkg-changed"),
            format!("{name} {file}\n"),
        )
        .expect("write dpkg-changed");
    }

    /// What `ufw status` (and `ufw status numbered`) prints; the first line is the one a probe
    /// reads, for example `Status: inactive`.
    pub(crate) fn set_ufw_status(&self, text: &str) {
        fs::write(self.root.join(".harness/ufw.status"), format!("{text}\n"))
            .expect("write ufw.status");
    }

    /// From now on `curl -K <file>` answers a request whose settings contain `text` with this
    /// status and body, as long as the file at `server_path` contains `needs`. The rule that was
    /// added last is asked first; without one that fits nobody answers.
    pub(crate) fn curl_answers(
        &self,
        text: &str,
        (server_path, needs): (&str, &str),
        status: u16,
        body: &[u8],
    ) {
        let rules = self.root.join(".harness/curl");
        fs::create_dir_all(&rules).expect("create the curl rules");
        let next = 999 - fs::read_dir(&rules).expect("read the curl rules").count() / 2;
        let rule = format!(
            "{text}\n{}{server_path}\n{needs}\n{status}\n",
            self.root_posix
        );
        fs::write(rules.join(format!("{next}.rule")), rule).expect("write a curl rule");
        fs::write(rules.join(format!("{next}.body")), body).expect("write a curl body");
        self.enable_stub("curl");
    }

    /// What `nginx -T` prints.
    pub(crate) fn set_nginx_dump(&self, text: &str) {
        fs::write(self.root.join(".harness/nginx-T.out"), text).expect("write nginx-T.out");
    }

    // ---- running ------------------------------------------------------------------

    /// The text defined before every script body: environment, helper and stub functions.
    fn preamble(&self) -> String {
        let h = format!("{}/.harness", self.root_posix);
        let mut text = String::new();
        text.push_str(&format!("export PATH='{h}/bin'\n"));
        text.push_str(&format!("export TT_H='{h}'\n"));
        text.push_str(&format!("export HOME='{}/home'\n", self.root_posix));
        text.push_str(&format!("export TMPDIR='{}/tmp'\n", self.root_posix));
        text.push_str("export LC_ALL=C\n");
        text.push_str(HELPERS);
        let mut exported = vec!["_tt_log".to_string(), "_tt_failed".to_string()];
        for name in self.stubs.borrow().iter() {
            if let Some(body) = stub_text(name) {
                text.push_str(body);
                exported.push(name.clone());
            }
        }
        for name in ["mktemp", "mv", "cp", "cmp"] {
            text.push_str(&format!(
                "{name}() {{ _tt_log \"{name} $*\"; if _tt_failed {name} \"$@\"; then return 1; fi; command {name} \"$@\"; }}\n"
            ));
            exported.push(name.to_string());
        }
        // `install -d -m MODE` fails on Windows (the mode cannot be set there): folders are made
        // with mkdir and the mode is not emulated.
        text.push_str(INSTALL_FN);
        exported.push("install".to_string());
        text.push_str(&format!("export -f {}\n", exported.join(" ")));
        text
    }

    /// Rebase the script, scan it, and run it only when nothing outside the root is named.
    pub(crate) fn try_run(&self, script: &str) -> Result<HarnessRun, String> {
        let body = self.rebase(script);
        let outside = self.scan_outside_root(&body);
        if !outside.is_empty() {
            return Err(format!(
                "refused: the script names paths outside the harness root: {}",
                outside.join(", ")
            ));
        }
        let harness = self.root.join(".harness");
        fs::write(harness.join("calls.log"), "").expect("reset calls.log");
        // The command line a `pkill -f` stub matches against (see `stub_text`).
        fs::write(harness.join("body.txt"), &body).expect("write body.txt");
        let full = format!(
            "{}set -u\nexport SHELLOPTS\n{}\n{}",
            self.preamble(),
            body,
            if body.ends_with('\n') { "" } else { "\n" }
        );
        let script_file = harness.join("script.sh");
        fs::write(&script_file, full).expect("write script.sh");
        let out_file = harness.join("out.txt");
        let err_file = harness.join("err.txt");
        let mut cmd = Command::new(&self.bash);
        // Start in the root so a relative path or `cd` cannot reach the real source tree.
        cmd.current_dir(&self.root)
            .env_clear()
            .env("PATH", harness.join("bin"))
            .env("HOME", self.root.join("home"))
            .env("LC_ALL", "C")
            .arg(to_posix_arg(&script_file))
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                fs::File::create(&out_file).expect("stdout file"),
            ))
            .stderr(Stdio::from(
                fs::File::create(&err_file).expect("stderr file"),
            ));
        if let Some(sys) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", sys);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start bash: {e}"))?;
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(-1),
                Ok(None) if started.elapsed() > RUN_LIMIT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "the script did not finish within {} seconds",
                        RUN_LIMIT.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => return Err(format!("waiting for bash failed: {e}")),
            }
        };
        let read = |p: &Path| String::from_utf8_lossy(&fs::read(p).unwrap_or_default()).to_string();
        let calls = read(&harness.join("calls.log"))
            .lines()
            .map(str::to_string)
            .collect();
        Ok(HarnessRun {
            status,
            stdout: read(&out_file),
            stderr: read(&err_file),
            calls,
        })
    }

    /// `try_run` for a test: a refused script fails the test.
    pub(crate) fn run(&self, script: &str) -> HarnessRun {
        self.try_run(script).unwrap_or_else(|e| panic!("{e}"))
    }
}

/// The script path as an argument for bash: forward slashes on every platform.
fn to_posix_arg(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

const INSTALL_FN: &str = r##"install() {
  _tt_log "install $*"
  if _tt_failed install "$@"; then return 1; fi
  local a dirs=0 skip=0
  for a in "$@"; do
    case "$a" in -d) dirs=1 ;; esac
  done
  if [ "$dirs" = 0 ]; then command install "$@"; return; fi
  for a in "$@"; do
    if [ "$skip" = 1 ]; then skip=0; continue; fi
    case "$a" in
      -m) skip=1 ;;
      -*) ;;
      *) command mkdir -p "$a" || return 1 ;;
    esac
  done
  return 0
}
"##;

const HELPERS: &str = r##"_tt_log() { printf '%s\n' "$*" >> "$TT_H/calls.log"; }
_tt_failed() {
  local n=$1 want='' path=''
  shift
  [ -e "$TT_H/fail/$n" ] || return 1
  [ -s "$TT_H/fail/$n" ] || return 0
  { IFS= read -r want; IFS= read -r path; } < "$TT_H/fail/$n" || true
  if [ -n "$path" ] && [ ! -e "$path" ]; then return 1; fi
  case "$*" in *"$want"*) return 0 ;; esac
  return 1
}
"##;

/// Shell text of one stub function. Every stub records `<name> <args>` first and then applies
/// the fail rule.
fn stub_text(name: &str) -> Option<&'static str> {
    Some(match name {
        "systemctl" => {
            r##"systemctl() {
  _tt_log "systemctl $*"
  if _tt_failed systemctl "$@"; then return 1; fi
  local quiet=0 now=0 verb='' a u units='' skip=0 property=''
  for a in "$@"; do
    if [ "$skip" = 1 ]; then skip=0; property=$a; continue; fi
    case "$a" in
      --quiet) quiet=1 ;;
      --now) now=1 ;;
      -p|--property) skip=1 ;;
      -*) ;;
      *) if [ -z "$verb" ]; then verb=$a; else units="$units ${a%.service}"; fi ;;
    esac
  done
  local U="$TT_H/units"
  case "$verb" in
    start|restart)
      for u in $units; do
        : > "$U/$u.active"
        if [ -e "$U/$u.needs" ]; then
          local file='' text=''
          { IFS= read -r file; IFS= read -r text; } < "$U/$u.needs" || true
          command grep -qF -e "$text" "$file" 2>/dev/null || command rm -f "$U/$u.active"
        fi
      done ;;
    stop)
      for u in $units; do command rm -f "$U/$u.active"; done ;;
    enable)
      for u in $units; do
        : > "$U/$u.enabled"
        if [ "$now" = 1 ]; then : > "$U/$u.active"; fi
      done ;;
    disable)
      for u in $units; do
        command rm -f "$U/$u.enabled"
        if [ "$now" = 1 ]; then command rm -f "$U/$u.active"; fi
      done ;;
    is-active)
      u=${units# }
      if [ -e "$U/$u.active" ]; then
        if [ "$quiet" = 0 ]; then echo active; fi
        return 0
      fi
      if [ "$quiet" = 0 ]; then if [ -e "$U/$u.failed" ]; then echo failed; else echo inactive; fi; fi
      return 3 ;;
    is-enabled)
      u=${units# }
      if [ -e "$U/$u.enabled" ]; then
        if [ "$quiet" = 0 ]; then echo enabled; fi
        return 0
      fi
      if [ "$quiet" = 0 ]; then echo disabled; fi
      return 1 ;;
    show)
      u=${units# }
      if [ "$property" = LoadState ]; then
        command cat "$U/$u.loadstate" 2>/dev/null || echo loaded
        return 0
      fi
      if [ "$property" = ActiveEnterTimestamp ]; then
        if [ "${TZ-}" = UTC ]; then command cat "$U/$u.since" 2>/dev/null; else echo 'in another zone'; fi
        return 0
      fi
      local n=0
      if [ -e "$U/$u.nrestarts" ]; then IFS= read -r n < "$U/$u.nrestarts" || true; fi
      echo "$n"
      if [ -e "$U/$u.crashloop" ]; then printf '%s\n' "$((n + 1))" > "$U/$u.nrestarts"; fi
      return 0 ;;
    cat)
      u=${units# }
      if [ -e "$U/$u.unitfile" ]; then command cat "$U/$u.unitfile"; return 0; fi
      return 1 ;;
  esac
  return 0
}
"##
        }
        "nft" => {
            "nft() { _tt_log \"nft $*\"; if _tt_failed nft \"$@\"; then return 1; fi; return 0; }\n"
        }
        // `ufw status ...` prints the text `set_ufw_status` stored; every other call only logs. The
        // server speaks another language, like many do, unless it is asked for English.
        "ufw" => {
            r##"ufw() {
  _tt_log "ufw $*"
  if _tt_failed ufw "$@"; then return 1; fi
  if [ "${1:-}" = status ] && [ -e "$TT_H/ufw.status" ]; then
    if [ "${LANGUAGE:-}" = C ]; then command cat "$TT_H/ufw.status"; else echo 'Estado: activo'; fi
  fi
  return 0
}
"##
        }
        // Logs only: a test reads the call list to see whether a certificate was deleted.
        "certbot" => {
            "certbot() { _tt_log \"certbot $*\"; if _tt_failed certbot \"$@\"; then return 1; fi; return 0; }\n"
        }
        "flock" => {
            "flock() { _tt_log \"flock $*\"; if _tt_failed flock \"$@\"; then return 1; fi; return 0; }\n"
        }
        "useradd" => {
            "useradd() { _tt_log \"useradd $*\"; if _tt_failed useradd \"$@\"; then return 1; fi; return 0; }\n"
        }
        "userdel" => {
            "userdel() { _tt_log \"userdel $*\"; if _tt_failed userdel \"$@\"; then return 1; fi; return 0; }\n"
        }
        // Real `pkill -f PATTERN` matches the full command line of every process, and an SSH
        // exec runs `sh -c "<command>"`, so a command that names its own pattern kills its own
        // shell (exit 143) and nothing after it runs. With `pkill_matches_own_command_line` the
        // stub does the same: the script text (`body.txt`, the part after the preamble) is
        // matched with the pattern as an extended regex, so a bracketed pattern such as
        // `[s]ome` survives, as it does for the real tool. `-x` matches a process name, not a
        // command line, and only logs.
        "pkill" => {
            r##"pkill() {
  _tt_log "pkill $*"
  if _tt_failed pkill "$@"; then return 1; fi
  if [ -e "$TT_H/pkill.selfmatch" ]; then
    local a full=0 pat=''
    for a in "$@"; do
      case "$a" in
        -f|--full) full=1 ;;
        -*) ;;
        *) pat=$a ;;
      esac
    done
    if [ "$full" = 1 ] && [ -n "$pat" ] && command grep -qE -e "$pat" "$TT_H/body.txt"; then
      exit 143
    fi
  fi
  return 0
}
"##
        }
        "sysctl" => {
            "sysctl() { _tt_log \"sysctl $*\"; if _tt_failed sysctl \"$@\"; then return 1; fi; return 0; }\n"
        }
        "systemd-run" => {
            "systemd-run() { _tt_log \"systemd-run $*\"; if _tt_failed systemd-run \"$@\"; then return 1; fi; return 0; }\n"
        }
        "sleep" => {
            "sleep() { _tt_log \"sleep $*\"; if _tt_failed sleep \"$@\"; then return 1; fi; return 0; }\n"
        }
        "getent" => "getent() { _tt_log \"getent $*\"; return 1; }\n",
        "pgrep" => "pgrep() { _tt_log \"pgrep $*\"; return 1; }\n",
        "ss" => {
            r##"ss() {
  _tt_log "ss $*"
  if _tt_failed ss "$@"; then return 1; fi
  if [ -e "$TT_H/ss.skip" ]; then
    local k
    k=$(command cat "$TT_H/ss.skip")
    if [ "$k" -gt 0 ] 2>/dev/null; then printf '%s
' "$((k - 1))" > "$TT_H/ss.skip"; return 0; fi
  fi
  if [ -e "$TT_H/ss.out" ]; then command cat "$TT_H/ss.out"; fi
  return 0
}
"##
        }
        "apt-get" => {
            r##"apt-get() {
  _tt_log "apt-get $*"
  if _tt_failed apt-get "$@"; then return 1; fi
  local a sim=0 n verb=Remv
  for a in "$@"; do
    case "$a" in -s|--simulate|--just-print|--dry-run) sim=1 ;; purge) verb=Purg ;; esac
  done
  if [ "$sim" = 1 ] && [ -e "$TT_H/apt-remv" ]; then
    while IFS= read -r n || [ -n "$n" ]; do
      if [ -n "$n" ]; then printf '%s %s [1]\n' "$verb" "$n"; fi
    done < "$TT_H/apt-remv"
  fi
  return 0
}
"##
        }
        "apt-mark" => {
            r##"apt-mark() {
  _tt_log "apt-mark $*"
  if _tt_failed apt-mark "$@"; then return 1; fi
  if [ "${1:-}" = showauto ] && [ -e "$TT_H/apt-auto" ]; then
    shift
    local n
    for n in "$@"; do
      if command grep -qx -- "$n" "$TT_H/apt-auto"; then printf '%s\n' "$n"; fi
    done
  fi
  return 0
}
"##
        }
        "dpkg" => {
            r##"dpkg() {
  _tt_log "dpkg $*"
  if _tt_failed dpkg "$@"; then return 1; fi
  if [ "${1:-}" = --verify ] && [ -e "$TT_H/dpkg-changed" ]; then
    local name='' file=''
    IFS=' ' read -r name file < "$TT_H/dpkg-changed"
    if [ "$name" = "${2:-}" ]; then printf '??5?????? c %s\n' "$file"; fi
    return 0
  fi
  if [ "${1:-}" = -s ] && [ -n "${2:-}" ] && [ -e "$TT_H/dpkg-installed" ] \
    && command grep -qx -- "$2" "$TT_H/dpkg-installed"; then
    printf 'Package: %s\nStatus: install ok installed\n' "$2"
    return 0
  fi
  return 1
}
"##
        }
        "nginx" => {
            r##"nginx() {
  _tt_log "nginx $*"
  if _tt_failed nginx "$@"; then return 1; fi
  case "${1:-}" in
    -T) if [ -e "$TT_H/nginx-T.out" ]; then command cat "$TT_H/nginx-T.out"; fi ;;
  esac
  return 0
}
"##
        }
        // Only the form with a settings file: what a request carries must not be on a command line.
        "curl" => {
            r##"curl() {
  _tt_log "curl $*"
  if _tt_failed curl "$@"; then return 7; fi
  local file='' out='' rule text path needs status
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -K) file=$2; shift ;;
      -o) out=$2; shift ;;
    esac
    shift
  done
  for rule in "$TT_H"/curl/*.rule; do
    { IFS= read -r text; IFS= read -r path; IFS= read -r needs; IFS= read -r status; } < "$rule" || continue
    command grep -qF -e "$text" "$file" || continue
    command grep -qF -e "$needs" "$path" 2>/dev/null || continue
    command cat "${rule%.rule}.body" > "$out"
    printf '%s' "$status"
    return 0
  done
  printf 000
  return 7
}
"##
        }
        "timeout" => {
            r##"timeout() {
  _tt_log "timeout $*"
  if _tt_failed timeout "$@"; then return 1; fi
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -s|--signal|-k|--kill-after) shift 2 2>/dev/null || shift ;;
      -*) shift ;;
      *) break ;;
    esac
  done
  if [ "$#" -gt 0 ]; then shift; fi
  if [ "$#" -eq 0 ]; then return 0; fi
  "$@"
}
"##
        }
        "sudo" => {
            r##"sudo() {
  _tt_log "sudo $*"
  if _tt_failed sudo "$@"; then return 1; fi
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -*) shift ;;
      *) break ;;
    esac
  done
  if [ "$#" -eq 0 ]; then return 0; fi
  "$@"
}
"##
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ROOT: &str = "/c/Temp/tt-harness-0123456789abcdef";

    // ---- pure containment: nothing runs ---------------------------------------------

    #[test]
    fn scan_reports_every_absolute_path_outside_the_root() {
        let found = scan_outside_root_with(TEST_ROOT, "touch /etc/x\n/usr/sbin/foo --help\n");
        assert_eq!(found, vec!["/etc/x", "/usr/sbin/foo"]);
    }

    #[test]
    fn scan_lets_an_address_of_the_web_pass_and_still_sees_a_path_behind_one() {
        let found = scan_outside_root_with(TEST_ROOT, "url = \"https://%s/x\" -o /etc/y\n");
        assert_eq!(found, vec!["/etc/y"]);
    }

    #[test]
    fn scan_lets_the_root_and_the_dev_streams_pass() {
        let text = format!(
            "cat {TEST_ROOT}/etc/nginx/a > /dev/null 2>/dev/null </dev/null\necho x >/dev/stderr\n"
        );
        assert!(
            scan_outside_root_with(TEST_ROOT, &text).is_empty(),
            "{text}"
        );
    }

    #[test]
    fn scan_finds_paths_after_quotes_equals_and_separators() {
        let found = scan_outside_root_with(
            TEST_ROOT,
            "x='/opt/a' y=\"/srv/b\" z=/root/c; (cd /home/d) | cat `/var/e` ,/mnt/f {/media/g\n",
        );
        for p in [
            "/opt/a", "/srv/b", "/root/c", "/home/d", "/var/e", "/mnt/f", "/media/g",
        ] {
            assert!(found.iter().any(|f| f == p), "{p} in {found:?}");
        }
    }

    #[test]
    fn scan_refuses_double_slash_paths_and_paths_after_bracket_and_expansion_characters() {
        for (text, path) in [
            (
                "ls //etc/x
",
                "//etc/x",
            ),
            (
                "test [/opt/a
",
                "/opt/a",
            ),
            (
                "test x]/opt/b
",
                "/opt/b",
            ),
            (
                "!/srv/c
", "/srv/c",
            ),
            (
                "echo $/mnt/d
",
                "/mnt/d",
            ),
            (
                "echo ${d}/media/e
",
                "/media/e",
            ),
            (
                "cmd &/home/f
",
                "/home/f",
            ),
            (
                "cmd &&/root/g
",
                "/root/g",
            ),
        ] {
            let found = scan_outside_root_with(TEST_ROOT, text);
            assert!(found.iter().any(|f| f == path), "{path} in {found:?}");
        }
    }

    #[test]
    fn scan_refuses_a_path_that_climbs_out_of_the_root() {
        let text = format!("cat {TEST_ROOT}/etc/../../../../etc/passwd\n");
        let found = scan_outside_root_with(TEST_ROOT, &text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains(".."), "{found:?}");
    }

    #[test]
    fn scan_does_not_mistake_a_regex_or_a_division_for_a_path() {
        let found = scan_outside_root_with(
            TEST_ROOT,
            "awk '$4 ~ \":8443$\"'\nsed 's/a/b/'\nn=$((4 / 2))\ngrep -c '^Remv'\n",
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn rebase_puts_every_whitelisted_server_path_under_the_root() {
        for p in SERVER_PREFIXES {
            let rebased = rebase_with(TEST_ROOT, &format!("ls {p}/x\n"));
            assert_eq!(rebased, format!("ls {TEST_ROOT}{p}/x\n"));
            assert!(
                scan_outside_root_with(TEST_ROOT, &rebased).is_empty(),
                "{p}"
            );
        }
    }

    #[test]
    fn rebase_works_once_even_though_the_root_contains_a_rebased_looking_tail() {
        let rebased = rebase_with(TEST_ROOT, "cat /etc/telemt/telemt.toml\n");
        assert_eq!(rebased, format!("cat {TEST_ROOT}/etc/telemt/telemt.toml\n"));
    }

    #[test]
    fn rebase_leaves_a_relative_looking_word_alone() {
        let rebased = rebase_with(TEST_ROOT, "cat conf/etc/nginx/x\n");
        assert_eq!(rebased, "cat conf/etc/nginx/x\n");
    }

    #[test]
    fn rebase_rewrites_the_absolute_path_of_a_tool_to_its_bare_name() {
        let rebased = rebase_with(
            TEST_ROOT,
            "/usr/sbin/nft list ruleset\nExecStop=-/usr/sbin/nft delete table\n/bin/sh -c x\n/usr/local/sbin/ufw status\n",
        );
        assert_eq!(
            rebased,
            "nft list ruleset\nExecStop=-nft delete table\nsh -c x\nufw status\n"
        );
    }

    #[test]
    fn rebase_keeps_a_path_to_something_that_is_not_a_listed_tool() {
        let rebased = rebase_with(TEST_ROOT, "/usr/sbin/foo --help\n");
        assert_eq!(rebased, "/usr/sbin/foo --help\n");
        assert_eq!(
            scan_outside_root_with(TEST_ROOT, &rebased),
            vec!["/usr/sbin/foo"]
        );
    }

    #[test]
    fn rebase_does_not_touch_a_tool_name_inside_a_longer_path() {
        let rebased = rebase_with(TEST_ROOT, "/usr/bin/env/x /usr/bin/nftables\n");
        assert_eq!(rebased, "/usr/bin/env/x /usr/bin/nftables\n");
    }

    #[test]
    fn find_bash_skips_the_system_folder_and_windowsapps() {
        let base = std::env::temp_dir().join(format!("tt-fb-{}", uuid::Uuid::new_v4().simple()));
        let file = if cfg!(windows) { "bash.exe" } else { "bash" };
        let system = base.join("Windows").join("system32");
        let apps = base.join("Microsoft").join("WindowsApps");
        let git = base.join("Git").join("usr").join("bin");
        for d in [&system, &apps, &git] {
            fs::create_dir_all(d).unwrap();
        }
        for d in [&system, &apps] {
            fs::write(d.join(file), "").unwrap();
        }
        let only_launchers = std::env::join_paths([&system, &apps]).unwrap();
        let root = base.join("Windows");
        assert_eq!(find_bash(&only_launchers, Some(&root)), None);
        fs::write(git.join(file), "").unwrap();
        let all = std::env::join_paths([&system, &apps, &git]).unwrap();
        assert_eq!(find_bash(&all, Some(&root)), Some(git.join(file)));
        let _ = fs::remove_dir_all(&base);
    }

    // ---- containment with a real bash: the first scripts that ever run -------------------

    #[test]
    fn harness_preamble_names_nothing_outside_the_root() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let found = h.scan_outside_root(&h.preamble());
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn harness_refuses_a_script_that_names_an_absolute_path_outside_the_root() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        for (script, path) in [
            ("touch /etc/x\n", "/etc/x"),
            ("/usr/sbin/foo --help\n", "/usr/sbin/foo"),
        ] {
            let err = h.try_run(script).expect_err("must be refused");
            assert!(err.contains(path), "{err}");
            let calls = fs::read_to_string(h.root.join(".harness/calls.log")).unwrap();
            assert!(calls.is_empty(), "nothing ran: {calls}");
            assert!(
                !h.root.join(".harness/script.sh").exists(),
                "no script written"
            );
        }
    }

    #[test]
    fn harness_refuses_double_slash_and_bracket_prefixed_paths_before_running() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        for script in [
            "touch //etc/x
",
            "test [/opt/a
",
            "echo ${d}/etc
",
            "x &/srv/b
",
        ] {
            let err = h.try_run(script).expect_err("must be refused");
            assert!(err.contains("outside the harness root"), "{err}");
            let calls = fs::read_to_string(h.root.join(".harness/calls.log")).unwrap();
            assert!(calls.is_empty(), "nothing ran: {calls}");
            assert!(
                !h.root.join(".harness/script.sh").exists(),
                "no script written"
            );
        }
    }

    #[test]
    fn harness_runs_the_script_inside_the_root_so_relative_paths_stay_there() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let name = "tt-harness-relative-canary.txt";
        let run = h.run(&format!(
            "echo hi > {name}
"
        ));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(h.root.join(name).exists(), "created under the root");
        assert!(
            !Path::new(name).exists(),
            "must not appear in the test working directory"
        );
    }

    #[test]
    fn harness_write_lands_in_the_root_and_never_at_the_host_location() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let host_etc = host_etc_dir(h.bash()).expect("host /etc location");
        let canaries = [
            host_etc.join("tt-harness-canary"),
            host_etc.join("nginx").join("tt-harness-canary"),
        ];
        for c in &canaries {
            assert!(!c.exists(), "stale host canary {}", c.display());
        }
        h.mkdir("/etc/nginx");
        let run = h.run("touch /etc/nginx/tt-harness-canary\n");
        assert_eq!(run.status, 0, "{run:?}");
        assert!(h.exists("/etc/nginx/tt-harness-canary"));
        for c in &canaries {
            assert!(!c.exists(), "host canary appeared: {}", c.display());
        }
    }

    #[test]
    fn harness_runs_the_stub_instead_of_the_absolute_tool_path() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run = h.run("/usr/sbin/nft list ruleset\n");
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.called("nft list ruleset"), "{run:?}");
    }

    #[test]
    fn harness_systemctl_keeps_the_unit_state() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run =
            h.run("systemctl restart telemt; systemctl is-active --quiet telemt && echo UP\n");
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("UP"), "{run:?}");
        assert!(run.called("systemctl restart telemt"), "{run:?}");
        assert!(run.called("systemctl is-active --quiet telemt"), "{run:?}");
        assert!(h.unit_active("telemt"));
        assert!(!h.unit_enabled("telemt"));
        let run = h.run("systemctl enable telemt; systemctl stop telemt\n");
        assert_eq!(run.status, 0, "{run:?}");
        assert!(!h.unit_active("telemt") && h.unit_enabled("telemt"));
    }

    #[test]
    fn harness_timer_units_keep_their_suffix_and_services_lose_it() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.run("systemctl start tt-guard.timer; systemctl start tt-fix.service\n");
        assert!(h.unit_active("tt-guard.timer"));
        assert!(h.unit_active("tt-fix"));
        assert!(h.unit_file("tt-fix", "active").exists());
        assert!(h.unit_file("tt-guard.timer", "active").exists());
    }

    #[test]
    fn harness_restart_counter_moves_only_in_a_crash_loop() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let read_twice = "a=$(systemctl show -p NRestarts --value telemt); b=$(systemctl show -p NRestarts --value telemt); echo \"$a $b\"\n";
        assert!(h.run(read_twice).printed("0 0"));
        h.set_restart_count("telemt", 4);
        assert!(h.run(read_twice).printed("4 4"));
        h.crash_loop("telemt");
        assert!(h.run(read_twice).printed("4 5"));
    }

    #[test]
    fn harness_fail_rule_fails_only_a_matching_call() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write("/var/www/a", "a");
        h.write("/var/www/b", "b");
        h.fail("mv", "x");
        let run = h.run(
            "mv /var/www/a /var/www/x; echo first=$?; mv /var/www/b /var/www/c; echo second=$?\n",
        );
        assert!(run.printed("first=1"), "{run:?}");
        assert!(run.printed("second=0"), "{run:?}");
        assert!(h.exists("/var/www/a") && h.exists("/var/www/c"));
        h.fail("cp", "");
        let run = h.run("cp /var/www/c /var/www/d; echo cp=$?\n");
        assert!(run.printed("cp=1"), "{run:?}");
    }

    #[test]
    fn harness_unknown_and_network_commands_are_not_found() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        for cmd in [
            "definitely-not-a-command",
            "curl --version",
            "wget -V",
            "ssh -V",
            "git --version",
        ] {
            let run = h.run(&format!("{cmd}; echo rc=$?\n"));
            assert!(run.printed("rc=127"), "{cmd}: {run:?}");
        }
    }

    #[test]
    fn harness_runs_under_set_u_also_in_inner_shells() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run = h.run("echo \"$TT_NEVER_SET\"\necho reached\n");
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.printed("reached"), "{run:?}");
        let run = h.run("bash <<'EOF_INNER'\necho \"$TT_NEVER_SET\"\necho reached\nEOF_INNER\n");
        assert!(!run.printed("reached"), "{run:?}");
        assert!(run.stderr.contains("unbound variable"), "{run:?}");
    }

    #[test]
    fn harness_stubs_are_visible_in_inner_bash_shells_and_sudo_runs_them() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run = h.run(
            "sudo bash <<'EOF_INNER'\nsystemctl restart telemt\nsystemctl is-active --quiet telemt && echo UP\nEOF_INNER\n",
        );
        assert!(run.printed("UP"), "{run:?}");
        assert!(run.called("sudo bash"), "{run:?}");
        assert!(run.called("systemctl restart telemt"), "{run:?}");
    }

    #[test]
    fn harness_a_disabled_stub_is_not_found_and_nginx_is_opt_in() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let probe = "command -v flock >/dev/null && echo has_flock; command -v nginx >/dev/null && echo has_nginx\n";
        let run = h.run(probe);
        assert!(
            run.printed("has_flock") && !run.printed("has_nginx"),
            "{run:?}"
        );
        h.disable_stub("flock");
        h.enable_stub("nginx");
        let run = h.run(probe);
        assert!(
            !run.printed("has_flock") && run.printed("has_nginx"),
            "{run:?}"
        );
    }

    #[test]
    fn harness_rebased_paths_round_trip_through_the_helpers() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write("/etc/telemt/telemt.toml", "secret = \"x\"\n");
        let run = h.run("cat /etc/telemt/telemt.toml\n");
        assert_eq!(run.stdout.replace("\r\n", "\n"), "secret = \"x\"\n");
        assert!(h.rebase("/etc/telemt").starts_with(h.root_posix()));
    }

    #[test]
    fn harness_install_makes_folders_even_where_the_mode_cannot_be_set() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run = h.run(
            "install -d -m 0700 /var/lib/tt-mtproto/.a/b; echo rc=$?\ninstall -d /var/www/x\n",
        );
        assert!(run.printed("rc=0"), "{run:?}");
        assert!(h.exists("/var/lib/tt-mtproto/.a/b") && h.exists("/var/www/x"));
        h.write("/var/www/src", "payload\n");
        let run = h.run("install -m 0644 /var/www/src /var/www/dst; echo rc=$?\n");
        assert!(
            run.printed("rc=0") && h.read("/var/www/dst") == "payload\n",
            "{run:?}"
        );
    }
}
