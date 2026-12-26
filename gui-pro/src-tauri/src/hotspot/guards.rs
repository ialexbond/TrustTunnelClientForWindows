//! Source guards over the sharing module (D-25, D-32, T-41-34, T-41-35, T-41-36).
//!
//! Exactly one file may start or stop the hotspot, and it may do only that: `control.rs`. Exactly one
//! may change the connection sharing behind it: `sharing.rs` (D-37). The rest of the folder reaches
//! nothing that changes Windows, the VPN or the app's other logs. A test reads the source files and
//! fails when one of those rules is broken, so a later edit cannot widen the reach without a red test.
//!
//! Comment lines and the test module of a file are not scanned, so a comment may name a forbidden call to
//! explain why it is forbidden. This file is skipped: its rules and samples necessarily spell the
//! forbidden words.

use std::path::{Path, PathBuf};

/// The two members that change the hotspot. Each occurs once, in `CONTROL`, and nowhere else.
const START_MEMBER: &str = "StartTetheringAsync";
const STOP_MEMBER: &str = "StopTetheringAsync";
const CONTROL: &str = "hotspot/control.rs";
const OBSERVER: &str = "hotspot/observer.rs";
const SHARING: &str = "hotspot/sharing.rs";
const ADAPTERS: &str = "hotspot/adapters.rs";
const SERVICE: &str = "hotspot/service.rs";

/// The WinRT types whose members are judged, by name after `Type::`.
const WINRT_OWNERS: [&str; 2] = ["NetworkOperatorTetheringManager", "NetworkInformation"];

/// The only IP Helper names of the folder, all in `observer.rs`: register, cancel, and the types of
/// the two callbacks.
const OBSERVER_IP_HELPER: [&str; 6] = [
    "CancelMibChangeNotify2",
    "MIB_IPINTERFACE_ROW",
    "MIB_NOTIFICATION_TYPE",
    "MIB_UNICASTIPADDRESS_ROW",
    "NotifyIpInterfaceChange",
    "NotifyUnicastIpAddressChange",
];

/// And those of `sharing.rs`: one row of one adapter, read, changed and written back.
const SHARING_IP_HELPER: [&str; 4] = [
    "GetIpInterfaceEntry",
    "InitializeIpInterfaceEntry",
    "MIB_IPINTERFACE_ROW",
    "SetIpInterfaceEntry",
];

/// `adapters.rs` only reads: the lists of the adapters and of the routes, and one row of one adapter.
const ADAPTERS_IP_HELPER: [&str; 15] = [
    "FreeMibTable",
    "GAA_FLAG_INCLUDE_GATEWAYS",
    "GAA_FLAG_SKIP_ANYCAST",
    "GAA_FLAG_SKIP_DNS_SERVER",
    "GAA_FLAG_SKIP_MULTICAST",
    "GetAdaptersAddresses",
    "GetIfEntry2",
    "GetIpForwardTable2",
    "GetIpInterfaceEntry",
    "IP_ADAPTER_ADDRESSES_LH",
    "InitializeIpInterfaceEntry",
    "MIB_IF_ROW2",
    "MIB_IPFORWARD_ROW2",
    "MIB_IPFORWARD_TABLE2",
    "MIB_IPINTERFACE_ROW",
];

/// Names and addresses of the computer pass through that file, so nothing there makes a text or a line.
const ADAPTERS_NO_TEXT: [&str; 6] = ["log_app", "format!", "write!", "println!", "dbg!", ":?}"];

/// All that `service.rs` takes from the Service Control Manager: two reads, the handle close, the rights
/// they need, and the states. The rights that start, stop or change a service are not here.
const SERVICE_NAMES: [&str; 14] = [
    "CloseServiceHandle",
    "OpenSCManagerW",
    "OpenServiceW",
    "QueryServiceStatus",
    "SC_MANAGER_CONNECT",
    "SERVICE_CONTINUE_PENDING",
    "SERVICE_PAUSE_PENDING",
    "SERVICE_QUERY_STATUS",
    "SERVICE_RUNNING",
    "SERVICE_START_PENDING",
    "SERVICE_STATUS",
    "SERVICE_STATUS_CURRENT_STATE",
    "SERVICE_STOPPED",
    "SERVICE_STOP_PENDING",
];

/// What changes the sharing of Windows, or looks up a call by its name. Only `sharing.rs` may: it asks for
/// the one call that gives a running sharing another source, and for the two reads of its ends.
const ONLY_SHARING: [&str; 5] = [
    "HNetCfg",
    "hnetcfg",
    "LoadLibrary",
    "GetProcAddress",
    "SetIpInterfaceEntry",
];

/// Calls of the same library that it has no use for: the end of a sharing, the address range, and the
/// firewall.
const SHARING_BANNED: [&str; 4] = [
    "HNetCfgStopSharing",
    "HNetCfgSetDhcpScopeAddress",
    "INetSharing",
    "INetFw",
];

/// What the observer's callbacks and registrations have no use for: they ask for a look, no more.
const OBSERVER_ONLY_ASKS: [&str; 5] = ["log_app", "lock(", "format!", "live::", "control::"];

/// The only WinRT members `control.rs` may name: the reads that find a connection and its state,
/// the one start, the one stop, and the status, result and cancel of an operation.
const CONTROL_ALLOWED: [&str; 16] = [
    "GetInternetConnectionProfile",
    "GetConnectionProfiles",
    "GetNetworkConnectivityLevel",
    "Size",
    "GetAt",
    "NetworkAdapter",
    "NetworkAdapterId",
    "CreateFromConnectionProfile",
    "GetTetheringCapabilityFromConnectionProfile",
    "TetheringOperationalState",
    "ClientCount",
    "StartTetheringAsync",
    "StopTetheringAsync",
    "Status",
    "GetResults",
    "Cancel",
];

/// Members that are named as banned so that a reader sees what is meant: the access point
/// configuration and everything that reads or sets the network name or password, the per-session
/// overload of the start, the overload with a chosen adapter, and the auto-off switch. The
/// allow-list already refuses them, whole word by whole word.
const CONTROL_BANNED: [&str; 12] = [
    "ConfigureAccessPointAsync",
    "GetCurrentAccessPointConfiguration",
    "SetSsid",
    "SetPassphrase",
    "Ssid",
    "Passphrase",
    "StartTetheringAsync2",
    "CreateFromConnectionProfileWithTargetAdapter",
    "EnableNoConnectionsTimeout",
    "DisableNoConnectionsTimeout",
    "IsNoConnectionsTimeoutEnabled",
    "GetTetheringClients",
];

/// Text that would put a string, a log call, a formatted value, the message of an error or a
/// blocking wait into `control.rs`: it hands numbers and closed words back, and never waits without
/// a limit.
const CONTROL_NO_TEXT: [(&str, &str); 12] = [
    ("log_app", "a log call"),
    ("write_record", "a log call"),
    ("format!", "a formatted value"),
    ("write!", "a formatted value"),
    ("println!", "a print"),
    ("dbg!", "a print"),
    ("to_string", "a string"),
    ("HSTRING", "a string"),
    ("String", "a string"),
    (".message()", "an error message text"),
    (".get()", "the blocking get of an operation"),
    (
        "windows_future",
        "the future crate: its blocking get has no limit",
    ),
];

/// What the rest of the folder may not reach: the firewall and service control, a process start,
/// everything that changes the VPN or its status, an app event, the other logs, and the question
/// whether logging is on (a line is dropped by the log itself).
const FOLDER_NO_REACH: [(&str, &str); 26] = [
    ("Fwpm", "the firewall"),
    ("StartService", "service control"),
    ("ControlService", "service control"),
    ("ChangeServiceConfig", "service control"),
    ("CreateService", "service control"),
    ("DeleteService", "service control"),
    ("Command::new", "a process start"),
    ("std::process", "a process start"),
    ("tokio::process", "a process start"),
    ("CreateProcess", "a process start"),
    ("ShellExecute", "a process start"),
    ("set_vpn_status", "the VPN status setter"),
    ("write_vpn_status_and_emit", "the VPN status writer"),
    ("set_held(", "the hold switch"),
    ("fire_connection_held_plate", "a hold plate"),
    ("fire_connection_restored_plate", "a hold plate"),
    ("vpn_connect(", "a connect call"),
    ("vpn_disconnect(", "a disconnect call"),
    ("set_switch_or_reconnect_pending", "the switch flag"),
    ("set_seamless_switch_active", "the switch flag"),
    ("emit(", "an app event"),
    ("emit_to(", "an app event"),
    ("emit_filter(", "an app event"),
    ("drop_journal", "the drop journal"),
    ("activity_log", "the activity log"),
    ("is_logging_enabled", "the log switch question"),
];

/// More that need their own words: the drop journal's file, the sidecar log, and the parts that watch over
/// the connection.
const FOLDER_NO_REACH_MORE: [(&str, &str); 6] = [
    ("drops.log", "the drop journal file"),
    ("log_sidecar", "the sidecar log"),
    ("set_logging_enabled", "the log switch"),
    ("connectivity::", "the connection monitor"),
    ("net_egress::", "the egress guard"),
    ("lifecycle::", "the reconnects of the VPN"),
];

/// A value printed as Rust sees it, and the text of an error of Windows: both can hold a name or an address.
const RAW_TEXT: [&str; 4] = ["?}", ".message()", "println!", "dbg!"];

fn src_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let listing = std::fs::read_dir(dir)
        .unwrap_or_else(|_| panic!("the folder cannot be read: {}", dir.display()));
    for entry in listing.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

/// The production code of a file: line ends normalised, cut at the test module, comment lines gone.
fn production(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let code = text.split("#[cfg(test)]\nmod ").next().unwrap_or_default();
    code.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn contains_any<'a>(code: &str, needles: &[&'a str]) -> Vec<&'a str> {
    needles
        .iter()
        .copied()
        .filter(|needle| code.contains(needle))
        .collect()
}

fn identifier_at(text: &str) -> String {
    text.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

/// The names a text takes from the module called `module`, under any path: every identifier after
/// the module name, the members of a `{ ... }` list, a glob as `*`, and the module itself when it is
/// imported whole (also with `as`).
fn module_names(code: &str, module: &str) -> Vec<String> {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let mut names = Vec::new();
    let mut from = 0;
    while let Some(found) = code[from..].find(module) {
        let at = from + found;
        let end = at + module.len();
        from = end;
        // Only the whole word: `IpHelperFoo` and `MyServices` are other names.
        if word(code[..at].chars().next_back()) || word(code[end..].chars().next()) {
            continue;
        }
        let rest = &code[end..];
        let Some(after) = rest.strip_prefix("::") else {
            names.push("the module itself".to_string());
            continue;
        };
        if let Some(list) = after.strip_prefix('{') {
            let close = list.find('}').unwrap_or(list.len());
            names.extend(
                list[..close]
                    .split(',')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty()),
            );
        } else if after.starts_with('*') {
            names.push("*".to_string());
        } else {
            names.push(identifier_at(after));
        }
    }
    names
}

/// Every WinRT member a text names: the identifier after `Owner::` (also under an alias made with
/// `Owner as Alias`), every capitalised method call, and a glob import of the Networking namespace
/// as `*`. Whole identifiers, so a longer name that starts with an allowed one is its own name.
fn winrt_members(code: &str) -> Vec<String> {
    let mut owners: Vec<String> = WINRT_OWNERS.iter().map(|owner| owner.to_string()).collect();
    for owner in WINRT_OWNERS {
        let pattern = format!("{owner} as ");
        let mut rest = code;
        while let Some(at) = rest.find(&pattern) {
            rest = &rest[at + pattern.len()..];
            let alias = identifier_at(rest);
            if !alias.is_empty() {
                owners.push(alias);
            }
        }
    }
    let mut names = Vec::new();
    for owner in &owners {
        let pattern = format!("{owner}::");
        let mut rest = code;
        while let Some(at) = rest.find(&pattern) {
            let boundary = rest[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            rest = &rest[at + pattern.len()..];
            if boundary {
                names.push(identifier_at(rest));
            }
        }
    }
    let chars: Vec<char> = code.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c != '.' || !chars.get(i + 1).is_some_and(|n| n.is_ascii_uppercase()) {
            continue;
        }
        let name: String = chars[i + 1..]
            .iter()
            .take_while(|n| n.is_alphanumeric() || **n == '_')
            .collect();
        let after = chars[i + 1 + name.chars().count()..]
            .iter()
            .find(|n| !n.is_whitespace());
        if after == Some(&'(') {
            names.push(name);
        }
    }
    if code
        .split(';')
        .any(|statement| statement.contains("windows::Networking") && statement.contains('*'))
    {
        names.push("*".to_string());
    }
    names
}

/// The text of a file without the one-line declarations of test-only modules (`#[cfg(test)]` and
/// `mod x;`): `production` cuts at the first test module, and such a declaration near the top of a
/// file would hide everything below it.
fn without_test_declarations(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let mut kept = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let declares = line.trim() == "#[cfg(test)]"
            && lines.peek().is_some_and(|next| {
                next.trim_start().starts_with("mod ") && next.trim_end().ends_with(';')
            });
        if declares {
            lines.next();
        } else {
            kept.push(line);
        }
    }
    kept.join("\n")
}

fn code_of(text: &str) -> String {
    production(&without_test_declarations(text))
}

/// A file that is a test module as a whole is `testkit.rs`, or lies in the folder of such a module.
fn is_all_test(name: &str) -> bool {
    name.ends_with("testkit.rs") || name.contains("/tests/")
}

/// What a file holds from its test module on.
fn test_text(name: &str, text: &str) -> String {
    let text = without_test_declarations(text);
    if is_all_test(name) {
        return text;
    }
    text.split_once("#[cfg(test)]\nmod ")
        .map(|(_, tail)| tail.to_string())
        .unwrap_or_default()
}

/// This file holds the forbidden words on purpose.
const THIS_FILE: &str = "hotspot/guards.rs";

/// Every `.rs` file under `src` but this one, as (path relative to `src` with `/`, text).
fn files() -> Vec<(String, String)> {
    let root = src_dir();
    let mut found = Vec::new();
    rust_files(&root, &mut found);
    found.sort();
    found
        .into_iter()
        .filter_map(|path| {
            let relative = path
                .strip_prefix(&root)
                .expect("a file under src")
                .to_string_lossy()
                .replace('\\', "/");
            if relative == THIS_FILE {
                return None;
            }
            let text =
                std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("cannot read {relative}"));
            Some((relative, text))
        })
        .collect()
}

/// The production code of every file of one folder of `src`.
fn folder(name: &str) -> Vec<(String, String)> {
    let prefix = format!("{name}/");
    files()
        .into_iter()
        .filter(|(relative, _)| relative.starts_with(&prefix))
        .map(|(relative, text)| (relative, code_of(&text)))
        .collect()
}

fn control_code() -> String {
    folder("hotspot")
        .into_iter()
        .find(|(relative, _)| relative == CONTROL)
        .map(|(_, code)| code)
        .expect("control.rs is in the module: the allow-list would check nothing")
}

fn control_refused(code: &str) -> Vec<String> {
    winrt_members(code)
        .into_iter()
        .filter(|name| !CONTROL_ALLOWED.contains(&name.as_str()))
        .collect()
}

fn no_reach_in(code: &str) -> Vec<&'static str> {
    FOLDER_NO_REACH
        .iter()
        .chain(FOLDER_NO_REACH_MORE.iter())
        .filter(|(needle, _)| code.contains(needle))
        .map(|(_, what)| *what)
        .collect()
}

/// The reach of one file of the folder. The state event is the one thing the sharing tells the app:
/// one call, in `mod.rs`.
fn reach_of(name: &str, code: &str) -> Vec<&'static str> {
    if name == "hotspot/mod.rs" {
        no_reach_in(&code.replacen("emit(", "", 1))
    } else {
        no_reach_in(code)
    }
}

fn no_text_in(code: &str) -> Vec<&'static str> {
    CONTROL_NO_TEXT
        .iter()
        .filter(|(needle, _)| code.contains(needle))
        .map(|(_, what)| *what)
        .collect()
}

#[test]
fn the_guards_see_every_file() {
    let all = files();
    assert!(all.len() > 50, "only {} files under src", all.len());
    let sharing = folder("hotspot");
    let names: Vec<&str> = sharing.iter().map(|(name, _)| name.as_str()).collect();
    for known in [
        "adapters", "codes", "control", "engine", "guard", "lines", "live", "machine", "mod",
        "observer", "record", "service", "sharing", "testkit", "verify",
    ] {
        let path = format!("hotspot/{known}.rs");
        assert!(
            names.contains(&path.as_str()),
            "{path} is not in the listing {names:?}: the folder moved, so the guards would pass over nothing"
        );
    }
    for (name, code) in &sharing {
        if name != "hotspot/testkit.rs" {
            assert!(code.len() > 100, "{name} has no production code to scan");
        }
    }
    // A declaration of a test module near the top of a file does not hide the code below it.
    let hidden = "use a;\n#[cfg(test)]\nmod testkit;\nfn real() { emit(1); }\n#[cfg(test)]\nmod tests {\n    fn t() { emit(2); }\n}\n";
    let code = code_of(hidden);
    assert!(code.contains("real") && !code.contains("fn t()"), "{code}");
}

#[test]
fn comments_and_the_test_module_are_not_scanned() {
    let text = "fn a() {}\n// emit( is explained here\n/// log_app( too\nfn b() {}\n#[cfg(test)]\nmod tests {\n    fn c() { emit(1); }\n}\n";
    let code = production(text);
    assert_eq!(
        contains_any(&code, &["emit(", "log_app("]),
        Vec::<&str>::new()
    );
    assert!(code.contains("fn b()"));
    assert!(!code.contains("fn c()"));
    // CRLF text is cut the same way.
    assert!(!production(&text.replace('\n', "\r\n")).contains("fn c()"));
}

#[test]
fn what_a_file_takes_from_a_module_is_seen_under_any_path() {
    let names = |code: &str| module_names(code, "IpHelper");
    let path = "windows_sys::Win32::NetworkManagement::IpHelper";
    assert_eq!(
        names(&format!(
            "use {path}::{{CreateIpForwardEntry2, GetIfEntry2}};\nlet r = {path}::DeleteIpForwardEntry2(&row);"
        )),
        ["CreateIpForwardEntry2", "GetIfEntry2", "DeleteIpForwardEntry2"]
    );
    assert_eq!(names(&format!("use {path}::*;")), ["*"]);
    assert_eq!(names(&format!("use {path};")), ["the module itself"]);
    assert_eq!(names(&format!("use {path} as ip;")), ["the module itself"]);
    // Nested imports, with the module under another path.
    let nested = "use windows_sys::Win32::{NetworkManagement::IpHelper::DeleteIpForwardEntry2};";
    assert_eq!(names(nested), ["DeleteIpForwardEntry2"]);
    let list = "use windows_sys::Win32::NetworkManagement::{IpHelper::{GetIfEntry2, SetIpInterfaceEntry}};";
    assert_eq!(names(list), ["GetIfEntry2", "SetIpInterfaceEntry"]);
    // Another name that merely contains the module's name is not the module.
    assert!(names("let x = MyIpHelperCache::new();").is_empty());
}

#[test]
fn only_control_rs_starts_or_stops_the_hotspot() {
    let mut seen_in_control = 0;
    for (name, text) in files() {
        let code = code_of(&text);
        for member in [START_MEMBER, STOP_MEMBER] {
            let count = code.matches(member).count();
            if name == CONTROL {
                assert_eq!(
                    count, 1,
                    "{CONTROL} must name {member} once, names it {count}"
                );
                seen_in_control += count;
            } else {
                assert_eq!(count, 0, "{name} names {member}: only {CONTROL} may");
            }
        }
    }
    assert_eq!(seen_in_control, 2, "one start and one stop");
    // The rule sees a start in any other file, and an alias or a method call does not hide it.
    let elsewhere = "let op = manager.StartTetheringAsync()?;";
    assert_eq!(code_of(elsewhere).matches(START_MEMBER).count(), 1);
    // A comment may name it, the test module may not be counted.
    let commented = "// StartTetheringAsync is explained here\nfn a() {}\n#[cfg(test)]\nmod tests {\n    fn b() { m.StopTetheringAsync(); }\n}\n";
    assert_eq!(code_of(commented).matches(STOP_MEMBER).count(), 0);
    assert_eq!(code_of(commented).matches(START_MEMBER).count(), 0);
}

#[test]
fn control_uses_only_allow_listed_members() {
    let code = control_code();
    let names = winrt_members(&code);
    assert!(
        !names.is_empty(),
        "no member extracted from control.rs: the allow-list would pass on nothing"
    );
    for sure in [
        START_MEMBER,
        STOP_MEMBER,
        "CreateFromConnectionProfile",
        "TetheringOperationalState",
        "Status",
        "GetResults",
        "Cancel",
        "GetConnectionProfiles",
    ] {
        assert!(
            names.iter().any(|name| name == sure),
            "{sure} not extracted: the parser does not see it"
        );
    }
    assert_eq!(control_refused(&code), Vec::<String>::new());
    assert_eq!(no_text_in(&code), Vec::<&str>::new());
    // No other file names a member of these types or the manager itself.
    for (name, other) in folder("hotspot") {
        if name != CONTROL {
            assert_eq!(winrt_members(&other), Vec::<String>::new(), "{name}");
            assert!(
                !other.contains("NetworkOperatorTetheringManager"),
                "{name} names the tethering manager"
            );
        }
    }
}

#[test]
fn the_rule_refuses_each_dangerous_member() {
    for member in CONTROL_BANNED {
        let after_type = format!("let m = NetworkOperatorTetheringManager::{member}(&p);");
        assert_eq!(
            control_refused(&after_type),
            [member],
            "{member} after a type"
        );
        let as_call = format!("let r = manager.{member}()?;");
        assert_eq!(control_refused(&as_call), [member], "{member} as a call");
        // The same through an alias.
        let aliased = format!(
            "use windows::Networking::NetworkOperators::NetworkOperatorTetheringManager as Mgr;\nlet m = Mgr::{member}(&p);"
        );
        assert_eq!(
            control_refused(&aliased),
            [member],
            "{member} through an alias"
        );
    }
    // A glob import of the namespace is refused, and nothing allowed is.
    assert_eq!(
        control_refused("use windows::Networking::NetworkOperators::*;"),
        ["*"]
    );
    for member in CONTROL_ALLOWED {
        let call = format!("let r = manager.{member}()?;");
        assert!(control_refused(&call).is_empty(), "{member}");
    }
    // A call split over a line break is still a call.
    assert_eq!(
        control_refused("let r = manager\n    .GetTetheringClients ()?;"),
        ["GetTetheringClients"]
    );
    // A longer name that starts with an allowed one is its own name.
    assert_eq!(
        control_refused("manager.StartTetheringAsyncOnBattery()"),
        ["StartTetheringAsyncOnBattery"]
    );
    assert_eq!(
        control_refused("NetworkInformation::GetConnectionProfilesAsync()"),
        ["GetConnectionProfilesAsync"]
    );
    // The text rules: an error message, a string and the blocking get.
    for (sample, what) in [
        ("let t = error.message();", "an error message text"),
        ("let t = x.to_string();", "a string"),
        (
            "let r = operation.get()?;",
            "the blocking get of an operation",
        ),
        (
            "use windows_future::IAsyncOperation;",
            "the future crate: its blocking get has no limit",
        ),
        ("let t = format!(\"{}\", 1);", "a formatted value"),
    ] {
        assert!(no_text_in(sample).contains(&what), "{sample}");
    }
    assert!(no_text_in("let s = op.Status().map(|s| s.0);").is_empty());
}

#[test]
fn the_folder_reaches_nothing_else() {
    for (name, code) in folder("hotspot") {
        let hits = reach_of(&name, &code);
        assert!(hits.is_empty(), "{name} reaches {hits:?}");
        let mut ip_helper = module_names(&code, "IpHelper");
        ip_helper.sort();
        if name == OBSERVER {
            assert_eq!(ip_helper, OBSERVER_IP_HELPER, "{name}");
        } else if name == SHARING {
            assert_eq!(ip_helper, SHARING_IP_HELPER, "{name}");
        } else if name == ADAPTERS {
            assert_eq!(ip_helper, ADAPTERS_IP_HELPER, "{name}");
        } else {
            assert!(
                ip_helper.is_empty(),
                "{name} takes something from IP Helper"
            );
        }
        let mut services = module_names(&code, "Services");
        services.sort();
        if name == SERVICE {
            assert_eq!(services, SERVICE_NAMES, "{name}");
        } else {
            assert!(
                services.is_empty(),
                "{name} takes something from the Service Control Manager module"
            );
        }
    }
    // Each rule sees a bad sample.
    for (needle, what) in FOLDER_NO_REACH.iter().chain(FOLDER_NO_REACH_MORE.iter()) {
        let sample = format!("fn a() {{ crate::x::{needle} }}");
        assert!(no_reach_in(&sample).contains(what), "{needle}");
    }
    assert!(no_reach_in("fn a() { app.emit(\"x\", 1); }").contains(&"an app event"));
    assert!(no_reach_in("let v = state.vpn_status.lock();").is_empty());
    assert!(no_reach_in("state.switch_or_reconnect_pending.load(o)").is_empty());
    assert!(!module_names(
        "use windows_sys::Win32::NetworkManagement::IpHelper::GetIfEntry2;",
        "IpHelper"
    )
    .is_empty());
    assert!(!module_names(
        "use windows::Win32::System::Services::StartServiceW;",
        "Services"
    )
    .is_empty());
    assert_eq!(
        contains_any(
            "FwpmFilterAdd0(); ControlService();",
            &["Fwpm", "ControlService"]
        ),
        ["Fwpm", "ControlService"]
    );
}

#[test]
fn no_raw_text_leaves_the_folder() {
    for (name, code) in folder("hotspot") {
        if !is_all_test(&name) {
            assert_eq!(contains_any(&code, &RAW_TEXT), Vec::<&str>::new(), "{name}");
        }
    }
    assert_eq!(
        contains_any("let t = format!(\"{x:#?}\"); e.message();", &RAW_TEXT),
        ["?}", ".message()"]
    );
}

/// The call that changes the sharing is not documented, so it has one place, and that place asks for
/// nothing else.
#[test]
fn only_sharing_rs_changes_the_sharing() {
    for (name, code) in folder("hotspot") {
        if name == SHARING {
            for (needle, count) in [
                ("HNetCfgStartSharing", 1),
                ("HNetCfgGetPublicIndex", 1),
                ("HNetCfgGetPrivateIndex", 1),
                ("HNetCfg", 3),
                ("LoadLibraryExW(", 1),
                ("GetProcAddress(", 1),
                ("SetIpInterfaceEntry(", 1),
            ] {
                assert_eq!(code.matches(needle).count(), count, "{needle}");
            }
            // Windows looks for the library in its own folder only.
            assert!(code.contains("LOAD_LIBRARY_SEARCH_SYSTEM32,\n        )"));
            // Without a running sharing of this hotspot the call would start one.
            let asked = code.find("if !is_the_hotspots(").expect("the check");
            let made = code.find("start(source, hotspot)").expect("the call");
            assert!(asked < made);
            assert_eq!(contains_any(&code, &SHARING_BANNED), Vec::<&str>::new());
        } else {
            assert_eq!(
                contains_any(&code, &ONLY_SHARING),
                Vec::<&str>::new(),
                "{name}"
            );
        }
        // One place of the folder asks for it, and the engine asks through its ports.
        for needle in ["sharing::point(", "sharing::pass("] {
            let wanted = usize::from(name == "hotspot/live.rs");
            assert_eq!(code.matches(needle).count(), wanted, "{name}: {needle}");
        }
    }
    let bad = "fn a() { unsafe { HNetCfgStopSharing(); SetIpInterfaceEntry(&mut row); } }";
    assert_eq!(
        contains_any(bad, &ONLY_SHARING),
        ["HNetCfg", "SetIpInterfaceEntry"]
    );
    assert_eq!(contains_any(bad, &SHARING_BANNED), ["HNetCfgStopSharing"]);
}

/// The name of a connection and the addresses of the computer are read in one file, and end there.
#[test]
fn names_and_addresses_do_not_leave_the_adapters() {
    let code = folder("hotspot")
        .into_iter()
        .find(|(name, _)| name == ADAPTERS)
        .map(|(_, code)| code)
        .expect("adapters.rs");
    assert_eq!(contains_any(&code, &ADAPTERS_NO_TEXT), Vec::<&str>::new());
    // A print of the raw adapter does not compile, and no other file can name the type.
    assert!(code.contains("#[derive(Clone)]\nstruct RawAdapter {"));
    assert!(!code.contains("for RawAdapter"));
    assert_eq!(
        contains_any("let t = format!(\"{a:?}\");", &ADAPTERS_NO_TEXT),
        ["format!", ":?}"]
    );
}

#[test]
fn the_observer_only_asks_for_a_look() {
    let code = folder("hotspot")
        .into_iter()
        .find(|(name, _)| name == OBSERVER)
        .map(|(_, code)| code)
        .expect("observer.rs");
    assert_eq!(contains_any(&code, &OBSERVER_ONLY_ASKS), Vec::<&str>::new());
    // Each callback makes one call on the shared state.
    let callbacks: Vec<&str> = code.split("unsafe extern \"system\" fn ").skip(1).collect();
    assert_eq!(callbacks.len(), 2);
    for callback in callbacks {
        let body = callback.split("\n    }\n").next().expect("a body");
        assert_eq!(body.matches("shared.").count(), 1, "{body}");
        assert_eq!(body.matches("shared.ask_look();").count(), 1, "{body}");
    }
    for needle in OBSERVER_ONLY_ASKS {
        let sample = ["fn a() { x", needle, "y }"].concat();
        assert!(contains_any(&sample, &OBSERVER_ONLY_ASKS).contains(&needle));
    }
}

#[test]
fn the_event_is_sent_from_one_place() {
    let mut seen = 0;
    for (name, code) in folder("hotspot") {
        let count = code.matches("emit(").count();
        if name == "hotspot/mod.rs" {
            assert_eq!(count, 1, "{name}");
            assert!(code.contains(".emit(SHARING_EVENT,"), "{name}");
            seen += count;
        } else {
            assert_eq!(count, 0, "{name} sends an app event");
        }
    }
    assert_eq!(seen, 1);
    // A second call is refused also where one is allowed.
    let two = "fn a() { app.emit(SHARING_EVENT, 1); app.emit(\"x\", 2); }";
    assert!(reach_of("hotspot/mod.rs", two).contains(&"an app event"));
    assert!(reach_of("hotspot/engine.rs", "app.emit(1)").contains(&"an app event"));
}

/// The test builds of the sharing carried readers that wrote about the network of the computer every few
/// seconds. No release may have them, not even switched off, so an old branch must not bring them back.
#[test]
fn nothing_is_left_of_the_test_builds() {
    let words = [
        "hotspot_diag",
        "hotspot-diag",
        "dns_path",
        "DIAG_MARKER",
        "SharedAccess_NAT",
    ];
    for (name, text) in files() {
        assert_eq!(contains_any(&text, &words), Vec::<&str>::new(), "{name}");
    }
    let manifest = include_str!("../../Cargo.toml");
    assert_eq!(contains_any(manifest, &words), Vec::<&str>::new());
}

#[test]
fn one_log_call_in_the_folder() {
    let mut calls = Vec::new();
    for (name, code) in folder("hotspot") {
        for (at, _) in code.match_indices("log_app(") {
            calls.push((name.clone(), code[..at].to_string()));
        }
    }
    assert_eq!(
        calls.len(),
        1,
        "`log_app(` must occur once in production code, found {}",
        calls.len()
    );
    let (name, head) = &calls[0];
    assert_eq!(name, "hotspot/live.rs");
    let start = head.rfind("fn ").expect("a call sits in a function") + 3;
    let function: String = head[start..]
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    assert_eq!(function, "write_line", "the one call is the line writer");
}

#[test]
fn no_apartment_before_the_first_windows_operation() {
    let live = folder("hotspot")
        .into_iter()
        .find(|(name, _)| name == "hotspot/live.rs")
        .map(|(_, code)| code)
        .expect("live.rs");
    assert_eq!(live.matches("Apartment::join(").count(), 1);
    let new = live
        .split("fn new(app: Option<tauri::AppHandle>,")
        .nth(1)
        .and_then(|tail| tail.split("\n    }").next())
        .expect("the body of LivePorts::new");
    assert!(
        !new.contains("Apartment::join("),
        "a user without a hotspot joins no apartment"
    );
}

#[test]
fn call_and_wait_share_one_limit() {
    let code = control_code();
    assert!(
        code.contains("START_LIMIT"),
        "control.rs does not name START_LIMIT"
    );
    assert!(
        code.contains("STOP_LIMIT"),
        "control.rs does not name STOP_LIMIT"
    );
    assert!(
        !code.contains("from_secs"),
        "control.rs holds a duration of its own: the limits come from the engine"
    );
    // The engine defines each once, and uses them for its own waits.
    let engine = folder("hotspot")
        .into_iter()
        .find(|(name, _)| name == "hotspot/engine.rs")
        .map(|(_, code)| code)
        .expect("engine.rs");
    for limit in ["START_LIMIT", "STOP_LIMIT"] {
        assert_eq!(
            engine.matches(&format!("const {limit}")).count(),
            1,
            "{limit} is defined once"
        );
        assert!(
            engine.matches(limit).count() >= 3,
            "{limit} is used by the waits"
        );
    }
}

/// The engine reads the hotspot in many waits, and an open way past the VPN has to be noticed in each.
#[test]
fn every_reading_of_the_hotspot_is_checked_for_an_open_way() {
    let engine = folder("hotspot")
        .into_iter()
        .find(|(name, _)| name == "hotspot/engine.rs")
        .map(|(_, code)| code)
        .expect("engine.rs");
    assert_eq!(engine.matches("ports.live()").count(), 1);
    let body = engine
        .split("fn live(&mut self) -> Live {")
        .nth(1)
        .and_then(|tail| tail.split("\n    }").next())
        .expect("the one place that reads");
    assert!(body.contains("self.ports.live()") && body.contains("self.note_open(&live)"));
}

/// At an uninstall there is no app, and nothing new may appear on disk: no data folder, no log.
#[test]
fn the_uninstall_step_leaves_nothing_new_on_disk() {
    let code = code_of(include_str!("mod.rs"));
    let body = code
        .split("fn restore_for_uninstall() -> bool {")
        .nth(1)
        .and_then(|tail| tail.split("\n}").next())
        .expect("the body of restore_for_uninstall");
    // `make_home` creates the folder; `home` only looks.
    assert!(body.contains("record::home()"), "{body}");
    assert!(!body.contains("make_home"), "{body}");
    // A line without an open log goes nowhere, and nothing here opens one.
    let sources = folder("hotspot");
    assert!(!sources.is_empty());
    for (name, code) in sources {
        assert!(!code.contains("init_logging"), "{name}");
    }
    // The helper ends the process before anything else of the app has run.
    let main = include_str!("../main.rs");
    let at = |needle: &str| main.find(needle).unwrap_or_else(|| panic!("{needle}"));
    assert!(at("install_helper_exit_code()") < at("init_data_root_early()"));
}

#[test]
fn tests_cannot_reach_the_live_ports() {
    // Nothing in a test module, or in the test kit, can build the live ports or make a Windows
    // call: `LivePorts` and the uninstaller's restore reach the real Windows, and the calls of
    // `control.rs` and `sharing.rs` are named here.
    for (name, text) in files() {
        if !name.starts_with("hotspot/") {
            continue;
        }
        let tests = test_text(&name, &text);
        for needle in [
            "LivePorts",
            "restore_for_uninstall(",
            "control::",
            "Apartment",
            "start_through(",
            "profile_of(",
            "internet_profile(",
            "NetworkInformation",
            "NetworkOperatorTetheringManager",
            "sharing::",
        ] {
            assert!(!tests.contains(needle), "the tests of {name} name {needle}");
        }
        if name == SHARING {
            for needle in [" point(", " pass(", "forward(", ".start)", "start("] {
                assert!(!tests.contains(needle), "its tests name {needle}");
            }
        }
    }
    // The ports are built in two places: for the worker, and for the uninstaller's helper, which
    // has no app and no worker.
    let mod_code = folder("hotspot")
        .into_iter()
        .find(|(name, _)| name == "hotspot/mod.rs")
        .map(|(_, code)| code)
        .expect("mod.rs");
    assert_eq!(mod_code.matches("LivePorts::new(").count(), 2);
    // The rule sees a test that does it.
    let bad =
        "fn a() {}\n#[cfg(test)]\nmod tests {\n    fn t() { let p = LivePorts::new(app); }\n}\n";
    assert!(test_text("live.rs", bad).contains("LivePorts"));
    for whole in ["testkit.rs", "hotspot/engine/tests/days.rs"] {
        assert!(test_text(whole, "fn k() { control::stop(&ids); }").contains("control::"));
    }
}
