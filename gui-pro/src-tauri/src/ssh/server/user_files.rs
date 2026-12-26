//! The files on the server that hold its VPN users: `credentials.toml`, `rules.toml` and the
//! app's own `users-advanced.toml`.
//!
//! Every change is written next to the file and put in place with one rename, so a broken session
//! or a full disk leaves the old file, and the endpoint never reads half of one. A file that could
//! not be read is told from one that is not there: taken for an empty one, it would lose every
//! other user with the next write.
//!
//! Nothing here goes to the log channel: the files hold passwords and names.

use russh::client;

use super::super::{ended, exec_command_quiet, exec_with_stdin_quiet, quiet_sudo, ENDPOINT_DIR};
use super::root_script::{is_complete, value, wrap, END_TOKEN};
use super::server_camouflage::as_root;

pub(crate) const RULES_FILE: &str = "rules.toml";

const ABSENT: &str = "TT_FILE_ABSENT";
const READ_OK: &str = "TT_READ_OK";

/// `text(line, key)` is the string of `key = "string"`. The name is compared with it as text: a
/// name with a dot in it is no pattern here.
const CHANGE_AWK: &str = r#"
function text(l, key,   q, e) {
  if (l !~ ("^[ \t]*" key "[ \t]*=")) return ""
  sub(/^[^=]*=[ \t]*/, "", l)
  q = substr(l, 1, 1)
  if (q != "\"" && q != "\047") return ""
  l = substr(l, 2)
  e = index(l, q)
  return e ? substr(l, 1, e - 1) : ""
}
function put_block(   i, hit) {
  if (!inside) return
  for (i = 1; i <= n; i++) if (text(line[i], "username") == ENVIRON["TT_USER"]) hit = i
  if (hit) found = 1
  if (hit && ENVIRON["TT_PASS"] == "") { n = 0; return }
  left++
  for (i = 1; i <= n; i++) {
    if (hit && line[i] ~ /^[ \t]*password[ \t]*=/) continue
    print line[i]
    if (i == hit) print "password = \"" ENVIRON["TT_PASS"] "\""
  }
  n = 0
}
index($0, "username") && !/^[ \t]*#/ {
  if (index($0, "\"" ENVIRON["TT_USER"] "\"") || index($0, "\047" ENVIRON["TT_USER"] "\047")) named = 1
}
/^[ \t]*\[/ {
  put_block()
  inside = ($0 ~ /^[ \t]*\[\[[ \t]*client[ \t]*\]\]/)
}
inside { line[++n] = $0; next }
{ print }
END { put_block(); if (!found) exit named ? 5 : 3; if (!left) exit 4 }
"#;

/// `$f` is the file, `$n` its copy to work on. One change at a time: of two that copy the file at
/// the same moment the first would be lost.
fn take_credentials() -> String {
    format!(
        r#"f=$(readlink -f {ENDPOINT_DIR}/credentials.toml)
[ -f "$f" ] || {{ echo NO_FILE; exit 0; }}
if command -v flock >/dev/null 2>&1; then
  exec 9<{ENDPOINT_DIR} && flock -w 20 9 || {{ echo FAILED; exit 0; }}
fi
n=$f.tt-new
rm -f "$n"
cp -p "$f" "$n" || {{ rm -f "$n"; echo FAILED; exit 0; }}"#
    )
}

/// What to do with the block of one user in `credentials.toml`.
pub(crate) enum UserChange<'a> {
    Remove,
    Password(&'a str),
}

/// How the change of `credentials.toml` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Changed {
    Done,
    /// No such user in the file.
    NoUser,
    NoFile,
    /// Refused: the endpoint does not start on a public address without a user.
    LastUser,
    /// The file is as it was.
    Failed,
    /// The answer did not come back whole.
    Unknown,
}

/// The caller has validated both values: neither holds a quote, a backslash or a line end.
fn build_change(username: &str, change: &UserChange) -> String {
    let password = match change {
        UserChange::Remove => "",
        UserChange::Password(new) => new,
    };
    let take = take_credentials();
    format!(
        r#"{take}
TT_USER='{username}' TT_PASS='{password}' awk '{CHANGE_AWK}' "$f" > "$n"
case $? in
  0) if [ -s "$n" ] && mv -f "$n" "$f"; then echo DONE; else echo FAILED; fi ;;
  3) echo NO_USER ;;
  4) echo LAST_USER ;;
  *) echo FAILED ;;
esac
rm -f "$n""#
    )
}

/// A new block at the end, also of a file that has gone. The caller has validated both values, as
/// above.
fn build_add(username: &str, password: &str) -> String {
    let take = take_credentials();
    let block = format!("\n[[client]]\nusername = \"{username}\"\npassword = \"{password}\"\n");
    let len = block.len();
    format!(
        r#"c={ENDPOINT_DIR}/credentials.toml
[ -e "$c" ] || (umask 077 && : > "$c") 2>/dev/null
{take}
if printf '%s' '{block}' >> "$n" && [ "$(wc -c < "$n")" -eq $(($(wc -c < "$f") + {len})) ] &&
  mv -f "$n" "$f"; then echo DONE; else echo FAILED; fi
rm -f "$n""#
    )
}

fn parse_change(out: &str) -> Changed {
    if !is_complete(out) {
        return Changed::Unknown;
    }
    let word = out
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    match word {
        "DONE" => Changed::Done,
        "NO_USER" => Changed::NoUser,
        "NO_FILE" => Changed::NoFile,
        "LAST_USER" => Changed::LastUser,
        _ => Changed::Failed,
    }
}

/// Remove a user from `credentials.toml`, or give them a new password.
pub(crate) async fn change_user<H: client::Handler>(
    handle: &client::Handle<H>,
    username: &str,
    change: UserChange<'_>,
) -> Result<Changed, String> {
    let sudo = quiet_sudo(handle).await;
    let script = build_change(username, &change);
    let (out, _) = exec_command_quiet(handle, &as_root(sudo, &wrap(&script))).await?;
    Ok(parse_change(&out))
}

/// Put a new user into `credentials.toml`. The caller has looked that the name is free.
pub(crate) async fn add_user<H: client::Handler>(
    handle: &client::Handle<H>,
    username: &str,
    password: &str,
) -> Result<Changed, String> {
    let sudo = quiet_sudo(handle).await;
    let script = build_add(username, password);
    let (out, _) = exec_command_quiet(handle, &as_root(sudo, &wrap(&script))).await?;
    Ok(parse_change(&out))
}

fn build_user_names() -> String {
    format!(
        r#"f={ENDPOINT_DIR}/credentials.toml
[ -e "$f" ] || {{ echo READ=0; exit 0; }}
names=$(grep -oP 'username\s*=\s*"\K[^"]+' "$f")
[ $? -le 1 ] || exit 0
printf '%s\n' "$names" | sed 's/^/USER=/'
echo READ=0"#
    )
}

/// `None` when the file could not be read.
fn parse_user_names(out: &str) -> Option<Vec<String>> {
    if !is_complete(out) || value(out, "READ").is_none() {
        return None;
    }
    Some(
        out.lines()
            .filter_map(|line| line.strip_prefix("USER="))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// The names in `credentials.toml`; none when the file is not there.
pub(crate) async fn user_names<H: client::Handler>(
    handle: &client::Handle<H>,
) -> Result<Vec<String>, String> {
    let sudo = quiet_sudo(handle).await;
    let command = as_root(sudo, &wrap(&build_user_names()));
    let (out, _) = exec_command_quiet(handle, &command).await?;
    parse_user_names(&out).ok_or_else(|| "SSH_READ_CONFIG_FAILED".to_string())
}

fn build_read(file: &str) -> String {
    format!(
        r#"f={ENDPOINT_DIR}/{file}
[ -e "$f" ] || {{ echo {ABSENT}; exit 0; }}
cat "$f" && printf '\n{READ_OK}\n'"#
    )
}

/// The outer `None` says that the file could not be read, the inner one that it is not there.
fn parse_read(out: &str) -> Option<Option<String>> {
    if !is_complete(out) {
        return None;
    }
    let body = out.trim_end().strip_suffix(END_TOKEN)?.trim_end();
    if body == ABSENT {
        return Some(None);
    }
    let text = body.strip_suffix(READ_OK)?;
    Some(Some(text.strip_suffix('\n').unwrap_or(text).to_string()))
}

/// Read one of the files; `None` when it is not there.
pub(crate) async fn read_file<H: client::Handler>(
    handle: &client::Handle<H>,
    file: &str,
) -> Result<Option<String>, String> {
    let sudo = quiet_sudo(handle).await;
    let command = as_root(sudo, &wrap(&build_read(file)));
    let (out, _) = ended(exec_command_quiet(handle, &command).await?)?;
    parse_read(&out).ok_or_else(|| "SSH_READ_CONFIG_FAILED".to_string())
}

/// Put stdin in the place of `file`. The length is compared because a broken session looks like
/// the end of the input. Owner and mode of a file that is there stay. With `keep_old` the file
/// goes to `<file>.broken` first.
fn build_replace(sudo: &str, file: &str, len: usize, keep_old: bool) -> String {
    let aside = if keep_old {
        "[ ! -e \"$f\" ] || cp -p \"$f\" \"$f.broken\" || exit 1\n"
    } else {
        ""
    };
    format!(
        r#"{sudo}sh -c 'f=$(readlink -f {ENDPOINT_DIR}/{file}) || exit 1
{aside}n=$f.tt-new
rm -f "$n"
if [ -e "$f" ]; then cp -p "$f" "$n"; else : > "$n" && chmod 644 "$n"; fi || exit 1
if cat > "$n" && [ "$(wc -c < "$n")" -eq {len} ] && mv -f "$n" "$f"; then exit 0; fi
rm -f "$n"
exit 1'"#
    )
}

/// Write one of the files as a whole. The error is the exit code of the server's shell.
pub(crate) async fn replace_file<H: client::Handler>(
    handle: &client::Handle<H>,
    file: &str,
    content: &str,
    keep_old: bool,
) -> Result<Result<(), i32>, String> {
    let sudo = quiet_sudo(handle).await;
    let command = build_replace(sudo, file, content.len(), keep_old);
    let (_, code) = exec_with_stdin_quiet(handle, &command, content.as_bytes()).await?;
    Ok(if code == 0 { Ok(()) } else { Err(code) })
}

#[cfg(test)]
mod tests {
    use super::super::script_harness::ScriptHarness;
    use super::*;

    const FILE: &str = "/opt/trusttunnel/credentials.toml";

    fn block(name: &str) -> String {
        format!("[[client]]\nusername = \"{name}\"\npassword = \"pw-{name}\"\n")
    }

    fn change(h: &ScriptHarness, name: &str, change: UserChange) -> Changed {
        let run = h.run(&as_root("", &wrap(&build_change(name, &change))));
        assert!(!h.exists(&format!("{FILE}.tt-new")), "{}", run.stderr);
        parse_change(&run.stdout)
    }

    #[test]
    fn a_name_is_compared_as_text_and_never_as_a_pattern() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let all = ["a.", "ab", "a1", ".*", "a+b", "x[1]", "mail@example.com"];
        let whole = all.map(block).join("\n");
        for name in ["a.", ".*", "a+b", "x[1]", "mail@example.com"] {
            h.write(FILE, &whole);
            assert_eq!(change(&h, name, UserChange::Remove), Changed::Done);
            let left = h.read(FILE);
            for other in all {
                let there = left.contains(&format!("username = \"{other}\""));
                assert_eq!(there, other != name, "{name} removed, {other} looked at");
            }
        }
    }

    #[test]
    fn everything_around_the_block_of_the_user_stays() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let head = "# users of this server\n\n";
        let tail = "[limits]\nusername = \"bob\"\nper_client = 8\n";
        let odd = "[[ client ]]  # the second\n  password = 'pw'\n  username = 'bob'\n  max_http2_conns = 4\n\n";
        h.write(
            FILE,
            &format!("{head}{}\n{odd}{}\n{tail}", block("alice"), block("carol")),
        );
        assert_eq!(change(&h, "bob", UserChange::Remove), Changed::Done);
        assert_eq!(
            h.read(FILE),
            format!("{head}{}\n{}\n{tail}", block("alice"), block("carol"))
        );
    }

    #[test]
    fn a_name_that_is_there_twice_goes_twice() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(FILE, &[block("bob"), block("alice"), block("bob")].concat());
        assert_eq!(change(&h, "bob", UserChange::Remove), Changed::Done);
        assert_eq!(h.read(FILE), block("alice"));
    }

    #[test]
    fn a_change_that_cannot_be_made_leaves_the_file_as_it_was() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let one = block("alice");
        h.write(FILE, &one);
        assert_eq!(change(&h, "alice", UserChange::Remove), Changed::LastUser);
        assert_eq!(change(&h, "bob", UserChange::Remove), Changed::NoUser);
        assert_eq!(
            change(&h, "bob", UserChange::Password("x")),
            Changed::NoUser
        );
        assert_eq!(h.read(FILE), one);

        // Written by hand in a form this script does not take apart: the user is still there, so
        // the answer is not "no such user".
        let inline = "client = [{ username = \"bob\", password = \"p\" }]\n";
        h.write(FILE, inline);
        assert_eq!(change(&h, "bob", UserChange::Remove), Changed::Failed);
        assert_eq!(h.read(FILE), inline);

        let two = [block("alice"), block("bob")].concat();
        h.write(FILE, &two);
        h.fail("mv", "");
        assert_eq!(change(&h, "bob", UserChange::Remove), Changed::Failed);
        assert_eq!(h.read(FILE), two);
    }

    #[test]
    fn a_server_without_the_file_says_so() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.mkdir("/opt/trusttunnel");
        assert_eq!(change(&h, "bob", UserChange::Remove), Changed::NoFile);
        assert!(!h.exists(FILE));
        assert_eq!(parse_change("DONE\n"), Changed::Unknown);
    }

    #[test]
    fn a_new_password_changes_one_line() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let odd = "[[client]]\npassword = \"old\"\nusername = \"bob\"\nmax_http2_conns = 4\n";
        h.write(FILE, &[block("a.ice"), block("alice"), odd.into()].concat());
        let new = "p$(id)`x`&|;*%s#é";
        assert_eq!(
            change(&h, "a.ice", UserChange::Password(new)),
            Changed::Done
        );
        assert_eq!(change(&h, "bob", UserChange::Password(new)), Changed::Done);
        assert_eq!(
            h.read(FILE),
            format!(
                "[[client]]\nusername = \"a.ice\"\npassword = \"{new}\"\n{}[[client]]\nusername = \
                 \"bob\"\npassword = \"{new}\"\nmax_http2_conns = 4\n",
                block("alice")
            )
        );
    }

    #[test]
    fn a_new_user_comes_whole_or_not_at_all() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let add = |h: &ScriptHarness, name: &str, password: &str| {
            let run = h.run(&as_root("", &wrap(&build_add(name, password))));
            assert!(!h.exists(&format!("{FILE}.tt-new")), "{}", run.stderr);
            parse_change(&run.stdout)
        };
        assert_eq!(add(&h, "bob", "x"), Changed::NoFile);
        // The file has gone, the server has not.
        h.mkdir("/opt/trusttunnel");
        assert_eq!(add(&h, "bob", "pw-bob"), Changed::Done);
        assert_eq!(h.read(FILE).trim(), block("bob").trim());

        // The last line has no end: written by hand.
        let old = block("alice").trim_end().to_string();
        h.write(FILE, &old);
        let password = "p$(id)`x`&|;*%s#é";
        assert_eq!(add(&h, "b.ob@example.com", password), Changed::Done);
        let both = format!(
            "{old}\n[[client]]\nusername = \"b.ob@example.com\"\npassword = \"{password}\"\n"
        );
        assert_eq!(h.read(FILE), both);
        assert_eq!(
            change(&h, "b.ob@example.com", UserChange::Remove),
            Changed::Done
        );
        assert_eq!(h.read(FILE).trim_end(), old);

        h.write(FILE, &both);
        h.fail("mv", "");
        assert_eq!(add(&h, "carol", "x"), Changed::Failed);
        assert_eq!(h.read(FILE), both);
    }

    #[test]
    fn each_change_of_the_users_waits_for_the_one_before() {
        for script in [
            build_change("bob", &UserChange::Remove),
            build_add("bob", "x"),
        ] {
            let lock = script.find("exec 9</opt/trusttunnel && flock -w 20 9");
            let copy = script.find("cp -p \"$f\" \"$n\"");
            assert!(lock.is_some() && lock < copy, "{script}");
        }
    }

    #[test]
    fn the_names_are_read_and_a_failed_read_is_not_an_empty_list() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let command = as_root("", &wrap(&build_user_names()));
        h.mkdir("/opt/trusttunnel");
        assert_eq!(parse_user_names(&h.run(&command).stdout), Some(vec![]));
        h.write(FILE, "# nobody yet\n");
        assert_eq!(parse_user_names(&h.run(&command).stdout), Some(vec![]));
        h.write(FILE, &[block("a.b"), block("READ=1")].concat());
        assert_eq!(
            parse_user_names(&h.run(&command).stdout),
            Some(vec!["a.b".to_string(), "READ=1".to_string()])
        );
        assert_eq!(parse_user_names(&format!("USER=a\n{END_TOKEN}\n")), None);
        assert_eq!(parse_user_names("USER=a\nREAD=0\n"), None);
    }

    #[test]
    fn a_file_is_read_as_it_is_and_absent_is_not_unreadable() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let command = as_root("", &wrap(&build_read(RULES_FILE)));
        h.mkdir("/opt/trusttunnel");
        assert_eq!(parse_read(&h.run(&command).stdout), Some(None));
        for text in ["", "x = 1", "x = 1\n\n", "# TT_FILE_ABSENT\n"] {
            h.write("/opt/trusttunnel/rules.toml", text);
            assert_eq!(
                parse_read(&h.run(&command).stdout),
                Some(Some(text.to_string())),
                "{text:?}"
            );
        }
        assert_eq!(parse_read(&format!("x = 1\n{END_TOKEN}\n")), None);
        assert_eq!(parse_read("x = 1\n"), None);
    }

    #[test]
    fn a_file_is_replaced_whole_or_not_at_all() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let at = "/opt/trusttunnel/rules.toml";
        let text = "a = '1'\nb = \"$x `y` \\\"\n";
        h.write("/tmp/tt-telemt.in", text);
        let feed = |h: &ScriptHarness, len: usize, keep: bool| {
            let command = build_replace("", RULES_FILE, len, keep);
            h.run(&format!("cat /tmp/tt-telemt.in | {command}")).status
        };
        h.mkdir("/opt/trusttunnel");
        assert_eq!(feed(&h, text.len(), false), 0);
        assert_eq!(h.read(at), text);

        h.write(at, "old\n");
        // A session that broke off in the middle of the text.
        assert_ne!(feed(&h, text.len() + 5, false), 0);
        assert_eq!(h.read(at), "old\n");
        assert_eq!(feed(&h, text.len(), true), 0);
        assert_eq!(h.read(at), text);
        assert_eq!(h.read(&format!("{at}.broken")), "old\n");
        assert!(!h.exists(&format!("{at}.tt-new")));
    }

    #[test]
    fn nothing_of_a_user_reaches_the_log_channel() {
        let source = include_str!("user_files.rs");
        let code = source.split("#[cfg(test)]").next().expect("the code");
        for loud in ["emit_log", "emit_step", "exec_command("] {
            assert!(!code.contains(loud), "{loud}");
        }
    }
}
