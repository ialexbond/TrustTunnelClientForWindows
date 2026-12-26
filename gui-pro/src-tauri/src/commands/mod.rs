pub mod activity_log;
pub mod config;
pub mod config_folder;
pub mod deeplink;
pub mod deeplink_local;
pub mod history;
pub mod manifest;
pub mod network;
pub mod paths;
pub mod ping;
pub mod profile_ipv6;
pub mod protocol;
pub mod relay;
pub mod ssh_commands;
pub mod updater;
pub mod vpn;

// Re-export items used directly by lib.rs (tray handlers, run() setup)
pub use vpn::{begin_shutdown, kill_sidecar_from_state, kill_stale_sidecar, AppState};
