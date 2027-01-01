import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useLeftRef } from "../../shared/hooks/useLeftRef";
import { formatError } from "../../shared/utils/formatError";
import {
  presentError,
  redactErrorDetail,
  usePresentError,
  type PresentedError,
} from "../../shared/utils/presentError";
import { useConfirm } from "../../shared/ui/useConfirm";
import { asBeforeText, changeErrorText, lookupMtProtoError, stayedText } from "./mtProtoErrors";
import {
  isLongChange,
  isProxyStep,
  needsKey,
  planSteps,
  PROXY_STEPS,
  stepRows,
  WEB_UNREAD,
  type ProxyKind,
  type ProxyKinds,
  type ProxyStepRow,
  type ProxyWeb,
  type StepReports,
} from "./proxyKinds";
import type { ChangeStepStatus } from "./ChangeSteps";

/** The backend's answer to a run the user stopped: an outcome, not an error. */
const CANCELLED = "MTPROTO_INSTALL_CANCELLED";

// Phase 39 (D-08, D-24): the upgrade error codes name what happened to the server.
//  - `MTPROTO_UPGRADE_FAILED|config|download|backup`: nothing was changed.
//  - `MTPROTO_UPGRADE_FAILED|restart|verify`: a step failed and the previous proxy is back.
//  - `MTPROTO_UPGRADE_FIX_FAILED`: only the fix failed; the previous proxy is back (D-24 offers
//    the forced clean reinstall).
//  - `MTPROTO_UPGRADE_RESTORE_FAILED`: even the way back failed; nothing is retried automatically.
//  - `MTPROTO_UPGRADE_FAILED|connection`: the SSH connection dropped and the previous proxy came
//    back (39-45); `MTPROTO_UPGRADE_RESTORE_FAILED|connection`: it dropped and the way back failed.
// Any other error (SSH, foreign proxy) is not an upgrade outcome and returns null.
function classifyUpgradeError(raw: string, detail: string): MtProtoUpgradeFailure | null {
  const [code, part = ""] = raw.trim().split("|");
  if (code === "MTPROTO_UPGRADE_RESTORE_FAILED") {
    return part === "connection"
      ? { kind: "restore_failed", partKey: "connection", detail }
      : { kind: "restore_failed", detail };
  }
  if (code === "MTPROTO_UPGRADE_FIX_FAILED") return { kind: "fix_only", partKey: "fix", detail };
  if (code !== "MTPROTO_UPGRADE_FAILED") return null;
  if (part === "connection") return { kind: "connection_lost", partKey: "connection", detail };
  if (part === "restart" || part === "verify") return { kind: "restored", partKey: part, detail };
  return { kind: "unchanged", partKey: part || "download", detail };
}

// ═══════════════════════════════════════════════════════
// Types mirroring Rust structs
// ═══════════════════════════════════════════════════════

export interface MtProtoStatus {
  installed: boolean;
  active: boolean;
  port: number;
  secret: string;
  proxy_link: string;
  /** The app's own marker proves it installed this proxy; the fix controls render only then (D-07). */
  managedByUs: boolean;
  /**
   * The server runs the official MTProxy the app did not install (G-39-36): installed, not ours. Its
   * port is known, and its link when it is clear (TG-04). A plain install is refused over it.
   */
  legacyMtproxy: boolean;
  /** Version recorded in the app's state file, null for a proxy without one. */
  telemtVersion: string | null;
  /** Connection fix (D-06): "unknown" means no state file, so no fix row is shown. */
  fixState: "on" | "off" | "not_applied" | "unknown";
  fixReason: "nft_missing" | "apply_failed" | null;
  /** An upgrade of an app-installed proxy is due (39-10 shows the notice). */
  needsUpgrade: boolean;
  /** `[censorship] tls_domain` of the proxy, empty when unknown. */
  tlsDomain: string;
  /** The proxy takes MTProto from everybody; without it there is no `proxy_link` (phase 47). */
  mtprotoOn: boolean;
  /** WEB on this server, also when no proxy is installed yet. */
  web: ProxyWeb;
  /** Client only: set on the status remembered from the cache, absent on anything the server answered. */
  fromCache?: boolean;
}

/**
 * D-09: the proxy runs on the server but the app's ownership marker is missing. A status that was
 * only remembered from the cache has no ownership facts yet (the marker is read from the server),
 * so it is never called foreign until a server answer replaces it.
 */
export function isForeignProxy(status: MtProtoStatus | null): boolean {
  return Boolean(status?.installed && !status.managedByUs && !status.fromCache);
}

/**
 * The server was asked and did not answer, so nothing is known about the proxy: a remembered link
 * does not say whether it runs, and without one nothing says that it is not installed. It stays true
 * while the server is asked again.
 */
export function proxyUnread(state: Pick<MtProtoState, "status" | "statusSettled">): boolean {
  return state.statusSettled && (!state.status || Boolean(state.status.fromCache));
}

/** WEB of the proxy as the cards see it that can end it: the website and the server program. */
export type WebKnown = "on" | "off" | "unknown";

/**
 * `unknown` when the server did not answer: those cards ask first then, too. WEB of a proxy the app
 * did not install is not the app's to know (D-09), and without a proxy there is none.
 */
export function webKnown(state: Pick<MtProtoState, "status" | "statusSettled">): WebKnown {
  const { status } = state;
  if (status?.web.on) return "on";
  if (isForeignProxy(status) || status?.installed === false) return "off";
  return proxyUnread(state) || status?.web.block === "unread" ? "unknown" : "off";
}

/**
 * Whether the upgrade notice has anything to show: a proxy the app installed that is due, a
 * running upgrade, or a failed restore. A failed restore stays on screen even when the re-read no
 * longer calls the proxy due: the user has to see it (the other failures are fully described by a
 * proxy that still needs it). It describes the app-installed proxy on the server, so it needs that
 * proxy to still be there (R2-UI-WR-01); the hook also drops it when a later change removes or
 * replaces it. The card uses the same answer to leave no empty body behind.
 */
export function upgradeNoticeVisible(
  state: Pick<MtProtoState, "status" | "upgradeBusy" | "upgradeFailure">,
): boolean {
  const status = state.status;
  const due = Boolean(status?.managedByUs && status.needsUpgrade);
  const restoreFailed =
    state.upgradeFailure?.kind === "restore_failed" && Boolean(status?.installed && status.managedByUs);
  return due || state.upgradeBusy || restoreFailed;
}

export type DomainChoice = "suggested" | "keep";

/** What `mtproto_probe_foreign` reports about a proxy the app did not install (never a secret). */
interface ForeignProbe {
  installed: boolean;
  managedByUs: boolean;
  /** The proxy found is the official MTProxy (readable is false, port when known). */
  legacyMtproxy: boolean;
  /** Port, key and domain could be read from a single-user config, so the old links survive. */
  readable: boolean;
  port: number;
  userCount: number;
  mekoRules: boolean;
  mekoSysctl: boolean;
  hasMssOrSynlimit: boolean;
}

// The backend caps the domain check at about 8 s of probing; this is the safety net for an SSH
// connection that never answers. A check that runs out of time is "unknown", never "unsupported".
const DOMAIN_CHECK_TIMEOUT_MS = 15_000;

/** Result of the iPhone domain check (`mtproto_check_domain`) plus the local `checking` phase. */
export interface DomainCheck {
  result: "checking" | "supported" | "unsupported" | "unknown";
  domain: string;
  suggestedDomain: string;
  isIp: boolean;
}

interface MtProtoInstallStep {
  step: string;
  status: string;
  message: string;
}

/** Why an upgrade did not finish; the UI maps `kind` and `partKey` to plain sentences. */
export interface MtProtoUpgradeFailure {
  kind: "unchanged" | "restored" | "fix_only" | "restore_failed" | "connection_lost";
  partKey?: string;
  detail: string;
}

/** The running change of the kinds (phase 47). */
export interface ProxyChange {
  /** What the proxy will have. */
  kinds: ProxyKinds;
  /** The switch that started it; an install has none. */
  pressed?: ProxyKind;
  /** The window shows the steps in place of the settings, and goes on doing so to the end. */
  long: boolean;
  steps: ProxyStepRow[];
}

/** Last `mtproto-upgrade-step` event of the running upgrade. */
export interface MtProtoUpgradeStep {
  step: string;
  status: string;
}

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
// localStorage persistence for MTPROTO-06
// ═══════════════════════════════════════════════════════

// WR-19: localStorage keys carry the app's `tt_` prefix. 3.2 wrote the link under the bare
// `mtproto_cache_<host>` key; loadCache moves such a value over once so an update loses no link.
const STORAGE_KEY_PREFIX = "tt_mtproto_cache_";
const LEGACY_STORAGE_KEY_PREFIX = "mtproto_cache_";

// What a status that was not read from the server knows about ownership and the fix: nothing.
// The fix row and the «Дополнительно» switch stay hidden until a real probe fills these in.
const NO_SERVER_FACTS = {
  managedByUs: false,
  legacyMtproxy: false,
  telemtVersion: null,
  fixState: "unknown",
  fixReason: null,
  needsUpgrade: false,
  tlsDomain: "",
  web: WEB_UNREAD,
} as const satisfies Pick<
  MtProtoStatus,
  | "managedByUs"
  | "legacyMtproxy"
  | "telemtVersion"
  | "fixState"
  | "fixReason"
  | "needsUpgrade"
  | "tlsDomain"
  | "web"
>;

function getCacheKey(host: string): string {
  return `${STORAGE_KEY_PREFIX}${host}`;
}

interface MtProtoCache {
  proxy_link: string;
  port: number;
}

function loadCache(host: string): MtProtoCache | null {
  try {
    const legacyKey = `${LEGACY_STORAGE_KEY_PREFIX}${host}`;
    const legacyRaw = localStorage.getItem(legacyKey);
    if (legacyRaw !== null) {
      // The tt_ value wins when both exist; the old key goes either way so this runs once.
      if (localStorage.getItem(getCacheKey(host)) === null) {
        localStorage.setItem(getCacheKey(host), legacyRaw);
      }
      localStorage.removeItem(legacyKey);
    }
    const raw = localStorage.getItem(getCacheKey(host));
    if (!raw) return null;
    const parsed = JSON.parse(raw) as MtProtoCache;
    if (parsed.proxy_link && parsed.port > 0) return parsed;
    return null;
  } catch {
    return null;
  }
}

function saveCache(host: string, status: MtProtoStatus): void {
  // IN-20: the cache is a convenience; a storage that refuses the write (quota, private mode)
  // must not turn the action that just succeeded into a reported failure.
  try {
    // The link of an MTProxy the app did not install (TG-04) is shown, not kept on this PC.
    if (status.installed && status.proxy_link && !status.legacyMtproxy) {
      localStorage.setItem(getCacheKey(host), JSON.stringify({
        proxy_link: status.proxy_link,
        port: status.port,
      }));
    } else {
      localStorage.removeItem(getCacheKey(host));
    }
  } catch {
    // storage unavailable: the next status probe fills the panel instead
  }
}

// ═══════════════════════════════════════════════════════
// Steps of an install, in order
// Phase 17.1 (D-5.5): 7 steps under telemt backend rewrite. Phase 39 (MTP-01) moved the
// pinned download and its SHA-256 check first: nothing on the server changes before it passes.
//   download_binary, cleanup_legacy, create_user, configure_telemt,
//   start_service, open_firewall, complete
// ═══════════════════════════════════════════════════════

const INSTALL_STEPS = [
  { key: "download_binary", labelKey: "server.service.mtproto.step.download_binary" },
  { key: "cleanup_legacy", labelKey: "server.service.mtproto.step.cleanup_legacy" },
  { key: "create_user", labelKey: "server.service.mtproto.step.create_user" },
  { key: "configure_telemt", labelKey: "server.service.mtproto.step.configure_telemt" },
  { key: "start_service", labelKey: "server.service.mtproto.step.start_service" },
  { key: "open_firewall", labelKey: "server.service.mtproto.step.open_firewall" },
  { key: "complete", labelKey: "server.service.mtproto.step.complete" },
];

// Place of each backend step on the bar
const STEP_INDEX: Record<string, number> = {
  download_binary: 0,
  cleanup_legacy: 1,
  create_user: 2,
  configure_telemt: 3,
  start_service: 4,
  open_firewall: 5,
  complete: 6,
};

// ═══════════════════════════════════════════════════════
// Hook
// ═══════════════════════════════════════════════════════

export function useMtProtoState(
  sshParams: SshParams,
  pushSuccess: PushSuccess,
  /**
   * Called after a change on the server (the Overview reloads silently). `site` says that the change
   * may have put the website there, whose card has to be read again.
   */
  onServerChanged?: (changed?: { site: boolean }) => void,
) {
  const { t } = useTranslation();

  // ── Core state ──
  const [status, setStatus] = useState<MtProtoStatus | null>(() => {
    // Rehydrate from localStorage on mount per MTPROTO-06
    const cached = loadCache(sshParams.host);
    if (cached) {
      return {
        installed: true,
        active: false, // will be updated by server query
        port: cached.port,
        secret: "",
        proxy_link: cached.proxy_link,
        mtprotoOn: true, // the link kept on this PC is one of MTProto
        ...NO_SERVER_FACTS,
        fromCache: true,
      };
    }
    return null;
  });
  const [loading, setLoading] = useState(false);
  // True once the first status read has finished, whether it worked or not. Until then the
  // status may be a cached guess, so nothing that depends on the real state (the domain check
  // of the modal) starts yet.
  const [statusSettled, setStatusSettled] = useState(false);
  const [error, setError] = useState<PresentedError | null>(null);

  // ── Install progress state ──
  const [installing, setInstalling] = useState(false);
  const [currentStep, setCurrentStep] = useState(0);
  const [stepStatus, setStepStatus] = useState<"active" | "error" | "completed">("active");

  // ── Uninstall state ──
  const [uninstalling, setUninstalling] = useState(false);

  const confirm = useConfirm();
  const presentErr = usePresentError();

  const { host, port, user, password, keyPath } = sshParams;

  // The latest callback without making every action depend on the caller's closure.
  const onServerChangedRef = useRef(onServerChanged);
  useEffect(() => {
    onServerChangedRef.current = onServerChanged;
  }, [onServerChanged]);

  // Phase 39 (UI-WR-03, UI-IN-06): one server change at a time. The flag is a ref, not state, so a
  // second click in the same tick (before any re-render) is refused too, and it is taken before an
  // action opens its confirm: a queued second confirm would run after the first change finished.
  // Read-only calls (load, checkDomain, the probe inside replaceForeign) never take it.
  const inFlightRef = useRef(false);
  // Counts the actions: an answer that was asked for before one began describes the server as it
  // was, and must not cover what the action left.
  const turnRef = useRef(0);
  const exclusive = useCallback(async (action: () => Promise<void>) => {
    if (inFlightRef.current) return;
    inFlightRef.current = true;
    turnRef.current += 1;
    try {
      await action();
    } finally {
      inFlightRef.current = false;
    }
  }, []);

  // One place builds what the user sees for a failed MTProto action. The typed SSH
  // password, host and user are scrubbed by exact value, so neither the activity-log line
  // nor the copied detail can carry them (D-29). A known backend code keeps its own sentence.
  const present = useCallback(
    (e: unknown, actionKey: string): PresentedError => {
      const raw = formatError(e);
      const secrets = [password, host, user];
      const base = presentErr(e, actionKey, { secrets });
      const known = lookupMtProtoError((k) => t(k), raw);
      if (known === null) return base;
      // A bare code says nothing the sentence does not; a payload is worth copying.
      const detail = raw.trim() === raw.split("|")[0] ? undefined : redactErrorDetail(raw, secrets);
      return detail ? { text: known, detail } : { text: known };
    },
    [presentErr, t, password, host, user],
  );

  const pushError = useCallback(
    (p: PresentedError) => {
      if (p.detail) pushSuccess(p.text, "error", { detail: p.detail });
      else pushSuccess(p.text, "error");
    },
    [pushSuccess],
  );

  // ── Load status from server (per D-08) ──
  // `silent` is for the re-read after an action that already changed the card (39-43): the last
  // known status stays on screen instead of dropping to «Проверка состояния…».
  // `read` is for the actions themselves and returns what the server answered, null when there is
  // nothing new to show. `load` is for everybody else: what an action is changing at that moment
  // is not worth reading, the action shows the result when it ends.
  const leftRef = useLeftRef();
  const read = useCallback(async (options?: { silent?: boolean }): Promise<MtProtoStatus | null> => {
    if (leftRef.current) return null;
    const silent = options?.silent === true;
    const turn = turnRef.current;
    if (!silent) setLoading(true);
    setError(null);
    try {
      const s = await invoke<MtProtoStatus>("mtproto_get_status", { host, port, user, password, keyPath });
      if (turn !== turnRef.current) return null;
      setStatus(s);
      // Persist to localStorage per MTPROTO-06. Only a SUCCESSFUL probe is
      // authoritative: if it reports not-installed, saveCache clears the cache.
      saveCache(host, s);
      return s;
    } catch {
      // E-13 (09-08): a transient SSH hiccup (channel failure, timeout) is
      // indistinguishable from "telemt genuinely not installed". Previously the
      // catch persisted `notInstalled` via saveCache → removeItem, nuking the
      // cached proxy_link and showing «Не установлен» for an installed proxy.
      // Fix: on error, do NOT touch the cache and do NOT overwrite the
      // rehydrated status — keep the last-known cached state. Only the SUCCESS
      // path above is allowed to clear the cache. We swallow the error (no
      // red toast) because the cached link is still the user's best guess.
      return null;
    } finally {
      if (!silent) setLoading(false);
      setStatusSettled(true);
    }
  }, [host, port, user, password, keyPath, leftRef]);
  const load = useCallback(
    async (options?: { silent?: boolean }): Promise<void> => {
      if (!inFlightRef.current) await read(options);
    },
    [read],
  );

  // Auto-load on sshParams change (per D-08)
  useEffect(() => { void load(); }, [load]);

  // Link polling (Phase 17.1, G-39-51). Telemt can take up to 30 s to learn its public IP, so
  // after an install of the app's own proxy the tg:// link may arrive after the install call
  // returned. While that proxy is running without a link, ask again every 3 s, 20 times at most.
  // Two limits keep the window steady:
  //  - A foreign or legacy proxy tells its link at once or not at all: nothing to wait for. The
  //    same holds for WEB: its link is made from the settings, and with MTProto off there is no other.
  //  - An answer read while an action runs describes a half-changed server. It is dropped; the
  //    action sets the final status itself when it ends.
  useEffect(() => {
    if (!status?.installed || !status?.active) return;
    if (!status.managedByUs || status.legacyMtproxy || !status.mtprotoOn) return;
    if (status.proxy_link && status.proxy_link.length > 0) return;
    let cancelled = false;
    let attempts = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const later = () => {
      if (!cancelled) timer = setTimeout(() => void tick(), 3000);
    };
    const tick = async () => {
      if (cancelled) return;
      if (inFlightRef.current) {
        later(); // an action runs: do not ask, and do not count this tick
        return;
      }
      attempts += 1;
      if (attempts > 20) return; // 20 × 3s = 60s max polling
      try {
        const s = await invoke<MtProtoStatus>("mtproto_get_status", {
          host, port, user, password, keyPath,
        });
        if (cancelled) return;
        if (!inFlightRef.current) {
          setStatus(s);
          saveCache(host, s);
          if (s.proxy_link && s.proxy_link.length > 0) return; // got link — stop
        }
      } catch {
        // best-effort polling; ignore transient errors
      }
      later();
    };
    timer = setTimeout(() => void tick(), 3000);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [status?.installed, status?.active, status?.managedByUs, status?.legacyMtproxy, status?.mtprotoOn, status?.proxy_link, host, port, user, password, keyPath]);

  // ── Listen for install step events ──
  // The event carries only the step and its status. An old MTProxy is named before the install
  // (card and window, G-39-36), so no step message is turned into a banner afterwards.
  useEffect(() => {
    if (!installing) return;
    const unlisten = listen<MtProtoInstallStep>("mtproto-install-step", (event) => {
      const { step, status: stepSt } = event.payload;
      const idx = STEP_INDEX[step] ?? 0;
      setCurrentStep(idx);
      if (stepSt === "error") {
        setStepStatus("error");
      } else if (stepSt === "done" && step === "complete") {
        setStepStatus("completed");
      } else {
        setStepStatus("active");
      }
    });
    return () => { unlisten.then(fn => fn()); };
  }, [installing]);

  // ── Install (per D-01, D-02, MTPROTO-01, MTPROTO-02) ──
  const runInstall = async (mtprotoPort: number) => {
    setInstalling(true);
    setCurrentStep(0);
    setStepStatus("active");
    setError(null);
    setChangeFailure(null);
    try {
      // NOTE: param name is mtprotoPort (camelCase) which Tauri serde maps to mtproto_port (snake_case) on Rust side
      const result = await invoke<MtProtoStatus>("mtproto_install", {
        host, port, user, password, keyPath,
        mtprotoPort: mtprotoPort,
        // D-05: only the kept recommendation is sent; otherwise the server default stays.
        ...(installTlsDomain ? { tlsDomain: installTlsDomain } : {}),
      });
      setStatus(result);
      // R2-UI-WR-01: a fresh install replaces the proxy a failed upgrade described.
      setUpgradeFailure(null);
      setInstalling(false);
      // Persist to localStorage per MTPROTO-06
      saveCache(host, result);
      pushSuccess(t("server.service.mtproto.snack.installed"));
      // UI-WR-05: a fresh install clears the Overview mark "connection fix available".
      onServerChangedRef.current?.();
    } catch (e) {
      const msg = formatError(e);
      setInstalling(false);
      // What is on the server now decides what the window offers next. The read clears `error`
      // when it starts, so it runs before the error below is set.
      void read({ silent: true });
      // UAT 2026-05-20 — explicit cancel is NOT an error: don't set error state,
      // don't show a red toast. The user knowingly cancelled; we just reset UI.
      if (msg.includes(CANCELLED)) {
        pushSuccess(t("server.service.mtproto.snack.cancelled"));
        return;
      }
      const presented = present(e, "server.service.mtproto.snack.install_error");
      setError(presented);
      pushError(presented);
    }
  };

  // ── MTProto, WEB or both (phase 47) ──
  // One command installs the proxy with the wanted kinds or gives an installed one other kinds. The
  // server reports its steps; the window shows them as a list when there is more to do than to
  // write settings. The status is read when the run is over, however it ended: a step that was
  // finished stays. Neither a link nor anything typed is logged (D-29).
  const [change, setChange] = useState<ProxyChange | null>(null);
  const [changeFailure, setChangeFailure] = useState<PresentedError | null>(null);

  const runSetKinds = async (
    kinds: ProxyKinds,
    start: { pressed?: ProxyKind; port?: number | null },
  ) => {
    if (!status) return;
    const isNew = !status.installed;
    const worked = status.mtprotoOn || status.web.on;
    const needs = kinds.web ? status.web.needs : [];
    const needed = needsKey(needs);
    // The install window says the same next to its button, so there the button is the consent.
    if (!isNew && needed) {
      const ok = await confirm({
        title: t("server.service.mtproto.web.confirm_title"),
        message: t(`server.service.mtproto.web.needs.${needed}`),
        variant: "warning",
        confirmText: t("server.service.mtproto.web.confirm_action"),
      });
      if (!ok) return;
    }
    const planned = planSteps(status, kinds);
    const reports: StepReports = {};
    let long = false;
    const show = () => {
      const steps = stepRows(planned, reports);
      long ||= isLongChange(steps);
      setChange({ kinds, pressed: start.pressed, long, steps });
    };
    show();
    setError(null);
    setChangeFailure(null);
    let unlisten: (() => void) | null = null;
    try {
      // Registered before the call so no early step is missed.
      unlisten = await listen<{ step: string; status: ChangeStepStatus }>("telegram-proxy-step", (event) => {
        const { step, status: reported } = event.payload;
        if (!isProxyStep(step)) return;
        reports[step] = reported;
        show();
      });
    } catch {
      // no listener: the list stays as it was planned, and the change runs all the same
    }
    const finished = () => PROXY_STEPS.filter((step) => reports[step] === "done");
    // The website and the server program restart the VPN: a session through it is dead.
    const readResult = async () => {
      if (needs.length > 0 || reports.program || reports.site) await resetSshPool();
      return read({ silent: true });
    };
    try {
      await invoke("telegram_proxy_set", {
        host, port, user, password, keyPath,
        mtproto: kinds.mtproto,
        web: kinds.web,
        // The port and the domain are MTProto's, and an installed proxy keeps both.
        ...(isNew && kinds.mtproto
          ? { mtprotoPort: start.port, ...(installTlsDomain ? { tlsDomain: installTlsDomain } : {}) }
          : {}),
      });
      // Changed, but not read: the window must not go on showing what was before.
      if (!(await readResult())) setStatus(null);
      setUpgradeFailure(null);
      pushSuccess(
        t(
          start.pressed
            ? `server.service.mtproto.snack.${start.pressed}_${kinds[start.pressed] ? "on" : "off"}`
            : "server.service.mtproto.snack.installed",
        ),
      );
      onServerChangedRef.current?.({ site: Boolean(reports.site) });
    } catch (e) {
      const raw = formatError(e);
      await readResult();
      if (raw.includes(CANCELLED)) {
        const say = (key: string) => t(key);
        const stayed = stayedText(say, finished());
        const said = isNew
          ? t("server.service.mtproto.snack.cancelled") + (stayed ? "." : "")
          : `${t("server.service.mtproto.change.cancelled")} ${asBeforeText(say, worked)}`;
        pushSuccess([said, stayed].filter(Boolean).join(" "));
      } else {
        const action = isNew
          ? "server.service.mtproto.snack.install_error"
          : "server.service.mtproto.change.error";
        const base = present(e, action);
        const loginText = (code: string) => {
          const { text } = presentError(code, t, action);
          return text === t(action) ? null : text;
        };
        const text = changeErrorText((key) => t(key), raw, { kinds, isNew, worked, done: finished() }, loginText);
        const stayed = stayedText((key) => t(key), finished());
        // An error nobody has a sentence for: the general one stands without a full stop.
        setChangeFailure({ ...base, text: text ?? (stayed ? `${base.text}. ${stayed}` : base.text) });
      }
      // A step that began may have changed the server, also when nobody saw it end.
      if (Object.keys(reports).some((step) => step !== "check")) {
        onServerChangedRef.current?.({ site: Boolean(reports.site) });
      }
    } finally {
      unlisten?.();
      setChange(null);
    }
  };

  /** Moves one switch of an installed proxy. */
  const changeKinds = (kinds: ProxyKinds, pressed: ProxyKind) =>
    exclusive(() => runSetKinds(kinds, { pressed }));

  /** `mtprotoPort` is null for a proxy without MTProto: then it has WEB. */
  const install = (mtprotoPort: number | null, web = false) =>
    exclusive(() =>
      mtprotoPort === null || web
        ? runSetKinds({ mtproto: mtprotoPort !== null, web }, { port: mtprotoPort })
        : runInstall(mtprotoPort),
    );

  /** Closes the notice about a change that did not finish. */
  const dismissFailure = useCallback(() => {
    setChangeFailure(null);
    setError(null);
  }, []);

  // ── Cancel install (UAT 2026-05-20) ──
  // Sets the AppState flag; the next exec_command checkpoint inside
  // server_mtproto.rs returns "MTPROTO_INSTALL_CANCELLED", which the catch
  // above swallows quietly. Safe to call multiple times.
  const cancelInstall = useCallback(async () => {
    try {
      await invoke("mtproto_cancel_install");
    } catch {
      /* noop — best-effort */
    }
  }, []);

  // ── Start / Stop (UAT 2026-05-21) ──
  // Toggle the systemd unit without uninstalling. Both backend verbs
  // re-read full MtProtoStatus before returning, so we can update local
  // state directly without a follow-up load() call.
  const [toggling, setToggling] = useState(false);
  const runStart = useCallback(async () => {
    setToggling(true);
    setError(null);
    setChangeFailure(null);
    try {
      const s = await invoke<MtProtoStatus>("mtproto_start", {
        host, port, user, password, keyPath,
      });
      setStatus(s);
      saveCache(host, s);
      if (s.active) {
        pushSuccess(t("server.service.mtproto.snack.started"));
      } else {
        // Service didn't reach 'active' after 6 retries — point user at journal.
        pushSuccess(t("server.service.mtproto.snack.start_failed"), "error");
      }
    } catch (e) {
      const presented = present(e, "server.service.mtproto.snack.start_error");
      setError(presented);
      pushError(presented);
    } finally {
      setToggling(false);
    }
  }, [host, port, user, password, keyPath, pushSuccess, t, present, pushError]);

  const start = useCallback(() => exclusive(runStart), [exclusive, runStart]);

  const runStop = useCallback(async () => {
    setToggling(true);
    setError(null);
    setChangeFailure(null);
    try {
      const s = await invoke<MtProtoStatus>("mtproto_stop", {
        host, port, user, password, keyPath,
      });
      setStatus(s);
      saveCache(host, s);
      pushSuccess(t("server.service.mtproto.snack.stopped"));
    } catch (e) {
      const presented = present(e, "server.service.mtproto.snack.stop_error");
      setError(presented);
      pushError(presented);
    } finally {
      setToggling(false);
    }
  }, [host, port, user, password, keyPath, pushSuccess, t, present, pushError]);

  const stop = useCallback(() => exclusive(runStop), [exclusive, runStop]);

  // ── Connection fix switch (Phase 39, D-06) ──
  // Switches only the firewall fix; the proxy, its port, secret and links stay as they are, so
  // there is no confirm. `status` changes only from the server's answer, which keeps the switch
  // where it was when the call fails. Errors go through `present`: scrubbed log line, no link.
  const [fixBusy, setFixBusy] = useState(false);
  const runSetFix = useCallback(
    async (enabled: boolean) => {
      setFixBusy(true);
      setChangeFailure(null);
      try {
        const s = await invoke<MtProtoStatus>("mtproto_set_fix", {
          host, port, user, password, keyPath, enabled,
        });
        setStatus(s);
        saveCache(host, s);
        pushSuccess(
          t(enabled ? "server.service.mtproto.snack.fix_on" : "server.service.mtproto.snack.fix_off"),
        );
      } catch (e) {
        pushError(present(e, "server.service.mtproto.snack.fix_error"));
      } finally {
        setFixBusy(false);
      }
    },
    [host, port, user, password, keyPath, pushSuccess, t, present, pushError],
  );
  const setFixEnabled = useCallback(
    (enabled: boolean) => exclusive(() => runSetFix(enabled)),
    [exclusive, runSetFix],
  );

  // ── Upgrade of an app-installed proxy (Phase 39, D-07, D-08, D-24) ──
  // One click is the consent, so there is no confirm. The server restores the previous proxy on
  // any failed step; the code that comes back names the failed part, which `classifyUpgradeError`
  // turns into a failure kind for the notice. Errors go through `present` (code-only log line,
  // scrubbed detail); neither the link nor the secret ever leaves this hook (D-29).
  const [upgradeBusy, setUpgradeBusy] = useState(false);
  const [upgradeStep, setUpgradeStep] = useState<MtProtoUpgradeStep | null>(null);
  const [upgradeFailure, setUpgradeFailure] = useState<MtProtoUpgradeFailure | null>(null);

  // A dropped connection leaves a dead session in the shared pool; closing it makes the next
  // call connect afresh. Not `ssh_disconnect_server`: that one is for leaving the server and ends the
  // reads of the other cards for good. Errors are ignored: the pool reconnects on the next call anyway.
  const resetSshPool = useCallback(async () => {
    try {
      await invoke("ssh_drop_connection");
    } catch {
      // nothing to close
    }
  }, []);

  const runUpgrade = useCallback(async () => {
    setUpgradeBusy(true);
    setUpgradeStep(null);
    setUpgradeFailure(null);
    setError(null);
    setChangeFailure(null);
    let unlisten: (() => void) | null = null;
    try {
      // Registered before the call so no early step is missed. Progress is cosmetic: if the
      // listener cannot be set up the upgrade still runs.
      unlisten = await listen<MtProtoUpgradeStep>("mtproto-upgrade-step", (event) => {
        setUpgradeStep({ step: event.payload.step, status: event.payload.status });
      });
    } catch {
      // no listener: the bar stays at its first step
    }
    try {
      const s = await invoke<MtProtoStatus>("mtproto_upgrade", { host, port, user, password, keyPath });
      setStatus(s);
      saveCache(host, s);
      pushSuccess(t("server.service.mtproto.upgrade.success"));
      onServerChangedRef.current?.();
    } catch (e) {
      const raw = formatError(e);
      const presented = present(e, "server.service.mtproto.snack.upgrade_error");
      const failure = classifyUpgradeError(raw, redactErrorDetail(raw, [password, host, user]));
      // UI-WR-04: whatever failed, the card may no longer match the server (the restore may be
      // what failed, or the connection dropped mid-swap), so read it again. read() clears `error`
      // when it starts, which is why it runs before the error below is set; it never touches
      // `upgradeFailure`, so the banner stays. The re-read is silent (39-43): the card keeps the
      // last status instead of sticking at «Проверка состояния…». After a lost connection the
      // pooled session is dead, so it is closed first and the re-read opens a fresh one.
      if (failure?.partKey === "connection") await resetSshPool();
      void read({ silent: true });
      if (failure) {
        setUpgradeFailure(failure);
        // Even the way back failed: the Overview mark must follow what the server really has.
        if (failure.kind === "restore_failed") onServerChangedRef.current?.();
      } else {
        setError(presented);
        pushError(presented);
      }
    } finally {
      unlisten?.();
      setUpgradeStep(null);
      setUpgradeBusy(false);
    }
  }, [host, port, user, password, keyPath, pushSuccess, t, present, pushError, read, resetSshPool]);
  const upgrade = useCallback(() => exclusive(runUpgrade), [exclusive, runUpgrade]);

  // D-24: the forced path replaces the proxy with a fresh one (new secret, old links die). It
  // runs only after the user confirms the danger dialog; cancel, Escape and backdrop do nothing.
  const runForceReinstall = useCallback(async () => {
    const ok = await confirm({
      title: t("server.service.mtproto.upgrade.force.dialog_title"),
      message: t("server.service.mtproto.upgrade.force.dialog_message"),
      variant: "danger",
      confirmText: t("server.service.mtproto.upgrade.force.button"),
    });
    if (!ok || !status) return;
    setUpgradeBusy(true);
    setUpgradeStep({ step: "reinstall", status: "running" });
    setUpgradeFailure(null);
    setError(null);
    setChangeFailure(null);
    try {
      const s = await invoke<MtProtoStatus>("mtproto_reinstall_clean", {
        host, port, user, password, keyPath,
        mtprotoPort: status.port,
        tlsDomain: status.tlsDomain || undefined,
      });
      setStatus(s);
      saveCache(host, s);
      pushSuccess(t("server.service.mtproto.upgrade.force_success"));
      onServerChangedRef.current?.();
    } catch (e) {
      const presented = present(e, "server.service.mtproto.snack.upgrade_error");
      setError(presented);
      pushError(presented);
      // The server restores the previous proxy when the clean install fails, but the answer may
      // have been lost on the way: show what the server really has.
      void read({ silent: true });
    } finally {
      setUpgradeStep(null);
      setUpgradeBusy(false);
    }
  }, [confirm, status, host, port, user, password, keyPath, pushSuccess, t, present, pushError, read]);
  const forceReinstall = useCallback(() => exclusive(runForceReinstall), [exclusive, runForceReinstall]);

  // ── Fake-TLS domain check (Phase 39, D-05) ──
  // Runs when the modal opens (new install, or an app-installed proxy). The reply says whether
  // the domain works for iPhone; a failed or slow check is "unknown" and never blocks anything.
  // The domain and the reply stay in this state only: nothing is written to the activity log.
  const [domainCheck, setDomainCheck] = useState<DomainCheck | null>(null);
  const [domainChoice, setDomainChoice] = useState<DomainChoice>("suggested");
  const checkSeq = useRef(0);
  // The recommended domain goes into a new install only when the check found the server own
  // domain unsupported and the user kept the recommendation; otherwise no domain is sent (the
  // install above reads this at call time).
  const installTlsDomain =
    domainCheck?.result === "unsupported" && domainChoice === "suggested" && domainCheck.suggestedDomain
      ? domainCheck.suggestedDomain
      : undefined;

  const checkDomain = useCallback(async () => {
    const seq = ++checkSeq.current;
    setDomainCheck((prev) => ({
      result: "checking",
      domain: prev?.domain ?? "",
      suggestedDomain: prev?.suggestedDomain ?? "",
      isIp: prev?.isIp ?? false,
    }));
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const reply = await Promise.race([
        invoke<{ domain: string; result: string; suggestedDomain: string; isIp: boolean }>(
          "mtproto_check_domain",
          { host, port, user, password, keyPath },
        ),
        new Promise<null>((resolve) => {
          timer = setTimeout(() => resolve(null), DOMAIN_CHECK_TIMEOUT_MS);
        }),
      ]);
      if (seq !== checkSeq.current) return;
      if (reply === null) throw new Error("timeout");
      setDomainCheck({
        result: reply.result === "supported" || reply.result === "unsupported" ? reply.result : "unknown",
        domain: reply.domain,
        suggestedDomain: reply.suggestedDomain,
        isIp: reply.isIp,
      });
      setDomainChoice("suggested");
    } catch {
      if (seq !== checkSeq.current) return;
      setDomainCheck((prev) => ({
        result: "unknown",
        domain: prev?.domain ?? "",
        suggestedDomain: prev?.suggestedDomain ?? "",
        isIp: prev?.isIp ?? false,
      }));
    } finally {
      clearTimeout(timer);
    }
  }, [host, port, user, password, keyPath]);

  // ── Domain change of an installed proxy (D-05, one-way, owner-settled) ──
  // The domain sits in every tg:// link, so only a clean reinstall can change it and every old
  // link dies. It runs only after the danger dialog; cancel, Escape and backdrop do nothing.
  const [domainBusy, setDomainBusy] = useState(false);
  const [foreignBusy, setForeignBusy] = useState(false);
  // Index of the step the running reinstall or replacement reports (null while none runs).
  const [reinstallStep, setReinstallStep] = useState<number | null>(null);

  // Both actions run the install pipeline on the server and report through the same event.
  const reinstalling = domainBusy || foreignBusy;
  useEffect(() => {
    if (!reinstalling) return;
    let cancelled = false;
    const unlisten = listen<MtProtoInstallStep>("mtproto-install-step", (event) => {
      if (cancelled) return;
      setReinstallStep(STEP_INDEX[event.payload.step] ?? 0);
    });
    return () => {
      cancelled = true;
      void unlisten.then((fn) => fn()).catch(() => {});
    };
  }, [reinstalling]);

  const runReinstallWithDomain = useCallback(async () => {
    const suggested = domainCheck?.suggestedDomain;
    if (!suggested || !status) return;
    const ok = await confirm({
      title: t("server.service.mtproto.domain.change.dialog_title"),
      message: t("server.service.mtproto.domain.change.dialog_message"),
      variant: "danger",
      confirmText: t("server.service.mtproto.domain.change.confirm"),
    });
    if (!ok) return;
    setDomainBusy(true);
    setError(null);
    setChangeFailure(null);
    try {
      const s = await invoke<MtProtoStatus>("mtproto_reinstall_clean", {
        host, port, user, password, keyPath,
        mtprotoPort: status.port,
        tlsDomain: suggested,
      });
      setStatus(s);
      // R2-UI-WR-01: the clean install replaced the proxy a failed upgrade described.
      setUpgradeFailure(null);
      saveCache(host, s);
      pushSuccess(t("server.service.mtproto.domain.change.success"));
      onServerChangedRef.current?.();
      void checkDomain();
    } catch (e) {
      const presented = present(e, "server.service.mtproto.domain.change.error");
      setError(presented);
      pushError(presented);
      // The server restores the previous proxy when the clean install fails, but the answer may
      // have been lost on the way: show what the server really has.
      void read();
    } finally {
      setReinstallStep(null);
      setDomainBusy(false);
    }
  }, [domainCheck, status, confirm, host, port, user, password, keyPath, pushSuccess, t, present, pushError, read, checkDomain]);
  const reinstallWithDomain = useCallback(
    () => exclusive(runReinstallWithDomain),
    [exclusive, runReinstallWithDomain],
  );

  // ── Replacing a proxy the app did not install (Phase 39, D-09) ──
  // Step one is a read-only probe; the dialog variant follows what it found. Only the confirm
  // calls `mtproto_replace_foreign`. A config that could not be read means a fresh secret and
  // new links (danger dialog); a readable one keeps port, key and domain (warning dialog). The
  // official MTProxy (G-39-36) is never carried over: its dialog names it and says the old links
  // stop working. The backend puts the new proxy on the old port, 8443 when that is not known.
  const runReplaceForeign = useCallback(async () => {
    setForeignBusy(true);
    setError(null);
    setChangeFailure(null);
    try {
      let probe: ForeignProbe;
      try {
        probe = await invoke<ForeignProbe>("mtproto_probe_foreign", { host, port, user, password, keyPath });
      } catch (e) {
        pushError(present(e, "server.service.mtproto.foreign.probe_error"));
        return;
      }
      if (!probe.installed || probe.managedByUs) {
        // Nothing foreign there any more (the card was stale): show the real state, ask nothing.
        void read();
        return;
      }
      const parts = [
        probe.legacyMtproxy
          ? t("server.service.mtproto.foreign.legacy.message", { port: probe.port > 0 ? probe.port : 8443 })
          : probe.readable
            ? t("server.service.mtproto.foreign.readable.message", { port: probe.port })
            : t("server.service.mtproto.foreign.unreadable.message"),
      ];
      if (!probe.legacyMtproxy) {
        if (probe.mekoRules) parts.push(t("server.service.mtproto.foreign.meko_rules"));
        if (probe.mekoSysctl) parts.push(t("server.service.mtproto.foreign.meko_sysctl"));
        if (probe.hasMssOrSynlimit) parts.push(t("server.service.mtproto.foreign.limits_not_carried"));
      }
      const variantKey = probe.readable ? "readable" : "unreadable";
      const ok = await confirm({
        title: probe.legacyMtproxy
          ? t("server.service.mtproto.foreign.legacy.dialog_title")
          : t(`server.service.mtproto.foreign.${variantKey}.dialog_title`),
        message: parts.join(" "),
        variant: probe.readable && !probe.legacyMtproxy ? "warning" : "danger",
        confirmText: probe.legacyMtproxy
          ? t("server.service.mtproto.foreign.legacy.confirm")
          : t(`server.service.mtproto.foreign.${variantKey}.confirm`),
      });
      if (!ok) return;
      try {
        const s = await invoke<MtProtoStatus>("mtproto_replace_foreign", { host, port, user, password, keyPath });
        setStatus(s);
        // R2-UI-WR-01: the replacement fixed the server another way.
        setUpgradeFailure(null);
        saveCache(host, s);
        pushSuccess(
          t(probe.readable && !probe.legacyMtproxy
            ? "server.service.mtproto.foreign.replaced_kept"
            : "server.service.mtproto.foreign.replaced_new"),
        );
        onServerChangedRef.current?.();
      } catch (e) {
        if (formatError(e).startsWith("MTPROTO_PORT_RESERVED")) {
          // The server was not changed; "choose another port" would be wrong advice here.
          pushSuccess(t("server.service.mtproto.foreign.port_reserved"), "error");
        } else {
          const presented = present(e, "server.service.mtproto.foreign.replace_error");
          setError(presented);
          pushError(presented);
          // A started replacement may have changed the server: show what it really has.
          void read();
        }
      }
    } finally {
      setReinstallStep(null);
      setForeignBusy(false);
    }
  }, [confirm, host, port, user, password, keyPath, pushSuccess, t, present, pushError, read]);
  const replaceForeign = useCallback(() => exclusive(runReplaceForeign), [exclusive, runReplaceForeign]);

  // ── Uninstall (per D-10, D-11, MTPROTO-08) ──
  const runUninstall = async () => {
    const ok = await confirm({
      title: t("server.service.mtproto.confirm_uninstall_title"),
      message: t("server.service.mtproto.confirm_uninstall_message"),
      variant: "warning",
      // §K CONF-04 (09-08): action-verb confirm label so the dialog does not
      // fall back to a generic «Подтвердить» on a destructive action.
      confirmText: t("server.service.mtproto.confirm_uninstall_action"),
    });
    if (!ok) return;
    await doUninstall();
  };
  const requestUninstall = () => exclusive(runUninstall);

  const doUninstall = async () => {
    setUninstalling(true);
    setError(null);
    setChangeFailure(null);
    try {
      await invoke("mtproto_uninstall", { host, port, user, password, keyPath });
      // The window offers a new install next, and only the server says whether WEB can be part of it.
      if (!(await read({ silent: true }))) {
        const notInstalled: MtProtoStatus = {
          installed: false,
          active: false,
          port: 0,
          secret: "",
          proxy_link: "",
          mtprotoOn: false,
          ...NO_SERVER_FACTS,
        };
        setStatus(notInstalled);
        // Clear localStorage cache per MTPROTO-06
        saveCache(host, notInstalled);
      }
      // R2-UI-WR-01: a "could not restore" card about a proxy that is gone would offer a button
      // that acts on a server with no proxy.
      setUpgradeFailure(null);
      pushSuccess(t("server.service.mtproto.snack.uninstalled"));
      // UI-WR-05: without the proxy the Overview mark "connection fix available" must go.
      onServerChangedRef.current?.();
    } catch (e) {
      const presented = present(e, "server.service.mtproto.snack.uninstall_error");
      setError(presented);
      pushError(presented);
    } finally {
      setUninstalling(false);
    }
  };

  // Phase 39 (UI-WR-03): one server change at a time. Every running change, whichever control
  // started it, turns the other controls off and holds the window open.
  const anyBusy =
    installing ||
    change !== null ||
    uninstalling ||
    toggling ||
    fixBusy ||
    upgradeBusy ||
    domainBusy ||
    foreignBusy;

  // ── Translated step labels ──
  const steps = INSTALL_STEPS.map(s => ({ key: s.key, label: t(s.labelKey) }));

  return {
    status,
    loading,
    statusSettled,
    error,
    installing,
    uninstalling,
    toggling,
    fixBusy,
    anyBusy,
    change,
    changeFailure,
    changeKinds,
    dismissFailure,
    setFixEnabled,
    upgradeBusy,
    upgradeStep,
    upgradeFailure,
    upgrade,
    forceReinstall,
    domainCheck,
    domainChoice,
    setDomainChoice,
    installTlsDomain,
    checkDomain,
    reinstallWithDomain,
    domainBusy,
    foreignBusy,
    replaceForeign,
    reinstallStep,
    currentStep,
    stepStatus,
    steps,
    load,
    install,
    cancelInstall,
    start,
    stop,
    requestUninstall,
    sshParams,
  };
}

export type MtProtoState = ReturnType<typeof useMtProtoState>;
