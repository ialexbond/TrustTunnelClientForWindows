import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { invoke } from "@tauri-apps/api/core";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
import { formatError } from "../../shared/utils/formatError";
import {
  redactErrorDetail,
  usePresentError,
  type PresentedError,
} from "../../shared/utils/presentError";

// ═══════════════════════════════════════════════════════
// Phase 16 Plan 04 — Fail2Ban presets (D-4.2).
// Three rule-of-thumb configurations + custom slot. Frontend constructs
// the values; backend `security_fail2ban_set_jail` is unchanged.
// ═══════════════════════════════════════════════════════

export const FAIL2BAN_PRESETS = {
  soft:     { maxretry: 10, bantime: "300",  findtime: "600" },
  balanced: { maxretry: 5,  bantime: "600",  findtime: "600" },
  strict:   { maxretry: 3,  bantime: "3600", findtime: "600" },
} as const;
export type Fail2banPresetId = keyof typeof FAIL2BAN_PRESETS | "custom";

// ═══════════════════════════════════════════════════════
// Types mirroring Rust structs
// ═══════════════════════════════════════════════════════

export interface JailInfo {
  name: string;
  enabled: boolean;
  currently_failed: number;
  total_failed: number;
  currently_banned: number;
  total_banned: number;
  banned_ips: string[];
  maxretry: number;
  bantime: string;
  findtime: string;
}

export interface Fail2banStatus {
  installed: boolean;
  active: boolean;
  jails: JailInfo[];
}

export interface FirewallRule {
  number: number;
  to: string;
  from: string;
  action: string;
  proto: string;
  comment: string;
  /** The login over SSH stands on this rule; the backend refuses to delete it. */
  keeps_ssh: boolean;
}

export interface FirewallStatus {
  installed: boolean;
  active: boolean;
  default_in: string;
  default_out: string;
  default_routed: string;
  logging: string;
  rules: FirewallRule[];
  current_ssh_port: number;
  vpn_port: number | null;
}

export interface SecurityStatus {
  fail2ban: Fail2banStatus;
  firewall: FirewallStatus;
}

// Phase 16 Plan 05 — Certbot timer (auto-renewal) status (D-5.3).
// Returned by `server_get_certbot_timer_status` backend command. Optional —
// invoke-time error (cert path missing / certbot not installed) fallbacks
// to all-false stub locally.
export interface CertbotTimerStatus {
  timer_enabled: boolean;
  timer_active: boolean;
  cron_present: boolean;
  auto_renewal_active: boolean;
}

// ═══════════════════════════════════════════════════════
// Client-side validators (mirror Rust server_security.rs)
// Returns an i18n error key on failure, or null if OK.
// ═══════════════════════════════════════════════════════

export function validatePort(raw: string): string | null {
  const port = raw.trim();
  if (!port) return "server.security.errors.port_empty";
  if (!/^[0-9]+(:[0-9]+)?$/.test(port)) return "server.security.errors.port_invalid";
  if (port.includes(":")) {
    const [a, b] = port.split(":").map(Number);
    if (!Number.isFinite(a) || !Number.isFinite(b)) return "server.security.errors.port_range_invalid";
    if (a < 1 || b < 1 || a > 65535 || b > 65535) return "server.security.errors.port_out_of_range";
    if (a >= b) return "server.security.errors.port_range_invalid";
  } else {
    const n = Number(port);
    if (!Number.isFinite(n) || n < 1 || n > 65535) return "server.security.errors.port_out_of_range";
  }
  return null;
}

export function validateSource(raw: string): string | null {
  const src = raw.trim();
  if (!src || src === "any") return null;
  if (src.length > 43) return "server.security.errors.source_invalid";
  if (!/^[0-9a-fA-F.:/]+$/.test(src)) return "server.security.errors.source_invalid";
  if (!src.includes(".") && !src.includes(":")) return "server.security.errors.source_invalid";
  return null;
}

export function validateComment(raw: string): string | null {
  if ([...raw].length > 80) return "server.security.errors.comment_too_long";
  if (/["`$\\\n\r]/.test(raw)) return "server.security.errors.comment_bad_chars";
  return null;
}

export function validateIp(raw: string): string | null {
  const ip = raw.trim();
  if (!ip) return "server.security.errors.ip_invalid";
  if (ip.length > 45) return "server.security.errors.ip_invalid";
  if (!/^[0-9a-fA-F.:]+$/.test(ip)) return "server.security.errors.ip_invalid";
  if (!ip.includes(".") && !ip.includes(":")) return "server.security.errors.ip_invalid";
  return null;
}

// ═══════════════════════════════════════════════════════
// SshParams type (matches useServerState.sshParams shape)
// ═══════════════════════════════════════════════════════

export interface SshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
  [key: string]: unknown;
}

type PushSuccess = (
  msg: string,
  type?: "success" | "error",
  options?: { detail?: string },
) => void;

// ═══════════════════════════════════════════════════════
// Backend error markers
// ═══════════════════════════════════════════════════════

/**
 * Maps the security-specific markers a backend error can carry to their sentence, or null
 * when none matches. The sentences never include the marker's payload (FIX-03, D-09): the
 * payload travels separately as the copyable detail.
 */
function mapSecurityMarker(raw: string, t: TFunction): string | null {
  if (raw.includes("SECURITY_UFW_REFUSE_DELETE_SSH")) return t("server.security.errors.refuse_delete_ssh");
  if (raw.includes("SECURITY_UFW_SSH_REFUSED"))  return t("server.security.errors.ssh_refused");
  if (raw.includes("SECURITY_UFW_INVALID_RULE")) return t("server.security.errors.generic_rule_rejected");
  if (raw.includes("SECURITY_F2B_START_FAILED")) return t("server.security.errors.fail2ban_not_started");
  if (raw.includes("SECURITY_F2B_INVALID_IP"))   return t("server.security.errors.ip_invalid");
  if (raw.includes("SECURITY_F2B_INVALID_JAIL")) return t("server.security.errors.generic_rule_rejected");
  if (raw.includes("CERTBOT_TIMER_ENABLE_FAILED")) return t("server.security.errors.certbot_timer_failed");
  return null;
}

// ═══════════════════════════════════════════════════════
// Hook
// ═══════════════════════════════════════════════════════

export function useSecurityState(sshParams: SshParams, pushSuccess: PushSuccess) {
  const { t } = useTranslation();

  const presentErr = usePresentError();

  // Depend on primitives, not the sshParams object.
  const { host, port, user, password, keyPath } = sshParams;

  const showError = useCallback((msg: string) => {
    pushSuccess(msg, "error");
  }, [pushSuccess]);

  // A presented error carries the redacted raw text only as a copyable detail (FIX-03, D-09).
  const showPresented = useCallback((p: PresentedError) => {
    if (p.detail) pushSuccess(p.text, "error", { detail: p.detail });
    else pushSuccess(p.text, "error");
  }, [pushSuccess]);

  const [status, setStatus] = useState<SecurityStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [busySet, setBusySet] = useState<Set<string>>(() => new Set());
  const isBusy = useCallback((key: string) => busySet.has(key), [busySet]);

  // Fail2ban UI state
  const [expandedJail, setExpandedJail] = useState<string | null>(null);
  const [jailDraft, setJailDraft] = useState<Record<string, JailInfo>>({});
  const [showF2bLog, setShowF2bLog] = useState(false);
  const [f2bLog, setF2bLog] = useState("");
  const [manualBanIp, setManualBanIp] = useState("");

  // Firewall UI state
  const [showAddRule, setShowAddRule] = useState(false);
  const [showFwLog, setShowFwLog] = useState(false);
  const [fwLog, setFwLog] = useState("");
  const [newRule, setNewRule] = useState({ port: "", proto: "tcp", action: "allow", from: "", comment: "" });

  // Phase 16 Plan 05 — Certbot timer (TLS auto-renewal) state.
  /** null: not read yet, or the server did not answer. */
  const [certbotTimerStatus, setCertbotTimerStatus] = useState<CertbotTimerStatus | null>(null);
  const [certbotTimerLoading, setCertbotTimerLoading] = useState(true);


  // Security-specific markers keep their own Russian text; anything else goes through the
  // boundary (SSH vocabulary, else the generic sentence). The raw text is never displayed.
  const presentBackendError = useCallback((e: unknown): PresentedError => {
    // Typed values are scrubbed by exact match from the copied detail: a server can echo them
    // back (D-29). Marker mapping reads the unredacted text, which only matches fixed markers.
    const raw = formatError(e);
    const secrets = [password, host, user];
    const mapped = mapSecurityMarker(raw, t);
    if (mapped !== null) {
      // A bare code says nothing beyond the sentence, so there is nothing to copy.
      return /^[A-Z][A-Z0-9_]*$/.test(raw.trim())
        ? { text: mapped }
        : { text: mapped, detail: redactErrorDetail(raw, secrets) };
    }
    return presentErr(e, "server.security.errors.backend_generic", { secrets });
  }, [t, presentErr, password, host, user]);

  // IN-21: `load` re-runs only when the SSH parameters change, so it reads the presenter through
  // refs; a language switch then reaches its next error sentence.
  const presentBackendErrorRef = useRef(presentBackendError);
  presentBackendErrorRef.current = presentBackendError;
  const showPresentedRef = useRef(showPresented);
  showPresentedRef.current = showPresented;

  const leftRef = useLeftRef();
  const load = useCallback(async () => {
    if (leftRef.current) return;
    setLoading(true);
    try {
      const s = await invoke<SecurityStatus>("security_get_status", { host, port, user, password, keyPath });
      setStatus(s);
    } catch (e) {
      // Leaving the server ends the reads that are still running.
      if (leftRef.current) return;
      // FIX-MM: codes like SSH_CHANNEL_FAILED must not leak into the UI; the boundary maps
      // known ones to their translation and shows the generic sentence otherwise.
      showPresentedRef.current(presentBackendErrorRef.current(e));
    } finally {
      setLoading(false);
    }
  }, [host, port, user, password, keyPath, leftRef]);

  useEffect(() => { void load(); }, [load]);


  // E-5/E-6 fix (Behavioral Cluster 5): run() now REPORTS its outcome via an
  // additive success boolean instead of swallowing the error and resolving void.
  // The internal toast-on-error is preserved (callers still rely on it; we do NOT
  // make run() throw — see 09-RESEARCH-behavioral.md Pitfall 2), but optimistic-UI
  // callers can now gate their close/clear/revert on the real result:
  //   - addRule keeps the form open with values when this is false (E-6)
  //   - the Fail2ban tab reverts the optimistic preset radio when this is false (E-5)
  // A message that depends on the answer of the server is given as a function of it.
  const run = async <T,>(
    key: string,
    fn: () => Promise<T>,
    success?: string | ((answer: T) => string),
  ): Promise<boolean> => {
    setBusySet(prev => { const n = new Set(prev); n.add(key); return n; });
    let ok = false;
    let successMsg = "";
    try {
      const answer = await fn();
      successMsg = (typeof success === "function" ? success(answer) : success) ?? "";
      await load();
      ok = true;
    } catch (e) {
      showPresented(presentBackendError(e));
    } finally {
      setBusySet(prev => { const n = new Set(prev); n.delete(key); return n; });
      if (ok && successMsg) pushSuccess(successMsg);
    }
    return ok;
  };

  // Section-level busy flags.
  const f2bBusy = isBusy("install-f2b") || isBusy("uninstall-f2b") || isBusy("start-f2b") || isBusy("stop-f2b");
  const fwBusy  = isBusy("install-fw")  || isBusy("uninstall-fw")  || isBusy("start-fw")  || isBusy("stop-fw");
  const fwWriting = fwBusy
    || Array.from(busySet).some(k => k.startsWith("del-") || k === "add-rule");

  // ── Fail2ban actions ──
  // P UAT 2026-05-04: hook-internal confirm() removed (mirror Brandmauer
  // overhaul pattern). UI layer (Fail2banModal) owns all confirm UX.
  const installFail2ban = () =>
    run(
      "install-f2b",
      () => invoke<{ settingsKept: boolean } | null>("security_install_fail2ban", sshParams),
      (answer) => t(
        answer?.settingsKept
          ? "server.security.snack.fail2ban_installed_settings_kept"
          : "server.security.snack.fail2ban_installed",
      ),
    );
  const uninstallFail2ban = () =>
    run(
      "uninstall-f2b",
      () => invoke("security_uninstall_fail2ban", sshParams),
      t("server.security.snack.fail2ban_uninstalled"),
    );
  const stopFail2ban = () =>
    run(
      "stop-f2b",
      () => invoke("security_stop_fail2ban", sshParams),
      t("server.security.snack.fail2ban_stopped"),
    );
  const startFail2ban = () =>
    run(
      "start-f2b",
      () => invoke("security_start_fail2ban", sshParams),
      t("server.security.snack.fail2ban_started"),
    );
  const unbanIp = (jail: string, ip: string) =>
    run(
      `unban-${ip}`,
      () => invoke("security_fail2ban_unban", { ...sshParams, jail, ip }),
      t("server.security.snack.ip_unbanned", { ip }),
    );
  const banIp = (jail: string) => {
    const ip = manualBanIp.trim();
    if (!ip) return;
    const err = validateIp(ip);
    if (err) { showError(t(err)); return; }
    void run(`ban-${ip}`, async () => {
      await invoke("security_fail2ban_ban", { ...sshParams, jail, ip });
      setManualBanIp("");
    }, t("server.security.snack.ip_banned", { ip }));
  };
  const saveJail = (jail: JailInfo) =>
    run(
      `save-${jail.name}`,
      () => invoke("security_fail2ban_set_jail", {
        ...sshParams,
        jail: jail.name,
        config: { enabled: jail.enabled, maxretry: jail.maxretry, bantime: jail.bantime, findtime: jail.findtime },
      }),
      t("server.security.snack.jail_saved", { jail: jail.name }),
    );
  const loadF2bLog = () =>
    run("f2b-log", async () => {
      const log = await invoke<string>("security_fail2ban_tail_log", { ...sshParams, lines: 200 });
      setF2bLog(log);
    });

  // ── Firewall actions ──
  // P UAT 2026-05-03 fix: removed hook-internal `confirm()` calls. Каждый
  // Firewall action был оборачивал свой confirm dialog — но UI layer
  // (FirewallModal) тоже добавлял confirm для same actions, в результате
  // получалось 2 stacked dialogs. UI layer теперь — single source of truth
  // для confirm UX. Hook actions = pure invocation + state.load() refresh.
  // Plus the hook-side dialog text was hostile («Не рекомендуется в продакшене»,
  // «Выключить firewall» mixed RU/EN, default «Удалить» button label).
  const installFirewall = () =>
    run(
      "install-fw",
      () => invoke("security_install_firewall", { ...sshParams, keepHttpOpen: false }),
      t("server.security.snack.firewall_enabled"),
    );
  const stopFirewall = () =>
    run(
      "stop-fw",
      () => invoke("security_stop_firewall", sshParams),
      t("server.security.snack.firewall_stopped"),
    );
  const startFirewall = () =>
    run(
      "start-fw",
      () => invoke("security_start_firewall", sshParams),
      t("server.security.snack.firewall_started"),
    );
  const deleteRule = (n: number) =>
    run(
      `del-${n}`,
      () => invoke("security_firewall_delete_rule", { ...sshParams, number: n }),
      t("server.security.snack.rule_deleted", { n }),
    );
  const addRule = async () => {
    const portErr    = validatePort(newRule.port);
    if (portErr)    { showError(t(portErr)); return; }
    const sourceErr  = validateSource(newRule.from);
    if (sourceErr)  { showError(t(sourceErr)); return; }
    const commentErr = validateComment(newRule.comment);
    if (commentErr) { showError(t(commentErr)); return; }

    // E-6 fix: gate the form close + reset on the real backend outcome. Before
    // this, the two lines below ran unconditionally after `await run(...)` — so a
    // REJECTED rule still cleared+closed the form, discarding the user's input.
    // run() surfaces the error toast internally; on failure we keep the form open
    // with the entered values so the user can correct and retry.
    const ok = await run("add-rule", async () => {
      await invoke("security_firewall_add_rule", { ...sshParams, rule: newRule });
    }, t("server.security.snack.rule_added"));
    if (!ok) return;
    setShowAddRule(false);
    setNewRule({ port: "", proto: "tcp", action: "allow", from: "", comment: "" });
  };
  const loadFwLog = () =>
    run("fw-log", async () => {
      const log = await invoke<string>("security_firewall_tail_log", { ...sshParams, lines: 200 });
      setFwLog(log);
    });

  // Phase 26 — смена SSH-порта удалена целиком: экшен хука, его busy-флаг, компонент,
  // Tauri-команда и backend-функция. Владелец выпилил контроль осознанно — менять порт
  // SSH из приложения нормально не получалось. Живой backend с живыми тестами, но без
  // единой точки рендера, читался как случайная поломка и уже стоил одного код-ревью и
  // мис-скоупленной фазы; см. .planning/milestones/v3.0-phases/26-control-panel-restore-ssh-port-change/26-CONTEXT.md.

  // P UAT 2026-05-04 — SSH-key actions УДАЛЕНЫ из hook surface вместе с UI
  // (generateSshKey/exportSshKeyBackup/disablePasswordAuth/enablePasswordAuth/
  // importSshKey/getPubkeyForRecovery). Backend Tauri commands остаются как
  // dead code (могут вернуться после redesign feature). UI-flow убран per
  // user request — фича работала плохо (false-positive uploads, lockout
  // scenarios, contradictory status display).

  // ── Phase 16 Plan 04 — Fail2Ban preset actions (D-4.2) ──
  // Backend command unchanged; frontend just constructs config from PRESETS map.
  // Note: ConfirmDialog NOT here — Fail2banModal owns immediate-apply UX
  // (preset radio click triggers apply; no confirm needed).
  // E-5 fix: return the run() success boolean (was `void run(...)`, which made the
  // tab's revert `catch` unreachable). The Fail2ban tab reverts the optimistic
  // preset radio when this resolves false → the radio snaps back to detectedPreset.
  const applyFail2banPreset = async (preset: keyof typeof FAIL2BAN_PRESETS): Promise<boolean> => {
    const cfg = FAIL2BAN_PRESETS[preset];
    return run(
      `f2b-preset-${preset}`,
      () => invoke("security_fail2ban_set_jail", {
        ...sshParams,
        jail: "sshd",
        config: { enabled: true, ...cfg },
      }),
      t("server.security.fail2ban.snack.preset_applied", {
        preset: t(`server.security.fail2ban.presets.${preset}`),
      }),
    );
  };

  const applyFail2banCustom = async (custom: { maxretry: number; bantime: string; findtime: string }): Promise<boolean> => {
    return run(
      "f2b-preset-custom",
      () => invoke("security_fail2ban_set_jail", {
        ...sshParams,
        jail: "sshd",
        config: { enabled: true, ...custom },
      }),
      t("server.security.fail2ban.snack.preset_applied_custom"),
    );
  };

  // ── Phase 16 Plan 05 — Certbot timer (TLS auto-renewal) actions (D-5.3) ──
  // Reads systemd timer state via `server_get_certbot_timer_status`. A server without certbot answers
  // «off»; a rejection means that no answer came, which says nothing about the renewal.
  const loadCertbotTimerStatus = useCallback(async () => {
    setCertbotTimerLoading(true);
    try {
      const result = await invoke<CertbotTimerStatus>("server_get_certbot_timer_status", sshParams);
      setCertbotTimerStatus(result);
    } catch {
      setCertbotTimerStatus(null);
    } finally {
      setCertbotTimerLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- depend on primitives just like load()
  }, [host, port, user, password, keyPath]);

  const enableCertbotTimer = async (): Promise<void> => {
    await run(
      "enable-certbot-timer",
      () => invoke("server_enable_certbot_timer", sshParams),
      t("server.cert.snack.auto_renewal_enabled"),
    );
    // Refresh timer status so UI flips to auto_renewal_active=true.
    await loadCertbotTimerStatus();
  };

  return {
    // State
    status,
    loading,
    isBusy,
    f2bBusy,
    fwBusy,
    fwWriting,

    // Fail2ban UI state
    expandedJail, setExpandedJail,
    jailDraft, setJailDraft,
    showF2bLog, setShowF2bLog,
    f2bLog,
    manualBanIp, setManualBanIp,

    // Firewall UI state
    showAddRule, setShowAddRule,
    showFwLog, setShowFwLog,
    fwLog,
    newRule, setNewRule,

    // Actions
    load,
    installFail2ban, uninstallFail2ban, startFail2ban, stopFail2ban,
    banIp, unbanIp, saveJail, loadF2bLog,
    installFirewall, startFirewall, stopFirewall,
    deleteRule, addRule, loadFwLog,


    // Phase 16 Plan 04 — Fail2Ban preset actions
    applyFail2banPreset,
    applyFail2banCustom,

    // Phase 16 Plan 05 — Certbot timer (TLS auto-renewal)
    certbotTimerStatus,
    certbotTimerLoading,
    loadCertbotTimerStatus,
    enableCertbotTimer,

    // For sub-components that need to run arbitrary ops
    run,
    pushSuccess,
    sshParams,
  };
}

export type SecurityState = ReturnType<typeof useSecurityState>;
// Phase 16 — alias for Fail2banModal/FirewallModal consumers per
// PATTERNS.md naming. SecurityState is the canonical name; Use*Return is
// kept for plan compliance + new compound Modals reading hook surface.
export type UseSecurityStateReturn = SecurityState;
