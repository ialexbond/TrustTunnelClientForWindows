//! Phase 42: the commands of the relay card, the saved SSH access of a relay, and a connection
//! that goes through one.
//!
//! The access lies in `ssh_credentials.json` beside the panel's own records, under `relays`, by
//! the host of the main server. It is no record on purpose: the panel opens records, and a relay
//! must never become the server it opens (D-11). The password lies in the protected store, like
//! every other one, and never comes back to the window. Nothing here is logged (D-29).

use super::ssh_commands::{
    forget_unused_keys, normalize_host, read_store_at, ssh_creds_path, stored_keys, write_store_at,
};
use crate::secret_store::{self, Lookup, SecretKind};
use crate::ssh::login_key;
use crate::ssh::server::server_relay::normalize_relay_domain;
use crate::ssh::server::server_relay_flow::{self as flow, RelaySetupInput, RelayStatus};
use crate::ssh::{SshParams, SshPool};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::Ordering;
use trusttunnel_settings::trusttunnel_deeplink::{self, DeepLinkConfig, Protocol};

// ── Saved access ────────────────────────────────────────────────────────────────────────

pub(super) const RELAYS: &str = "relays";

/// The SSH access of the relay's server. No `Debug`: it holds a password or a key.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayAccess {
    host: String,
    port: u16,
    user: String,
    #[serde(default)]
    password: String,
    /// A key file, or the marker of a pasted key in the protected store.
    #[serde(default)]
    key_path: Option<String>,
    /// A key that was just pasted. It is stored with the access once the relay works.
    #[serde(default)]
    key_data: Option<String>,
}

impl RelayAccess {
    fn key_file(&self) -> Option<String> {
        self.key_path.clone().filter(|path| !path.is_empty())
    }

    fn pasted_key(&self) -> Option<&str> {
        self.key_data
            .as_deref()
            .filter(|text| !text.trim().is_empty())
    }

    fn params(&self) -> SshParams {
        let key_path = self.key_file();
        let key_data = self.pasted_key().map(str::to_string);
        SshParams {
            host: self.host.trim().to_string(),
            port: self.port,
            ssh_user: self.user.trim().to_string(),
            ssh_password: self.password.clone(),
            auth_method: Some(
                if key_path.is_some() || key_data.is_some() {
                    "key"
                } else {
                    "password"
                }
                .into(),
            ),
            key_path,
            key_data,
        }
    }

    fn password_key(&self, main: &str) -> String {
        password_key(main, self.host.trim(), self.port, self.user.trim())
    }
}

/// What the window may know about a saved access: everything but the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelaySavedAccess {
    host: String,
    port: u16,
    user: String,
    key_path: Option<String>,
}

/// The main server and the relay's own login are both in the key, so a password can never be
/// sent to another relay than the one it was typed for.
fn password_key(main: &str, host: &str, port: u16, user: &str) -> String {
    format!("relay|m={main}|h={host}|p={port}|u={user}")
}

fn saved_view(entry: &Value) -> Option<RelaySavedAccess> {
    let text = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_string);
    Some(RelaySavedAccess {
        host: text("host")?,
        port: u16::try_from(entry.get("port")?.as_u64()?).ok()?,
        user: text("user")?,
        key_path: text("keyPath").filter(|path| !path.is_empty()),
    })
}

fn entry_password_key(main: &str, entry: &Value) -> Option<String> {
    saved_view(entry).map(|saved| password_key(main, &saved.host, saved.port, &saved.user))
}

fn saved_entry<'a>(store: &'a Map<String, Value>, main: &str) -> Option<&'a Value> {
    store.get(RELAYS)?.as_object()?.get(main)
}

fn forget_password(key: &str) {
    let _ = secret_store::delete(SecretKind::SshPassword, key);
}

fn save_access_at(
    path: &Path,
    main_host: &str,
    domain: &str,
    access: &RelayAccess,
) -> Result<(), String> {
    const FAILED: &str = "RELAY_ACCESS_NOT_SAVED";
    let main = normalize_host(main_host);
    let mut store = read_store_at(path);
    let keys_before = stored_keys(&store);
    let key = access.password_key(&main);
    let old_key = saved_entry(&store, &main).and_then(|entry| entry_password_key(&main, entry));
    let pasted = match access.pasted_key() {
        Some(text) => Some(login_key::store(text).map_err(|_| FAILED)?),
        None => None,
    };
    let key_path = pasted.clone().or_else(|| access.key_file());
    if key_path.is_none() {
        secret_store::put_verified(SecretKind::SshPassword, &key, &access.password)
            .map_err(|_| FAILED)?;
    }
    let entry = serde_json::json!({
        "domain": domain,
        "host": access.host.trim(),
        "port": access.port,
        "user": access.user.trim(),
        "keyPath": key_path.clone().unwrap_or_default(),
    });
    let relays = store
        .entry(RELAYS)
        .or_insert_with(|| Value::Object(Map::new()));
    if !relays.is_object() {
        *relays = Value::Object(Map::new());
    }
    if let Some(relays) = relays.as_object_mut() {
        relays.insert(main, entry);
    }
    if write_store_at(path, &store).is_err() {
        if let Some(marker) = &pasted {
            login_key::forget(marker);
        }
        return Err(FAILED.into());
    }
    if let Some(old) = old_key.filter(|old| *old != key || key_path.is_some()) {
        forget_password(&old);
    }
    forget_unused_keys(&keys_before, &store);
    Ok(())
}

fn load_access_at(path: &Path, main_host: &str) -> Option<RelayAccess> {
    let main = normalize_host(main_host);
    let store = read_store_at(path);
    let saved = saved_view(saved_entry(&store, &main)?)?;
    let password = if saved.key_path.is_some() {
        String::new()
    } else {
        let key = password_key(&main, &saved.host, saved.port, &saved.user);
        match secret_store::get(SecretKind::SshPassword, &key) {
            Lookup::Found(password) => password,
            Lookup::Missing | Lookup::Unavailable => return None,
        }
    };
    Some(RelayAccess {
        host: saved.host,
        port: saved.port,
        user: saved.user,
        password,
        key_path: saved.key_path,
        key_data: None,
    })
}

fn forget_access_at(path: &Path, main_host: &str) {
    let main = normalize_host(main_host);
    let mut store = read_store_at(path);
    let keys_before = stored_keys(&store);
    if forget_entry(&mut store, &main) {
        let _ = write_store_at(path, &store);
        forget_unused_keys(&keys_before, &store);
    }
}

fn forget_entry(store: &mut Map<String, Value>, main: &str) -> bool {
    let Some(relays) = store.get_mut(RELAYS).and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(entry) = relays.remove(main) else {
        return false;
    };
    if relays.is_empty() {
        store.remove(RELAYS);
    }
    if let Some(key) = entry_password_key(main, &entry) {
        forget_password(&key);
    }
    true
}

/// Forget the relays of main servers the store no longer holds a record of: who signs out of a
/// server wants its passwords gone, and nothing on the screen would name the relay's afterwards.
pub(super) fn forget_orphans(store: &mut Map<String, Value>) {
    let hosts: Vec<String> = store
        .get("records")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values)
        .filter_map(|record| record.get("host").and_then(Value::as_str))
        .map(normalize_host)
        .collect();
    let orphans: Vec<String> = store
        .get(RELAYS)
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .filter(|main| !hosts.contains(main))
        .cloned()
        .collect();
    for main in orphans {
        forget_entry(store, &main);
    }
}

/// The domain of the relay of `main_host` when a connection with these hosts goes through it. A
/// restart of the main server cuts such a connection too, although it names another server.
pub(super) fn relay_in_use(
    store_path: &Path,
    main_host: &str,
    profile_hosts: &[String],
) -> Option<String> {
    let store = read_store_at(store_path);
    let domain = saved_entry(&store, &normalize_host(main_host))?
        .get("domain")?
        .as_str()?
        .to_string();
    profile_hosts
        .contains(&normalize_host(&domain))
        .then_some(domain)
}

/// Whether a connection with these hosts goes through a relay this app has set up.
pub(crate) fn is_a_relay(profile_hosts: &[String]) -> bool {
    is_a_relay_at(&ssh_creds_path(), profile_hosts)
}

fn is_a_relay_at(store_path: &Path, profile_hosts: &[String]) -> bool {
    read_store_at(store_path)
        .get(RELAYS)
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values)
        .filter_map(|entry| entry.get("domain")?.as_str())
        .any(|domain| profile_hosts.contains(&normalize_host(domain)))
}

fn typed_or_saved(main_host: &str, typed: Option<RelayAccess>) -> Result<RelayAccess, String> {
    typed
        .or_else(|| load_access_at(&ssh_creds_path(), main_host))
        .ok_or_else(|| "RELAY_ACCESS_MISSING".to_string())
}

// ── A connection through the relay ──────────────────────────────────────────────────────

/// Where a connection enters the relay.
struct RelayRoute {
    domain: String,
    address: String,
}

impl RelayRoute {
    fn new(domain: &str, address: &str, port: u16) -> Result<Self, String> {
        let domain = normalize_relay_domain(domain)?;
        let address: Ipv4Addr = address.parse().map_err(|_| "RELAY_LINK_FAILED")?;
        if port == 0 {
            return Err("RELAY_LINK_FAILED".into());
        }
        Ok(Self {
            domain,
            address: format!("{address}:{port}"),
        })
    }

    /// The same user on the same server by way of the relay: its name and address, TCP only, and
    /// its own public certificate instead of one pinned for the main server.
    fn redirect(&self, direct: DeepLinkConfig, name: Option<String>) -> DeepLinkConfig {
        DeepLinkConfig {
            hostname: Some(self.domain.clone()),
            addresses: vec![self.address.clone()],
            upstream_protocol: Protocol::Http2,
            custom_sni: None,
            certificate: None,
            skip_verification: false,
            subscription_url: None,
            name,
            ..direct
        }
    }

    fn redirect_file(&self, text: &str) -> Result<String, String> {
        const FAILED: &str = "RELAY_FILE_FAILED";
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|_| FAILED)?;
        let endpoint = doc
            .get_mut("endpoint")
            .and_then(toml_edit::Item::as_table_mut)
            .ok_or(FAILED)?;
        endpoint["hostname"] = toml_edit::value(self.domain.as_str());
        endpoint["addresses"] =
            toml_edit::value(toml_edit::Array::from_iter([self.address.as_str()]));
        endpoint["upstream_protocol"] = toml_edit::value("http2");
        endpoint["skip_verification"] = toml_edit::value(false);
        for key in ["custom_sni", "certificate", "name"] {
            endpoint.remove(key);
        }
        Ok(doc.to_string())
    }
}

fn read_direct_link(link: &str) -> Result<DeepLinkConfig, String> {
    let link = trusttunnel_deeplink::decode(link.trim()).map_err(|_| "RELAY_LINK_FAILED")?;
    if link.subscription_url.is_some() {
        return Err("RELAY_LINK_FAILED".into());
    }
    Ok(link)
}

/// What this PC has to do with one server: the connections that go to it directly, and whether
/// this user's connection through the relay is there already.
#[derive(Debug, Default, PartialEq, Eq)]
struct OnThisPc {
    direct_ids: Vec<String>,
    through_relay: bool,
}

/// `profiles` are the id and the text of every connection of this PC.
fn look_at_profiles<'a>(
    profiles: impl Iterator<Item = (&'a str, &'a str)>,
    direct: &DeepLinkConfig,
    entry: &RelayRoute,
) -> OnThisPc {
    let mut found = OnThisPc::default();
    let main_name = direct.hostname.as_deref().unwrap_or_default();
    for (id, text) in profiles {
        let Ok(profile) = toml::from_str::<toml::Value>(text) else {
            continue;
        };
        let field = |key: &str| {
            profile
                .get("endpoint")
                .and_then(|endpoint| endpoint.get(key))
                .cloned()
        };
        let name = field("hostname").and_then(|v| v.as_str().map(str::to_string));
        let Some(name) = name else { continue };
        if !main_name.is_empty() && name.eq_ignore_ascii_case(main_name) {
            found.direct_ids.push(id.to_string());
        }
        let same_user =
            field("username").and_then(|v| v.as_str().map(str::to_string)) == direct.username;
        let same_address = field("addresses")
            .and_then(|v| v.as_array().cloned())
            .is_some_and(|all| all.iter().any(|a| a.as_str() == Some(&entry.address)));
        if same_user && same_address && name.eq_ignore_ascii_case(&entry.domain) {
            found.through_relay = true;
        }
    }
    found
}

/// The answer to «Добавить подключение».
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayConnection {
    /// `false` when this PC already has this connection.
    added: bool,
    /// The connections that go to the same server without the relay.
    direct_ids: Vec<String>,
}

// ── Commands ────────────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn main_params(
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
) -> SshParams {
    SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    }
}

/// Pooled and read-only. With `look` the way through the relay is tried, which takes some seconds.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn relay_get_status(
    app: tauri::AppHandle,
    pool: tauri::State<'_, SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
    look: bool,
) -> Result<RelayStatus, String> {
    let params = main_params(host, port, user, password, key_path, key_data, auth_method);
    let handle = pool.acquire(&params, Some(app)).await?;
    flow::relay_get_status(&handle, look).await
}

/// Set the relay up or repair it. Without `relay` the saved access is used.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn relay_enable(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
    relay: Option<RelayAccess>,
    domain: String,
    relay_port: u16,
) -> Result<RelayStatus, String> {
    let main = main_params(host, port, user, password, key_path, key_data, auth_method);
    let main_host = main.host.clone();
    let access = typed_or_saved(&main_host, relay)?;
    let input = RelaySetupInput {
        relay: access.params(),
        domain,
        port: relay_port,
    };
    let cancel = state.relay_cancel.clone();
    let status = flow::relay_enable(&app, main, input, cancel).await?;
    // The relay works whether or not its access could be kept; without it the window asks again.
    if let Some(domain) = &status.domain {
        let _ = save_access_at(&ssh_creds_path(), &main_host, domain, &access);
    }
    Ok(status)
}

/// Remove the relay. With `main_only` its own server is left alone, because it is gone.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn relay_disable(
    app: tauri::AppHandle,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
    relay: Option<RelayAccess>,
    main_only: bool,
) -> Result<RelayStatus, String> {
    let main = main_params(host, port, user, password, key_path, key_data, auth_method);
    let main_host = main.host.clone();
    let relay = if main_only {
        None
    } else {
        Some(typed_or_saved(&main_host, relay)?.params())
    };
    let status = flow::relay_disable(&app, main, relay).await?;
    forget_access_at(&ssh_creds_path(), &main_host);
    Ok(status)
}

/// Ask a running setup to stop before its next step.
#[tauri::command]
pub fn relay_cancel(state: tauri::State<'_, crate::AppState>) {
    state.relay_cancel.store(true, Ordering::SeqCst);
}

/// The saved access without its password. `None` when there is none or its password is gone.
#[tauri::command]
pub fn relay_saved_access(host: String) -> Option<RelaySavedAccess> {
    let access = load_access_at(&ssh_creds_path(), &host)?;
    Some(RelaySavedAccess {
        key_path: access.key_file(),
        host: access.host,
        port: access.port,
        user: access.user,
    })
}

/// The link of the same user through the relay.
#[tauri::command]
pub fn relay_link(
    link: String,
    domain: String,
    address: String,
    port: u16,
) -> Result<String, String> {
    let entry = RelayRoute::new(&domain, &address, port)?;
    let through = entry.redirect(read_direct_link(&link)?, None);
    crate::ssh::server::tlv_encoder::encode_link(&through).map_err(|_| "RELAY_LINK_FAILED".into())
}

/// Turn a file that was exported into the staging folder into one that goes through the relay.
#[tauri::command]
pub fn relay_config_file(
    path: String,
    domain: String,
    address: String,
    port: u16,
) -> Result<(), String> {
    let entry = RelayRoute::new(&domain, &address, port)?;
    let staged = super::paths::validate_temp_staged_path(&path).map_err(|_| "RELAY_FILE_FAILED")?;
    let text = std::fs::read_to_string(&staged).map_err(|_| "RELAY_FILE_FAILED")?;
    let through = entry.redirect_file(&text)?;
    super::manifest::write_bytes_atomic(&staged, through.as_bytes())
        .map_err(|_| "RELAY_FILE_FAILED".into())
}

/// Add the connection of `link` through the relay to this PC.
#[tauri::command]
pub async fn relay_add_connection(
    link: String,
    domain: String,
    address: String,
    port: u16,
    name: String,
) -> Result<RelayConnection, String> {
    let entry = RelayRoute::new(&domain, &address, port)?;
    let direct = read_direct_link(&link)?;
    let profiles: Vec<(String, String)> = super::manifest::list_configs()
        .map_err(|_| "RELAY_LINK_FAILED")?
        .into_iter()
        .filter_map(|config| {
            let text = crate::profile_store::read_text(Path::new(&config.path)).ok()?;
            Some((config.id, text))
        })
        .collect();
    let here = look_at_profiles(
        profiles
            .iter()
            .map(|(id, text)| (id.as_str(), text.as_str())),
        &direct,
        &entry,
    );
    if !here.through_relay {
        let through = entry.redirect(direct, Some(name).filter(|name| !name.trim().is_empty()));
        let endpoint = super::deeplink::endpoint_toml_from_config(through)?;
        let content = crate::ssh::build_client_config(&endpoint, "Added from the server panel");
        super::deeplink::import_profile_text(&content, "relay", None)?;
    }
    Ok(RelayConnection {
        added: !here.through_relay,
        direct_ids: here.direct_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_store(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tt_relay_{tag}_{}.json", uuid::Uuid::new_v4()))
    }

    fn unique_host() -> String {
        format!("tt-test-{}.example", uuid::Uuid::new_v4().simple())
    }

    fn access(host: &str, password: &str) -> RelayAccess {
        RelayAccess {
            host: host.into(),
            port: 2222,
            user: "root".into(),
            password: password.into(),
            key_path: None,
            key_data: None,
        }
    }

    fn stored(main: &str, access: &RelayAccess) -> Lookup {
        secret_store::get(SecretKind::SshPassword, &access.password_key(main))
    }

    #[test]
    fn a_saved_access_comes_back_and_its_password_is_not_in_the_file() {
        let path = temp_store("roundtrip");
        let main = unique_host();
        let relay = access("203.0.113.20", "relay-pw-1");
        save_access_at(&path, &main.to_uppercase(), "relay.example.net", &relay).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("relay-pw-1"));
        let back = load_access_at(&path, &main).unwrap();
        assert_eq!(back.host, "203.0.113.20");
        assert_eq!(back.port, 2222);
        assert_eq!(back.password, "relay-pw-1");
        assert_eq!(back.params().auth_method.as_deref(), Some("password"));

        forget_access_at(&path, &main);
        assert!(load_access_at(&path, &main).is_none());
        assert_eq!(stored(&main, &relay), Lookup::Missing);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_new_access_leaves_no_password_of_the_old_one() {
        let path = temp_store("replace");
        let main = unique_host();
        let old = access("203.0.113.20", "old");
        save_access_at(&path, &main, "relay.example.net", &old).unwrap();
        let new = access("203.0.113.21", "new");
        save_access_at(&path, &main, "relay.example.net", &new).unwrap();
        assert_eq!(stored(&main, &old), Lookup::Missing);

        let with_key = RelayAccess {
            password: String::new(),
            key_path: Some("C:/keys/relay.pem".into()),
            ..new.clone()
        };
        save_access_at(&path, &main, "relay.example.net", &with_key).unwrap();
        assert_eq!(stored(&main, &new), Lookup::Missing);
        let back = load_access_at(&path, &main).unwrap();
        assert_eq!(back.params().auth_method.as_deref(), Some("key"));
        forget_access_at(&path, &main);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_pasted_key_of_a_relay_is_kept_with_its_access_and_goes_with_it() {
        let path = temp_store("pasted");
        let main = unique_host();
        let pem = crate::ssh::server::server_ssh_key::generate_ssh_keypair("relay-test")
            .unwrap()
            .private_pem;
        let typed: RelayAccess = serde_json::from_value(serde_json::json!({
            "host": "203.0.113.20", "port": 22, "user": "root", "password": "", "keyPath": null,
            "keyData": pem,
        }))
        .unwrap();
        assert_eq!(typed.params().auth_method.as_deref(), Some("key"));
        assert_eq!(typed.params().key_data.as_deref(), Some(pem.as_str()));
        save_access_at(&path, &main, "relay.example.net", &typed).unwrap();

        let secret = pem.lines().nth(1).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains(secret));
        let saved = load_access_at(&path, &main).unwrap();
        let marker = saved.key_file().expect("a marker");
        assert!(login_key::is_marker(&marker) && saved.params().key_data.is_none());
        assert!(login_key::load(Some(&marker), None).unwrap().is_some());

        // A repair with the saved access writes it again and keeps the key.
        save_access_at(&path, &main, "relay.example.net", &saved).unwrap();
        assert!(login_key::load(Some(&marker), None).is_ok());
        forget_access_at(&path, &main);
        assert!(login_key::load(Some(&marker), None).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_relay_is_no_record_of_the_panel_and_goes_with_its_server() {
        let path = temp_store("orphan");
        let main = unique_host();
        let relay = access("203.0.113.20", "pw");
        super::super::ssh_commands::save_creds_at(&path, &main, "22", "root", "main-pw", None)
            .unwrap();
        save_access_at(&path, &main, "relay.example.net", &relay).unwrap();

        let store = read_store_at(&path);
        assert_eq!(store["records"].as_object().unwrap().len(), 1);
        assert!(store["last_active"].as_str().unwrap().contains(&main));

        // A changed SSH port saves the new record first and clears the old one after it.
        super::super::ssh_commands::save_creds_at(&path, &main, "2022", "root", "main-pw", None)
            .unwrap();
        super::super::ssh_commands::clear_for_at(&path, &main, "22", "root");
        assert!(load_access_at(&path, &main).is_some());

        super::super::ssh_commands::clear_active_at(&path);
        assert!(!path.exists(), "nothing is left of the last server");
        assert_eq!(stored(&main, &relay), Lookup::Missing);
    }

    #[test]
    fn a_session_through_the_relay_belongs_to_the_main_server() {
        let path = temp_store("in_use");
        let main = unique_host();
        let relay = access("203.0.113.20", "pw");
        save_access_at(&path, &main, "relay.example.net", &relay).unwrap();
        let through = ["relay.example.net".to_string(), "203.0.113.20".to_string()];
        assert_eq!(
            relay_in_use(&path, &main, &through).as_deref(),
            Some("relay.example.net")
        );
        assert_eq!(relay_in_use(&path, "other.example", &through), None);
        assert_eq!(relay_in_use(&path, &main, &["x.example".into()]), None);

        assert!(is_a_relay_at(&path, &through));
        assert!(!is_a_relay_at(&path, std::slice::from_ref(&main)));
        forget_access_at(&path, &main);
        assert!(!is_a_relay_at(&path, &through));
        let _ = std::fs::remove_file(&path);
    }

    fn direct() -> DeepLinkConfig {
        DeepLinkConfig {
            hostname: Some("main.example.com".into()),
            addresses: vec!["198.51.100.10:443".into(), "[2001:db8::10]:443".into()],
            username: Some("anna".into()),
            password: Some("secret".into()),
            client_random_prefix: Some("aabb".into()),
            client_random_auth_key: None,
            tls_profile: None,
            custom_sni: Some("cdn.example.org".into()),
            has_ipv6: false,
            skip_verification: true,
            certificate: Some(vec![1, 2, 3]),
            upstream_protocol: Protocol::Http3,
            anti_dpi: true,
            name: Some("Main".into()),
            dns_upstreams: vec!["1.1.1.1".into()],
            subscription_url: None,
        }
    }

    #[test]
    fn a_link_through_the_relay_keeps_the_user_and_changes_only_the_way() {
        let link = trusttunnel_deeplink::encode(&direct()).unwrap();
        let through = relay_link(
            link,
            "Relay.Example.net".into(),
            "203.0.113.20".into(),
            8443,
        )
        .unwrap();
        let got = trusttunnel_deeplink::decode(&through).unwrap();
        assert_eq!(
            got,
            DeepLinkConfig {
                hostname: Some("relay.example.net".into()),
                addresses: vec!["203.0.113.20:8443".into()],
                custom_sni: None,
                skip_verification: false,
                certificate: None,
                upstream_protocol: Protocol::Http2,
                name: None,
                ..direct()
            }
        );
    }

    #[test]
    fn a_link_is_refused_when_the_way_or_the_link_is_no_good() {
        let link = trusttunnel_deeplink::encode(&direct()).unwrap();
        let try_link = |link: &str, domain: &str, address: &str, port| {
            relay_link(link.into(), domain.into(), address.into(), port)
        };
        assert!(try_link(&link, "relay.example.net", "not an address", 443).is_err());
        assert!(try_link(&link, "relay.example.net", "203.0.113.20", 0).is_err());
        assert!(try_link(&link, "bad domain", "203.0.113.20", 443).is_err());
        let bad = try_link("tt://nonsense", "relay.example.net", "203.0.113.20", 443);
        assert_eq!(bad, Err("RELAY_LINK_FAILED".into()));
    }

    #[test]
    fn a_file_through_the_relay_keeps_everything_else() {
        let text = "# note\nloglevel = \"info\"\nvpn_mode = \"general\"\n\n[endpoint]\nhostname = \"main.example.com\"\naddresses = [\"198.51.100.10:443\", \"[2001:db8::10]:443\"]\nusername = \"anna\"\npassword = \"secret\"\nskip_verification = true\ncertificate = \"\"\"PEM\"\"\"\nupstream_protocol = \"http3\"\nanti_dpi = true\ncustom_sni = \"cdn.example.org\"\nclient_random = \"aabb\"\n\n[listener.tun]\nmtu_size = 1350\n";
        let entry = RelayRoute::new("relay.example.net", "203.0.113.20", 443).unwrap();
        let got = entry.redirect_file(text).unwrap();
        assert_eq!(
            got,
            "# note\nloglevel = \"info\"\nvpn_mode = \"general\"\n\n[endpoint]\nhostname = \"relay.example.net\"\naddresses = [\"203.0.113.20:443\"]\nusername = \"anna\"\npassword = \"secret\"\nskip_verification = false\nupstream_protocol = \"http2\"\nanti_dpi = true\nclient_random = \"aabb\"\n\n[listener.tun]\nmtu_size = 1350\n"
        );
        assert!(entry.redirect_file("vpn_mode = \"general\"\n").is_err());
    }

    #[test]
    fn this_pc_is_searched_for_the_direct_and_the_new_connection() {
        let entry = RelayRoute::new("relay.example.net", "203.0.113.20", 443).unwrap();
        let profile = |host: &str, address: &str, user: &str| {
            format!("[endpoint]\nhostname = \"{host}\"\naddresses = [\"{address}\"]\nusername = \"{user}\"\n")
        };
        let all = [
            (
                "a",
                profile("Main.example.com", "198.51.100.10:443", "anna"),
            ),
            (
                "b",
                profile("main.example.com", "198.51.100.10:443", "boris"),
            ),
            ("c", profile("other.example.com", "192.0.2.4:443", "anna")),
            (
                "d",
                profile("relay.example.net", "203.0.113.20:443", "boris"),
            ),
            ("e", "not toml [".to_string()),
        ];
        let look = |all: &[(&'static str, String)]| {
            look_at_profiles(
                all.iter().map(|(id, text)| (*id, text.as_str())),
                &direct(),
                &entry,
            )
        };
        let found = look(&all);
        assert_eq!(found.direct_ids, ["a", "b"]);
        assert!(!found.through_relay, "that one belongs to another user");

        let mine = [(
            "f",
            profile("relay.example.net", "203.0.113.20:443", "anna"),
        )];
        assert!(look(&mine).through_relay);
        // The relay moved to another address: the old connection does not count.
        let stale = [("g", profile("relay.example.net", "192.0.2.9:443", "anna"))];
        assert!(!look(&stale).through_relay);
    }
}
