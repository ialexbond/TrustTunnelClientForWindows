/**
 * Types of the read-only configuration tab. The schema-driven editor these types once served
 * (SchemaFieldRenderer, useTomlConfigState, config/schema) was never wired into the app and was
 * removed after the phase 35 review (IN-16, owner 2026-10-25); Git history keeps it.
 *
 * Backend contract: shape mirrors ConfigBundle in
 * `gui-pro/src-tauri/src/ssh/server/server_config.rs` через serde
 * `#[serde(rename_all = "camelCase")]` (Plan 15.1-01 extends bundle до 4 файлов).
 */

// ────────────────────────────────────────────────────────────────────────────
// Allowed file_name для server_save_config_file (D-15.1).
// ────────────────────────────────────────────────────────────────────────────

/**
 * Allowed file names for the generic save command. credentials = forbidden
 * by design (D-2.1 — credentials.toml = read-only, edited only через Users tab;
 * D-15.1 — backend file_name enum rejects "credentials" via char-whitelist).
 *
 * Type-level enforcement: TS code passing `fileName: "credentials"` would not
 * compile. Backend re-validates per V13 trust-boundary invariant.
 */
export type ConfigFileName = "vpn" | "hosts" | "rules";

// ────────────────────────────────────────────────────────────────────────────
// Backend ConfigBundle TS mirror (Plan 15.1-01 backend extends to 4 files).
// ────────────────────────────────────────────────────────────────────────────

/**
 * Mirrors `ConfigBundle` struct в gui-pro/src-tauri/src/ssh/server/server_config.rs.
 * Backend uses `#[serde(rename_all = "camelCase")]` so Rust `vpn_toml` →
 * JS `vpnToml`, `rules_toml` → `rulesToml`, etc.
 *
 * Phase 15.1-01 (parallel Wave 1 task) extends backend ConfigBundle с двумя
 * новыми полями: `credentials_toml` + `rules_toml`. Этот TS interface уже
 * включает их; backend SUMMARY должен подтвердить exact key spelling.
 */
export interface ConfigBundle {
  vpnToml: string;
  hostsToml: string;
  /** D-2.1: read-only preview content — never mutated via this bundle. */
  credentialsToml: string;
  /**
   * D-2.3: editable с frontend pre-merge ownership split.
   *
   * NOTE: serde camelCase converts `rules_toml` → `rulesToml`, NOT `ruleToml`.
   * If Plan 15.1-01 SUMMARY documents a different spelling, update this name.
   */
  rulesToml: string;
  typed: VpnConfigKnown;
  allowedSni: AllowedSniHost[];
  serviceStatus: string;
}

/**
 * Typed Quick Settings fields (Plan 15-01 shipped). Mirrors `VpnConfigKnown`
 * struct в server_config.rs. `extra` preserves untyped TOML values that
 * Rust serde flattens via `HashMap<String, toml::Value>`.
 */
export interface VpnConfigKnown {
  listen_address: string;
  ipv6_available: boolean;
  allow_private_network_connections: boolean;
  log_level: string | null;
  auth_failure_status_code: number;
  ping_enable: boolean;
  speedtest_enable: boolean;
  ping_path: string;
  speedtest_path: string;
  credentials_file: string;
  /**
   * Catch-all preserving timeouts, [listen_protocols.*], [forward_protocol],
   * [reverse_proxy], [icmp], [metrics] sub-tables. Rust HashMap → JS
   * `Record<string, unknown>`.
   */
  extra?: Record<string, unknown>;
}

/**
 * One `[[main_hosts]]` entry, trimmed to fields the frontend SNI autocomplete
 * needs (Plan 15-02 shipped). Backend struct `AllowedSniHost { hostname,
 * allowed_sni }` → camelCase → `{ hostname, allowedSni }`.
 */
export interface AllowedSniHost {
  hostname: string;
  allowedSni: string[];
}

/** SSH connection parameters the configuration tab reads the server files with. */
export interface SshParams {
  host: string;
  port: string | number;
  user: string;
  password: string;
  keyPath?: string;
  keyData?: string;
}
