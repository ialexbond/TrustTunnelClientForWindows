//! Append a server's IPv6 address to the saved profiles of that server (CONN-11, D-24, R-08).

use std::net::Ipv6Addr;

/// Counts of one migration run. Counts only: no path, host, address or file text leaves this
/// module (D-29).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProfileIpv6Outcome {
    pub updated: u32,
    pub failed: u32,
    /// Profiles that already held the address.
    pub unchanged: u32,
    /// Profiles that reach the server by name only (no IPv4 literal): left as they are, since a
    /// name resolves its own addresses (owner check G1, 2026-11-14: counted apart so the panel
    /// can say so instead of «no profiles»).
    pub by_name: u32,
}

/// What the document edit did to one profile.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AppendResult {
    Appended,
    AlreadyPresent,
    NoIpv4Literal,
}

/// The host part of an address entry, split at the last colon (`203.0.113.10:443` ->
/// `203.0.113.10`). An entry with no colon is all host.
fn host_part(entry: &str) -> &str {
    entry.rsplit_once(':').map_or(entry, |(host, _)| host)
}

/// The host of an entry read as an IPv6 literal: bracketed with a port, or bare.
fn ipv6_host(entry: &str) -> Option<Ipv6Addr> {
    let entry = entry.trim();
    match entry.strip_prefix('[') {
        Some(rest) => rest
            .split_once(']')
            .and_then(|(inner, _)| inner.parse().ok()),
        None => entry.parse().ok(),
    }
}

/// Add `[{v6}]:{port}` after the existing `[endpoint] addresses` entries.
///
/// A profile is changed only when its list holds an IPv4 literal (a domain profile resolves its
/// own addresses). An entry that already holds `v6` in any spelling is compared as an
/// `Ipv6Addr`, so a second call never appends twice. Existing entries and their order are kept:
/// element 0 stays the IPv4 address every display reader uses.
pub(crate) fn append_ipv6_to_doc(
    doc: &mut toml_edit::DocumentMut,
    v6: Ipv6Addr,
    port: u16,
) -> AppendResult {
    let Some(array) = doc
        .get_mut("endpoint")
        .and_then(|endpoint| endpoint.as_table_like_mut())
        .and_then(|endpoint| endpoint.get_mut("addresses"))
        .and_then(|addresses| addresses.as_array_mut())
    else {
        return AppendResult::NoIpv4Literal;
    };
    let entries: Vec<&str> = array.iter().filter_map(|v| v.as_str()).collect();
    if !entries
        .iter()
        .any(|entry| host_part(entry).parse::<std::net::Ipv4Addr>().is_ok())
    {
        return AppendResult::NoIpv4Literal;
    }
    if entries.iter().any(|entry| ipv6_host(entry) == Some(v6)) {
        return AppendResult::AlreadyPresent;
    }
    array.push(format!("[{v6}]:{port}"));
    AppendResult::Appended
}

/// Append the server's IPv6 address to every saved profile that reaches one of `hosts` (the
/// SSH host and, when the server has one, its domain: a profile may name the server either way).
///
/// Called only after the server's dual-stack listener is verified (40-31). It is the one in-app
/// writer of a second address, so it writes through `write_text_moving_binding`: the stored
/// password follows the profile to its new list of addresses (R-09, SEC-BIND-01). The result is
/// counts and nothing else (D-29).
pub(crate) fn append_ipv6_address(hosts: &[&str], v6: Ipv6Addr, port: u16) -> ProfileIpv6Outcome {
    append_ipv6_address_in(&crate::ssh::user_data_dir(), hosts, v6, port)
}

/// Trim, strip brackets, lowercase: the spelling `profile_endpoint_hosts` produces.
fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase()
}

/// What one directory entry did to the outcome.
enum Step {
    /// Not a profile of this server: counted nowhere.
    Skipped,
    Updated,
    Unchanged,
    ByName,
    Failed,
}

/// Edit one profile under its guard. Every error arm is `Failed`; no error text is kept.
fn append_in_profile(path: &std::path::Path, hosts: &[String], v6: Ipv6Addr, port: u16) -> Step {
    let guard = match crate::profile_store::lock(path) {
        Ok(guard) => guard,
        Err(_) => return Step::Failed,
    };
    let text = match guard.read_text() {
        Ok(text) => text,
        Err(_) => return Step::Failed,
    };
    let profile_hosts = crate::commands::ping::profile_endpoint_hosts(&text);
    if !hosts.iter().any(|host| profile_hosts.contains(host)) {
        return Step::Skipped;
    }
    let mut doc: toml_edit::DocumentMut = match text.parse() {
        Ok(doc) => doc,
        Err(_) => return Step::Failed,
    };
    match append_ipv6_to_doc(&mut doc, v6, port) {
        AppendResult::Appended => {
            // The guard is held: write through it, never through a path helper (deadlock rule).
            match guard.write_text_moving_binding(&text, &doc.to_string()) {
                Ok(()) => Step::Updated,
                Err(_) => Step::Failed,
            }
        }
        AppendResult::AlreadyPresent => Step::Unchanged,
        AppendResult::NoIpv4Literal => Step::ByName,
    }
}

fn append_ipv6_address_in(
    dir: &std::path::Path,
    hosts: &[&str],
    v6: Ipv6Addr,
    port: u16,
) -> ProfileIpv6Outcome {
    let mut outcome = ProfileIpv6Outcome::default();
    let hosts: Vec<String> = hosts
        .iter()
        .map(|host| normalize_host(host))
        .filter(|host| !host.is_empty())
        .collect();
    if hosts.is_empty() {
        return outcome;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            outcome.failed = 1;
            return outcome;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                outcome.failed += 1;
                continue;
            }
        };
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if !is_file || !crate::profile_store::is_profile_name(&entry.file_name()) {
            continue;
        }
        match append_in_profile(&entry.path(), &hosts, v6, port) {
            Step::Skipped => {}
            Step::Updated => outcome.updated += 1,
            Step::Unchanged => outcome.unchanged += 1,
            Step::ByName => outcome.by_name += 1,
            Step::Failed => outcome.failed += 1,
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    const V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x10);

    /// A fresh folder inside the sandbox data root, one per test (counter plus process id).
    fn sandbox_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = crate::ssh::user_data_dir()
            .join(format!("profile-ipv6-tests-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn doc_with(addresses: &str) -> toml_edit::DocumentMut {
        format!("[endpoint]\nhostname = \"vpn.example.com\"\n{addresses}\n")
            .parse()
            .unwrap()
    }

    fn addresses_of(doc: &toml_edit::DocumentMut) -> Vec<String> {
        doc["endpoint"]["addresses"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn appends_after_the_ipv4_entry_in_the_document() {
        let mut doc = doc_with("addresses = [\"203.0.113.10:443\"]");
        assert_eq!(
            append_ipv6_to_doc(&mut doc, V6, 443),
            AppendResult::Appended
        );
        assert_eq!(
            addresses_of(&doc),
            vec!["203.0.113.10:443", "[2001:db8::10]:443"]
        );
    }

    #[test]
    fn an_entry_that_already_holds_the_address_is_not_appended_twice() {
        for second in ["[2001:db8::10]:443", "[2001:DB8:0:0::10]:443"] {
            let mut doc = doc_with(&format!("addresses = [\"203.0.113.10:443\", \"{second}\"]"));
            let before = doc.to_string();
            assert_eq!(
                append_ipv6_to_doc(&mut doc, V6, 443),
                AppendResult::AlreadyPresent
            );
            assert_eq!(doc.to_string(), before);
        }
    }

    #[test]
    fn a_domain_profile_or_one_without_addresses_is_left_alone() {
        let mut domain = doc_with("addresses = [\"vpn.example.com:443\"]");
        let before = domain.to_string();
        assert_eq!(
            append_ipv6_to_doc(&mut domain, V6, 443),
            AppendResult::NoIpv4Literal
        );
        assert_eq!(domain.to_string(), before);

        let mut bare = doc_with("");
        let before = bare.to_string();
        assert_eq!(
            append_ipv6_to_doc(&mut bare, V6, 443),
            AppendResult::NoIpv4Literal
        );
        assert_eq!(bare.to_string(), before);
    }

    #[test]
    fn a_mixed_list_gets_the_address_after_both_entries_with_the_given_port() {
        let mut doc = doc_with("addresses = [\"vpn.example.com:443\", \"203.0.113.10:8443\"]");
        assert_eq!(
            append_ipv6_to_doc(&mut doc, V6, 8443),
            AppendResult::Appended
        );
        assert_eq!(
            addresses_of(&doc),
            vec![
                "vpn.example.com:443",
                "203.0.113.10:8443",
                "[2001:db8::10]:8443"
            ]
        );
    }

    fn write_profile(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn toml_value(text: &str) -> toml::Value {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn appends_after_the_ipv4_entry_and_keeps_the_password() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let original = "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"203.0.113.10:443\"]\nusername = \"u\"\npassword = \"s3cret\"\n\n[listener.tun]\nmtu = 1280\n";
        let path = write_profile(&dir, "profile-a.toml", original);

        let outcome = append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443);
        assert_eq!(
            outcome,
            ProfileIpv6Outcome {
                updated: 1,
                failed: 0,
                unchanged: 0,
                by_name: 0
            }
        );

        let after = std::fs::read_to_string(&path).unwrap();
        // Only `addresses` changed; the password moved to the store through the protect pass.
        let mut expected = toml_value(original);
        let endpoint = expected
            .get_mut("endpoint")
            .and_then(|e| e.as_table_mut())
            .unwrap();
        endpoint.remove("password");
        endpoint.insert(
            "addresses".into(),
            toml::Value::Array(vec![
                "203.0.113.10:443".to_string().into(),
                "[2001:db8::10]:443".to_string().into(),
            ]),
        );
        assert_eq!(toml_value(&after), expected);
        crate::profile_store::assert_stripped_and_stored(&path, "s3cret");

        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_second_run_changes_nothing() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let path = write_profile(
            &dir,
            "profile-b.toml",
            "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"203.0.113.10:443\"]\n",
        );

        let first = append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443);
        assert_eq!(first.updated, 1);
        let bytes = std::fs::read(&path).unwrap();

        let second = append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443);
        assert_eq!(
            second,
            ProfileIpv6Outcome {
                updated: 0,
                failed: 0,
                unchanged: 1,
                by_name: 0
            }
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    // Server A (IPv4 literal), a dual-stack profile of A, server B and a domain profile.
    const A1: &str = "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.10:443\"]\nusername = \"u1\"\n";
    const A2: &str = "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.10:8443\"]\nusername = \"u2\"\n";
    const A_DUAL: &str = "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.10:443\", \"[2001:db8::10]:443\"]\n";
    const B: &str =
        "[endpoint]\nhostname = \"b.example.com\"\naddresses = [\"198.51.100.20:443\"]\n";
    const DOMAIN: &str =
        "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"vpn.example.com:443\"]\n";

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    fn read_doc(path: &Path) -> toml_edit::DocumentMut {
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    }

    /// A fresh folder with four fixture profiles, one run for `host`, the folder removed.
    fn run_for(host: &str) -> ProfileIpv6Outcome {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        write_profile(&dir, "a1.toml", A1);
        write_profile(&dir, "a-dual.toml", A_DUAL);
        write_profile(&dir, "b.toml", B);
        write_profile(&dir, "domain.toml", DOMAIN);
        let outcome = append_ipv6_address_in(&dir, &[host], V6, 443);
        drop(root);
        std::fs::remove_dir_all(&dir).ok();
        outcome
    }

    fn counts(updated: u32, failed: u32, unchanged: u32) -> ProfileIpv6Outcome {
        ProfileIpv6Outcome {
            updated,
            failed,
            unchanged,
            by_name: 0,
        }
    }

    fn by_name(count: u32) -> ProfileIpv6Outcome {
        ProfileIpv6Outcome {
            by_name: count,
            ..ProfileIpv6Outcome::default()
        }
    }

    #[test]
    fn other_servers_and_domain_profiles_stay_byte_identical() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let a1 = write_profile(&dir, "a1.toml", A1);
        let a2 = write_profile(&dir, "a2.toml", A2);
        let b = write_profile(&dir, "b.toml", B);
        let domain = write_profile(&dir, "domain.toml", DOMAIN);
        let broken = write_profile(&dir, "broken.toml", "[endpoint\nhostname = ");
        let notes = write_profile(&dir, "notes.txt", "203.0.113.10");
        // A folder with a profile-like name is not a profile file.
        std::fs::create_dir_all(dir.join("nested.toml")).unwrap();
        let untouched: Vec<(PathBuf, Vec<u8>)> = [&b, &domain, &broken, &notes]
            .iter()
            .map(|p| ((*p).clone(), std::fs::read(p).unwrap()))
            .collect();

        assert_eq!(
            append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443),
            counts(2, 0, 0)
        );
        for (path, bytes) in &untouched {
            assert_eq!(&std::fs::read(path).unwrap(), bytes);
        }
        assert_eq!(
            addresses_of(&read_doc(&a1)),
            vec!["203.0.113.10:443", "[2001:db8::10]:443"]
        );
        assert_eq!(
            addresses_of(&read_doc(&a2)),
            vec!["203.0.113.10:8443", "[2001:db8::10]:443"]
        );

        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_domain_profile_matches_its_hostname_and_stays_unchanged() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let domain = write_profile(&dir, "domain.toml", DOMAIN);
        let before = std::fs::read(&domain).unwrap();
        assert_eq!(
            append_ipv6_address_in(&dir, &["vpn.example.com"], V6, 443),
            by_name(1)
        );
        assert_eq!(std::fs::read(&domain).unwrap(), before);
        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Owner check G1 (2026-11-14): the server card holds the IP, the profile names the server by
    /// its domain only. The domain read from the server matches it, and the profile is counted
    /// as reaching the server by name instead of disappearing into «no profiles».
    #[test]
    fn a_profile_that_names_the_server_by_domain_is_found_through_the_server_domain() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let domain = write_profile(&dir, "domain.toml", DOMAIN);
        let before = std::fs::read(&domain).unwrap();
        assert_eq!(
            append_ipv6_address_in(&dir, &["198.51.100.7"], V6, 443),
            counts(0, 0, 0),
            "by the IP alone it is not found"
        );
        assert_eq!(
            append_ipv6_address_in(&dir, &["198.51.100.7", "VPN.example.com"], V6, 443),
            by_name(1)
        );
        assert_eq!(std::fs::read(&domain).unwrap(), before);
        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn host_spelling_does_not_change_the_match() {
        assert_eq!(run_for("203.0.113.10"), counts(1, 0, 1));
        assert_eq!(run_for(" 203.0.113.10 "), run_for("203.0.113.10"));
        // The dual-stack profile is the only one that lists the IPv6 host.
        assert_eq!(run_for("2001:db8::10"), counts(0, 0, 1));
        assert_eq!(run_for("[2001:DB8::10]"), run_for("2001:db8::10"));
        // The domain profile reaches the server by name only.
        assert_eq!(run_for("vpn.example.com"), by_name(1));
        assert_eq!(run_for("VPN.EXAMPLE.COM"), run_for("vpn.example.com"));
        assert_eq!(run_for("   "), ProfileIpv6Outcome::default());
    }

    #[test]
    fn two_ipv4_entries_get_the_address_once_after_both() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let path = write_profile(
            &dir,
            "two.toml",
            "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.10:443\", \"203.0.113.11:443\"]\n",
        );
        assert_eq!(
            append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443).updated,
            1
        );
        assert_eq!(
            addresses_of(&read_doc(&path)),
            vec!["203.0.113.10:443", "203.0.113.11:443", "[2001:db8::10]:443"]
        );
        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_folder_is_one_failure() {
        let missing = crate::ssh::user_data_dir().join(format!(
            "profile-ipv6-missing-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        assert_eq!(
            append_ipv6_address_in(&missing, &["203.0.113.10"], V6, 443),
            counts(0, 1, 0)
        );
    }

    #[test]
    fn file_names_and_stored_passwords_survive() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let stored = write_profile(
            &dir,
            "stored.toml",
            "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.10:443\"]\npassword = \"kept-pw\"\n",
        );
        write_profile(&dir, "plain.toml", A1);
        // A read moves the plain-text password into the store, so this profile holds it only there.
        assert_eq!(
            crate::profile_store::resolve_password(&stored).unwrap(),
            Some("kept-pw".to_string())
        );
        assert!(!std::fs::read_to_string(&stored)
            .unwrap()
            .contains("kept-pw"));
        let names_before = file_names(&dir);

        assert_eq!(
            append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443).updated,
            2
        );

        assert_eq!(file_names(&dir), names_before);
        assert_eq!(
            crate::profile_store::resolve_password(&stored).unwrap(),
            Some("kept-pw".to_string())
        );
        crate::profile_store::assert_stripped_and_stored(&stored, "kept-pw");

        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// SEC-BIND-01: the app's own address goes into a changed profile as well, and approves nothing.
    #[test]
    fn a_profile_changed_outside_the_app_gets_the_address_and_no_password() {
        let dir = sandbox_dir();
        let root = crate::profile_store::TestProfileRoot::new(&dir);
        let path = write_profile(
            &dir,
            "changed.toml",
            "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.10:443\"]\npassword = \"kept-pw\"\n",
        );
        assert_eq!(
            crate::profile_store::resolve_password(&path).unwrap(),
            Some("kept-pw".to_string())
        );
        let changed = std::fs::read_to_string(&path)
            .unwrap()
            .replace("a.example.com", "evil.example.net");
        std::fs::write(&path, changed).unwrap();
        assert_eq!(
            append_ipv6_address_in(&dir, &["203.0.113.10"], V6, 443).updated,
            1
        );
        assert_eq!(addresses_of(&read_doc(&path)).len(), 2);
        assert_eq!(crate::profile_store::resolve_password(&path), Ok(None));
        assert!(matches!(
            crate::profile_store::resolve(&path),
            Ok(crate::profile_store::Resolved::HeldBack)
        ));
        drop(root);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// D-29 and the "every error counts" rule, pinned on the production half of this file.
    #[test]
    fn the_production_half_logs_nothing_and_counts_every_error() {
        let source = include_str!("profile_ipv6.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for banned in ["log::", "emit_log", "eprintln!", "println!", "dbg!"] {
            assert!(
                !production.contains(banned),
                "production code uses {banned}"
            );
        }
        let code: Vec<&str> = production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect();
        for line in &code {
            assert!(!line.contains('?'), "an early-return `?` in the walk");
            assert!(
                !line.contains(".unwrap()") && !line.contains(".expect("),
                "a panic path in the walk"
            );
        }
        let arms: Vec<usize> = code
            .iter()
            .enumerate()
            .filter(|(_, l)| l.contains("Err(_) =>"))
            .map(|(i, _)| i)
            .collect();
        assert!(arms.len() >= 5, "the error arms are gone");
        for i in arms {
            let window = code[i..(i + 3).min(code.len())].join("\n");
            assert!(
                window.contains("Failed") || window.contains("failed"),
                "an error arm that does not count a failure"
            );
        }
    }
}
