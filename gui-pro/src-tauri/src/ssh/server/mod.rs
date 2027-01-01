mod server_bbr;
mod server_benchmark;
// Phase 39 (R2-CAM-WR-06): deploy.rs asks `refuse_while_site_change_pending` by its full path.
pub(crate) mod server_config;
mod server_geoip;
mod server_hosts;
mod server_install;
// Phase 37.1 (D-12, D-23): journald defaults for the endpoint. Callers use the full
// module path, so there is no glob re-export.
pub(crate) mod server_journal;
mod server_lifecycle;
mod server_monitoring;
mod server_mtproto;
// Phase 39 (MTP-02): MEKO-based connection fix builders. Callers use the full module path,
// so there is no glob re-export.
pub(crate) mod server_mtproto_fix;
// Phase 39 (CAM-02): site camouflage builders. Callers use the full module path, so there
// is no glob re-export.
pub(crate) mod server_camouflage;
// Phase 40 (CONN-11): IPv6 detection and switch. Callers use the full module path.
pub(crate) mod server_ipv6;
// Phase 42 (RELAY-02): the relay in front of the server. Callers use the full module path.
mod root_script;
mod root_session;
pub(crate) mod server_relay;
pub(crate) mod server_relay_flow;
pub mod server_rules;
// Phase 47 (TG-01 … TG-03): MTProto, WEB or both. Callers use the full module path.
pub(crate) mod server_web_proxy;
pub(crate) mod server_web_proxy_flow;
// Phase 39 (R2-MTP-IN-03): contained bash harness that runs generated server scripts in tests.
#[cfg(test)]
pub(crate) mod script_harness;
#[cfg(test)]
mod server_lab;
mod server_security;
pub mod server_ssh_key;
// Phase 18 — UN-2 pre-install server snapshot (Plan 18-01, D-04): captured before the
// first install mutation; the uninstall side reads it to prove "ours vs the admin's".
pub(crate) mod snapshot;
// Phase 18 — atomic-swap sidecar update pipeline (Plan 18-05, REQ-18-UPDATE-FLOW-03..07)
pub mod cert_probe;
mod server_update;
mod server_uptime;
pub mod tlv_encoder;
pub(crate) mod user_files;
pub mod users_advanced;

pub use server_bbr::*;
pub use server_benchmark::*;
pub use server_config::*;
pub use server_geoip::get_server_geoip;
pub use server_hosts::*;
pub use server_install::*;
pub use server_ipv6::{server_detect_ipv6, Ipv6Status};
pub use server_lifecycle::*;
pub use server_monitoring::*;
pub use server_mtproto::*;
// Phase 18 — Plan 18-05 (server_update.rs) re-exports follow at module bottom.
pub use cert_probe::{decode_cert_der_b64, fetch_endpoint_cert, EndpointCertInfo};
pub use server_rules::{add_user_rule, find_user_rule, remove_user_rule, set_user_rule, UserRule};
pub use server_security::*;
pub use server_update::update_sidecar;
pub use server_uptime::*;
pub use tlv_encoder::append_missing_tlvs;
pub use users_advanced::{
    delete_user_advanced, get_user_advanced, list_user_advanced, reconcile_users_advanced,
    upsert_user_advanced, UserAdvanced,
};
