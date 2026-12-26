import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Shield } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { ActionRow, type ActionRowItem } from "../../shared/ui/ActionRow";
import { UnsavedChangesNote } from "../../shared/ui/UnsavedChangesNote";
import { TabsInline } from "../../shared/ui/TabsInline";
import { useConfirm } from "../../shared/ui/useConfirm";
import { useOpenEditorDraft } from "../../shared/hooks/useOpenEditorDraft";
import type { SecurityState, SshParams } from "./useSecurityState";
import { Fail2banSettingsTab, type Fail2banSettingsTabHandle } from "./Fail2banSettingsTab";
import { Fail2banBannedTab } from "./Fail2banBannedTab";

/**
 * Phase 16 Plan 04 — Fail2banModal compound.
 *
 * Two states:
 *   - !installed → Install button + helper text. Invokes
 *     `state.installFail2ban` (existing Plan 16 backend command).
 *   - installed → TabsInline (first non-Configuration consumer of
 *     the Phase 15.1 dead-code primitive) с 2 табами:
 *       1. Настройки → Fail2banSettingsTab (3 presets + Accordion custom)
 *       2. Забаненные IP → Fail2banBannedTab (table + Unban actions)
 *
 * Modal lifecycle (T-03):
 *   - НИКОГДА `if (!isOpen) return null` — Modal primitive owns 200ms exit anim.
 *   - На re-open вызываем state.load() для refresh (initial state может быть stale).
 *
 * Storybook escape hatches:
 *   - `_forceTab` pre-selects banned tab (для visual review без click).
 *
 * Backend `security_fail2ban_set_jail` НЕ изменяется (Plan 16 frontend-only).
 */
export interface Fail2banModalProps {
  isOpen: boolean;
  onClose: () => void;
  state: SecurityState;
  sshParams: SshParams;
  /**
   * P UAT 2026-05-04 — parent reload callback. Без этого SecuritySection
   * card 2 + Overview tab security card остаются stale после
   * install/uninstall/preset apply.
   */
  onSecurityChanged?: () => void | Promise<void>;
  /** Storybook escape hatch — pre-select banned tab for stories. */
  _forceTab?: "settings" | "banned";
}

export function Fail2banModal({
  isOpen,
  onClose,
  state,
  sshParams,
  onSecurityChanged,
  _forceTab,
}: Fail2banModalProps) {
  const { t } = useTranslation();
  const confirm = useConfirm();

  // P UAT 2026-05-04 — Uninstall handler с confirm.
  const handleUninstall = async () => {
    const ok = await confirm({
      title: t("server.security.fail2ban.uninstall_confirm_title"),
      message: t("server.security.fail2ban.uninstall_confirm_message"),
      variant: "danger",
      confirmText: t("buttons.delete"),
    });
    if (!ok) return;
    await state.uninstallFail2ban();
    void onSecurityChanged?.();
  };

  const handleInstall = async () => {
    await state.installFail2ban();
    void onSecurityChanged?.();
  };

  // P UAT 2026-05-04 — Stop/Start handlers (отключить vs удалить).
  // Stop = `systemctl stop fail2ban` (mute pkg sits, can be re-enabled).
  // Uninstall = `apt-get remove` (полное удаление).
  const handleStop = async () => {
    const ok = await confirm({
      title: t("server.security.fail2ban.stop_confirm_title"),
      message: t("server.security.fail2ban.stop_confirm_message"),
      variant: "warning",
      confirmText: t("server.security.fail2ban.stop_confirm_action"),
    });
    if (!ok) return;
    await state.stopFail2ban();
    void onSecurityChanged?.();
  };

  const handleStart = async () => {
    await state.startFail2ban();
    void onSecurityChanged?.();
  };

  const fail2banActive = state.status?.fail2ban.active ?? false;

  // Find sshd jail (primary). Phase 16 Plan 04 wires только sshd.
  const sshdJail = state.status?.fail2ban.jails.find((j) => j.name === "sshd");
  const installed = state.status?.fail2ban.installed ?? false;

  // P0-2 #K — track custom-mode dirty state из Fail2banSettingsTab.
  // Used для close-confirm dialog когда юзер закрывает Modal с unsaved edits.
  const [customDirty, setCustomDirty] = useState(false);
  // «Применить настройки» sits in the footer only while «Своя конфигурация» is the active preset.
  const [customActive, setCustomActive] = useState(false);
  // The footer button runs the settings tab's own apply (validation, optimistic preset, revert).
  const settingsTabRef = useRef<Fail2banSettingsTabHandle>(null);

  // WR-06 (10.1 review): customDirty is the COMPLETE unsaved-state surface of this
  // modal. The «Своя конфигурация» draft is the only thing a user can edit without
  // committing; the three presets (Мягкая/Сбалансированная/Строгая) AUTO-APPLY the
  // instant they're selected (Fail2banSettingsTab.handleApplyPreset →
  // state.applyFail2banPreset), so there is no pending preset edit to lose. The
  // close-confirm guard below is therefore intentionally scoped to customDirty.
  // The close button, Esc and a backdrop click all end up here and ask the shared question (D-21).
  const [confirmOpen, setConfirmOpen] = useState(false);
  const handleClose = async () => {
    if (confirmOpen) return;
    if (customDirty) {
      setConfirmOpen(true);
      const discard = await confirm({
        title: t("unsaved.close.title"),
        message: t("unsaved.close.message"),
        variant: "warning",
        confirmText: t("unsaved.close.confirm"),
      });
      setConfirmOpen(false);
      if (!discard) return;
    }
    onClose();
  };

  // Quit question (Scope of D-16 and D-17): while the window is open with a dirty custom draft it
  // is a server editor, so the tray quit question covers it with the VPN on or off, and its
  // save-and-quit runs the settings tab's own apply (validation, then applyFail2banCustom over the
  // existing SSH path). Deliberately NOT stashed in Rust: an exit the user did not start (a Windows
  // shutdown, an update) must never send server edits, since a send cut off midway could leave the
  // server half-configured. Only the registry's booleans cross. A missing tab means the draft is
  // already gone, so there is nothing left to save.
  useOpenEditorDraft({
    id: "fail2ban-custom",
    kind: "server",
    dirty: isOpen && customDirty,
    save: () => settingsTabRef.current?.applyCustom() ?? Promise.resolve(true),
  });

  // T-03 — refresh status on open if installed (initial state may be stale
  // when Modal re-mounted from previously-closed instance).
  useEffect(() => {
    if (isOpen && installed) {
      void state.load();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- intentional: trigger reload only on isOpen flip; state.load identity changes on every render but we don't want recurring reloads
  }, [isOpen]);

  // T-03 — initial focus is now owned by the Modal primitive (09-05): on open it
  // focuses the first focusable inside the content box (the canonical close
  // button). The hand-rolled auto-focus effect + ref were removed in 09-23 when
  // this modal adopted Modal's showCloseButton.

  const tabs = [
    {
      id: "settings",
      label: t("server.security.fail2ban.tabs.settings"),
      content: (
        <Fail2banSettingsTab
          ref={settingsTabRef}
          state={state}
          jail={sshdJail}
          onDirtyChange={setCustomDirty}
          onCustomActiveChange={setCustomActive}
        />
      ),
    },
    {
      id: "banned",
      label: t("server.security.fail2ban.tabs.banned"),
      content: (
        <Fail2banBannedTab state={state} jail={sshdJail} sshParams={sshParams} />
      ),
    },
  ];

  // Footer actions in DOM and Tab order: danger first, primary last (UI-SPEC B). Presets and the
  // server actions apply at once (D-21), so only «Своя конфигурация» has a draft to apply. While one
  // action runs the others are disabled, so two SSH commands never overlap.
  const anyFooterBusy = ["install-f2b", "stop-f2b", "start-f2b", "uninstall-f2b", "f2b-preset-custom"].some(
    (key) => state.isBusy(key),
  );
  const footerActions: ActionRowItem[] = !installed
    ? [
        {
          key: "install",
          label: t("server.security.fail2ban.install_button"),
          variant: "primary",
          onClick: () => void handleInstall(),
          loading: state.isBusy("install-f2b"),
          disabled: anyFooterBusy,
          testId: "install-fail2ban-button",
        },
      ]
    : [
        {
          key: "uninstall",
          label: t("server.security.fail2ban.uninstall_button"),
          variant: "danger-outline",
          onClick: () => void handleUninstall(),
          loading: state.isBusy("uninstall-f2b"),
          disabled: anyFooterBusy,
          testId: "uninstall-fail2ban-button",
        },
        fail2banActive
          ? {
              key: "stop",
              label: t("server.security.fail2ban.stop_button"),
              variant: "secondary",
              onClick: () => void handleStop(),
              loading: state.isBusy("stop-f2b"),
              disabled: anyFooterBusy,
              testId: "stop-fail2ban-button",
            }
          : {
              key: "start",
              label: t("server.security.fail2ban.start_button"),
              variant: "secondary",
              onClick: () => void handleStart(),
              loading: state.isBusy("start-f2b"),
              disabled: anyFooterBusy,
              testId: "start-fail2ban-button",
            },
        ...(customActive
          ? [
              {
                key: "apply",
                label: t("server.security.fail2ban.custom_apply_button"),
                variant: "primary" as const,
                onClick: () => void settingsTabRef.current?.applyCustom(),
                loading: state.isBusy("f2b-preset-custom"),
                disabled: anyFooterBusy,
                testId: "apply-custom-button",
              },
            ]
          : []),
      ];

  const footer = (
    <div role="group" aria-label={installed && customDirty ? t("unsaved.bar_aria") : undefined} className="w-full">
      <ActionRow
        surface="dialog"
        note={installed && customDirty ? <UnsavedChangesNote mode="pending" basis="basis-48" /> : undefined}
        actions={footerActions}
      />
    </div>
  );

  // T-03 — NEVER early return null. Modal owns mount/animating lifecycle.
  return (
    <Modal
      isOpen={isOpen}
      onClose={() => void handleClose()}
      closeOnEscape={!confirmOpen}
      size="md"
      showCloseButton
      // a11y (review a11y-3): Modal applies an unconditional focus-trap, so the
      // trapped container must be announced as a NAMED dialog (role + accessible
      // name via aria-labelledby → the visible <h2>). Mirrors UserModal.
      role="dialog"
      ariaModal
      ariaLabelledby="fail2ban-modal-title"
      // Pinned layout (Phase 37): the header and the footer stay in view, only the body scrolls.
      header={
        <div className="flex items-center gap-2 pr-[var(--space-7)]">
          <Shield
            className="w-5 h-5"
            style={{ color: "var(--color-accent-interactive)" }}
            aria-hidden="true"
          />
          <h2 id="fail2ban-modal-title" className="text-title">
            {t("server.security.fail2ban.modal_title")}
          </h2>
        </div>
      }
      footer={footer}
    >
      {!installed ? (
        <div className="space-y-3" data-testid="fail2ban-install">
          <p className="text-body-sm">
            {t("server.security.fail2ban.install_help")}
          </p>
        </div>
      ) : (
        <TabsInline
          tabs={tabs}
          defaultTab={_forceTab ?? "settings"}
          ariaLabel={t("server.security.fail2ban.tabs_aria")}
          // The settings tab holds the custom draft; unmounting it on a tab switch dropped it unasked (WR-04).
          keepMounted
        />
      )}
    </Modal>
  );
}
