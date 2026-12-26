use crate::ssh::user_data_dir;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tauri::Emitter;

const WHITELIST_URLS: &[&str] = &[
    "https://raw.githubusercontent.com/hxehex/russia-mobile-internet-whitelist/main/whitelist.txt",
    "https://raw.githubusercontent.com/RockBlack-VPN/ip-address/main/RU-RU/ozon/ozon_domain",
    "https://raw.githubusercontent.com/RockBlack-VPN/ip-address/main/RU-RU/rutube/rutube_domain",
    "https://raw.githubusercontent.com/RockBlack-VPN/ip-address/main/RU-RU/vk/vk_domain",
    "https://raw.githubusercontent.com/RockBlack-VPN/ip-address/main/RU-RU/wildberries/wildberries_domain",
];

const IPLIST_BASE_URL: &str = "https://iplist.opencck.org";

/// The host of `IPLIST_BASE_URL`. Its name tells an observer what this PC is busy with, so the app
/// asks it by itself only through the VPN (`geodata_scheduler`), and the routing policy sends it
/// there (`routing_policy::keep_inside`).
pub(crate) const IPLIST_HOST: &str = "iplist.opencck.org"; // pii-gate-allow: the public source of the site lists

/// The reserved cache key for the RU whitelist. It is not an iplist group — it is the union of the
/// five `WHITELIST_URLS` — but it is stored under the same cache directory and the same id rules
/// (lowercase + underscore, so `is_valid_group_id` accepts it with no special case). Named here
/// because Plan 23-03 gave it a second call site: the scheduler branches on it to pick the fetcher.
pub(crate) const RU_WHITELIST_GROUP_ID: &str = "ru_whitelist";

/// Largest text list (a whitelist source or an iplist group answer) the app accepts, counted in
/// raw bytes while the body streams in (SEC-03, D-10). It applies ONLY to these small text lists:
/// `geosite.dat` / `geoip.dat` keep their own 256 MB ceiling in `geodata_v2ray`, which is a
/// different, much larger file class.
pub(crate) const MAX_GEODATA_TEXT_BYTES: u64 = 10 * 1024 * 1024;

/// The stable code a fetch command returns when a list source was refused for size. The frontend
/// maps it to a readable sentence; it never carries a URL or a group id.
pub(crate) const GEODATA_LIST_TOO_LARGE: &str = "GEODATA_LIST_TOO_LARGE";

/// The stable code for a group id that fails the whitelist. Returned instead of the id itself: the
/// id is typed by the user and must not travel back through an IPC error.
const INVALID_GROUP_ID: &str = "INVALID_GROUP_ID";

/// The stable code for an iplist group that answered with no usable domains. The previous cache
/// stays; the code names no group.
const GEODATA_GROUP_EMPTY: &str = "GEODATA_GROUP_EMPTY";

/// Why one text-list body could not be used. Carries no text on purpose: the request URL lives in
/// reqwest's own error `Display`, and none of these variants may leak it into a returned string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextListError {
    /// More than `MAX_GEODATA_TEXT_BYTES` arrived, or the server advertised more.
    TooLarge,
    /// The connection failed while the body streamed in.
    Transport,
    /// The bytes were not valid UTF-8 (the cap counts raw bytes, never a lossy decode).
    Parse,
    /// The server answered with a non-success status.
    Http,
}

/// Available iplist.opencck.org groups (English labels — frontend localizes via i18n)
const IPLIST_GROUPS: &[(&str, &str)] = &[
    ("anime", "Anime"),
    ("art", "Art"),
    ("casino", "Casino"),
    ("discord", "Discord"),
    ("education", "Education"),
    ("games", "Games"),
    ("jetbrains", "JetBrains"),
    ("messengers", "Messengers"),
    ("music", "Music"),
    ("news", "News"),
    ("porn", "18+"),
    ("shop", "Shopping"),
    ("socials", "Social Media"),
    ("tools", "Tools"),
    ("torrent", "Torrents"),
    ("video", "Video"),
    ("youtube", "YouTube"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IplistGroup {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ActiveGroups {
    pub ru_whitelist: bool,
    pub iplist_groups: Vec<String>,
}

fn exclusions_json_path() -> std::path::PathBuf {
    user_data_dir().join("exclusions.json")
}

fn active_groups_path() -> std::path::PathBuf {
    user_data_dir().join("active_groups.json")
}

/// Whitelist guard for a manual `iplist_group:<id>` id before it becomes a filesystem cache
/// path or a fetch URL/filename. Per CLAUDE.md security rule, validators use a WHITELIST of
/// allowed characters, NOT a blacklist. An id is accepted only when it is non-empty, ≤64 chars,
/// and every char is ASCII lowercase / ASCII digit / `_` / `-`. This rejects the path-traversal
/// vector (`../etc`, `a/b`, `a\b`), separators, uppercase, over-length, and any prefixed value
/// like `iplist_group:games` (the colon is not in the whitelist) — closing threat T-22-01. The
/// special `ru_whitelist` cache key (see fetch_whitelist_domains) already satisfies this shape
/// (lowercase + underscore), so it passes without a special case. This is the backend belt to the
/// frontend `validateEntry` suspenders (defense-in-depth, Security V5/V12).
fn is_valid_group_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 {
        return false;
    }
    id.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn group_cache_path(group_id: &str) -> std::path::PathBuf {
    let cache_dir = user_data_dir().join("group_cache");
    std::fs::create_dir_all(&cache_dir).ok();
    // Sanitize before joining: a rejected id (e.g. `../etc`, `a/b`) must NEVER build a path that
    // traverses out of the cache dir. Return a fixed sentinel INSIDE the cache dir whose name
    // carries no user bytes — its `.exists()` is always false, so a load reads nothing and a
    // write (only reached after fetch, which errors first on an invalid id) targets a dead file.
    if !is_valid_group_id(group_id) {
        return cache_dir.join("__invalid_group__.nonexistent");
    }
    cache_dir.join(format!("{group_id}.json"))
}

/// Public accessor for group_cache_path (used by routing_rules module)
pub fn group_cache_path_pub(group_id: &str) -> std::path::PathBuf {
    group_cache_path(group_id)
}

/// One text list the app refused for size, as the geodata card shows it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TextListIssue {
    /// A list id from the constants (`RU_WHITELIST_GROUP_ID` or an `IPLIST_GROUPS` id); never a URL.
    pub list: String,
    /// Whether a cache file existed before the refused attempt, i.e. whether a previous list is in
    /// use. False means the list is simply unavailable and routing works without it.
    pub had_previous: bool,
}

/// The event the card listens to; the payload is the full current list of issues.
pub(crate) const LIST_ISSUE_EVENT: &str = "geodata-list-issue";

/// The one activity-log line a refusal writes: a fixed class, with no URL and no group id.
const LIST_TOO_LARGE_LOG_CLASS: &str = "geodata.list_too_large";

/// Current issues by list id. In memory only: after a restart the message reappears when the
/// scheduler re-runs shortly after launch. Behind one mutex so the manual button and the scheduler
/// share it and the last finished result wins.
static TEXT_LIST_ISSUES: Mutex<BTreeMap<String, TextListIssue>> = Mutex::new(BTreeMap::new());

/// The issue map, poison-tolerant: a panic elsewhere must not turn the card's message into a
/// second panic.
fn lock_issues() -> std::sync::MutexGuard<'static, BTreeMap<String, TextListIssue>> {
    TEXT_LIST_ISSUES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Tell the card the full current list. Called with the map locked, so two results finishing at
/// once reach the card in the order they reached the map: the last finished result wins.
fn emit_issues(app: Option<&tauri::AppHandle>, issues: &BTreeMap<String, TextListIssue>) {
    if let Some(app) = app {
        let current: Vec<TextListIssue> = issues.values().cloned().collect();
        let _ = app.emit(LIST_ISSUE_EVENT, current);
    }
}

/// Record a size refusal. Returns true when the issue is new or changed, which is also the only
/// time the activity log is written and the event is emitted: a scheduler that keeps failing every
/// cycle neither logs nor notifies again while the same issue persists (D-11, E-09).
fn record_text_list_issue(list: &str, had_previous: bool, app: Option<&tauri::AppHandle>) -> bool {
    let issue = TextListIssue {
        list: list.to_string(),
        had_previous,
    };
    let mut issues = lock_issues();
    if issues.get(list) == Some(&issue) {
        return false;
    }
    issues.insert(list.to_string(), issue);
    // The class only (T-35-27): no URL and no group id reach the activity log.
    let _ = crate::commands::activity_log::write_activity_log(
        "GEODATA".to_string(),
        LIST_TOO_LARGE_LOG_CLASS.to_string(),
        None,
    );
    emit_issues(app, &issues);
    true
}

/// Drop a list's issue after a fetch that fit the cap. Returns true when there was one.
fn clear_text_list_issue(list: &str, app: Option<&tauri::AppHandle>) -> bool {
    let mut issues = lock_issues();
    if issues.remove(list).is_none() {
        return false;
    }
    emit_issues(app, &issues);
    true
}

/// Apply the outcome of one fetch to the issue map. A size refusal records the issue; a fetch that
/// fit the cap clears it (the message says the file is too large, which is no longer true, even if
/// a later guard still declines to apply the result); any other failure changes nothing, so a
/// network blip cannot hide an unresolved refusal.
fn note_list_result(
    list: &str,
    had_previous: bool,
    result: &Result<Vec<String>, String>,
    app: Option<&tauri::AppHandle>,
) {
    match result {
        Ok(_) => {
            clear_text_list_issue(list, app);
        }
        Err(code) if code == GEODATA_LIST_TOO_LARGE => {
            record_text_list_issue(list, had_previous, app);
        }
        Err(_) => {}
    }
}

/// WR-08: drop the issues of lists the routing setup stopped using. `before` and `after` are the
/// in-use sets (`groups_to_refresh`) around one save. Nothing fetches a dropped list again, so
/// without this its "too large" message would stay until a restart and wrongly say a previous
/// list is in use. Only dropped ids are touched: an issue of a list still in use stays.
pub(crate) fn forget_dropped_list_issues(
    before: &[String],
    after: &[String],
    app: Option<&tauri::AppHandle>,
) {
    let dropped: Vec<&String> = before.iter().filter(|id| !after.contains(id)).collect();
    if dropped.is_empty() {
        return;
    }
    let mut issues = lock_issues();
    let count = issues.len();
    for id in dropped {
        issues.remove(id);
    }
    if issues.len() != count {
        emit_issues(app, &issues);
    }
}

/// The current issues, for the card's first paint (later changes arrive as events).
#[tauri::command]
pub fn get_text_list_issues() -> Vec<TextListIssue> {
    lock_issues().values().cloned().collect()
}

/// Read a text body from a chunk stream, refusing it once more than `cap` bytes have arrived.
///
/// The advertised length is only an early exit: the streamed count decides, so an absent or lying
/// `Content-Length` cannot bypass the cap. The buffer never grows beyond `cap` plus one chunk.
async fn read_text_capped_from<S, B, E>(
    stream: S,
    declared_len: Option<u64>,
    cap: u64,
) -> Result<String, TextListError>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    if declared_len.is_some_and(|len| len > cap) {
        return Err(TextListError::TooLarge);
    }
    futures_util::pin_mut!(stream);
    let mut buf: Vec<u8> = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|_| TextListError::Transport)?;
        let bytes = chunk.as_ref();
        // Checked BEFORE the chunk is appended, so the buffer never holds more than `cap` bytes.
        if (buf.len() as u64).saturating_add(bytes.len() as u64) > cap {
            return Err(TextListError::TooLarge);
        }
        buf.extend_from_slice(bytes);
    }
    String::from_utf8(buf).map_err(|_| TextListError::Parse)
}

/// `read_text_capped_from` over a live HTTP response.
async fn read_text_capped(resp: reqwest::Response, cap: u64) -> Result<String, TextListError> {
    let declared_len = resp.content_length();
    read_text_capped_from(resp.bytes_stream(), declared_len, cap).await
}

/// The text shown to callers for a failed list read; never contains a URL.
fn text_list_error_message(err: TextListError) -> String {
    match err {
        TextListError::TooLarge => GEODATA_LIST_TOO_LARGE.to_string(),
        TextListError::Transport => "Read error".to_string(),
        TextListError::Parse => "Parse error".to_string(),
        TextListError::Http => "HTTP error".to_string(),
    }
}

#[tauri::command]
pub fn load_exclusion_json() -> Result<Vec<String>, String> {
    let path = exclusions_json_path();
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let domains: Vec<String> = serde_json::from_str(&content)
                .map_err(|e| format!("Failed to parse exclusions.json: {e}"))?;
            Ok(domains)
        }
        Err(_) => Ok(Vec::new()),
    }
}

#[tauri::command]
pub fn save_exclusion_json(domains: Vec<String>) -> Result<(), String> {
    let path = exclusions_json_path();
    let json =
        serde_json::to_string_pretty(&domains).map_err(|e| format!("Failed to serialize: {e}"))?;
    crate::commands::manifest::write_bytes_atomic(&path, json.as_bytes())
        .map_err(|e| format!("Failed to write exclusions.json: {e}"))?;
    eprintln!(
        "[exclusions] {} domains backed up to {}",
        domains.len(),
        path.display()
    );
    Ok(())
}

/// Manual entry point: fetch the RU whitelist and commit it to the cache.
///
/// The fetch itself lives in `fetch_whitelist_domains_inner` so the automatic path
/// (`refresh_group_cache_if_stale`) can inspect the result BEFORE anything is written — the same
/// "download returns data, a separate guarded step owns the write" shape Plan 23-01 introduced for
/// the `.dat` files. Previously the write was inline here and its error was swallowed with `.ok()`.
#[tauri::command]
pub async fn fetch_whitelist_domains(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    fetch_and_commit_list(
        RU_WHITELIST_GROUP_ID,
        Some(&app),
        fetch_whitelist_domains_inner(),
    )
    .await
}

/// Fetch, then commit atomically. The commit is reached only when the fetch succeeded, so a
/// refusal (size, empty, network) leaves the previous cache file exactly as it was.
///
/// D-15/D-18: the write is the shared atomic writer (`write_bytes_atomic`, reached through
/// `commit_group_cache`) and its error is propagated. A truncate-then-write cut short leaves a
/// resolve reading half a domain list; a rename cannot.
async fn fetch_and_commit_list<Fut>(
    group_id: &str,
    app: Option<&tauri::AppHandle>,
    fetch: Fut,
) -> Result<Vec<String>, String>
where
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    let had_previous = group_cache_path(group_id).exists();
    let fetched = fetch.await;
    note_list_result(group_id, had_previous, &fetched, app);
    let domains = fetched?;
    commit_group_cache(group_id, &domains)?;
    Ok(domains)
}

/// The fetch half of the RU whitelist: five sources unioned, per-source failure tolerated, empty
/// total rejected. Writes nothing.
async fn fetch_whitelist_domains_inner() -> Result<Vec<String>, String> {
    // CR-02: the SHARED geodata client, not a bare `reqwest::Client::builder()`. The bare builder
    // inherits reqwest's default `Policy::limited(10)` — ten redirects to any host, https → http
    // downgrade included — which reduced the `validate_geodata_url` call below to a first-hop-only
    // check. `geodata_http_client` re-validates every hop against the same allowlist and caps the
    // chain, so a hijacked source cannot redirect a whitelist fetch to attacker-controlled bytes
    // that then land in `group_cache/ru_whitelist.json` and steer what bypasses the tunnel.
    let client = crate::geodata_v2ray::geodata_http_client(15)?;

    union_whitelist_sources(WHITELIST_URLS, |url| {
        let client = client.clone();
        async move {
            // T-23-17: HTTPS + host allowlist, reusing the geodata validator rather than adding a
            // third one. These five URLs are compile-time constants, so this is defence against
            // future drift, not a fix for a live injection. A rejected URL is skipped like any
            // other unreachable source — the shrunken result is then caught by
            // `refresh_is_acceptable` on the auto path.
            if let Err(e) = crate::geodata_v2ray::validate_geodata_url(url) {
                eprintln!("[whitelist]   Refusing {url}: {e}");
                return Err(TextListError::Transport);
            }
            eprintln!("[whitelist] Fetching {url}");
            match client.get(url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    read_text_capped(resp, MAX_GEODATA_TEXT_BYTES).await
                }
                Ok(resp) => {
                    eprintln!("[whitelist]   HTTP {} for {url}", resp.status());
                    Err(TextListError::Http)
                }
                Err(e) => {
                    eprintln!("[whitelist]   Error fetching {url}: {e}");
                    Err(TextListError::Transport)
                }
            }
        }
    })
    .await
}

/// Union the domain lists of `urls`, one body per source, via `fetch`.
///
/// A source that fails for any reason except size is skipped, as it always was: the union is
/// best-effort and the collapse guard on the automatic path catches a badly shrunken result. A
/// source refused for SIZE is different (SEC-03, E-08): dropping it would apply a partial union and
/// silently change what bypasses the tunnel, so the whole union is abandoned and the previous list
/// stays on disk. The result is sorted and de-duplicated.
async fn union_whitelist_sources<F, Fut>(
    urls: &[&'static str],
    fetch: F,
) -> Result<Vec<String>, String>
where
    F: Fn(&'static str) -> Fut,
    Fut: Future<Output = Result<String, TextListError>>,
{
    let mut all = HashSet::new();

    for url in urls {
        let text = match fetch(url).await {
            Ok(text) => text,
            // SEC-03: never fold a size refusal into the skipped-source path.
            Err(TextListError::TooLarge) => return Err(GEODATA_LIST_TOO_LARGE.to_string()),
            Err(_) => continue,
        };
        let count_before = all.len();
        for line in text.lines() {
            let d = line.trim().to_lowercase();
            if !d.is_empty() && !d.starts_with('#') {
                all.insert(d);
            }
        }
        eprintln!(
            "[whitelist]   +{} domains from {url}",
            all.len() - count_before
        );
    }

    if all.is_empty() {
        return Err("Failed to load domains from any source".into());
    }

    let mut domains: Vec<String> = all.into_iter().collect();
    domains.sort();
    eprintln!(
        "[whitelist] Total: {} unique domains from {} sources",
        domains.len(),
        urls.len()
    );
    Ok(domains)
}

#[tauri::command]
pub fn get_iplist_groups() -> Vec<IplistGroup> {
    IPLIST_GROUPS
        .iter()
        .map(|(id, label)| IplistGroup {
            id: id.to_string(),
            label: label.to_string(),
        })
        .collect()
}

/// Manual entry point: fetch one iplist group and commit it to the cache.
///
/// Split like `fetch_whitelist_domains` so the automatic path can apply its guards before any
/// write; see `fetch_whitelist_domains` for the reasoning.
#[tauri::command]
pub async fn fetch_iplist_group_domains(
    app: tauri::AppHandle,
    group_id: String,
) -> Result<Vec<String>, String> {
    fetch_and_commit_list(
        &group_id,
        Some(&app),
        fetch_iplist_group_domains_inner(&group_id),
    )
    .await
}

/// The fetch half of an iplist group: validate, fetch, filter, reject an empty result. Writes
/// nothing.
async fn fetch_iplist_group_domains_inner(group_id: &str) -> Result<Vec<String>, String> {
    // Backend belt (T-22-01): reject an invalid id BEFORE it is interpolated into the request URL
    // or a cache filename. A manual `iplist_group:<id>` entry is user-controlled; without this a
    // value like `../etc` would traverse the cache dir and taint the fetch URL. Whitelist-only.
    if !is_valid_group_id(group_id) {
        return Err(INVALID_GROUP_ID.to_string());
    }

    let url = format!("{IPLIST_BASE_URL}/?format=json&data=domains&group={group_id}");
    // T-23-17: validate the URL AFTER interpolation, so the guard sees exactly what will be
    // requested. The id inside it is already whitelist-guarded above, so this is defence in depth
    // on the host (HTTPS + allowlist), not a fix for a live injection.
    crate::geodata_v2ray::validate_geodata_url(&url)?;
    eprintln!("[iplist] Fetching group '{group_id}' from {url}");

    // CR-02: the shared geodata client (see `fetch_whitelist_domains_inner` for the reasoning). The
    // iplist host is the one geodata source that is NOT GitHub, so a first-hop-only check here was
    // the weakest link: the fetched JSON becomes `group_cache/<id>.json` verbatim.
    let client = crate::geodata_v2ray::geodata_http_client(30)?;

    let resp = client.get(&url).send().await.map_err(iplist_send_error)?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }

    // SEC-03: streamed 10 MB cap. The error text is a fixed class, never reqwest's `Display`,
    // which carries the request URL.
    let text = read_text_capped(resp, MAX_GEODATA_TEXT_BYTES)
        .await
        .map_err(text_list_error_message)?;

    parse_iplist_domains(group_id, &text)
}

/// Reqwest's `Display` for a failed send carries the request URL, and that URL carries the typed
/// group id, so the error is dropped and the fixed transport class is returned.
fn iplist_send_error<E: std::fmt::Display>(_e: E) -> String {
    text_list_error_message(TextListError::Transport)
}

/// The text half of an iplist fetch: parse the portal map, filter, sort, refuse an empty result.
/// Pure, so tests can feed it any answer without a network.
fn parse_iplist_domains(group_id: &str, text: &str) -> Result<Vec<String>, String> {
    // Parse JSON: {"portal": ["domain1", "domain2", ...], ...}
    let portal_map: HashMap<String, Vec<String>> =
        serde_json::from_str(text).map_err(|e| format!("Parse error: {e}"))?;

    // Extract unique base domains, filtering out massive subdomain lists
    let mut domains = HashSet::new();
    for (portal_key, subdomains) in &portal_map {
        // Always include portal key if it looks like a domain
        if portal_key.contains('.') {
            domains.insert(portal_key.to_lowercase());
        }
        for d in subdomains {
            let d_lower = d.trim().to_lowercase();
            if d_lower.is_empty() {
                continue;
            }
            // Skip massive numbered regional subdomains (e.g. atlanta1068.discord.gg)
            // Keep only domains that don't match pattern: word+digits.domain
            if is_numbered_subdomain(&d_lower) {
                continue;
            }
            // Skip googlevideo.com CDN subdomains (rr1---sn-xxx.googlevideo.com)
            if d_lower.contains(".googlevideo.com") && d_lower.starts_with("rr") {
                continue;
            }
            // Skip yandexwebcache.org subdomains
            if d_lower.contains(".yandexwebcache.org") {
                continue;
            }
            domains.insert(d_lower);
        }
    }

    let mut result: Vec<String> = domains.into_iter().collect();
    result.sort();
    eprintln!(
        "[iplist] Group '{}': {} unique domains from {} portals",
        group_id,
        result.len(),
        portal_map.len()
    );

    // D-16, the gap this plan closes: upstream JSON that parses to an empty map (or to portals
    // whose entries are all filtered out) used to be cached as an empty list, which silently
    // deletes a working group from routing. `fetch_whitelist_domains_inner` has always rejected
    // this; the iplist fetcher did not. Nothing beats an empty answer, so refuse it here and let
    // the previous cache stand.
    if result.is_empty() {
        return Err(GEODATA_GROUP_EMPTY.to_string());
    }

    Ok(result)
}

/// The ONE writer for a group cache file (D-15/D-18).
///
/// Routes through `crate::commands::manifest::write_bytes_atomic` (temp → fsync → rename →
/// parent-dir fsync), so `routing_rules::resolve_entries` — which reads these files from disk on
/// every resolve — sees either the whole old file or the whole new one, never a truncated prefix.
/// The id is re-validated here as well: `group_cache_path` would otherwise hand back its sentinel
/// path and we would create a junk file rather than report the problem.
fn commit_group_cache(group_id: &str, domains: &[String]) -> Result<(), String> {
    if !is_valid_group_id(group_id) {
        return Err(INVALID_GROUP_ID.to_string());
    }
    // The on-disk shape stays a bare JSON array of strings. TWO independent deserializers read it
    // (`load_group_cache` here and the `iplist_group` arm in routing_rules), so any envelope would
    // be a two-reader migration; see `cache_is_stale` for why freshness lives in the mtime instead.
    let json = serde_json::to_string_pretty(domains)
        .map_err(|e| format!("Failed to serialize cache: {e}"))?;
    crate::commands::manifest::write_bytes_atomic(&group_cache_path(group_id), json.as_bytes())
        .map_err(|e| format!("Failed to write cache: {e}"))
}

/// Check if a domain is a numbered regional subdomain like "atlanta1068.discord.gg"
fn is_numbered_subdomain(domain: &str) -> bool {
    if let Some(first_part) = domain.split('.').next() {
        // Pattern: letters followed by digits (e.g. atlanta1068, brazil104, russia34)
        let has_letters = first_part.chars().any(|c| c.is_ascii_alphabetic());
        let has_digits = first_part.chars().any(|c| c.is_ascii_digit());
        let has_hyphen = first_part.contains('-');
        // "us-east1234" or "atlanta1234" but not "cdn" or "api"
        if has_letters && has_digits && first_part.len() > 4 {
            // Count trailing digits
            let digit_count = first_part
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .count();
            if digit_count >= 2 && !has_hyphen {
                return true;
            }
            // Patterns like "us-east1234.discord.gg" or "buenos-aires500.discord.gg"
            if has_hyphen && digit_count >= 1 {
                // check if it ends with digits after a word
                let without_digits: String = first_part
                    .chars()
                    .take(first_part.len() - digit_count)
                    .collect();
                if without_digits.ends_with(|c: char| c.is_ascii_alphabetic()) {
                    return true;
                }
            }
        }
    }
    false
}

#[tauri::command]
pub fn load_active_groups() -> Result<ActiveGroups, String> {
    let path = active_groups_path();
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse active_groups.json: {e}")),
        Err(_) => Ok(ActiveGroups::default()),
    }
}

#[tauri::command]
pub fn save_active_groups(app: tauri::AppHandle, groups: ActiveGroups) -> Result<(), String> {
    save_active_groups_with(groups, Some(&app))
}

fn save_active_groups_with(
    groups: ActiveGroups,
    app: Option<&tauri::AppHandle>,
) -> Result<(), String> {
    // The rules stay as they are; only this record changes what is in use.
    let rules = crate::routing_rules::load_routing_rules().unwrap_or_default();
    let before = load_active_groups()
        .map(|g| crate::geodata_scheduler::groups_to_refresh(&g, &rules))
        .unwrap_or_default();
    let path = active_groups_path();
    let json =
        serde_json::to_string_pretty(&groups).map_err(|e| format!("Failed to serialize: {e}"))?;
    crate::commands::manifest::write_bytes_atomic(&path, json.as_bytes())
        .map_err(|e| format!("Failed to write active_groups.json: {e}"))?;
    eprintln!(
        "[groups] Saved: ru_whitelist={}, iplist={:?}",
        groups.ru_whitelist, groups.iplist_groups
    );
    let after = crate::geodata_scheduler::groups_to_refresh(&groups, &rules);
    forget_dropped_list_issues(&before, &after, app);
    Ok(())
}

#[tauri::command]
pub fn load_group_cache(group_id: String) -> Result<Vec<String>, String> {
    let path = group_cache_path(&group_id);
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            serde_json::from_str(&content).map_err(|e| format!("Failed to parse cache: {e}"))
        }
        Err(_) => Ok(Vec::new()),
    }
}

// ─── Automatic refresh (D-14) ───────────────────────
//
// Until Phase 23 a group cache was fetched once, when the group was added, and never again. These
// items are the update path: a clock, two guards and one public entry point. The single consumer
// is `geodata_scheduler::run_cycle`.

/// What one refresh attempt did. `Rejected` is NOT an error: the fetch succeeded but its result was
/// refused by a guard, and the previous cache is still live — the caller logs a count and moves on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupRefreshOutcome {
    Fresh,
    Refreshed { domains: usize },
    Rejected,
}

/// Is a cache due for a refresh? Pure, so the TTL rule is testable without a clock or a filesystem.
///
/// **Why the modification time is the clock, and not a field inside the file.** The cache is a bare
/// JSON array of strings read by TWO independent deserializers — `load_group_cache` here and the
/// `iplist_group` arm of `routing_rules::resolve_entries`. Wrapping it in a
/// `{ domains, fetched_at }` envelope would mean changing both readers plus a
/// backward-compatibility branch for every cache file already on disk: a real migration, for a
/// freshness heuristic. `std::fs::metadata(path)?.modified()?` answers the same question with zero
/// format change and zero migration.
///
/// The mtime can lie in exactly two benign ways, and neither costs anything worse than one cycle:
/// an atomic rename stamps the new file with "now" (correct here — the content IS new), and a
/// backup/restore tool can carry a stale timestamp forward, which triggers one extra refresh. A
/// clock that has jumped backwards makes `duration_since` fail; that reads as "fresh" and costs at
/// most one skipped refresh, which the next cycle takes.
///
/// A missing timestamp means "no cache yet, or an unreadable one" and returns true — refreshing
/// something already fresh is cheap, leaving a hole unfilled forever is not.
pub fn cache_is_stale(now: SystemTime, modified: Option<SystemTime>, ttl: Duration) -> bool {
    match modified {
        None => true,
        Some(modified) => match now.duration_since(modified) {
            Ok(elapsed) => elapsed > ttl,
            Err(_) => false,
        },
    }
}

/// The cache file's modification time, or `None` when there is no file or its metadata is
/// unreadable. The id is validated by `group_cache_path`, whose sentinel never exists.
fn cache_age(group_id: &str) -> Option<SystemTime> {
    std::fs::metadata(group_cache_path(group_id))
        .ok()
        .and_then(|meta| meta.modified().ok())
}

/// May an AUTOMATIC refresh replace a cache of `previous_len` domains with one of `new_len`?
///
/// Emptiness alone is not enough here, and that is the whole reason this guard exists.
/// `fetch_whitelist_domains_inner` deliberately tolerates per-source failure across five URLs: with
/// four of them unreachable it returns a much-shrunk but non-empty list, which the empty check
/// waves through and which would then overwrite a good cache with a fraction of it. Half the
/// previous size is the line — a legitimate upstream slimming stays well above it, a partial
/// outage lands well below.
///
/// Plan 23-01 deliberately declined a collapse heuristic for the `.dat` files, and the asymmetry is
/// justified by the fetchers, not by taste: the `.dat` download is all-or-nothing (a failed fetch
/// is an error, never a smaller file), while the whitelist fetcher is a best-effort union.
///
/// **WR-03 — and that same reasoning is why this is applied to the whitelist ONLY.** See
/// `automatic_refresh_is_acceptable`.
///
/// Automatic path only. A manual click is an explicit user act with a visible result; refusing it
/// because the answer shrank would be a surprise the user cannot act on.
pub fn refresh_is_acceptable(previous_len: usize, new_len: usize) -> bool {
    new_len > 0 && new_len.saturating_mul(2) >= previous_len
}

/// Which guard applies to an automatic refresh of `group_id` (WR-03).
///
/// The collapse guard above was applied uniformly, but its justification is specific to the
/// whitelist's best-effort five-source union. The iplist fetcher is all-or-nothing —
/// `fetch_iplist_group_domains_inner` returns `Err` on an HTTP failure AND on an empty result — so
/// it has exactly the "a failed fetch is an error, never a smaller file" property that made Plan
/// 23-01 decline a collapse heuristic for the `.dat` files. A smaller iplist answer is a real
/// upstream edit, not an outage.
///
/// Applying the half-size rule there had no escape hatch and no way out. A `Rejected` refresh does
/// not touch the cache file, so its mtime does not advance and `cache_is_stale` reports stale again
/// next cycle. A group whose upstream legitimately halves — entirely plausible for the smaller
/// groups, where 10 domains becoming 4 is a normal edit — entered a permanent state of: fetch every
/// 24 h, reject, keep the stale cache, tell the user nothing (D-08). Forever, with a wasted daily
/// fetch, and no exit but removing and re-adding the group by hand.
///
/// The fix is scoping rather than a counter on purpose. Counting consecutive rejections and
/// eventually accepting would be the failure counter D-08 explicitly rules out, and surfacing it
/// would break D-04's silence. Scoping the guard to the fetcher whose shape justifies it needs
/// neither.
///
/// D-16 still holds for both: an empty result is never a valid update.
pub fn automatic_refresh_is_acceptable(
    group_id: &str,
    previous_len: usize,
    new_len: usize,
) -> bool {
    if group_id == RU_WHITELIST_GROUP_ID {
        refresh_is_acceptable(previous_len, new_len)
    } else {
        new_len > 0
    }
}

/// How many domains the current cache holds; 0 when there is none or it will not parse.
fn cached_domain_count(group_id: &str) -> usize {
    load_group_cache(group_id.to_string())
        .map(|domains| domains.len())
        .unwrap_or(0)
}

/// Would an automatic refresh of this group ask its source now? False for an invalid id: the
/// refresh itself refuses that one.
pub(crate) fn group_cache_wants_refresh(group_id: &str, ttl: Duration) -> bool {
    is_valid_group_id(group_id) && cache_is_stale(SystemTime::now(), cache_age(group_id), ttl)
}

/// The ONE public entry point for the automatic path (the scheduler, Plan 23-03 Task 2).
///
/// Deliberately the only new export: `is_valid_group_id` stays module-private, as Phase 22 decided,
/// so no caller can reach a cache path while skipping the checks that surround it. This wrapper
/// validates internally instead — the same shape as the narrow `group_cache_path_pub` above.
///
/// Returns `Fresh` when the cache is younger than `ttl`, `Rejected` when a guard refused the result
/// (previous cache untouched), and `Refreshed` after an atomic commit.
pub async fn refresh_group_cache_if_stale(
    group_id: &str,
    ttl: Duration,
    app: Option<&tauri::AppHandle>,
) -> Result<GroupRefreshOutcome, String> {
    if !is_valid_group_id(group_id) {
        return Err(INVALID_GROUP_ID.to_string());
    }

    // The reserved whitelist id is the union of five sources; everything else is one iplist group.
    if group_id == RU_WHITELIST_GROUP_ID {
        refresh_group_cache_with(group_id, ttl, app, fetch_whitelist_domains_inner).await
    } else {
        refresh_group_cache_with(group_id, ttl, app, || {
            fetch_iplist_group_domains_inner(group_id)
        })
        .await
    }
}

/// The automatic refresh with the fetch injected, so the guards around it are testable without a
/// network. `fetch` runs only when the cache is stale; a failure from it (size included) returns
/// before anything is written, so the previous cache file stays byte-identical.
async fn refresh_group_cache_with<F, Fut>(
    group_id: &str,
    ttl: Duration,
    app: Option<&tauri::AppHandle>,
    fetch: F,
) -> Result<GroupRefreshOutcome, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    if !cache_is_stale(SystemTime::now(), cache_age(group_id), ttl) {
        return Ok(GroupRefreshOutcome::Fresh);
    }

    let previous_len = cached_domain_count(group_id);

    let had_previous = group_cache_path(group_id).exists();
    let fetched = fetch().await;
    note_list_result(group_id, had_previous, &fetched, app);
    let fetched = fetched?;

    // WR-03: the collapse guard applies to the whitelist only — the iplist fetch is all-or-nothing,
    // so a smaller list from it is a real upstream edit, and refusing it stranded the group on a
    // stale cache forever (a rejection does not advance the mtime, so it is re-fetched and
    // re-rejected every cycle, silently).
    if !automatic_refresh_is_acceptable(group_id, previous_len, fetched.len()) {
        eprintln!(
            "[groups] Refresh of '{group_id}' rejected: {} domains vs {previous_len} cached",
            fetched.len()
        );
        return Ok(GroupRefreshOutcome::Rejected);
    }

    commit_group_cache(group_id, &fetched)?;
    Ok(GroupRefreshOutcome::Refreshed {
        domains: fetched.len(),
    })
}

// ─── Tests ──────────────────────────────────────────
//
// The security whitelist sanitizer `is_valid_group_id` (Phase 22, T-22-01). A manual
// `iplist_group:<id>` entry is user-controlled input that reaches `group_cache_path(<id>)` →
// `user_data_dir().join("group_cache").join("<id>.json")`. Without a whitelist a value like
// `../etc` or `a/b` would traverse out of the cache dir (tampering / info-disclosure). The
// mitigation is a `[a-z0-9_-]`-only, ≤64-char, non-empty allowlist that also accepts the 17 known
// iplist group ids + `ru_whitelist`.
//
// The validator is module-PRIVATE and stays that way: Phase 22 decided that exporting it would
// invite call sites that reach a cache path while skipping the checks around it. Phase 23 needed a
// caller outside this module and added the re-validating `refresh_group_cache_if_stale` wrapper
// rather than reversing that decision. (This banner used to describe a Wave-0 RED state in which
// the function did not exist yet; it has existed since Plan 22-03.)
#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the tests that write the sandbox `active_groups.json`.
    static ACTIVE_GROUPS_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn active_groups_round_trip_and_leave_no_temp_file() {
        let _g = ACTIVE_GROUPS_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let groups = ActiveGroups {
            ru_whitelist: true,
            iplist_groups: vec!["games".to_string(), "youtube".to_string()],
        };
        save_active_groups_with(groups.clone(), None).expect("save must succeed");
        let loaded = load_active_groups().expect("load must succeed");
        assert!(loaded.ru_whitelist);
        assert_eq!(loaded.iplist_groups, groups.iplist_groups);
        let leftovers: Vec<_> = std::fs::read_dir(user_data_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("active_groups.json") && n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
    }

    #[test]
    fn is_valid_group_id_accepts_known_ids_and_rejects_traversal() {
        // Accepts every known iplist group id (the 17 in IPLIST_GROUPS)…
        for (id, _label) in IPLIST_GROUPS {
            assert!(
                is_valid_group_id(id),
                "known iplist group id '{id}' must be accepted"
            );
        }
        // …plus the special ru_whitelist cache key (not in IPLIST_GROUPS, see fetch_whitelist_domains).
        assert!(is_valid_group_id("ru_whitelist"));
        // …and shape-valid lowercase ids with digits / hyphen / underscore.
        assert!(is_valid_group_id("a"));
        assert!(is_valid_group_id("group-1_x"));

        // Rejects path traversal and separators (the core threat).
        assert!(
            !is_valid_group_id("../etc"),
            "path traversal must be rejected"
        );
        assert!(!is_valid_group_id("a/b"), "forward slash must be rejected");
        assert!(!is_valid_group_id("a\\b"), "backslash must be rejected");
        // Rejects uppercase (ids are lowercase in IPLIST_GROUPS).
        assert!(!is_valid_group_id("A"), "uppercase must be rejected");
        assert!(!is_valid_group_id("Games"), "mixed case must be rejected");
        // Rejects empty and over-length (>64 chars).
        assert!(!is_valid_group_id(""), "empty must be rejected");
        assert!(
            !is_valid_group_id(&"a".repeat(65)),
            "a 65-char id must be rejected"
        );
        // Rejects any other non-[a-z0-9_-] character.
        assert!(!is_valid_group_id("a.b"), "dot must be rejected");
        assert!(!is_valid_group_id("a b"), "space must be rejected");
        assert!(!is_valid_group_id("a;b"), "semicolon must be rejected");
        assert!(
            !is_valid_group_id("iplist_group:games"),
            "prefixed value must be rejected"
        );
    }

    // ─── Phase 23 (D-14): the automatic refresh rules ───
    //
    // Three pure rules decide whether a group cache is touched at all, and they are the only thing
    // standing between a partial upstream outage and a routing table that lost most of its domains.
    // All three are tested with no clock, no filesystem and no network, which is why they were
    // extracted as pure functions in the first place.

    /// The TTL rule. The missing-timestamp case is the one that matters most: it is what makes a
    /// group added before Phase 23 (or one whose metadata is unreadable) get a first refresh at all
    /// instead of being treated as eternally fresh.
    #[test]
    fn cache_staleness_is_decided_by_the_modification_time() {
        let ttl = Duration::from_secs(24 * 60 * 60);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);

        assert!(
            cache_is_stale(now, None, ttl),
            "no readable timestamp must refresh rather than assume fresh"
        );
        assert!(
            cache_is_stale(now, Some(now - Duration::from_secs(25 * 60 * 60)), ttl),
            "older than the TTL is stale"
        );
        assert!(
            !cache_is_stale(now, Some(now - Duration::from_secs(23 * 60 * 60)), ttl),
            "inside the TTL is fresh"
        );
        assert!(
            !cache_is_stale(now, Some(now), ttl),
            "just written is fresh"
        );
        assert!(
            !cache_is_stale(now, Some(now + Duration::from_secs(60)), ttl),
            "a timestamp in the future (clock skew) costs at most one skipped refresh, not a spin"
        );
    }

    /// The collapse guard for the automatic path. The middle case is the real one: four of the five
    /// whitelist sources unreachable returns a non-empty list that the emptiness check would let
    /// through and that would overwrite a working cache with a fraction of itself.
    #[test]
    fn refresh_is_acceptable_rejects_empty_and_collapsed_results() {
        assert!(
            !refresh_is_acceptable(1000, 0),
            "an empty fetch never replaces a cache"
        );
        assert!(
            !refresh_is_acceptable(0, 0),
            "empty is refused even with no previous cache"
        );
        assert!(
            !refresh_is_acceptable(1000, 499),
            "under half the previous size is a collapse"
        );
        assert!(refresh_is_acceptable(1000, 500), "exactly half is accepted");
        assert!(
            refresh_is_acceptable(1000, 990),
            "a small legitimate slimming is accepted"
        );
        assert!(
            refresh_is_acceptable(1000, 5000),
            "growth is always accepted"
        );
        assert!(
            refresh_is_acceptable(0, 42),
            "a first fetch has nothing to collapse from"
        );
        assert!(
            !refresh_is_acceptable(usize::MAX, 1),
            "no overflow panic on an absurd previous size"
        );
    }

    /// WR-03: the collapse guard is scoped to the fetcher whose shape justifies it.
    ///
    /// A rejection leaves the cache file untouched, so its mtime does not advance and the group is
    /// stale again next cycle — meaning a rejection is not "retry later", it is a permanent silent
    /// stall plus a wasted fetch every 24 hours. The whitelist earns that risk (a best-effort union
    /// of five sources genuinely can return a fraction of itself during an outage). The iplist
    /// fetcher cannot produce a partial result at all — it errors on HTTP failure and on an empty
    /// map — so a smaller list from it is an upstream edit, and 10 domains becoming 4 is a normal
    /// one for the smaller groups.
    #[test]
    fn the_collapse_guard_applies_to_the_whitelist_and_not_to_the_iplist_groups() {
        // The whitelist keeps the half-size rule: a four-of-five-sources outage is refused.
        assert!(
            !automatic_refresh_is_acceptable(RU_WHITELIST_GROUP_ID, 1000, 200),
            "a collapsed whitelist union must still be refused — that is what the guard is for"
        );
        assert!(
            automatic_refresh_is_acceptable(RU_WHITELIST_GROUP_ID, 1000, 900),
            "a legitimate whitelist slimming is still accepted"
        );

        // An iplist group legitimately halving is accepted, not stranded forever.
        assert!(
            automatic_refresh_is_acceptable("games", 10, 4),
            "an all-or-nothing fetcher returning fewer domains is an upstream edit, not an outage"
        );
        assert!(
            automatic_refresh_is_acceptable("youtube", 5000, 1),
            "even a drastic shrink is a real answer when a failed fetch would have been an error"
        );

        // D-16 still holds on BOTH paths: nothing beats an empty answer.
        assert!(
            !automatic_refresh_is_acceptable("games", 10, 0),
            "an empty iplist result is a rejected update (D-16)"
        );
        assert!(
            !automatic_refresh_is_acceptable(RU_WHITELIST_GROUP_ID, 10, 0),
            "an empty whitelist result is a rejected update (D-16)"
        );
        // ...including on a first fetch, where there is nothing to collapse from.
        assert!(!automatic_refresh_is_acceptable("games", 0, 0));
        assert!(automatic_refresh_is_acceptable("games", 0, 42));
    }

    /// T-23-17: every URL this module fetches must survive the shared geodata allowlist. Asserted
    /// against the real constants, so editing `WHITELIST_URLS` or `IPLIST_BASE_URL` to an
    /// off-allowlist host fails here rather than silently skipping the source at runtime.
    ///
    /// CR-02 — the limit of this test, stated so it is not mistaken for coverage again: it checks
    /// the FIRST hop only. It passed while both fetchers used a bare `reqwest::Client::builder()`
    /// that followed ten redirects to any host. The client-level control is asserted separately in
    /// `geodata_v2ray::tests::the_geodata_client_refuses_an_off_policy_redirect_hop`.
    #[test]
    fn every_group_fetch_url_passes_the_geodata_allowlist() {
        use crate::geodata_v2ray::validate_geodata_url;

        // The scheduler asks the routes for this name, the requests go to the address.
        assert_eq!(IPLIST_BASE_URL.strip_prefix("https://"), Some(IPLIST_HOST));
        for url in WHITELIST_URLS {
            assert!(
                validate_geodata_url(url).is_ok(),
                "whitelist source must be on the allowlist: {url}"
            );
        }
        let group_url = format!("{IPLIST_BASE_URL}/?format=json&data=domains&group=games");
        assert!(
            validate_geodata_url(&group_url).is_ok(),
            "the interpolated iplist group URL must be on the allowlist"
        );

        // A non-HTTPS scheme and a suffix look-alike must both be refused — the look-alike is why
        // the validator matches `host == d || host.ends_with(".{d}")` rather than `contains`.
        assert!(validate_geodata_url("http://iplist.opencck.org/?group=games").is_err());
        assert!(validate_geodata_url("https://iplist.opencck.org.evil.com/?group=games").is_err());
        assert!(validate_geodata_url("https://evil-githubusercontent.com/x").is_err());
    }

    // ─── Phase 35 (SEC-03): the 10 MB text-list cap ───
    //
    // Everything below runs on in-memory streams and injected source bodies: no test reaches the
    // network (the dev VM's only internet path is the owner's VPN).

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn chunk_stream(chunks: Vec<Vec<u8>>) -> impl Stream<Item = Result<Vec<u8>, std::io::Error>> {
        futures_util::stream::iter(chunks.into_iter().map(Ok))
    }

    /// The read outcome by length only, so a failing assertion never dumps a 10 MB body.
    async fn capped<S, B, E>(
        stream: S,
        declared_len: Option<u64>,
        cap: u64,
    ) -> Result<usize, TextListError>
    where
        S: Stream<Item = Result<B, E>>,
        B: AsRef<[u8]>,
    {
        read_text_capped_from(stream, declared_len, cap)
            .await
            .map(|text| text.len())
    }

    #[tokio::test]
    async fn a_body_of_exactly_the_cap_is_accepted() {
        let chunks = vec![vec![b'a'; 1024 * 1024]; 10];
        let text = read_text_capped_from(chunk_stream(chunks), None, MAX_GEODATA_TEXT_BYTES)
            .await
            .expect("exactly 10 MB must be accepted");
        assert_eq!(text.len() as u64, MAX_GEODATA_TEXT_BYTES);
    }

    #[tokio::test]
    async fn a_body_one_byte_over_the_cap_is_rejected() {
        let mut chunks = vec![vec![b'a'; 1024 * 1024]; 10];
        chunks.push(vec![b'a']);
        let result = capped(chunk_stream(chunks), None, MAX_GEODATA_TEXT_BYTES).await;
        assert_eq!(result, Err(TextListError::TooLarge));
    }

    #[tokio::test]
    async fn many_small_chunks_crossing_the_cap_stop_the_read_early() {
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = pulled.clone();
        let stream = chunk_stream(vec![vec![b'x'; 10]; 1000]).map(move |item| {
            counter.fetch_add(1, Ordering::SeqCst);
            item
        });
        let result = capped(stream, None, 100).await;
        assert_eq!(result, Err(TextListError::TooLarge));
        // 100 bytes fit in ten chunks; the eleventh crosses the cap and ends the read.
        assert!(
            pulled.load(Ordering::SeqCst) <= 11,
            "the reader pulled {} chunks, buffering past the cap plus one chunk",
            pulled.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn an_advertised_length_over_the_cap_is_rejected_before_reading() {
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = pulled.clone();
        let stream = chunk_stream(vec![b"example.com\n".to_vec()]).map(move |item| {
            counter.fetch_add(1, Ordering::SeqCst);
            item
        });
        let result = capped(stream, Some(20 * 1024 * 1024), MAX_GEODATA_TEXT_BYTES).await;
        assert_eq!(result, Err(TextListError::TooLarge));
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            0,
            "no byte may be read after an early reject"
        );
    }

    #[tokio::test]
    async fn an_absent_or_lying_length_cannot_bypass_the_streamed_count() {
        let chunks = vec![vec![b'a'; 1024 * 1024]; 11];
        let absent = capped(chunk_stream(chunks.clone()), None, MAX_GEODATA_TEXT_BYTES).await;
        assert_eq!(
            absent,
            Err(TextListError::TooLarge),
            "11 MB with no Content-Length"
        );
        let lying = capped(chunk_stream(chunks), Some(10), MAX_GEODATA_TEXT_BYTES).await;
        assert_eq!(
            lying,
            Err(TextListError::TooLarge),
            "11 MB claiming 10 bytes"
        );
    }

    #[tokio::test]
    async fn invalid_utf8_under_the_cap_is_a_parse_failure_not_a_lossy_decode() {
        let result = read_text_capped_from(
            chunk_stream(vec![vec![b'o', b'k', 0xFF, 0xFE, b'\n']]),
            None,
            MAX_GEODATA_TEXT_BYTES,
        )
        .await;
        assert_eq!(result, Err(TextListError::Parse));
    }

    #[tokio::test]
    async fn a_transport_error_mid_body_is_a_transport_failure() {
        let stream = futures_util::stream::iter(vec![
            Ok(b"example.com\n".to_vec()),
            Err(std::io::Error::other("connection reset")),
        ]);
        let result = read_text_capped_from(stream, None, MAX_GEODATA_TEXT_BYTES).await;
        assert_eq!(result, Err(TextListError::Transport));
    }

    const FIVE_URLS: [&str; 5] = ["s://1", "s://2", "s://3", "s://4", "s://5"];

    /// Five fake sources. Each carries one shared domain (in a different case, so the union must
    /// lowercase and de-duplicate) and one entry of its own.
    fn fake_source(
        oversized: Option<&'static str>,
        failing: Option<&'static str>,
    ) -> impl Fn(&'static str) -> std::future::Ready<Result<String, TextListError>> {
        move |url| {
            std::future::ready(if Some(url) == oversized {
                Err(TextListError::TooLarge)
            } else if Some(url) == failing {
                Err(TextListError::Transport)
            } else {
                Ok(format!(
                    "# comment\nShared.Example\nonly-{}.example\n",
                    &url[4..]
                ))
            })
        }
    }

    #[tokio::test]
    async fn the_union_stays_sorted_and_deduplicated() {
        let domains = union_whitelist_sources(&FIVE_URLS, fake_source(None, None))
            .await
            .expect("five good sources union");
        let mut expected = domains.clone();
        expected.sort();
        expected.dedup();
        assert_eq!(domains, expected);
        assert_eq!(domains.iter().filter(|d| *d == "shared.example").count(), 1);
        assert_eq!(domains.len(), 6, "one shared entry plus one per source");
    }

    #[tokio::test]
    async fn one_plain_network_failure_still_unions_the_other_four() {
        let domains = union_whitelist_sources(&FIVE_URLS, fake_source(None, Some("s://2")))
            .await
            .expect("a failed source is skipped as before");
        assert!(domains.contains(&"shared.example".to_string()));
        assert_eq!(
            domains.len(),
            5,
            "shared entry plus four distinct source entries"
        );
    }

    #[tokio::test]
    async fn a_size_rejection_of_one_source_abandons_the_whole_union() {
        let result = union_whitelist_sources(&FIVE_URLS, fake_source(Some("s://3"), None)).await;
        assert_eq!(result, Err(GEODATA_LIST_TOO_LARGE.to_string()));
    }

    #[tokio::test]
    async fn a_size_rejection_keeps_the_previous_cache_byte_identical_on_the_manual_path() {
        let id = "t35-12-manual-whitelist";
        commit_group_cache(
            id,
            &["old-a.example".to_string(), "old-b.example".to_string()],
        )
        .unwrap();
        let before = std::fs::read(group_cache_path(id)).unwrap();

        let result = fetch_and_commit_list(
            id,
            None,
            union_whitelist_sources(&FIVE_URLS, fake_source(Some("s://3"), None)),
        )
        .await;

        assert_eq!(result, Err(GEODATA_LIST_TOO_LARGE.to_string()));
        assert_eq!(std::fs::read(group_cache_path(id)).unwrap(), before);
    }

    #[tokio::test]
    async fn a_size_rejection_keeps_the_previous_cache_byte_identical_on_the_scheduler_path() {
        let id = "t35-12-auto-whitelist";
        commit_group_cache(
            id,
            &["old-a.example".to_string(), "old-b.example".to_string()],
        )
        .unwrap();
        let before = std::fs::read(group_cache_path(id)).unwrap();

        let result = refresh_group_cache_with(id, Duration::ZERO, None, || {
            union_whitelist_sources(&FIVE_URLS, fake_source(Some("s://3"), None))
        })
        .await;

        assert_eq!(result, Err(GEODATA_LIST_TOO_LARGE.to_string()));
        assert_eq!(std::fs::read(group_cache_path(id)).unwrap(), before);
    }

    #[tokio::test]
    async fn a_good_union_still_replaces_the_cache() {
        let id = "t35-12-good-whitelist";
        let fetched = fetch_and_commit_list(
            id,
            None,
            union_whitelist_sources(&FIVE_URLS, fake_source(None, None)),
        )
        .await
        .unwrap();
        let on_disk: Vec<String> =
            serde_json::from_slice(&std::fs::read(group_cache_path(id)).unwrap()).unwrap();
        assert_eq!(on_disk, fetched);
    }

    #[test]
    fn the_text_cap_is_ten_megabytes_and_does_not_touch_the_dat_ceiling() {
        assert_eq!(MAX_GEODATA_TEXT_BYTES, 10 * 1024 * 1024);
        let v2ray = include_str!("geodata_v2ray.rs");
        assert!(
            v2ray.contains("const MAX_GEODATA_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;"),
            "the .dat ceiling must stay 256 MB"
        );
        assert!(
            !v2ray.contains("MAX_GEODATA_TEXT_BYTES"),
            "the 10 MB text cap must not be applied to geosite.dat / geoip.dat (D-10)"
        );
    }

    #[test]
    fn list_read_errors_never_carry_a_url() {
        for err in [
            TextListError::TooLarge,
            TextListError::Transport,
            TextListError::Parse,
            TextListError::Http,
        ] {
            let text = text_list_error_message(err);
            assert!(!text.contains("http") && !text.contains("://"), "{text}");
        }
        assert_eq!(
            text_list_error_message(TextListError::TooLarge),
            "GEODATA_LIST_TOO_LARGE"
        );
    }

    // ─── Phase 35 (D-11, E-08): the issue the card shows ───
    //
    // Each test owns a distinct list id, so the process-wide issue map needs no reset between them.

    /// WR-08 (batch review): the UI keeps groups in routing rules, so a rule the user deletes
    /// drops its list's issue; a list another rule still uses keeps its issue.
    #[test]
    fn dropping_a_rule_group_drops_only_its_list_issue() {
        use crate::geodata_scheduler::groups_to_refresh;
        use crate::routing_rules::{RoutingRules, RuleEntry};
        let rule = |id: &str| RuleEntry {
            id: format!("rule-{id}"),
            entry_type: "iplist_group".to_string(),
            value: format!("iplist_group:{id}"),
            label: None,
        };
        let (gone, kept) = ("wr08-rule-gone", "wr08-rule-kept");
        let active = ActiveGroups::default();
        let before_rules = RoutingRules {
            direct: vec![rule(gone)],
            proxy: vec![rule(kept)],
            ..RoutingRules::default()
        };
        let after_rules = RoutingRules {
            proxy: vec![rule(kept)],
            ..RoutingRules::default()
        };
        record_text_list_issue(gone, true, None);
        record_text_list_issue(kept, true, None);

        forget_dropped_list_issues(
            &groups_to_refresh(&active, &before_rules),
            &groups_to_refresh(&active, &after_rules),
            None,
        );

        assert!(
            issue_for(gone).is_none(),
            "the deleted rule's issue must go"
        );
        assert!(
            issue_for(kept).is_some(),
            "a list still in use keeps its issue"
        );
        clear_text_list_issue(kept, None);
    }

    /// WR-08 (whole-phase review): a group the user removed is no longer in use, so its
    /// "list too large" issue goes with it instead of staying until a restart.
    #[test]
    fn removing_a_group_drops_its_list_issue() {
        let _g = ACTIVE_GROUPS_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let list = "wr08-removed-group";
        save_active_groups_with(
            ActiveGroups {
                ru_whitelist: false,
                iplist_groups: vec![list.to_string()],
            },
            None,
        )
        .expect("save must succeed");
        record_text_list_issue(list, true, None);
        assert!(issue_for(list).is_some());

        save_active_groups_with(ActiveGroups::default(), None).expect("save must succeed");

        assert!(
            issue_for(list).is_none(),
            "the removed group's issue must be dropped"
        );
    }

    fn issue_for(list: &str) -> Option<TextListIssue> {
        get_text_list_issues().into_iter().find(|i| i.list == list)
    }

    fn too_large() -> std::future::Ready<Result<Vec<String>, String>> {
        std::future::ready(Err(GEODATA_LIST_TOO_LARGE.to_string()))
    }

    fn fine() -> std::future::Ready<Result<Vec<String>, String>> {
        std::future::ready(Ok(vec!["fresh.example".to_string()]))
    }

    #[test]
    fn a_recorded_issue_is_reported_once_and_cleared_on_success() {
        let list = "t35-12-record-clear";
        assert!(
            record_text_list_issue(list, true, None),
            "a new issue is a change"
        );
        assert_eq!(
            issue_for(list),
            Some(TextListIssue {
                list: list.to_string(),
                had_previous: true
            })
        );
        assert!(
            !record_text_list_issue(list, true, None),
            "the same issue again is not a change, so it neither logs nor emits again"
        );
        assert!(
            clear_text_list_issue(list, None),
            "clearing an existing issue is a change"
        );
        assert_eq!(issue_for(list), None);
        assert!(
            !clear_text_list_issue(list, None),
            "clearing nothing is not a change"
        );
        assert!(
            record_text_list_issue(list, true, None),
            "a new refusal after a clear logs again"
        );
        clear_text_list_issue(list, None);
    }

    #[tokio::test]
    async fn a_refusal_with_a_cache_on_disk_records_had_previous() {
        let id = "t35-12-issue-had-previous";
        commit_group_cache(id, &["old.example".to_string()]).unwrap();
        let result = fetch_and_commit_list(id, None, too_large()).await;
        assert_eq!(result, Err(GEODATA_LIST_TOO_LARGE.to_string()));
        assert_eq!(
            issue_for(id),
            Some(TextListIssue {
                list: id.to_string(),
                had_previous: true
            })
        );
        clear_text_list_issue(id, None);
    }

    #[tokio::test]
    async fn a_first_fetch_refusal_records_that_no_previous_list_exists() {
        let id = "t35-12-issue-no-previous";
        let _ = std::fs::remove_file(group_cache_path(id));
        let result = fetch_and_commit_list(id, None, too_large()).await;
        assert_eq!(result, Err(GEODATA_LIST_TOO_LARGE.to_string()));
        assert_eq!(
            issue_for(id),
            Some(TextListIssue {
                list: id.to_string(),
                had_previous: false
            })
        );
        assert!(
            !group_cache_path(id).exists(),
            "a refusal must not create a list"
        );
        clear_text_list_issue(id, None);
    }

    #[tokio::test]
    async fn the_next_successful_manual_update_clears_the_issue() {
        let id = "t35-12-issue-manual-clear";
        let _ = fetch_and_commit_list(id, None, too_large()).await;
        assert!(issue_for(id).is_some());
        fetch_and_commit_list(id, None, fine()).await.unwrap();
        assert_eq!(issue_for(id), None);
    }

    #[tokio::test]
    async fn the_scheduler_path_records_and_clears_through_the_same_map() {
        let id = "t35-12-issue-auto";
        commit_group_cache(id, &["old.example".to_string()]).unwrap();
        let refused = refresh_group_cache_with(id, Duration::ZERO, None, too_large).await;
        assert_eq!(refused, Err(GEODATA_LIST_TOO_LARGE.to_string()));
        assert!(issue_for(id).is_some());
        let ok = refresh_group_cache_with(id, Duration::ZERO, None, fine).await;
        assert_eq!(ok, Ok(GroupRefreshOutcome::Refreshed { domains: 1 }));
        assert_eq!(issue_for(id), None);
    }

    #[tokio::test]
    async fn a_plain_network_failure_leaves_an_existing_issue_alone() {
        let id = "t35-12-issue-network";
        let _ = fetch_and_commit_list(id, None, too_large()).await;
        let failed = fetch_and_commit_list(
            id,
            None,
            std::future::ready(Err("Request failed".to_string())),
        )
        .await;
        assert!(failed.is_err());
        assert!(
            issue_for(id).is_some(),
            "only a fetch that fit the cap clears the message"
        );
        clear_text_list_issue(id, None);
    }

    #[test]
    fn the_log_entry_is_a_fixed_class_without_a_url_or_group_id() {
        assert_eq!(LIST_TOO_LARGE_LOG_CLASS, "geodata.list_too_large");
        assert!(!LIST_TOO_LARGE_LOG_CLASS.contains("://"));
        for (id, _) in IPLIST_GROUPS {
            assert!(!LIST_TOO_LARGE_LOG_CLASS.contains(id), "{id}");
        }
        assert!(!LIST_TOO_LARGE_LOG_CLASS.contains(RU_WHITELIST_GROUP_ID));
    }

    // ─── Phase 35 (SEC-03, WR-06): no URL and no typed group id in a returned error ───

    #[tokio::test]
    async fn an_invalid_group_id_returns_the_fixed_code_from_every_entry_point() {
        let fetched = fetch_iplist_group_domains_inner("../x").await;
        assert_eq!(fetched, Err("INVALID_GROUP_ID".to_string()));
        assert_eq!(
            commit_group_cache("../x", &[]),
            Err("INVALID_GROUP_ID".to_string())
        );
        let refreshed = refresh_group_cache_if_stale("../x", Duration::ZERO, None).await;
        assert_eq!(refreshed, Err("INVALID_GROUP_ID".to_string()));
        for err in [fetched.unwrap_err(), refreshed.unwrap_err()] {
            assert!(!err.contains("../x"), "{err}");
        }
    }

    #[test]
    fn a_cache_write_failure_names_no_group_id() {
        let id = "t35-28-write";
        // A directory where the cache file belongs makes the atomic rename fail.
        let path = group_cache_path(id);
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&path).unwrap();

        let err = commit_group_cache(id, &["a.example".to_string()])
            .expect_err("a directory in place of the file must fail the write");

        let _ = std::fs::remove_dir_all(&path);
        assert!(err.starts_with("Failed to write cache"), "{err}");
        assert!(!err.contains(id), "{err}");
    }

    #[test]
    fn a_cache_parse_failure_names_no_group_id() {
        let id = "t35-28-parse";
        let path = group_cache_path(id);
        std::fs::write(&path, "not json").unwrap();

        let err = load_group_cache(id.to_string()).expect_err("a broken cache must not parse");

        let _ = std::fs::remove_file(&path);
        assert!(err.starts_with("Failed to parse cache"), "{err}");
        assert!(!err.contains(id), "{err}");
    }

    #[test]
    fn production_geodata_errors_never_echo_the_group_id_or_reqwest_text() {
        let source = include_str!("geodata.rs");
        let production = &source[..source
            .find("#[cfg(test)]")
            .expect("the test module marker exists")];
        let offenders: Vec<(usize, &str)> = production
            .lines()
            .enumerate()
            .filter(|(_, line)| {
                (line.contains("Err(format!(") && line.contains("{group_id}"))
                    || line.contains("for {group_id}")
                    || line.contains("Request failed: {e}")
            })
            .map(|(i, line)| (i + 1, line.trim()))
            .collect();
        assert!(
            offenders.is_empty(),
            "a production error text echoes the group id or reqwest's Display: {offenders:?}"
        );
    }

    #[test]
    fn an_iplist_answer_without_domains_returns_the_fixed_empty_code() {
        let id = "t35-28-empty";
        assert_eq!(
            parse_iplist_domains(id, "{}"),
            Err("GEODATA_GROUP_EMPTY".to_string())
        );
        // A numbered regional subdomain is filtered out, so nothing is left.
        assert_eq!(
            parse_iplist_domains(id, r#"{"portal":["atlanta1068.discord.gg"]}"#),
            Err("GEODATA_GROUP_EMPTY".to_string())
        );
        assert_eq!(
            parse_iplist_domains(id, r#"{"portal":["Real.Example"]}"#),
            Ok(vec!["real.example".to_string()])
        );
    }

    #[tokio::test]
    async fn an_empty_iplist_answer_keeps_the_previous_cache_byte_identical() {
        let id = "t35-28-empty";
        commit_group_cache(id, &["old-a.example".to_string()]).unwrap();
        let before = std::fs::read(group_cache_path(id)).unwrap();

        let result =
            fetch_and_commit_list(id, None, std::future::ready(parse_iplist_domains(id, "{}")))
                .await;

        assert_eq!(result, Err("GEODATA_GROUP_EMPTY".to_string()));
        assert_eq!(std::fs::read(group_cache_path(id)).unwrap(), before);
        let _ = std::fs::remove_file(group_cache_path(id));
    }

    #[test]
    fn an_iplist_send_failure_is_the_fixed_transport_class() {
        let reqwest_text = "error sending request for url             (https://iplist.opencck.org/?format=json&data=domains&group=secret-grp)";
        let message = iplist_send_error(reqwest_text);
        assert_eq!(message, text_list_error_message(TextListError::Transport));
        assert!(!message.contains("secret-grp"), "{message}");
        assert!(!message.contains("https://"), "{message}");
    }
}
