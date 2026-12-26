//! What a user of 3.2.0 has must be there after the update.
//!
//! `tests/fixtures/data-3.2.0` is a data folder written by the code of 3.2.0 itself: a profile of
//! its wizard, one from a `tt://` link it decoded, a copy, a second server with other switches,
//! routing rules applied to two of them, two saved SSH logins, a pinned host key, settings and
//! history. Only two things were changed by hand: `{DATA}` stands for the folder, which 3.2.0
//! writes into its files as an absolute path, and the first profile is marked as the last used one.
//! All names and addresses are reserved for documentation.

use crate::commands::{deeplink, history, manifest, ssh_commands};
use crate::lifecycle::StepProtocol;
use crate::secret_store::legacy_fixture;
use crate::session_override::{prepare_with_decision, SessionOverrides};
use crate::{profile_store, routing_rules};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item};

/// The link `config.toml` was made from by 3.2.0.
const LINK: &str = "tt://?AQ5kZS5leGFtcGxlLm5ldAIQMjAzLjAuMTEzLjMwOjQ0MwUGZnJpZW5kBglwdy1mcmllbmQMENCT0LXRgNC80LDQvdC40Y8";
const SSH_HOST: &str = "203.0.113.10";
/// The entry of Windows Credential Manager in which 3.2.0 keeps the SSH password of that server.
/// Its service is `TrustTunnel`; a test uses another one, so no real password is ever touched.
const SSH_ENTRY: &str = "ssh|h=203.0.113.10|p=22|u=root";
const SSH_SERVICE: &str = "tt-test.TrustTunnel";
const CHILD: &str = "update_from_3_2_0::opens_the_folder";
const CHILD_ENV: &str = "TT_UPDATE_FROM_3_2_0";

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_below(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// Puts the folder of 3.2.0 to `dir`, with the paths it would hold there.
fn lay_out(dir: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data-3.2.0");
    let native = dir.to_string_lossy().to_string();
    for file in files_below(&from) {
        let name = file.strip_prefix(&from).unwrap();
        let is_json = name.extension().is_some_and(|e| e == "json");
        // As 3.2.0 wrote them: Windows' own path in JSON, forward slashes in a profile.
        let folder = if is_json {
            native.replace('\\', "\\\\")
        } else {
            native.replace('\\', "/")
        };
        let text = std::fs::read_to_string(&file)
            .unwrap()
            .replace("\r\n", "\n")
            .replace("{DATA}", &folder);
        let to = dir.join(name);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(to, text).unwrap();
    }
    // The answer about data of a still older install in another folder. Without it the outcome would
    // hang on what is installed on the computer that runs the test.
    std::fs::write(dir.join(".adopted-legacy-data"), "already\n").unwrap();
}

/// The data folder of the app is one per process, so the opening runs in a process of its own.
#[test]
fn a_user_of_3_2_0_finds_everything_after_the_update() {
    let root = std::env::temp_dir().join(format!("tt-update-from-3-2-0-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("TrustTunnel");
    lay_out(&dir);
    let _cleanup = legacy_fixture::Cleanup::new(SSH_SERVICE, SSH_ENTRY);
    legacy_fixture::put(SSH_SERVICE, SSH_ENTRY, "ssh-password");

    let done = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            CHILD,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TT_DATA_DIR_OVERRIDE", &dir)
        .env(CHILD_ENV, "1")
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(done.status.success() && said.contains("1 passed"), "{said}");
    assert!(!legacy_fixture::exists(SSH_SERVICE, SSH_ENTRY));
    let _ = std::fs::remove_dir_all(&root);
}

/// The calls of the start in `lib.rs` that touch saved data, in its order, and the first question
/// of the window. Two are left out: the ones that change this computer and not the data folder
/// (DNS, autostart), and the take-over of every entry in Windows Credential Manager, which would
/// take the passwords of a program that is installed here. The panel takes over the one it asks for.
fn start() {
    let dir = crate::ssh::user_data_dir();
    crate::logging::apply_log_default(&dir, false);
    ssh_commands::sweep_stale_credentials_temps();
    crate::protected_dir::ensure(crate::protected_dir::Area::Secrets).unwrap();
    assert_eq!(manifest::move_tracked_profiles_into_root(), 0);
    assert_eq!(profile_store::absorb_all_profiles(), 0);
    profile_store::sweep_orphan_vpn_secrets().unwrap();
    crate::ssh::take_over_pins();
    crate::net_egress::sweep_stale_overrides();
    manifest::migrate_configs(None).unwrap();
}

fn everything_in(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    files_below(dir)
        .into_iter()
        .map(|file| (file.clone(), std::fs::read(file).unwrap()))
        .collect()
}

/// What the core is started with for the profile at `path`: the rules are applied as a connect does
/// it, and the text is the one the core reads.
fn started_with(path: &str) -> DocumentMut {
    let rules = routing_rules::load_routing_rules().unwrap();
    let lists = crate::geodata_v2ray::GeoDataState::new();
    routing_rules::resolve_and_apply_inner(path, &rules, &lists).unwrap();
    let prepared = prepare_with_decision(
        path,
        &SessionOverrides::default(),
        StepProtocol::Profile,
        &crate::net_egress::EgressDecision::default(),
    )
    .unwrap();
    std::fs::read_to_string(&prepared.spawn_path)
        .unwrap()
        .parse()
        .unwrap()
}

/// A value as TOML writes it, without comments around it.
fn value(item: &Item) -> String {
    item.as_value()
        .map(|v| v.clone().decorated("", "").to_string())
        .unwrap_or_default()
}

fn assert_values(doc: &DocumentMut, table: &str, expected: &[(&str, &str)]) {
    for (key, wanted) in expected {
        let item = match table {
            "" => &doc[*key],
            "tun" => &doc["listener"]["tun"][*key],
            _ => &doc[table][*key],
        };
        assert_eq!(value(item), *wanted, "{table}.{key} of\n{doc}");
    }
}

/// The rules reach the core as 3.2.0 gave them to it. One line is new: the site with the lists is
/// asked through the VPN only, so the usual provider does not learn that name.
fn assert_policy(dir: &Path, of_3_2_0: &str, list_site: &str) {
    let lines = |file: &Path| -> Vec<String> {
        let text = std::fs::read_to_string(file).unwrap();
        text.lines().map(str::to_string).collect()
    };
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut expected = lines(&fixtures.join(of_3_2_0));
    expected.push(list_site.into());
    expected.sort();
    let mut written = lines(&dir.join("resolved/exclusions.txt"));
    written.sort();
    assert_eq!(written, expected, "{of_3_2_0}");
}

#[tokio::test]
#[ignore = "the second half of the test above, in a process of its own"]
async fn opens_the_folder() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let dir = crate::ssh::user_data_dir();
    start();

    // The cards on «Подключение»: the same ones, in the same order, under the same names.
    let cards = manifest::list_configs().unwrap();
    let shown: Vec<_> = cards
        .iter()
        .map(|c| {
            let c = c.clone();
            (c.name, c.display_host, c.user, c.last_used, c.copy)
        })
        .collect();
    let card = |name: &str, host: &str, user: &str, last_used: bool, copy: bool| {
        (name.into(), host.into(), user.into(), last_used, copy)
    };
    assert_eq!(
        shown,
        [
            card("Дом", "vpn.example.com", "owner", true, false),
            card("Германия", "de.example.net", "friend", false, false),
            card("Дом (копия)", "vpn.example.com", "owner", false, true),
            card("owner", "198.51.100.20", "owner", false, false),
        ]
    );
    let (home, germany, copy, second) = (
        &cards[0].path,
        &cards[1].path,
        &cards[2].path,
        &cards[3].path,
    );

    // Every password left the file for the protected store and still belongs to its profile.
    for (path, password) in [
        (home, "pw-owner"),
        (germany, "pw-friend"),
        (copy, "pw-owner"),
        (second, "pw-owner"),
    ] {
        profile_store::assert_stripped_and_stored(Path::new(path), password);
    }

    // Settings, and the new ones with their defaults.
    let settings = crate::app_settings::load_app_settings();
    assert!(!settings.geodata_auto_update);
    assert!(settings.failover_enabled);
    assert_eq!(settings.failover_excluded_ids, [cards[1].id.clone()]);
    assert!(settings.failover_order.is_empty());
    assert!(settings.hotspot_sharing);
    assert!(!settings.dns_inside);
    assert!(crate::logging::is_logging_enabled());
    assert!(crate::start_minimized_requested());
    assert!(crate::tray_hint_already_shown());
    assert_eq!(history::get_connection_history().len(), 1);
    assert_eq!(
        crate::geodata::load_exclusion_json().unwrap(),
        ["old.example"]
    );

    // Routing rules.
    let rules = routing_rules::load_routing_rules().unwrap();
    let values = |list: &[routing_rules::RuleEntry]| -> Vec<String> {
        list.iter().map(|rule| rule.value.clone()).collect()
    };
    assert_eq!(
        values(&rules.direct),
        ["bank.example", "192.0.2.7", "192.0.2.128/25"]
    );
    assert_eq!(values(&rules.proxy), ["video.example", "*.social.example"]);
    assert_eq!(rules.processes, ["game.exe"]);

    // The servers of the panel: the last one with its key file, the other one by its address, and
    // the pinned host key, so nobody is asked about a server they already trust.
    let last = ssh_commands::load_ssh_credentials().unwrap();
    assert_eq!(last["host"], SSH_HOST);
    assert_eq!(last["port"], "2222");
    assert_eq!(last["user"], "op");
    assert_eq!(last["keyPath"], "C:/keys/id_ed25519");
    for _ in 0..2 {
        let (host, port, user) = (SSH_HOST.into(), "22".into(), "root".into());
        let root = ssh_commands::load_ssh_credentials_for(host, port, user).unwrap();
        assert_eq!(root["user"], "root");
        assert_eq!(root["password"], "ssh-password");
    }
    let pins = crate::protected_dir::secrets_dir()
        .unwrap()
        .join("known_hosts.json");
    let pins: BTreeMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(pins).unwrap()).unwrap();
    assert!(pins[&format!("{SSH_HOST}:22")].starts_with("SHA256:"));

    // The second start finds nothing left to do.
    let after_the_first = everything_in(&dir);
    start();
    assert!(everything_in(&dir) == after_the_first, "a file was changed");

    // What the core gets at the next connect.
    let core = started_with(home);
    assert_values(
        &core,
        "",
        &[
            ("vpn_mode", "\"general\""),
            ("killswitch_enabled", "true"),
            ("killswitch_allow_ports", "[67, 68]"),
            ("post_quantum_group_enabled", "true"),
        ],
    );
    assert_values(
        &core,
        "endpoint",
        &[
            ("hostname", "\"vpn.example.com\""),
            (
                "addresses",
                "[\"203.0.113.10:443\", \"[2001:db8::10]:443\"]",
            ),
            ("username", "\"owner\""),
            ("password", "\"pw-owner\""),
            ("upstream_protocol", "\"http2\""),
            ("anti_dpi", "true"),
            ("skip_verification", "false"),
            ("dns_upstreams", "[\"tls://1.1.1.1\"]"),
        ],
    );
    assert_values(
        &core,
        "tun",
        &[
            ("mtu_size", "1350"),
            ("change_system_dns", "true"),
            ("included_routes", "[\"0.0.0.0/0\", \"::/1\", \"8000::/1\"]"), // pii-gate-allow: Required IPv6 half-space route, not a server address.
        ],
    );
    assert_policy(&dir, "policy-3.2.0-general.txt", "!iplist.opencck.org");
    let past_the_vpn = std::fs::read_to_string(dir.join("resolved/process_direct.txt")).unwrap();
    assert_eq!(past_the_vpn.trim(), "game.exe");

    let core = started_with(second);
    assert_policy(
        &dir,
        "data-3.2.0/resolved/exclusions.txt",
        "iplist.opencck.org",
    );
    assert_values(
        &core,
        "",
        &[
            ("vpn_mode", "\"selective\""),
            ("killswitch_enabled", "false"),
        ],
    );
    assert_values(
        &core,
        "endpoint",
        &[
            ("addresses", "[\"198.51.100.20:8443\"]"),
            ("custom_sni", "\"cdn.example.net\""),
            ("upstream_protocol", "\"http3\""),
            ("skip_verification", "true"),
            ("password", "\"pw-owner\""),
        ],
    );

    // The old link opens as it did, and its server is known.
    let imported: DocumentMut = deeplink::decode_deeplink(LINK.into())
        .await
        .unwrap()
        .parse()
        .unwrap();
    let kept: DocumentMut = profile_store::read_text_with_password(Path::new(germany))
        .unwrap()
        .parse()
        .unwrap();
    for (table, keys) in [
        ("", &["vpn_mode", "killswitch_enabled"][..]),
        (
            "endpoint",
            &[
                "hostname",
                "addresses",
                "username",
                "password",
                "upstream_protocol",
                "anti_dpi",
                "name",
            ],
        ),
        ("tun", &["mtu_size", "included_routes", "excluded_routes"]),
    ] {
        for key in keys {
            let of = |doc: &DocumentMut| match table {
                "" => value(&doc[*key]),
                "tun" => value(&doc["listener"]["tun"][*key]),
                _ => value(&doc[table][*key]),
            };
            assert_eq!(of(&imported), of(&kept), "{table}.{key}");
        }
    }
    let (_, already_there) =
        manifest::import_config_under_lock(&dir, &imported.to_string(), None).unwrap();
    assert!(
        already_there,
        "the server of the old link was not recognised"
    );

    if let Ok(secrets) = crate::protected_dir::secrets_dir() {
        // <root>/secrets/<account>: everything this process has put into its sandbox.
        let _ = std::fs::remove_dir_all(secrets.ancestors().nth(2).unwrap());
    }
}
