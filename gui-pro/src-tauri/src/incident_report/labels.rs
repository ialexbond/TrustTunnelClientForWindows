//! The last pass over «Отчёт о сбое»: host names become labels (37.2 D-07, D-08, D-14).
//!
//! The report is always private (D-08, no switch): the server's host, the personal DNS address,
//! the visited sites and raw packet dumps never reach the text. Only this report is labelled; the
//! raw-log copy, the server journal copy and the files on disk stay raw local tools (D-14, L-01).
//!
//! Pure functions over text: no file, no clock, nothing logged (D-29).

/// What the labeller is told to hide before it guesses: the involved servers' own names and hosts,
/// the chain exits, the configured personal DNS addresses and the user names.
#[derive(Debug, Clone, Default)]
pub(crate) struct LabelSeeds {
    /// Each involved server in section order: its display name and its host names.
    pub servers: Vec<(String, Vec<String>)>,
    /// Hosts named by a relay chain's exit; each gets the next server number (L-03).
    pub exit_hosts: Vec<String>,
    /// Every configured DNS upstream string, whole (L-04).
    pub personal_dns: Vec<String>,
    /// Profile user names; a server whose display name equals one is shown as its label (L-05).
    pub usernames: Vec<String>,
}

/// The whole assembled report with host names replaced by labels. Every section is labelled
/// (D-07): the seeds first, so a server host never becomes a site.
pub(crate) fn label_report(text: &str, seeds: &LabelSeeds, ru: bool) -> String {
    let text = remove_payloads(text, ru);
    let servers = server_aliases(seeds, ru);
    let personal = personal_dns_aliases(seeds, &servers, ru);
    let text = replace_aliases(&text, &personal);
    let text = replace_aliases(&text, &servers);
    let text = hide_profile_file_names(&text);
    label_sites(&strip_user_doh_paths(&text), ru)
}

/// The wizard names the file of a profile after the VPN login. A saved profile has its label by
/// now, so what is left belongs to one that is gone or was renamed, and the login goes.
fn hide_profile_file_names(text: &str) -> String {
    use std::sync::LazyLock;
    static NAME: LazyLock<regex::Regex> = LazyLock::new(|| {
        // As much as a file name can hold, without the punctuation of the sentence behind it.
        regex::Regex::new(r#"TrustTunnel_[^\s"'<>|:*?/\\]*[^\s"'<>|:*?/\\).,;]"#)
            .expect("a fixed pattern")
    });
    NAME.replace_all(text, "TrustTunnel_***").into_owned()
}

/// The core line that carries a raw packet dump, up to its opening parenthesis (L-07).
const PACKET_MARKER: &str = "routing it as usual (";
/// A run of this many hex digits is a dump wherever it stands. A drop id is 32, a salted server
/// reference as long, so they are far below it (Pitfall 8).
const LONG_HEX_RUN: usize = 64;

/// Raw packet dumps out (L-07): first by line shape (the parenthesised hex after the marker,
/// whatever its length: a 16-byte packet is as long as a drop id), then any run of 64 or more hex
/// digits.
fn remove_payloads(text: &str, ru: bool) -> String {
    let placeholder = super::tr(ru, "(данные пакета удалены)", "(packet data removed)");
    let mut by_shape = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(PACKET_MARKER) {
        let open = at + PACKET_MARKER.len() - 1;
        let after = &rest[open + 1..];
        let hex = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        let ends = matches!(after.as_bytes().get(hex), None | Some(b')' | b'\n' | b'\r'));
        by_shape.push_str(&rest[..open]);
        if hex > 0 && ends {
            by_shape.push_str(placeholder);
            let close = usize::from(after.as_bytes().get(hex) == Some(&b')'));
            rest = &after[hex + close..];
        } else {
            by_shape.push('(');
            rest = after;
        }
    }
    by_shape.push_str(rest);

    let bytes = by_shape.as_bytes();
    let mut out = String::with_capacity(by_shape.len());
    let (mut copied, mut i) = (0, 0);
    while i < bytes.len() {
        if !bytes[i].is_ascii_hexdigit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
            i += 1;
        }
        if i - start >= LONG_HEX_RUN {
            out.push_str(&by_shape[copied..start]);
            out.push_str(placeholder);
            copied = i;
        }
    }
    out.push_str(&by_shape[copied..]);
    out
}

/// A DoH URL's last segment is a per-user id: whatever host the URL names, the id goes.
fn strip_user_doh_paths(text: &str) -> String {
    const PATH: &str = "/dns-query/";
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(found) = lower[from..].find(PATH) {
        let at = from + found;
        out.push_str(&text[from..at + PATH.len() - 1]);
        let id = text.as_bytes()[at + PATH.len()..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(**b, b'_' | b'-'))
            .count();
        from = at + PATH.len() + id;
    }
    out.push_str(&text[from..]);
    out
}

/// Extensions of the files and processes the app's own lines name (L-02, Pitfall 7).
const FILE_EXTENSIONS: [&str; 20] = [
    "exe", "dll", "sys", "cpp", "h", "hpp", "c", "rs", "toml", "json", "log", "txt", "md", "ini",
    "dat", "tmp", "lnk", "bat", "cmd", "ps1",
];

/// The entries of `FILE_EXTENSIONS` that are also real top-level domains (`rs` Serbia, `md`
/// Moldova); every other entry was checked and is no TLD. A token ending in one of these is a file
/// only when it looks like one (`is_file_shaped`), else it is a visited site (WR-05).
const TLD_EXTENSIONS: [&str; 2] = ["rs", "md"];

/// Conventional file names that stand bare in a line (no path, no line number).
const BARE_FILE_NAMES: [&str; 7] = [
    "readme.md",
    "changelog.md",
    "license.md",
    "contributing.md",
    "security.md",
    "notice.md",
    "todo.md",
];

/// The core's resolver pseudo-name: not a host, never labelled.
const RESOLVER_TOKEN: &str = "__vpn_dns_resolver__";

/// The core's TCP/IP stack tags (`TCPIP.UDPMNGR`, `TCPIP.API`): dotted like a host, but module names.
/// Found by the check against the real core logs (the largest class of mislabelled tokens).
const CORE_TAG_PREFIXES: [&str; 1] = ["tcpip."];

/// The parts of the window that name themselves with a dot at the end of an activity.log line.
const ACTIVITY_SOURCES: [&str; 4] = [
    "OverviewSection.PingRefresh",
    "OverviewSection.SpeedRefresh",
    "ServerTabs.LogOutIcon",
    "useServerState.loadServerInfo",
];

/// Where a line of activity.log names its event: right after `[2026-10-27T10:00:00.000+0300] [USER] `.
/// The window writes a fixed name there, dotted like a host (`tab.switch`), and nothing a person
/// typed (pinned below against the sources of the window). `None` for a line of any other log.
fn event_at(line: &str) -> Option<usize> {
    const TAGS: [&str; 4] = ["USER", "STATE", "ERROR", "PROTO"];
    let (stamp, rest) = line.strip_prefix('[')?.split_once("] [")?;
    chrono::DateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.3f%z").ok()?;
    let (tag, _) = rest.split_once("] ")?;
    TAGS.contains(&tag)
        .then_some("[".len() + stamp.len() + "] [".len() + tag.len() + "] ".len())
}

/// Whether the token at `start..end` is a name the window gave itself: the event, the text key after
/// `ui.error action=`, or one of `ACTIVITY_SOURCES` in the closing parentheses. `event` is `event_at`.
fn is_activity_name(chars: &[char], start: usize, end: usize, event: Option<usize>) -> bool {
    const ACTION: &str = "ui.error action=";
    let Some(event) = event else {
        return false;
    };
    let text = |range: std::ops::Range<usize>| {
        chars
            .get(range)
            .map(|part| part.iter().collect::<String>())
            .unwrap_or_default()
    };
    let closes = || start > event && chars[start - 1] == '(' && chars.get(end) == Some(&')');
    start == event
        || (start == event + ACTION.len() && text(event..start) == ACTION)
        || (closes() && ACTIVITY_SOURCES.contains(&text(start..end).as_str()))
}

/// The app's fixed public probe hosts, lower case: they name which endpoint failed, so they keep
/// their names (L-02).
fn probe_hosts() -> Vec<String> {
    use crate::connectivity::{DNS_FREE_PROBES, HOST_PROBES, YANDEX_DOH_HOST};
    let mut hosts: Vec<String> = DNS_FREE_PROBES.iter().map(|p| p.host.to_string()).collect();
    hosts.push(YANDEX_DOH_HOST.to_string());
    for (_, url) in HOST_PROBES {
        let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
        hosts.push(
            rest.split(['/', ':', '?'])
                .next()
                .unwrap_or(rest)
                .to_string(),
        );
    }
    hosts.iter().map(|host| host.to_lowercase()).collect()
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
}

/// An ASCII host shape: two or more labels of letters, digits, `-` and `_` (no label starts or
/// ends with `-`), the last one letters only (two or more) or a punycode `xn--` label. Russian
/// text, numbers, versions and IP addresses never have it.
fn is_host_shape(token: &str) -> bool {
    let mut count = 0;
    let mut last = "";
    for label in token.split('.') {
        let plain = !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !plain {
            return false;
        }
        count += 1;
        last = label;
    }
    let punycode = last.len() > 4 && last[..4].eq_ignore_ascii_case("xn--");
    count >= 2 && (punycode || (last.len() >= 2 && last.bytes().all(|b| b.is_ascii_alphabetic())))
}

/// Whether a token ending in a TLD-like file extension is a file and not a site: a path segment
/// stands before it (`src/main.rs`, `src\main.rs`, but not the `//` of a URL), a `:line:column`
/// or `:line:` suffix follows it (a bare `:443` stays a port, so the host keeps its label), or it
/// is a conventional bare file name.
fn is_file_shaped(chars: &[char], start: usize, end: usize, key: &str) -> bool {
    if BARE_FILE_NAMES.contains(&key) {
        return true;
    }
    let after_path = start >= 1
        && match chars[start - 1] {
            '\\' => true,
            '/' => start < 2 || chars[start - 2] != '/',
            _ => false,
        };
    if after_path {
        return true;
    }
    let rest = &chars[end..];
    if rest.first() != Some(&':') {
        return false;
    }
    // Trade-off: a bare `foo.rs:42` is labelled as a site because a plain `:N` on rs/md reads as a
    // port, so a visited host:port never leaks; it over-redacts a file name and leaks nothing.
    let digits = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && rest.get(1 + digits) == Some(&':')
}

/// Every remaining host-shaped token becomes a numbered site label (D-07, L-02), numbered by first
/// appearance in the whole text; one host, one label, whatever its case or trailing dot. A
/// trailing dot goes with the name, a `:port` stays.
fn label_sites(text: &str, ru: bool) -> String {
    let word = super::tr(ru, "сайт", "site");
    let mut numbers = std::collections::HashMap::new();
    let mut out = String::with_capacity(text.len());
    // Line by line: a list of characters takes four times the text, and an archive of logs can hold
    // hundreds of megabytes. No name spans two lines.
    for line in text.split_inclusive('\n') {
        label_sites_of_line(line, word, &mut numbers, &mut out);
    }
    out
}

fn label_sites_of_line(
    line: &str,
    word: &str,
    numbers: &mut std::collections::HashMap<String, usize>,
    out: &mut String,
) {
    let probes = probe_hosts();
    let chars: Vec<char> = line.chars().collect();
    let event = event_at(line);
    let mut i = 0;
    while i < chars.len() {
        if !is_token_char(chars[i]) {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_token_char(chars[i]) {
            i += 1;
        }
        let run: String = chars[start..i].iter().collect();
        let body = run.trim_start_matches('.');
        let lead = run.len() - body.len();
        let core = body.trim_end_matches('.');
        let trail = body.len() - core.len();
        let key = core.to_ascii_lowercase();
        // After `://` the token is a host whatever its ending: `foo.rs` is a file, `https://foo.rs` is not.
        let in_url = start >= 3 && chars[start - 3..start] == [':', '/', '/'];
        let extension = key.rsplit_once('.').map_or("", |(_, ext)| ext);
        let spared = key == RESOLVER_TOKEN
            || CORE_TAG_PREFIXES.iter().any(|tag| key.starts_with(tag))
            || probes.contains(&key)
            || is_activity_name(&chars, start, i, event)
            || (!in_url
                && FILE_EXTENSIONS.contains(&extension)
                && (!TLD_EXTENSIONS.contains(&extension)
                    || is_file_shaped(&chars, start, i, &key)));
        if spared || !is_host_shape(core) {
            out.push_str(&run);
            continue;
        }
        let next = numbers.len() + 1;
        let number = *numbers.entry(key).or_insert(next);
        out.push_str(&run[..lead]);
        out.push_str(&format!("{word}-{number}"));
        // One trailing dot is the name's own (`host.`); more are punctuation.
        if trail > 1 {
            out.push_str(&run[run.len() - trail..]);
        }
    }
}

/// A name or address to hide, case-folded char by char, with its label.
type Alias = (Vec<char>, String);

fn alias_of(text: &str, label: &str) -> Alias {
    (text.chars().map(super::fold).collect(), label.to_string())
}

/// A host spelling as the seeds compare it: no spaces, no trailing dot, no `:port`.
fn host_key(host: &str) -> String {
    let host = host.trim();
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    host.trim_end_matches('.').to_string()
}

/// Longest first, so a name never loses to a shorter name inside it; one entry per spelling.
fn finish(mut aliases: Vec<Alias>) -> Vec<Alias> {
    aliases.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let mut seen: Vec<Vec<char>> = Vec::new();
    aliases.retain(|(name, _)| {
        let new = !seen.contains(name);
        if new {
            seen.push(name.clone());
        }
        new
    });
    aliases
}

/// «сервер» for the only server, «сервер-N» when several are involved (L-03).
fn server_label(ru: bool, number: usize, total: usize) -> String {
    let word = super::tr(ru, "сервер", "server");
    if total <= 1 {
        word.to_string()
    } else {
        format!("{word}-{number}")
    }
}

/// The server seeds: each involved server's host names and, when its display name is its user
/// name or one of its hosts, that display name (L-05); then the chain exits not already named.
fn server_aliases(seeds: &LabelSeeds, ru: bool) -> Vec<Alias> {
    let known: Vec<String> = seeds
        .servers
        .iter()
        .flat_map(|(_, hosts)| hosts.iter().map(|host| host_key(host).to_lowercase()))
        .collect();
    let mut exits: Vec<String> = Vec::new();
    for host in &seeds.exit_hosts {
        let key = host_key(host).to_lowercase();
        if !key.is_empty() && !known.contains(&key) && !exits.contains(&key) {
            exits.push(key);
        }
    }
    let total = seeds.servers.len() + exits.len();
    let mut aliases = Vec::new();
    for (index, (name, hosts)) in seeds.servers.iter().enumerate() {
        let label = server_label(ru, index + 1, total);
        for host in hosts.iter().map(|host| host_key(host)) {
            if host.ends_with('»') {
                aliases.push(alias_of(&host, &format!("«{label}»")));
            } else if !host.is_empty() {
                aliases.push(alias_of(&host, &label));
            }
        }
        let name = name.trim();
        let name_is_private = hosts
            .iter()
            .any(|host| host_key(host).eq_ignore_ascii_case(name))
            || seeds
                .usernames
                .iter()
                .any(|user| user.trim().to_lowercase() == name.to_lowercase());
        // Short or letterless names are skipped like the account mask does: they are ordinary words.
        if name_is_private && name.chars().count() > 2 && name.chars().any(char::is_alphabetic) {
            aliases.push(alias_of(name, &label));
        }
    }
    for (index, host) in exits.iter().enumerate() {
        let label = server_label(ru, seeds.servers.len() + index + 1, total);
        aliases.push(alias_of(host, &label));
    }
    finish(aliases)
}

/// The personal DNS seeds (L-04): the whole configured string, the same without its scheme, and its
/// bare host when that host is not a server host.
fn personal_dns_aliases(seeds: &LabelSeeds, servers: &[Alias], ru: bool) -> Vec<Alias> {
    let label = super::tr(ru, "личный DNS", "personal DNS");
    let mut aliases = Vec::new();
    for upstream in seeds.personal_dns.iter().map(|s| s.trim()) {
        if upstream.is_empty() {
            continue;
        }
        aliases.push(alias_of(upstream, label));
        let rest = upstream
            .split_once("://")
            .map_or(upstream, |(_, rest)| rest);
        aliases.push(alias_of(rest, label));
        let host = host_key(rest.split(['/', '?', '#']).next().unwrap_or(rest));
        let host_alias = alias_of(&host, label);
        let plain_host = !host.is_empty()
            && !host.contains(':')
            && !host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        if plain_host && !servers.iter().any(|(name, _)| *name == host_alias.0) {
            aliases.push(host_alias);
        }
    }
    finish(aliases)
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// Where the alias ends when it stands at `i` as a whole token, else `None`. A trailing dot and a
/// `:port` belong to the name (they do not make a second spelling); a longer name does not match.
fn match_alias(chars: &[char], lower: &[char], i: usize, alias: &[char]) -> Option<usize> {
    let end = i + alias.len();
    if lower.get(i..end)? != alias {
        return None;
    }
    if alias.last() == Some(&'»') {
        // What follows a name in quotes belongs to the sentence.
        return Some(end);
    }
    let mut j = end;
    match chars.get(j) {
        Some(c) if is_name_char(*c) => return None,
        Some('.') => {
            if chars.get(j + 1).is_some_and(|c| is_name_char(*c)) {
                return None;
            }
            j += 1;
        }
        _ => {}
    }
    if chars.get(j) == Some(&':') {
        let digits = chars[j + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let free = chars.get(j + 1 + digits).is_none_or(|c| !is_name_char(*c));
        if (1..=5).contains(&digits) && free {
            j += 1 + digits;
        }
    }
    Some(j)
}

/// A name starts a token: no name character before it, and no `.` that itself follows one
/// (`sub.` before a host makes a longer name).
fn free_before(chars: &[char], i: usize) -> bool {
    match i.checked_sub(1).map(|p| chars[p]) {
        None => true,
        Some('.') => i < 2 || !is_name_char(chars[i - 2]),
        Some(c) => !is_name_char(c),
    }
}

/// Replace every whole-token, case-insensitive occurrence of an alias by its label.
fn replace_aliases(text: &str, aliases: &[Alias]) -> String {
    if aliases.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    // Line by line for the same reason as `label_sites`.
    for line in text.split_inclusive('\n') {
        replace_aliases_of_line(line, aliases, &mut out);
    }
    out
}

fn replace_aliases_of_line(line: &str, aliases: &[Alias], out: &mut String) {
    let chars: Vec<char> = line.chars().collect();
    let lower: Vec<char> = chars.iter().copied().map(super::fold).collect();
    let mut i = 0;
    while i < chars.len() {
        let hit = if free_before(&chars, i) {
            aliases.iter().find_map(|(alias, label)| {
                match_alias(&chars, &lower, i, alias).map(|end| (end, label))
            })
        } else {
            None
        };
        match hit {
            Some((end, label)) => {
                out.push_str(label);
                i = end;
            }
            None => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> LabelSeeds {
        LabelSeeds {
            servers: vec![("Home".to_string(), vec!["vpn.example.com".to_string()])],
            personal_dns: vec!["https://doh.example.test/dns-query/0123456789abcdef".to_string()],
            ..LabelSeeds::default()
        }
    }

    #[test]
    fn the_server_host_is_one_label_in_every_spelling() {
        let text = "SNI: vpn.example.com, VPN.EXAMPLE.COM. and vpn.example.com:443";
        assert_eq!(
            label_report(text, &home(), true),
            "SNI: сервер, сервер and сервер"
        );
        assert_eq!(
            label_report(text, &home(), false),
            "SNI: server, server and server"
        );
    }

    #[test]
    fn a_longer_name_is_not_the_server_host() {
        let text =
            "xvpn.example.com sub.vpn.example.com vpn.example.com.other vpn.example.community";
        let out = label_report(text, &home(), true);
        assert!(!out.contains("сервер"), "{out}");
    }

    #[test]
    fn two_servers_are_numbered_in_order_and_the_chain_exit_comes_next() {
        let seeds = LabelSeeds {
            servers: vec![
                ("Home".to_string(), vec!["vpn.example.com".to_string()]),
                ("Work".to_string(), vec!["work.example.net".to_string()]),
            ],
            exit_hosts: vec!["exit.example.org".to_string()],
            ..LabelSeeds::default()
        };
        let text = "a vpn.example.com b work.example.net c exit.example.org";
        assert_eq!(
            label_report(text, &seeds, true),
            "a сервер-1 b сервер-2 c сервер-3"
        );
        assert_eq!(
            label_report(text, &seeds, false),
            "a server-1 b server-2 c server-3"
        );
    }

    #[test]
    fn the_personal_dns_string_is_one_label_with_its_path() {
        let mut seeds = home();
        seeds
            .personal_dns
            .push("tls://dns.example.test:853".to_string());
        let text = "Upstream (https://doh.example.test/dns-query/0123456789abcdef) response, \
                    via tls://dns.example.test:853";
        assert_eq!(
            label_report(text, &seeds, true),
            "Upstream (личный DNS) response, via личный DNS"
        );
        assert_eq!(
            label_report(text, &seeds, false),
            "Upstream (personal DNS) response, via personal DNS"
        );
    }

    #[test]
    fn a_display_name_equal_to_the_username_becomes_the_server_label() {
        let seeds = LabelSeeds {
            servers: vec![("alice".to_string(), vec!["vpn.example.com".to_string()])],
            usernames: vec!["alice".to_string()],
            ..LabelSeeds::default()
        };
        let text = "Сервер «alice»: обрыв.";
        assert_eq!(label_report(text, &seeds, true), "Сервер «сервер»: обрыв.");
        // A name that is not a seed stays where it stands.
        let other = LabelSeeds {
            servers: vec![("Home".to_string(), vec!["vpn.example.com".to_string()])],
            usernames: vec!["alice".to_string()],
            ..LabelSeeds::default()
        };
        assert_eq!(label_report(text, &other, true), text);
    }

    #[test]
    fn a_name_in_quotes_keeps_them_and_the_full_stop_behind_it() {
        let seeds = LabelSeeds {
            servers: vec![("Home".to_string(), vec!["«alice»".to_string()])],
            ..LabelSeeds::default()
        };
        assert_eq!(
            label_report("на другой сервер «alice». Интернета не было", &seeds, true),
            "на другой сервер «сервер». Интернета не было"
        );
    }

    /// Spy: the login in the file name of a profile that is not in the list any more.
    #[test]
    fn a_file_name_of_the_wizard_never_shows_a_login() {
        let text =
            "path=C:\\data\\NL_TrustTunnel_swift-fox12.toml ok (TrustTunnel_owl@example.org.toml) \
                    [PING-DIAG] TrustTunnel_ivan.petrov 203.0.113.7:443, de_TrustTunnel_swift-fox.";
        assert_eq!(
            label_report(text, &none(), true),
            "path=C:\\data\\NL_TrustTunnel_*** ok (TrustTunnel_***) [PING-DIAG] TrustTunnel_*** 203.0.113.7:443, de_TrustTunnel_***."
        );
        for own in [
            "TrustTunnel Client Pro_3.2.0_x64-setup.exe",
            "trusttunnel_client.exe",
        ] {
            assert_eq!(label_report(own, &none(), true), own);
        }
    }

    #[test]
    fn no_seeds_leave_the_text_alone() {
        let text = "Сервер «Home»: обрыв связи.";
        assert_eq!(label_report(text, &LabelSeeds::default(), true), text);
    }

    // ── Visited sites and packet dumps (L-02, L-07, Pitfalls 7-8) ──

    fn none() -> LabelSeeds {
        LabelSeeds::default()
    }

    #[test]
    fn the_windows_own_event_names_are_not_sites() {
        let at = "[2026-10-27T10:00:00.000+0300]";
        for own in [
            "[USER] tab.switch target=\"overview\" (ServerTabs)",
            "[STATE] panel.load.completed installed=true (useServerState.loadServerInfo)",
            "[USER] overview.speedtest.started (OverviewSection.SpeedRefresh)",
            "[ERROR] ui.error action=errors.action.connect code=SSH_CONNECT_FAILED",
        ] {
            let line = format!("{at} {own}");
            assert_eq!(label_report(&line, &none(), true), line);
        }

        // Anything else on such a line is a site as before, a crash text above all.
        for (line, labelled) in [
            (
                format!("{at} [ERROR] [ErrorBoundary] no answer from shop.example.net"),
                format!("{at} [ERROR] [ErrorBoundary] no answer from сайт-1"),
            ),
            (
                format!("{at} [ERROR] tab.switch code=shop.example.net (shop.example.net)"),
                format!("{at} [ERROR] tab.switch code=сайт-1 (сайт-1)"),
            ),
            (
                "[2026-10-27 10:00:00] [INFO] tab.switch".to_string(),
                "[2026-10-27 10:00:00] [INFO] сайт-1".to_string(),
            ),
        ] {
            assert_eq!(label_report(&line, &none(), true), labelled);
        }
    }

    /// `event_at` trusts the first word of a line, so the window must never begin one with a value.
    #[test]
    fn the_window_begins_every_activity_line_with_a_fixed_name() {
        fn sources(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    sources(&path, found);
                } else if (name.ends_with(".ts") || name.ends_with(".tsx"))
                    && !name.contains(".test.")
                    && !name.contains(".stories.")
                {
                    found.push(std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        let mut texts = Vec::new();
        let window = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src");
        sources(&window, &mut texts);

        let call = regex::Regex::new(
            r#"\w+\(\s*"(?:USER|STATE|ERROR|PROTO)"\s*,\s*(?://[^\n]*\n\s*)*([^\n]*)"#,
        )
        .unwrap();
        // The name ends with the string, before a blank, or before a choice whose first text begins
        // with one: `benchmark.cancelled${forced ? " forced=true" : ""}`.
        let fixed =
            regex::Regex::new(r#"^["`][a-z0-9_]+(?:\.[a-z0-9_]+)+(?:["` ]|\$\{[^}]* \? " )"#)
                .unwrap();
        let mut calls = 0;
        for text in &texts {
            for found in call.captures_iter(text) {
                calls += 1;
                assert!(
                    fixed.is_match(&found[1]),
                    "begins with a value: {}",
                    &found[1]
                );
            }
        }
        assert!(calls > 80, "the search finds the calls: {calls}");
        for source in ACTIVITY_SOURCES {
            let quoted = format!("\"{source}\"");
            assert!(texts.iter().any(|text| text.contains(&quoted)), "{source}");
        }
    }

    #[test]
    fn detector_labels_hosts_in_every_section() {
        let text = "== Settings ==\n\
                    sni cache shop.example.net\n\
                    == Drops ==\n\
                    gone: news.test\n\
                    == Server journal ==\n\
                    2026-10-27 10:10:00 +05:00 see Shop.Example.Net:443\n\
                    == App log ==\n\
                    [INFO] Tunnel probe https://shop.example.net/ => OK\n\
                    == Core log ==\n\
                    Found domain in outgoing data: shop.example.net\n\
                    [ROUTE] Final {\"domain\":\"SHOP.example.net.\"}\n\
                    Matched excluded domain: xn--80ak6aa92e.test\n\
                    last news.test";
        let ru = label_report(text, &none(), true);
        assert_eq!(
            ru,
            "== Settings ==\n\
             sni cache сайт-1\n\
             == Drops ==\n\
             gone: сайт-2\n\
             == Server journal ==\n\
             2026-10-27 10:10:00 +05:00 see сайт-1:443\n\
             == App log ==\n\
             [INFO] Tunnel probe https://сайт-1/ => OK\n\
             == Core log ==\n\
             Found domain in outgoing data: сайт-1\n\
             [ROUTE] Final {\"domain\":\"сайт-1\"}\n\
             Matched excluded domain: сайт-3\n\
             last сайт-2"
        );
        let en = label_report("a shop.example.net b news.test", &none(), false);
        assert_eq!(en, "a site-1 b site-2");
    }

    #[test]
    fn a_server_host_is_never_a_site() {
        let seeds = LabelSeeds {
            servers: vec![("Home".to_string(), vec!["vpn.example.com".to_string()])],
            ..none()
        };
        let out = label_report("vpn.example.com shop.example.net", &seeds, false);
        assert_eq!(out, "server site-1");
    }

    #[test]
    fn russian_text_ids_and_numbers_are_not_hosts() {
        let text = "Хранение логов: 5 МБ, 7 дн.\n\
                    Сервер «Home»: обрыв связи.\n\
                    Версия: 3.3.0, метка сборки: a1b2c3, UTC+05:00\n\
                    [2026-10-27 10:10:00.123 +05:00] [INFO] dnsfree-1 ok, host-2 failed, 1.1.11 e.g. i.e.\n\
                    Отчёт.Конец end... and a...b";
        assert_eq!(label_report(text, &none(), true), text);
    }

    #[test]
    fn file_and_process_names_and_the_resolver_token_keep_their_names() {
        let text = "src/connectivity.rs trusttunnel.exe wintun.dll README.md app.log app.log.1 \
                    client.toml state.json notes.txt tun.sys x.cpp y.h z.hpp w.c settings.ini \
                    a.dat b.tmp c.lnk d.bat e.cmd f.ps1 __vpn_dns_resolver__ VPN_DNS_RESOLVER";
        assert_eq!(label_report(text, &none(), true), text);
    }

    #[test]
    fn the_cores_stack_tags_are_module_names_not_hosts() {
        // Found by the check against the real core logs: the commonest non-host token.
        let text = "TCPIP.UDPMNGR udp_cm_complete_connect_request: [id=1] rejecting connection\n\
                    INFO [1] TCPIP.API tcpip_open: open: OK, TCPIP.TCPMNGR";
        assert_eq!(label_report(text, &none(), true), text);
        // The tag is a prefix rule, not a pass for names that merely contain it.
        assert_eq!(label_report("mytcpip.example.net", &none(), true), "сайт-1");
    }

    #[test]
    fn the_app_probe_hosts_keep_their_names() {
        let text = "dns.quad9.net dns.adguard-dns.com common.dot.dns.yandex.net cp.cloudflare.com \
                    clients3.google.com www.msftconnecttest.com DNS.QUAD9.NET.";
        assert_eq!(label_report(text, &none(), false), text);
        // A name next to a probe host is still a site.
        assert_eq!(
            label_report("dns.quad9.net.evil.example.net", &none(), false),
            "site-1"
        );
    }

    #[test]
    fn a_file_extension_that_is_also_a_top_level_domain_is_a_host_after_a_scheme() {
        let out = label_report("file src/foo.rs and url https://foo.rs/x", &none(), false);
        assert_eq!(out, "file src/foo.rs and url https://site-1/x");
    }

    #[test]
    fn a_visited_site_on_a_file_extension_tld_is_labelled_unless_it_is_file_shaped() {
        // `rs` (Serbia) and `md` (Moldova) are real TLDs: a bare host-shaped token is a site.
        assert_eq!(
            label_report("Found domain in outgoing data: blic.rs", &none(), false),
            "Found domain in outgoing data: site-1"
        );
        assert_eq!(
            label_report(r#"{"domain":"point.md"}"#, &none(), false),
            r#"{"domain":"site-1"}"#
        );
        assert_eq!(
            label_report("connecting to blic.rs:443 failed", &none(), false),
            "connecting to site-1:443 failed"
        );
        // A path segment before the name, or a line number after it, make it a file.
        let files = "at src/main.rs:42:5 and src\\lib.rs and README.md and docs/guide.md:7: note";
        assert_eq!(label_report(files, &none(), false), files);
        // Extensions that are no TLD keep the old rule: spared bare, labelled after a scheme.
        assert_eq!(
            label_report("trusttunnel.exe notes.txt", &none(), false),
            "trusttunnel.exe notes.txt"
        );
    }

    #[test]
    fn a_per_user_doh_path_never_survives() {
        let out = label_report(
            "Upstream (https://other.example.test/dns-query/0123456789abcdef) response",
            &none(),
            false,
        );
        assert_eq!(out, "Upstream (https://site-1/dns-query) response");
    }

    #[test]
    fn packet_dumps_are_removed_by_their_shape_and_ids_survive() {
        let hex16 = "0123456789abcdef0123456789abcdef";
        let hex517 = "16030102000100".repeat(74);
        let id = "9f8e7d6c5b4a39281706f5e4d3c2b1a0";
        let text = format!(
            "x routing it as usual ({hex16})\ny routing it as usual ({hex517}) tail\n\
             z routing it as usual (see above)\ndrop {id} ref {hex16}\nblob {}\nnear {}",
            "ab".repeat(35),
            "cd".repeat(31) + "e"
        );
        let ru = label_report(&text, &none(), true);
        let expected = format!(
            "x routing it as usual (данные пакета удалены)\n\
             y routing it as usual (данные пакета удалены) tail\n\
             z routing it as usual (see above)\ndrop {id} ref {hex16}\n\
             blob (данные пакета удалены)\nnear {}",
            "cd".repeat(31) + "e"
        );
        assert_eq!(ru, expected);
        let en = label_report("a routing it as usual (00ff00ff)", &none(), false);
        assert_eq!(en, "a routing it as usual (packet data removed)");
    }
}
