import { useCallback, useEffect, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { HelpCircle, FolderOpen } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { Input } from "../../shared/ui/Input";
import { PasswordInput } from "../../shared/ui/PasswordInput";
import { Toggle } from "../../shared/ui/Toggle";
import { Button } from "../../shared/ui/Button";
import { ActionRow, type ActionRowItem } from "../../shared/ui/ActionRow";
import { UnsavedChangesNote } from "../../shared/ui/UnsavedChangesNote";
import { IconButton } from "../../shared/ui/IconButton";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { Tooltip } from "../../shared/ui/Tooltip";
import { NumberInput } from "../../shared/ui/NumberInput";
import { DnsUpstreamsInput } from "../server/DnsUpstreamsInput";
import { isLiveStatus, useSettingsState } from "../settings/useSettingsState";
import { useErrorReporter } from "../../shared/ui/SnackBarContext";
import { lanAllowed, withLanAllowed } from "../../shared/utils/lanRoutes";
import { askPasswordProblem, type PasswordProblem } from "../../shared/hooks/useEndpointPasswordProblem";
import { useSessionOverrides } from "../../shared/hooks/useSessionOverrides";
import { useOpenEditorDraft } from "../../shared/hooks/useOpenEditorDraft";
import { placeFocus } from "../../shared/hooks/usePointerPresence";
import { useConfirm } from "../../shared/ui/useConfirm";
import { SessionNote } from "./SessionNote";
// (validateListenAddress import removed with the SOCKS5 address field — TUN-only now)
import type { VpnStatus, VpnConfig } from "../../shared/types";

/**
 * `ConfigEditView` (production, Phase 11 Plan 11-06) — the per-config settings modal.
 *
 * It is the real component behind the «Изменить» overflow action on a `ConfigCard`. It
 * reuses the existing `useSettingsState` hook SCOPED to the SELECTED config's `.toml`
 * path (the hook already reads/writes `read_client_config`/`save_client_config` by
 * `configPath`) and folds the four inline settings sections
 * (Connection/Tunnel/Security/Network) into ONE flat field list — no accordion, no
 * «Дополнительно» disclosure (the design retired the disclosure, connection.md
 * §ConfigEditView).
 *
 * Composition (top→bottom, mirrors the story-tier `ConfigEditView.stories.tsx` and
 * connection.md):
 *   - header: «Настройки конфигурации» h2 + config name + active/inactive flag + corner ×
 *   - read-only credentials (server address / login / password: dots until the eye is clicked, D-29 / 37.2 D-13)
 *   - Protocol segment (HTTP/2 | HTTP/3)
 *   - MTU (TUN listener parameter)
 *   - Kill Switch / Anti-DPI / Post-Quantum / IPv6 toggles (flat, one benefit line + «?» each)
 *   - DnsUpstreamsInput
 *   - read-only config file path + «Открыть папку»
 *   - footer (pinned, Phase 37 D-18): [unsaved note] Отмена / Сохранить / Сохранить и переподключить
 *
 * «Сохранить» only writes the profile (D-04). «Сохранить и переподключить» is offered only for the
 * ACTIVE connection while the VPN is `connected` and the change reaches the tunnel (D-19); a
 * non-active connection and a name-only change never show it.
 *
 * States: validation-error (bad MTU → inline), load-error (ErrorBanner instead of the form; the
 * footer holds only «Отмена», NO retry — re-reading a corrupt file is pointless),
 * first-connect-locked (save disabled while the first handshake runs), saving (spinner on the
 * clicked button, close/save blocked).
 *
 * Password rule (D-29, T-10, 37.2 D-13/D-15): the field is a masked placeholder by default and
 * stays `disabled` / read-only (server data, not editable here). The real value is read ONLY
 * when the user clicks the eye, through the reveal command; it is never logged, never
 * put in an error report, and dropped on the next click, on close and on a profile switch.
 * The view data from `read_client_config` carries no password at all.
 */

// The fixed dots shown while the password is hidden: they say «a password is set» without the
// value being in the DOM. The real value replaces them only after an eye click returned it
// (37.2 D-13, see the header rule) and only while the view is open for the same profile.
const MASKED_PASSWORD_PLACEHOLDER = "••••••••••";

// The eye's read sequence. `value` is only set while `status` is "shown"; `path` ties it to one
// profile. Nothing outside this state ever holds the secret. `line` is what the line under the
// field holds: once a note («not saved», «could not read») has appeared there, the line keeps its
// height for as long as the view shows this profile. It keeps the note while the next read runs
// and goes blank, not away, when a value is shown or hidden, so nothing below the field moves.
interface PasswordReveal {
  status: "hidden" | "loading" | "shown" | "empty" | "error";
  value: string | null;
  path: string;
  line: "empty" | "error" | "blank" | null;
}
const REVEAL_HIDDEN: PasswordReveal = { status: "hidden", value: null, path: "", line: null };
// Holds the line's height without words: a non-breaking space keeps the helper paragraph one line tall.
const BLANK_HELPER_LINE = " ";

const MTU_MIN = 576;
const MTU_MAX = 9000;

export interface ConfigEditViewProps {
  /** Open/close — keep the modal MOUNTED across close so its exit animation plays. */
  isOpen: boolean;
  onClose: () => void;
  /** The selected config's `.toml` path on disk — `useSettingsState` reads/writes it. */
  configPath: string;
  /** Manifest id of the config. «Открыть папку» sends it to Rust, which resolves the folder. */
  configId: string;
  /** Display name of the config (header) + active/inactive pill. */
  configName: string;
  /** F26: drives the save LABEL («Сохранить и переподключить» vs «Сохранить») — derived
   *  from whether THIS is the active config, not from the live save mode. */
  isActiveConfig: boolean;
  /** The live VPN status (only meaningful when isActiveConfig). Used to gate the
   *  first-connect-lock and to decide whether a save reconnects. */
  status: VpnStatus;
  /** Reconnect the active tunnel after a save (the manual-reconnect path). No-op for an
   *  inactive config. */
  onReconnect: () => Promise<void>;
  /** Called after a successful save so the caller can re-summarise the card / refresh the
   *  manifest entry (name/host may have changed). */
  onConfigChange?: (config: VpnConfig) => void;
  /**
   * Phase 14 (D-13): a seamless A→B switch is in flight (App-owned FE-only flag, threaded
   * App→ConnectionPanel→here). While it is true AND this is the ACTIVE config, the save is LOCKED —
   * «Сохранить и переподключить» would fire a competing reconnect that races the in-flight swap.
   * An INACTIVE-config edit does not touch the live tunnel, so its save stays enabled. Re-enables
   * atomically when the single App flag flips on settle (no per-control timer).
   */
  isSwitching?: boolean;
  /**
   * G-30.1-01 (30.1 UAT, T-14): this config's `.toml` has been deleted from disk while the modal
   * was open — established by `useConfigFileGone` in `ConnectionPanel`, which asks the backend
   * rather than guessing from list membership.
   *
   * It is NOT the same fact as `loadError` and must not be folded into it. `loadError` means the
   * file is there and unparseable, and its copy tells the user to re-import; this means the file is
   * gone, the card behind the modal has already disappeared, and there is nothing to re-import.
   * Only one of the two is true at a time, but this one wins if both are somehow set — a deletion
   * is the more specific and more recent fact.
   */
  fileMissing?: boolean;
  /**
   * D-06 (Phase 38): where keyboard focus goes once the view is open. "password" moves it to the
   * password field, but only while that field is editable (the stored password is missing). The
   * connection panel passes it when something sends the user here to retype the password.
   */
  initialFocus?: "password";
}

/** «?» help on a label — extra detail on hover (HelpCircle in a Tooltip), the canonical
 *  pattern reused from the settings sections / the story. */
function HelpHint({ text }: { text: string }) {
  return (
    <Tooltip text={text} maxWidth={320}>
      <HelpCircle
        className="w-3 h-3 cursor-help"
        style={{ color: "var(--color-text-muted)" }}
        aria-hidden="true"
      />
    </Tooltip>
  );
}

/** A labelled field: label + «?» on one line, the control below. No muted helper line under
 *  the field — the «?» carries the explanation (connection.md flat-list rule). */
function Field({ label, help, children }: { label: string; help?: string; children: ReactNode }) {
  return (
    <div>
      <div className="mb-1.5 flex items-center gap-1">
        <span className="text-sm font-medium text-[var(--color-text-secondary)]">{label}</span>
        {help && <HelpHint text={help} />}
      </div>
      {children}
    </div>
  );
}

/** A two-option segmented control (the protocol / listener-mode picker). */
function Segmented({
  ariaLabel,
  options,
  value,
  onChange,
  describedBy,
}: {
  ariaLabel: string;
  options: { id: string; label: string }[];
  value: string;
  onChange: (id: string) => void;
  /** Id of a hint under the group, read out together with its name. */
  describedBy?: string;
}) {
  return (
    <div className="grid grid-cols-2 gap-1.5" role="group" aria-label={ariaLabel} aria-describedby={describedBy}>
      {options.map((o) => (
        <Button
          key={o.id}
          variant={value === o.id ? "primary" : "secondary"}
          size="sm"
          aria-pressed={value === o.id}
          onClick={() => onChange(o.id)}
        >
          {o.label}
        </Button>
      ))}
    </div>
  );
}

export function ConfigEditView({
  isOpen,
  onClose,
  configPath,
  configId,
  configName,
  isActiveConfig,
  status,
  onReconnect,
  onConfigChange,
  isSwitching = false,
  fileMissing = false,
  initialFocus,
}: ConfigEditViewProps) {
  const { t } = useTranslation();
  // Ties the hint under the disabled local-network switch to the switch for screen readers.
  const lanHintId = useId();
  // Ties the D-05 hint under the protocol choice to the choice.
  const http3HintId = useId();

  // Scope the existing settings hook to the SELECTED config. The hook already takes
  // configPath and reads/writes the per-config .toml via read/save_client_config — no new
  // backend plumbing needed. onConfigChange routes back to the caller so the card
  // re-summarises after a save. onReconnect is the active-config reconnect path. The other
  // app-level callbacks (onSwitchToSetup/onClearConfig) are no-ops in this surface — the
  // config is deleted via the card's delete flow, not here.
  // G-36-3: what the live session runs for THIS server that its profile does not say. Asked only
  // for the live server; the switches below keep the profile values (D-10).
  const sessionOverrides = useSessionOverrides(configId, isActiveConfig && isOpen, status);

  const state = useSettingsState({
    configPath,
    status,
    onReconnect,
    onConfigChange: onConfigChange ?? (() => {}),
    onSwitchToSetup: () => {},
    onClearConfig: () => {},
    // B3 (16-UAT round 2): NO auto-save in the config editor. Edits must persist ONLY when the
    // user presses «Сохранить»/«Сохранить и переподключить» (handleSave), in BOTH the connected
    // and disconnected states. Opting out disables the 1200ms debounce AND the save-coordinator
    // peer registration so a field edit never touches disk before the button.
    autoSave: false,
  });

  const { config, saving, dirty, loadError } = state;

  const [dnsError, setDnsError] = useState(false);
  const [mtuError, setMtuError] = useState(false);

  // The eye on the read-only password (37.2 D-13). A click while hidden reads this profile's
  // password; the next click drops it. A failed read is never reported anywhere: no error
  // reporter, no activity log, no console, so the stable code cannot reach a sink (D-29).
  const [reveal, setReveal] = useState<PasswordReveal>(REVEAL_HIDDEN);
  // Bumped whenever the state is dropped, so a read that finishes late is discarded.
  const revealToken = useRef(0);
  const revealNow = isOpen && reveal.path === configPath;
  const passwordShown = revealNow && reveal.status === "shown";
  // F6: the secret is dropped at once when the view closes or the profile changes. This is a
  // deliberate exception to Modal's 200 ms cleanup advice: the view stays mounted during the exit
  // fade, so a state kept until unmount would still hold the value then. The derived
  // `passwordShown` above already blanks the closing render itself; this effect makes the drop
  // permanent, so a reopen within 200 ms cannot bring the value back. The line under the field
  // goes with it: a new view of a profile starts without one.
  useEffect(() => {
    revealToken.current += 1;
    // eslint-disable-next-line react-hooks/set-state-in-effect -- drops a secret when its owner closes or changes, not a render loop
    setReveal(REVEAL_HIDDEN);
  }, [isOpen, configPath]);
  // The hook read the profile again (the first load runs twice on open): a shown value goes. A read
  // still in flight is kept, it asks the file itself.
  const loadVersion = state.loadVersion ?? 0;
  useEffect(() => {
    setReveal((prev) => {
      if (prev.status !== "shown") return prev;
      revealToken.current += 1;
      return { ...REVEAL_HIDDEN, path: prev.path, line: prev.line };
    });
  }, [loadVersion]);
  // No new line while the read runs: it takes milliseconds, so a line shown for that time only made
  // everything below the field jump down and back on each click (owner, 2026-11-04). For the same
  // reason a line that is already there stays while the read runs (560 px audit: removing the note
  // on the click moved everything below the field up and back down).
  const passwordLine = revealNow ? reveal.line : null;
  const passwordHelper =
    passwordLine === "empty"
      ? t("connection.editView.password_not_saved")
      : passwordLine === "error"
        ? t("connection.editView.password_read_failed")
        : passwordLine === "blank"
          ? BLANK_HELPER_LINE
          : undefined;
  const onPasswordEye = () => {
    if (reveal.status === "loading") return;
    // A line from an earlier answer for this profile; it only ever turns blank or changes words.
    const line = revealNow ? reveal.line : null;
    if (passwordShown) {
      revealToken.current += 1;
      setReveal({ status: "hidden", value: null, path: configPath, line });
      return;
    }
    const token = ++revealToken.current;
    setReveal({ status: "loading", value: null, path: configPath, line });
    Promise.resolve(invoke<string | null>("reveal_endpoint_password", { configPath })).then(
      (value) => {
        if (token !== revealToken.current) return;
        setReveal(
          typeof value === "string" && value !== ""
            ? { status: "shown", value, path: configPath, line: line ? "blank" : null }
            : { status: "empty", value: null, path: configPath, line: "empty" },
        );
      },
      () => {
        if (token !== revealToken.current) return;
        setReveal({ status: "error", value: null, path: configPath, line: "error" });
      },
    );
  };

  // D-06 (Phase 38): is this profile's password missing on this computer (copied data folder, other
  // Windows account, password reset), or was it saved for another server (SEC-BIND-01)? Asked of
  // Rust, which answers with a code only. The answer
  // carries its path so a late reply for a previous profile is never applied to this one, and the
  // token drops a reply that finishes after the view closed or the question was asked again. Only a
  // definite code opens the field: a failed check or no answer keeps it read-only, so a profile
  // that has a password can never be overwritten by accident. Nothing here logs or shows the error
  // (D-29).
  const [problemAnswer, setProblemAnswer] = useState<{ path: string; problem: PasswordProblem | null } | null>(null);
  const problemToken = useRef(0);
  const passwordProblem = problemAnswer?.path === configPath ? problemAnswer.problem : null;
  const passwordMissing = passwordProblem !== null;
  const checkPasswordProblem = useCallback(() => {
    const token = ++problemToken.current;
    const answer = (problem: PasswordProblem | null) => {
      if (token !== problemToken.current) return;
      setProblemAnswer({ path: configPath, problem });
    };
    askPasswordProblem(configPath).then(answer, () => answer(null));
  }, [configPath]);
  useEffect(() => {
    if (!isOpen) return;
    checkPasswordProblem();
    return () => {
      problemToken.current += 1;
      // Closing forgets the answer. The parent keeps this view mounted for its 200 ms exit and a
      // reopen inside that window reuses it, so without this a stale «missing» would open the field
      // before the fresh answer arrives.
      setProblemAnswer(null);
    };
  }, [isOpen, checkPasswordProblem]);

  // Focus on the password field once, after it becomes editable. Modal has already put focus on its
  // first control by then, so this moves it. placeFocus: the app places this focus, no tooltip pops.
  const passwordInputRef = useRef<HTMLInputElement>(null);
  const focusPlaced = useRef(false);
  useEffect(() => {
    if (!isOpen) {
      focusPlaced.current = false;
      return;
    }
    if (initialFocus !== "password" || !passwordMissing || focusPlaced.current) return;
    focusPlaced.current = true;
    placeFocus(passwordInputRef.current);
  }, [isOpen, initialFocus, passwordMissing]);

  // Every save path goes through here. After a save that carried a typed password the question is
  // asked again: the field goes back to read-only once Rust finds the password (D-06). That matters
  // only while the view stays open (the quit question's save): both footer saves close it, closing
  // drops the answer and its pending reply, and the next open asks afresh.
  const handleSave: typeof state.handleSave = async (...args) => {
    const ok = await state.handleSave(...args);
    if (ok && passwordMissing) checkPasswordProblem();
    return ok;
  };

  // Derived per-config field values (read straight off the hook's `config`, the parsed
  // .toml). The updateField path mutates the same nested shape the settings sections use.
  const protocol = config?.endpoint?.upstream_protocol || "http2";
  const mtu = String(config?.listener?.tun?.mtu_size ?? 1350);
  const killSwitch = Boolean(config?.killswitch_enabled);
  // Reads ON only when all five private ranges are excluded, so an existing profile never
  // shows it on without the user's click (E-19).
  const lanAccess = lanAllowed(config?.listener?.tun?.excluded_routes);
  const antiDpi = Boolean(config?.endpoint?.anti_dpi);
  const postQuantum = Boolean(config?.post_quantum_group_enabled);
  const ipv6 = Boolean(config?.endpoint?.has_ipv6);
  const dns = config?.endpoint?.dns_upstreams || [];

  const host = config?.endpoint?.hostname || "";
  const user = config?.endpoint?.username || "";

  // «Имя конфига» — the config's TITLE on the «Подключение» card (the same field set when
  // adding/editing a user). Stored as `endpoint.name` in the .toml (where real server configs
  // carry it); empty → the card falls back to the username. This is the ONLY place the ACTIVE
  // config's title is edited (the lead card is read-only). Persists via the normal save:
  // save_client_config re-serializes the whole config, so endpoint.name round-trips. Empty
  // input removes the key (→ username fallback).
  const displayName =
    typeof config?.endpoint?.name === "string" ? (config.endpoint.name as string) : "";
  const nameTooLong = [...displayName].length > 64; // count CHARACTERS (multi-byte fairness)
  const nameHasControl = Array.from(displayName).some((c) => { const code = c.codePointAt(0) ?? 0; return code <= 0x1f || code === 0x7f; });
  const nameInvalid = nameTooLong || nameHasControl;
  const nameErrorMsg = nameTooLong
    ? t("connection.editView.name_too_long")
    : nameHasControl
      ? t("connection.editView.name_bad_chars")
      : null;

  // first-connect-locked: while the FIRST handshake of the active config runs the save is
  // blocked (you cannot change settings mid-handshake). «connecting» on the active config.
  const firstConnectLocked = isActiveConfig && status === "connecting";

  // Phase 14 (D-13): while a switch is in flight, re-saving the ACTIVE config would fire
  // «Сохранить и переподключить» → a competing reconnect that races the in-flight swap. Lock the
  // save for the active config only (an inactive-config edit does not touch the live tunnel, so it
  // stays editable). Reuses the existing disabled idiom — OR'd into saveDisabled, no parallel lock.
  const switchLocked = isActiveConfig && isSwitching;

  // A wrong value must not turn Save into a dead button: Save stays pressable and points at the
  // field instead (D-14, UI-17), so validity is not part of saveDisabled.
  const invalid = mtuError || dnsError || nameInvalid;

  // Save is disabled when: nothing changed, the first-connect lock is on, a save is already in
  // flight, or a switch is in flight on the active config (D-13).
  const saveDisabled = !dirty || firstConnectLocked || saving || switchLocked;

  // The form box, so the first wrong field can be found in DOM order inside the body.
  const formRef = useRef<HTMLDivElement>(null);
  const focusFirstInvalid = () => {
    const target = formRef.current?.querySelector<HTMLElement>('[aria-invalid="true"]');
    if (!target) return;
    const reduceMotion =
      typeof window !== "undefined" && window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
    target.scrollIntoView?.({ block: "center", behavior: reduceMotion ? "auto" : "smooth" });
    // placeFocus, not focus(): the field is reached by the app, so no tooltip may pop up on it.
    placeFocus(target);
  };

  // D-19: the reconnect button exists only for the live connection, only while it is up, and only
  // when the change reaches the tunnel (a name-only edit changes nothing a reconnect would apply).
  const showReconnect = isActiveConfig && status === "connected" && Boolean(state.affectsTunnel);

  // Which button is running, so only that one shows the spinner while the rest stay disabled.
  const [running, setRunning] = useState<"save" | "reconnect" | null>(null);

  // «Сохранить» (D-04): write the profile and close; never reconnect. On the live connection with a
  // tunnel change the new values only apply at the next connection, and the one snackbar says so.
  // Decided BEFORE the write: afterwards the draft equals the saved profile and affectsTunnel is false.
  const handleSaveOnly = async () => {
    if (invalid) {
      focusFirstInvalid();
      return;
    }
    const appliesNext = isActiveConfig && isLiveStatus(status) && Boolean(state.affectsTunnel);
    setRunning("save");
    const ok = await handleSave(false, {
      reconnectIntent: false,
      successText: appliesNext ? t("unsaved.saved_applies_next") : undefined,
    });
    setRunning(null);
    if (!ok) return;
    onClose();
  };

  // «Сохранить и переподключить»: save the file WITHOUT awaiting a reconnect inside, so on success
  // we can close the modal IMMEDIATELY (+ the SnackBar confirms the save). The reconnect then runs
  // in the BACKGROUND — the modal no longer hangs open through the whole disconnect→connect. A
  // failed save returns false: the SnackBar shows the error, the modal stays open to retry and
  // nothing reconnects.
  // D-12: a failed write says the VPN was not reconnected. The reconnect goes through the app's
  // coalescing wrapper (onReconnect), which holds a request made while reconnecting/recovering until
  // the flow ends (WR-09).
  const handleSaveAndReconnect = async () => {
    if (invalid) {
      focusFirstInvalid();
      return;
    }
    setRunning("reconnect");
    const ok = await handleSave(false, { reconnectIntent: true });
    setRunning(null);
    if (!ok) return;
    onClose();
    void onReconnect();
  };

  // Open the folder that holds this connection's file in the OS file explorer. Rust resolves
  // the folder from the connection id (the shell plugin's open scope is https-only and the
  // webview never hands over a path). A failure reaches the user as a sentence plus a
  // copyable detail, never as a raw code or a path.
  const reportError = useErrorReporter();
  const openFolder = () => {
    invoke("open_config_folder", { configId }).catch((e) =>
      reportError(e, "errors.action.open_config_folder"),
    );
  };

  // The close button, Esc, a backdrop click and «Отмена» all end up here, so none of them can drop
  // typed values behind the user's back (D-20). Edits that cannot be saved anyway (the file is gone
  // or unreadable) are nothing to protect.
  const confirm = useConfirm();
  const [confirmOpen, setConfirmOpen] = useState(false);
  const hasEdits = dirty && !loadError && !fileMissing;
  const requestClose = async () => {
    if (saving || confirmOpen) return;
    if (!hasEdits) {
      onClose();
      return;
    }
    setConfirmOpen(true);
    const discard = await confirm({
      title: t("unsaved.close.title"),
      message: t("unsaved.close.message"),
      variant: "warning",
      confirmText: t("unsaved.close.confirm"),
    });
    setConfirmOpen(false);
    if (discard) onClose();
  };

  // Quit question and silent exit (Scope of D-16 and D-17). While the editor is open with edits it
  // is listed as an open editor, so the tray «Выход» question covers it with the VPN on or off.
  // This is deliberately NOT the save coordinator: the Routing bar and the tab dot never show the
  // editor (D-12, D-19). Its save never reconnects, the app is quitting (D-04), and an invalid
  // draft is pointed at, not written (D-14).
  const editorOpenWithEdits = isOpen && hasEdits;
  useOpenEditorDraft({
    id: "connection-editor",
    kind: "local",
    dirty: editorOpenWithEdits,
    save: async () => {
      if (invalid) {
        focusFirstInvalid();
        return false;
      }
      return handleSave(false, { reconnectIntent: false });
    },
  });

  // Rust keeps a copy for an exit the user did not answer (a Windows shutdown or sign-out, an
  // update, a tray quit with the VPN off) and writes it silently. Only a valid draft goes there: an
  // invalid one is never written (D-14). The component flags an MTU only after the field is left,
  // so a half-typed value is also checked by number. Closed, clean or invalid stashes null, so
  // «Отмена», «Закрыть без сохранения» and wrong values never reach the file. Nothing about the
  // payload is logged or shown (D-29).
  // A password typed into the missing-password field (D-06) is left out: the stash follows every
  // keystroke, so an unanswered exit would write a half-typed one and the field would then lock
  // read-only with no way to retype it. Only an explicit save sends a typed password; without the
  // key the stored one is kept (37.2-05 merge rule).
  const stashDraft = useMemo(() => {
    const draft = state.draftForSave ?? null;
    if (!draft?.endpoint || !("password" in draft.endpoint)) return draft;
    const { password: _typed, ...endpoint } = draft.endpoint;
    return { ...draft, endpoint };
  }, [state.draftForSave]);
  const mtuValue = config?.listener?.tun?.mtu_size;
  const mtuOutOfRange = typeof mtuValue === "number" && (mtuValue < MTU_MIN || mtuValue > MTU_MAX);
  const stashable = editorOpenWithEdits && !invalid && !mtuOutOfRange && stashDraft !== null;
  const stashedRef = useRef(false);
  useEffect(() => {
    const report = () => console.error("connection draft stash failed");
    const send = (draft: { configPath: string; config: unknown } | null) => {
      try {
        Promise.resolve(invoke("stash_unsaved_connection", { draft })).catch(report);
      } catch {
        report();
      }
    };
    if (stashable) {
      stashedRef.current = true;
      send({ configPath: state.localPath, config: stashDraft });
    } else if (stashedRef.current) {
      stashedRef.current = false;
      send(null);
    }
  }, [stashable, state.localPath, stashDraft]);
  // The editor can vanish while holding a stash (its parent unmounts it a moment after close).
  useEffect(
    () => () => {
      if (!stashedRef.current) return;
      stashedRef.current = false;
      Promise.resolve(invoke("stash_unsaved_connection", { draft: null })).catch(() =>
        console.error("connection draft stash failed"),
      );
    },
    [],
  );

  // Footer buttons in DOM and Tab order: dismissive first, primary last (UI-SPEC B). With the
  // reconnect button present «Отмена» steps down to ghost and «Сохранить» to secondary, so two
  // secondary buttons never sit side by side.
  const footerActions: ActionRowItem[] = [
    {
      key: "cancel",
      label: t("connection.editView.cancel"),
      variant: showReconnect ? "ghost" : "secondary",
      onClick: requestClose,
      disabled: saving,
    },
    // A literal list, not push calls: the React Compiler reads a handler that touches the form ref
    // as a render-time ref access when it is handed to a function.
    ...(loadError
      ? []
      : [
          {
            key: "save",
            label: t("connection.editView.save"),
            variant: showReconnect ? ("secondary" as const) : ("primary" as const),
            onClick: handleSaveOnly,
            disabled: saveDisabled,
            loading: running === "save",
          },
        ]),
    ...(!loadError && showReconnect
      ? [
          {
            key: "reconnect",
            label: t("connection.editView.save_and_reconnect"),
            variant: "primary" as const,
            onClick: handleSaveAndReconnect,
            disabled: saveDisabled,
            loading: running === "reconnect",
          },
        ]
      : []),
  ];

  // invalid wins over locked: a wrong value is the thing the user can act on right now.
  const noteMode = invalid ? "invalid" : firstConnectLocked ? "locked" : "pending";
  const lockedHintId = useId();
  const footer = fileMissing ? null : (
    <div
      role="group"
      aria-label={hasEdits ? t("unsaved.bar_aria") : undefined}
      aria-describedby={hasEdits && noteMode === "locked" ? lockedHintId : undefined}
      className="w-full"
    >
      <ActionRow
        surface="dialog"
        note={hasEdits ? <UnsavedChangesNote mode={noteMode} basis="basis-48" hintId={lockedHintId} /> : undefined}
        actions={footerActions}
      />
    </div>
  );

  return (
    <Modal
      isOpen={isOpen}
      onClose={requestClose}
      size="lg"
      showCloseButton
      closeButtonDisabled={saving}
      closeOnBackdrop={!saving}
      closeOnEscape={!saving && !confirmOpen}
      role="dialog"
      ariaLabelledby="config-edit-title"
      ariaModal
      header={
        <>
          {/* pr keeps a long, wrapping title clear of the corner × (E4 long-text). */}
          <h2
            id="config-edit-title"
            className="pr-[var(--space-7)] text-lg font-semibold text-[var(--color-text-primary)]"
          >
            {t("connection.editView.title")}
          </h2>
          {/* F5 (14-UAT): keep the config name + its active/inactive status on ONE line. A long name
              must TRUNCATE with «…» instead of pushing the status onto a second line — flex + min-w-0 on
              the row lets the name span shrink/ellipsize while the separator and status stay `shrink-0`. */}
          <p className="mt-0.5 flex min-w-0 items-center gap-1 text-sm text-[var(--color-text-secondary)]">
            <span className="truncate">{configName}</span>
            <span className="shrink-0" aria-hidden="true">·</span>
            {isActiveConfig ? (
              <span className="shrink-0 font-medium text-[var(--color-status-connected)]">
                {t("connection.editView.active")}
              </span>
            ) : (
              <span className="shrink-0">{t("connection.editView.inactive")}</span>
            )}
          </p>
        </>
      }
      footer={footer}
    >
      {fileMissing ? (
        // G-30.1-01: the `.toml` this modal edits was deleted on disk while it was open.
        //
        // WHY THE MODAL STAYS OPEN INSTEAD OF CLOSING ITSELF. Yanking a pane out from under someone
        // mid-edit is its own rudeness, and it would leave the user with a list that silently lost
        // both the card and the window, with no statement of what happened. So the pane stays and
        // says it: the form — and with it «Сохранить»/«Сохранить и переподключить» — is replaced by
        // the reason. The user closes when they have read it.
        //
        // WHY THIS SHAPE. It is the one the app already uses for «the thing you were looking at is
        // gone»: a banner naming the cause plus a single way forward, no «Повторить» (RoutingPanel's
        // D-02 «Правила маршрутизации не читаются», and this component's own loadError below).
        // Re-reading a file that is not there changes nothing, exactly as re-reading a corrupt one
        // does not.
        <div className="mt-[var(--space-5)] flex flex-col gap-[var(--space-4)]">
          <ErrorBanner variant="error" message={t("connection.editView.file_missing")} />
          <div className="flex justify-end">
            <Button variant="secondary" size="sm" onClick={onClose}>
              {t("connection.editView.close")}
            </Button>
          </div>
        </div>
      ) : loadError ? (
        // The config file is corrupt / unparseable — there is nothing to «retry» (re-reading
        // the same broken file changes nothing), so NO retry button: just the error; the pinned
        // footer holds only «Отмена». The user closes and re-imports the config.
        <div className="mt-[var(--space-5)]">
          <ErrorBanner variant="error" message={t("connection.editView.load_error")} />
        </div>
      ) : (
        <div ref={formRef} className="mt-[var(--space-5)] flex flex-col gap-[var(--space-5)]">
          {/* «Имя конфига» — the config's TITLE on the «Подключение» card. Editable here
              (incl. for the ACTIVE config — the lead card itself is read-only); applied on save.
              Empty → the card falls back to the username. Stored as endpoint.name. The N/64
              character counter lives INSIDE the field (Input counterMax), not above it. */}
          <Field label={t("connection.editView.display_name")} help={t("connection.editView.help_display_name")}>
            <Input
              value={displayName}
              onChange={(e) =>
                // IN-58: send the RAW value (empty string included) so clearing the field PERSISTS
                // as a clear. Sending `undefined` dropped the key from the payload and the
                // non-destructive merge then KEPT the old on-disk name (the «снэкбар сохранено, а
                // имя не менялось» bug). Empty → backend strips endpoint.name → card shows the username.
                state.updateField("endpoint.name", e.target.value)
              }
              // IN-56: no per-keystroke input cap (owner request — the old 80 limit was an
              // arbitrary buffer). The user can type/paste any length; the N/64 counter turns red
              // over the limit and «Сохранить» is disabled (saveDisabled ← nameInvalid) + the
              // backend rejects > 64, so the ONLY real limit is at SAVE, not while typing.
              counterMax={64}
              error={nameErrorMsg ?? undefined}
              placeholder={t("connection.editView.display_name_placeholder")}
              aria-label={t("connection.editView.display_name")}
            />
          </Field>

          {/* Read-only credentials. The password is dots until the eye is clicked, then the real
              value only while this view is open for this profile (37.2 D-13, header rule); the
              field stays disabled in both states (owner, 2026-11-04). The one exception is D-06
              (owner, 2026-11-05): while the password is not on this computer the field is empty and
              editable, so it can be typed and saved. Other server credentials belong to the server
              and editing them here would only break the config. */}
          <Field label={t("connection.editView.server_address")}>
            <Input
              value={host}
              disabled
              readOnly
              aria-label={t("connection.editView.credentials_address_aria")}
            />
          </Field>
          <Field label={t("connection.editView.login")}>
            <Input
              value={user}
              disabled
              readOnly
              aria-label={t("connection.editView.credentials_login_aria")}
            />
          </Field>
          <Field label={t("connection.editView.password")}>
            {passwordMissing ? (
              <PasswordInput
                ref={passwordInputRef}
                value={typeof config?.endpoint?.password === "string" ? config.endpoint.password : ""}
                // An empty field removes the key, so nothing is sent for it (37.2-05 merge rule).
                onChange={(e) =>
                  state.updateField("endpoint.password", e.target.value === "" ? undefined : e.target.value)
                }
                // SEC-BIND-01: a typed password approves the server the profile names now, so the
                // user reads about the change before typing.
                helperText={t(
                  passwordProblem === "profile-endpoint-changed"
                    ? "connection.editView.endpoint_changed_help"
                    : "connection.editView.password_missing_help",
                )}
                showPasswordAriaLabel={t("common.show_password")}
                hidePasswordAriaLabel={t("common.hide_password")}
                autoComplete="off"
                showIcon
                // Its own name: the read-only field's one says «только чтение», and this one is typed in.
                aria-label={t("connection.editView.password_aria")}
              />
            ) : (
            <PasswordInput
              value={passwordShown ? (reveal.value ?? MASKED_PASSWORD_PLACEHOLDER) : MASKED_PASSWORD_PLACEHOLDER}
              visible={passwordShown}
              onVisibleChange={onPasswordEye}
              helperText={passwordHelper}
              showPasswordAriaLabel={t("common.show_password")}
              hidePasswordAriaLabel={t("common.hide_password")}
              // Greyed like the other credentials whether masked or shown: the eye changes the
              // value only, never the field's look, so a shown password never looks editable
              // (owner, 2026-11-04).
              disabled
              readOnly
              showIcon
              aria-label={t("connection.editView.credentials_password_aria")}
            />
            )}
          </Field>

          {/* Protocol */}
          <Field label={t("connection.editView.protocol")} help={t("connection.editView.help_protocol")}>
            <Segmented
              ariaLabel={t("connection.editView.protocol")}
              options={[
                { id: "http2", label: "HTTP/2" },
                { id: "http3", label: "HTTP/3" },
              ]}
              value={protocol}
              onChange={(id) => state.updateField("endpoint.upstream_protocol", id)}
              describedBy={protocol === "http3" ? http3HintId : undefined}
            />
            {/* D-05: HTTP/3 to servers abroad is often slowed in Russia; the choice stays the user's. */}
            {protocol === "http3" && (
              <p
                id={http3HintId}
                data-testid="http3-hint"
                className="mt-2 text-xs text-[var(--color-text-muted)]"
              >
                {t("connection.editView.http3_hint")}
              </p>
            )}
            {/* G-36-7: the choice above is the profile's value and stays so (D-07, D-09). While the
                live session runs over HTTP/2 after the fallback, only this note says so. */}
            {sessionOverrides.http2Session && (
              <SessionNote className="mt-2">{t("connection.editView.http2_session_on")}</SessionNote>
            )}
          </Field>

          {/* MTU — the only TUN listener parameter surfaced here (SOCKS5 mode removed). */}
          <Field label={t("connection.editView.mtu")} help={t("tooltips.mtu")}>
            <NumberInput
              value={mtu}
              onChange={(v) => state.updateField("listener.tun.mtu_size", Number(v) || 0)}
              min={MTU_MIN}
              max={MTU_MAX}
              maxLength={4}
              onErrorChange={setMtuError}
              aria-label={t("connection.editView.mtu")}
            />
          </Field>

          {/* Security + network toggles — flat list, no section headings, no per-row icons.
              Kill Switch is per-config here (part of the .toml), not the global switch. */}
          <Toggle
            checked={killSwitch}
            onChange={(v) => state.updateField("killswitch_enabled", v)}
            label={t("connection.editView.kill_switch")}
            description={t("connection.editView.kill_switch_desc")}
            labelExtra={<HelpHint text={t("tooltips.kill_switch_detailed")} />}
          />
          {sessionOverrides.killswitchForced && (
            <SessionNote>{t("connection.editView.kill_switch_session_on")}</SessionNote>
          )}
          {/* G-36-4: usable only together with Kill Switch. The stored ranges stay and keep
              showing: without Kill Switch they still route off-link private subnets outside
              the tunnel, so turning Kill Switch off never edits excluded_routes. */}
          <Toggle
            checked={lanAccess}
            disabled={!killSwitch}
            aria-describedby={killSwitch ? undefined : lanHintId}
            onChange={(v) =>
              state.updateField(
                "listener.tun.excluded_routes",
                withLanAllowed(config?.listener?.tun?.excluded_routes, v),
              )
            }
            label={t("connection.editView.lan_access")}
            // Kill Switch off: the reason the switch is disabled takes the description's place (the
            // two texts have the same length), so a Kill Switch click adds or removes nothing below
            // and the rows under it do not move.
            description={t(
              killSwitch
                ? "connection.editView.lan_access_desc"
                : "connection.editView.lan_needs_kill_switch",
            )}
            descriptionId={lanHintId}
            labelExtra={<HelpHint text={t("tooltips.lan_access_detailed")} />}
          />
          {sessionOverrides.lanSession !== null && (
            <SessionNote>
              {t(
                sessionOverrides.lanSession
                  ? "connection.editView.lan_session_on"
                  : "connection.editView.lan_session_off",
              )}
            </SessionNote>
          )}
          <Toggle
            checked={antiDpi}
            onChange={(v) => state.updateField("endpoint.anti_dpi", v)}
            label={t("connection.editView.anti_dpi")}
            description={t("connection.editView.anti_dpi_desc")}
            labelExtra={<HelpHint text={t("tooltips.anti_dpi_detailed")} />}
          />
          <Toggle
            checked={postQuantum}
            onChange={(v) => state.updateField("post_quantum_group_enabled", v)}
            label={t("connection.editView.post_quantum")}
            description={t("connection.editView.post_quantum_desc")}
            labelExtra={<HelpHint text={t("tooltips.post_quantum_detailed")} />}
          />
          <Toggle
            checked={ipv6}
            onChange={(v) => state.updateField("endpoint.has_ipv6", v)}
            label={t("connection.editView.ipv6")}
            description={t("connection.editView.ipv6_desc")}
            labelExtra={<HelpHint text={t("tooltips.ipv6_detailed")} />}
          />
          {/* DNS-FIRST-01 / D-27: the note that IPv6 connections go nowhere with Kill Switch on and
              IPv6 off is gone. The core now refuses such connections at once (40-32), so programs
              fall back to IPv4 by themselves; the owner's live check DNS-1 passed on 2026-11-14. */}

          {/* DNS upstreams — add/remove, with the format hint in «?». */}
          <Field label={t("connection.editView.dns")} help={t("connection.editView.help_dns")}>
            <DnsUpstreamsInput
              value={dns}
              onChange={(arr) => state.updateField("endpoint.dns_upstreams", arr)}
              onError={setDnsError}
            />
          </Field>

          {/* Read-only path to the config .toml on disk + a button to open its folder. */}
          <Field label={t("connection.editView.config_file")}>
            <div className="flex items-center gap-[var(--space-2)]">
              <div className="min-w-0 flex-1">
                <Input value={configPath} readOnly aria-label={t("connection.editView.config_file")} />
              </div>
              <IconButton
                icon={<FolderOpen className="w-4 h-4" />}
                aria-label={t("connection.editView.open_folder")}
                tooltip={t("connection.editView.open_folder")}
                onClick={openFolder}
                className="shrink-0"
              />
            </div>
          </Field>
        </div>
      )}
    </Modal>
  );
}
