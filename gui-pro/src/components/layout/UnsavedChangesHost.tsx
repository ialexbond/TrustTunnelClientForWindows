import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { AppTab, VpnStatus } from "../../shared/types";
import { canOfferReconnect, unsavedBarState, useUnsavedChanges } from "../../shared/hooks/useUnsavedChanges";
import { placeFocus } from "../../shared/hooks/usePointerPresence";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { UnsavedChangesBar, type UnsavedBarSaving } from "../../shared/ui/UnsavedChangesBar";
import { usePresentError } from "../../shared/utils/presentError";
import { discardAll, saveAll, saveAndReconnect } from "../../shared/utils/saveCoordinator";
import { isLiveStatus } from "../../shared/utils/vpnStatus";

interface UnsavedChangesHostProps {
  activeTab: AppTab;
  status: VpnStatus;
  /** The app's guarded reconnect; it coalesces a request made while another flow is running. */
  onReconnect: () => Promise<void>;
}

/**
 * The one unsaved-changes bar of the app (Phase 37). It reads what every editor registered with the
 * save coordinator and offers discard, save and save-and-reconnect for all of them at once.
 *
 * Only the Routing tab shows it: the server «Конфигурация» view lives on the control tab and stays
 * read-only (E-05). Panels stay mounted when the user leaves a tab, so edits survive the switch and
 * the bar simply comes back with them (D-12).
 */
export function UnsavedChangesHost({ activeTab, status, onReconnect }: UnsavedChangesHostProps) {
  const { t } = useTranslation();
  const pushSnack = useSnackBar();
  const presentErr = usePresentError();
  const snapshot = useUnsavedChanges();

  const barState = unsavedBarState(snapshot, status);
  const visible = activeTab === "routing" && barState !== "hidden";

  const [saving, setSaving] = useState<UnsavedBarSaving>(null);
  // A click that lands while an action runs does nothing (E-02). A ref, because five clicks inside
  // one tick all see the same rendered state.
  const busyRef = useRef(false);
  // The latest status for work that finishes later: a save that outlives a status change must
  // report against what the tunnel is now, not what it was at the click.
  const statusRef = useRef(status);
  statusRef.current = status;

  // Focus bookkeeping for the moment the bar leaves (UI-SPEC focus rules): the last element that had
  // focus outside the bar, and whether focus is currently inside the bar.
  const wrapRef = useRef<HTMLDivElement>(null);
  const lastOutsideRef = useRef<HTMLElement | null>(null);
  const focusInBarRef = useRef(false);
  const activeTabRef = useRef(activeTab);
  activeTabRef.current = activeTab;

  useEffect(() => {
    const onFocusIn = (event: FocusEvent) => {
      const target = event.target;
      if (!(target instanceof HTMLElement)) return;
      if (wrapRef.current?.contains(target)) {
        focusInBarRef.current = true;
      } else {
        focusInBarRef.current = false;
        lastOutsideRef.current = target;
      }
    };
    document.addEventListener("focusin", onFocusIn);
    return () => document.removeEventListener("focusin", onFocusIn);
  }, []);

  const wasVisibleRef = useRef(visible);
  useEffect(() => {
    const wasVisible = wasVisibleRef.current;
    wasVisibleRef.current = visible;

    if (wasVisible && !visible) {
      // Focus that sat in the bar is gone with it (the browser parks it on body). Put it back where
      // the user was; never leave it on body. Focus that already moved on is left alone.
      if (!focusInBarRef.current) return;
      focusInBarRef.current = false;
      const active = document.activeElement;
      if (active && active !== document.body && !wrapRef.current?.contains(active)) return;
      const last = lastOutsideRef.current;
      placeFocus(last?.isConnected ? last : document.getElementById(`tab-${activeTabRef.current}`));
      return;
    }

    if (!wasVisible && visible) {
      // The bar covers the bottom of the list: a control the user is typing in may now sit under it.
      // The scroll reserve (padding and scroll padding on the Routing list) makes "nearest" clear it.
      const frame = requestAnimationFrame(() => {
        const active = document.activeElement;
        if (active instanceof HTMLElement && document.getElementById("tabpanel-routing")?.contains(active)) {
          active.scrollIntoView?.({ block: "nearest" });
        }
      });
      return () => cancelAnimationFrame(frame);
    }
  }, [visible]);

  const run = async (kind: Exclude<UnsavedBarSaving, null>, action: () => Promise<void>) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setSaving(kind);
    try {
      await action();
    } finally {
      busyRef.current = false;
      setSaving(null);
    }
  };

  // The action sentence plus the redacted raw text as copy-only detail (D-29: never raw text).
  const pushError = (error: unknown, actionKey: string, text?: string) => {
    const presented = presentErr(error, actionKey);
    pushSnack(text ?? presented.text, "error", presented.detail ? { detail: presented.detail } : undefined);
  };

  const handleDiscard = () =>
    run("discard", async () => {
      const outcome = await discardAll();
      if (outcome.kind === "discard_failed") pushError(outcome.error, "errors.action.load_settings");
    });

  const handleSave = () => {
    if (barState === "invalid") {
      // D-14: nothing is written; the user is taken to the first field that needs fixing.
      const field = document
        .getElementById("tabpanel-routing")
        ?.querySelector<HTMLElement>('[aria-invalid="true"]');
      if (field) {
        field.scrollIntoView?.({ block: "center" });
        placeFocus(field);
      }
      return Promise.resolve();
    }
    return run("save", async () => {
      const outcome = await saveAll();
      if (outcome.kind === "ok") {
        pushSnack(
          isLiveStatus(statusRef.current) ? t("unsaved.saved_applies_next") : t("routing.settingsSaved"),
        );
      } else if (outcome.kind === "save_failed") {
        pushError(outcome.error, "errors.action.save_settings");
      }
    });
  };

  const handleReconnect = () =>
    run("reconnect", async () => {
      let requested = false;
      const outcome = await saveAndReconnect({
        reconnect: async () => {
          if (!isLiveStatus(statusRef.current)) return;
          requested = true;
          await onReconnect();
        },
        // A failed reconnect goes through the status machinery instead of throwing.
        reconnectFailed: () => requested && statusRef.current === "error",
      });
      if (outcome.kind === "ok") {
        pushSnack(t("routing.settingsSaved"));
      } else if (outcome.kind === "save_failed") {
        pushError(outcome.error, "errors.action.save_settings", t("errors.save_failed_not_reconnected"));
      } else {
        pushSnack(t("messages.saved_reconnect_failed"), "error");
      }
    });

  return (
    <>
      {/* Persistent and visually hidden: a live region that mounts together with its text is often
          not announced, so this one exists before the bar does. Its text is derived from `visible`,
          so it changes once on the way in and once on the way out, never on later edits (UI-18). */}
      <div
        role="status"
        aria-live="polite"
        aria-atomic="true"
        className="sr-only"
        data-testid="unsaved-live-region"
      >
        {visible ? t("unsaved.note") : ""}
      </div>
      {/* `contents` keeps the wrapper out of layout: the bar positions itself against the content column. */}
      <div ref={wrapRef} className="contents">
        <UnsavedChangesBar
          visible={visible}
          // The bar keeps its last content while it slides out, so any mode will do once hidden.
          mode={barState === "hidden" ? "pending" : barState}
          showReconnect={canOfferReconnect(snapshot, status)}
          saving={saving}
          onDiscard={() => void handleDiscard()}
          onSave={() => void handleSave()}
          onReconnect={() => void handleReconnect()}
        />
      </div>
    </>
  );
}
