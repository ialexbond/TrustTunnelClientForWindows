import { useEffect, useId, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Send, Trash2, Play, Square, ExternalLink } from "lucide-react";
import { Modal } from "../../shared/ui/Modal";
import { ActionRow, type ActionRowItem } from "../../shared/ui/ActionRow";
import { cn } from "../../shared/lib/cn";
import { NumberInput, RowToggle, SettingsRow } from "../../shared/ui";
import { Button } from "../../shared/ui/Button";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { copyText } from "../../shared/utils/copyText";
import { useOpenExternalLink } from "../../shared/utils/openExternalLink";
import { ChangeSteps, type ChangeStep } from "./ChangeSteps";
import { CopyLinkField } from "./CopyLinkField";
import { DomainCheckBlock } from "./DomainCheckBlock";
import { MtProtoUpgradeNoticeConnected } from "./MtProtoUpgradeNotice";
import { kindsOf, needsKey, WEB_UNREAD, withKind, type ProxyKind, type ProxyKinds } from "./proxyKinds";
import { isForeignProxy, proxyUnread, type MtProtoState } from "./useMtProtoState";

/**
 * MtProtoModal — the window «Прокси для Telegram» (Phase 17 Plan 04, D-4.1; phase 47).
 *
 * One proxy on the server with two ways to it, each with its switch: MTProto on a port of its own
 * and WEB, which looks like the server's website from outside. At least one of them stays on.
 *
 *  - Install view (no proxy): the switches choose what to install, with the port of MTProto.
 *  - Installed view: a switch changes the server at once; every way shows its link under it.
 *  - A change that takes minutes shows its steps in place of the settings, with a cancel.
 *  - A proxy the app did not install shows only what belongs to it and can be replaced.
 *
 * A switch moves nothing in the window: its texts and fields keep their places (0 px).
 *
 * T-03 invariants (Modal lifecycle): never `if (!isOpen) return null` in front of <Modal>, the
 * primitive owns its 200 ms exit animation; the local state is cleaned up after it.
 *
 * D-29 invariant: neither a link (both carry the key) nor anything typed reaches the activity
 * log, only what was done: the port, which way was switched, that a link was copied.
 */

export interface MtProtoModalProps {
  isOpen: boolean;
  onClose: () => void;
  state: MtProtoState;
  /** Unused since WR-19 (the modal logs no typed SSH value); optional until the callers drop it. */
  sshParams?: {
    host: string;
    port: number;
    user: string;
    password: string;
    keyPath?: string;
    keyData?: string;
  };
}

// MTP-04 / D-12: the fixed https address of the method the connection fix is adapted from.
const MEKO_REPOSITORY_URL = "https://github.com/Mekotofeuka/MTPROTO_FIX_By_MEKO";

const onOff = (on: boolean) => (on ? "on" : "off");

export function MtProtoModal({ isOpen, onClose, state }: MtProtoModalProps) {
  const { t } = useTranslation();
  const { log } = useActivityLog();
  const pushSnack = useSnackBar();
  const openExternalLink = useOpenExternalLink();
  const webTextId = useId();

  // ── Local form state ──
  const [portInput, setPortInput] = useState<string>("");
  const [portError, setPortError] = useState<string | null>(null);
  // What the user chose in the install view; until then everything the server can do is on.
  const [picked, setPicked] = useState<Partial<ProxyKinds>>({});
  // UAT 2026-05-20 — `cancelling` flips to true the moment the user clicks «Отменить», BEFORE the
  // backend observes the cancel flag at its next checkpoint. Without this the button looks dead
  // for as long as the current command keeps running on the server.
  const [cancelling, setCancelling] = useState(false);
  const [lostNoticeClosed, setLostNoticeClosed] = useState(false);

  const { status, change } = state;
  const installed = status?.installed ?? false;
  const managedByUs = status?.managedByUs ?? false;
  // D-09: installed, but not by the app (and not just a remembered guess).
  const foreign = isForeignProxy(status);
  const statusPending = state.statusSettled === false;
  // Nothing here is known about the proxy before the server answers: a remembered link says only that
  // there was one, so the window neither calls it stopped nor offers to start it.
  const remembered = Boolean(status?.fromCache);
  const unread = proxyUnread(state) || remembered;
  const checking = statusPending || state.loading;
  const ours = installed && !foreign && !unread;
  const active = status?.active ?? false;
  const proxyLink = status?.proxy_link ?? "";
  const web = status?.web ?? WEB_UNREAD;

  // ── T-03: cleanup delayed by 200ms after close (matches Modal exit animation) ──
  useEffect(() => {
    if (isOpen) return;
    const timer = setTimeout(() => {
      setPortInput("");
      setPortError(null);
      setPicked({});
      setCancelling(false);
      setLostNoticeClosed(false);
    }, 200);
    return () => clearTimeout(timer);
  }, [isOpen]);

  // «Отменяем…» belongs to one run: it ends with it, however it ended.
  const stoppable = state.installing || Boolean(change?.long);
  useEffect(() => {
    if (!stoppable) setCancelling(false);
  }, [stoppable]);

  // ── Default port on first open when not installed ──
  // Phase 17.1 (D-2.3 / D-2.4): 8443 per the mtproto-org/proxy guide, 443 belongs to the VPN.
  // portInput excluded from deps intentionally — fires only when isOpen/installed flips
  // (the "initialize on open" pattern). Including portInput would re-fire on every keystroke.
  useEffect(() => {
    if (isOpen && !installed && portInput === "") {
      setPortInput("8443");
    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, installed]);

  // The website, its domain and the server program belong to other cards, and WEB depends on all
  // three: the server is read again at every opening. The last answer stays on screen meanwhile,
  // and a notice about an earlier change has been seen by then.
  useEffect(() => {
    if (!isOpen) return;
    state.dismissFailure();
    if (!statusPending && !state.loading) void state.load({ silent: !unread });
  // eslint-disable-next-line react-hooks/exhaustive-deps -- once per opening
  }, [isOpen]);

  // ── The two ways ──
  const wantsWeb = web.block === null && (picked.web ?? true);
  const wanted: ProxyKinds = { mtproto: (picked.mtproto ?? true) || !wantsWeb, web: wantsWeb };
  const current: ProxyKinds = status ? kindsOf(status) : { mtproto: false, web: false };
  // A change of the other way repairs a WEB that is switched on but does not work. One that nothing
  // can repair now is left out: it would only make the server refuse the change.
  const kept: ProxyKinds = { ...current, web: current.web && web.block === null };

  const move = (kinds: ProxyKinds, kind: ProxyKind, on: boolean, then: (next: ProxyKinds) => void) => {
    const next = withKind(kinds, kind, on);
    if (next) then(next);
    else pushSnack(t("server.service.mtproto.kinds.one_stays"), "warning");
  };
  const pickKind = (kind: ProxyKind, on: boolean) => move(wanted, kind, on, setPicked);
  const changeKind = (kind: ProxyKind, on: boolean) =>
    move(kept, kind, on, (next) => {
      log("STATE", `mtproto.kinds.change mtproto=${onOff(next.mtproto)} web=${onOff(next.web)}`);
      void state.changeKinds(next, kind);
    });

  // ── Handlers ──

  // E-14 (09-08): the port range is checked here before anything is sent.
  const validatePort = (): number | null => {
    const parsed = parseInt(portInput, 10);
    if (isNaN(parsed) || parsed < 1024 || parsed > 65535) {
      setPortError(t("server.service.mtproto.port_validation_error"));
      return null;
    }
    setPortError(null);
    return parsed;
  };

  const handleInstall = () => {
    const port = wanted.mtproto ? validatePort() : null;
    if (wanted.mtproto && port === null) return;
    log("STATE", `mtproto.install.start port=${port ?? "none"}${wanted.web ? " web=on" : ""}`);
    void state.install(port, wanted.web);
  };

  const handleUninstall = () => {
    log("STATE", "mtproto.uninstall.start");
    void state.requestUninstall();
  };

  const handleCopy = async (kind: ProxyKind, link: string) => {
    if (await copyText(link)) {
      if (kind === "web") log("USER", "mtproto.web_link.copied");
      else log("USER", "mtproto.link.copied");
      pushSnack(t("server.users.link_copied"));
    } else {
      // IN-13: a failed copy says so instead of doing nothing.
      pushSnack(t("errors.copy_failed"), "error");
    }
  };

  // D-05: the domain check runs once per open — for a new install, and for a proxy the app
  // installed (its domain is fixed by the links). A proxy the app did not install is left alone,
  // and so is the domain while MTProto, the only way that uses it, is off.
  // While the first status read is still pending nothing is checked, so one open is one check.
  const domainMode: "install" | "existing" | null = !isOpen || statusPending || unread
    ? null
    : !installed
      ? "install"
      : managedByUs && current.mtproto
        ? "existing"
        : null;
  const checkDomain = state.checkDomain;
  useEffect(() => {
    if (domainMode !== null) void checkDomain();
  }, [domainMode, checkDomain]);

  // Any running server change (install, uninstall, start/stop, a way or the fix switched, upgrade,
  // domain change, replacement) holds the window open and turns the other controls off.
  const serverBusy = state.anyBusy;

  // D-06 / D-07: the connection fix is shown only for a proxy the app installed and whose state
  // file it can read. An old proxy without that file gets the fix through the upgrade, not here.
  const fixState = status?.fixState ?? "unknown";
  const showFix = managedByUs && fixState !== "unknown";
  const fixReason = status?.fixReason ?? null;

  // ── The steps of a change that takes a while ──

  // The install, the reinstall with another domain and the replacement run the same pipeline.
  const pipelineRows = (running: number, outcome: MtProtoState["stepStatus"]): ChangeStep[] =>
    state.steps.flatMap((step, index): ChangeStep[] => {
      if (step.key === "complete") return [];
      if (index < running || outcome === "completed") return [{ ...step, status: "done" }];
      if (index > running) return [{ ...step, status: "pending" }];
      return [{ ...step, status: outcome === "error" ? "failed" : "running" }];
    });

  let steps: ChangeStep[] | null = null;
  if (change?.long) {
    steps = change.steps.map(({ step, status: stepStatus }) => ({
      key: step,
      label: t(`server.service.mtproto.change.steps.${step === "proxy" && installed ? "update" : step}`),
      status: stepStatus,
    }));
  } else if (state.installing) {
    steps = pipelineRows(state.currentStep, state.stepStatus);
  } else if ((state.domainBusy || state.foreignBusy) && state.reinstallStep !== null) {
    steps = pipelineRows(state.reinstallStep, "active");
  }

  // 18-UAT (point of no return): a run can be stopped until its last part begins: the start of
  // the service in an install of MTProto alone, the new settings in every other change. After that
  // the server finishes by itself, so «Отменить» stays in its place but goes DISABLED, like the
  // corner ×: the button never offers a cancel it cannot perform.
  const serviceStart = state.steps.findIndex((step) => step.key === "start_service");
  const committing = change
    ? change.steps.some(({ step, status: stepStatus }) => step === "settings" && stepStatus !== "pending")
    : serviceStart >= 0 && state.currentStep >= serviceStart;

  const siteRuns = change?.steps.some(({ step, status: s }) => step === "site" && s === "running");
  const stepNote = cancelling
    ? t("server.service.mtproto.change.cancel_note")
    : siteRuns
      ? t("server.service.camouflage.card.slow_web_server")
      : undefined;

  // Pinned footer (Phase 37, D-18): the window actions never scroll away. Modal-footer standard
  // (09-25, owner §6):
  //   - a run that can be stopped: «Отменить» alone.
  //   - unread: «Повторить» alone, because every other action depends on what the server says.
  //   - foreign (a proxy the app did not install, G-39-46): «Заменить прокси» alone, primary, on the
  //     right like the footers of other windows. Stop, Start and Delete are not offered for a
  //     proxy the app did not set up; the replacement goes through the hook's probe and confirm.
  //   - installed: left→right [Удалить (danger-outline)] then the primary slot [Stop/Start].
  //     «Остановить» = secondary (a reversible action), «Запустить» = solid primary — both real
  //     actions, sharing one slot (owner §6.4). «Удалить» is the window's only red control
  //     (39-UAT G-39-13). The corner × replaces the old labeled «Закрыть».
  //   - no proxy: «Установить».
  const footerActions: ActionRowItem[] = stoppable
    ? [
        {
          key: "cancel",
          label: t(cancelling ? "server.service.mtproto.cancelling" : "server.service.mtproto.cancel_install"),
          variant: "danger-outline",
          loading: cancelling,
          disabled: !cancelling && committing,
          onClick: () => {
            setCancelling(true);
            void state.cancelInstall();
          },
          testId: "mtproto-cancel-install-button",
        },
      ]
    : unread
    ? [
        {
          key: "read-again",
          label: t("server.service.mtproto.retry"),
          variant: "primary",
          loading: checking,
          onClick: () => void state.load(),
          testId: "mtproto-read-again-button",
        },
      ]
    : foreign
    ? [
        // D-09 / G-39-46: disabled while any change runs (owner rule 9); the pressed one keeps its
        // spinner (Button dims loading and disabled alike).
        {
          key: "replace-foreign",
          label: t("server.service.mtproto.foreign.button"),
          variant: "primary",
          loading: state.foreignBusy,
          disabled: serverBusy,
          onClick: () => void state.replaceForeign(),
          testId: "mtproto-replace-foreign-button",
        },
      ]
    : installed
    ? [
        {
          key: "uninstall",
          label: t("server.service.mtproto.uninstall"),
          variant: "danger-outline",
          icon: <Trash2 className="w-3.5 h-3.5" />,
          loading: state.uninstalling,
          disabled: serverBusy,
          onClick: handleUninstall,
        },
        active
          ? {
              key: "stop",
              label: t("server.service.mtproto.stop"),
              variant: "secondary",
              icon: <Square className="w-3.5 h-3.5" />,
              loading: state.toggling,
              disabled: serverBusy,
              onClick: () => void state.stop(),
              testId: "mtproto-stop-button",
            }
          : {
              key: "start",
              label: t("server.service.mtproto.start"),
              variant: "primary",
              icon: <Play className="w-3.5 h-3.5" />,
              loading: state.toggling,
              disabled: serverBusy,
              onClick: () => void state.start(),
              testId: "mtproto-start-button",
            },
      ]
    : [
        {
          key: "install",
          label: t("server.service.mtproto.install"),
          variant: "primary",
          disabled: serverBusy || checking,
          onClick: handleInstall,
          testId: "mtproto-install-button",
        },
      ];

  // ── The body ──

  const caption = (text: string) => (
    <p className="text-caption pb-[var(--space-3)]" style={{ color: "var(--color-text-muted)" }}>
      {text}
    </p>
  );

  /** What stands under a switch belongs to it, so only the next row draws a line. */
  const under = (content: ReactNode) => <div className="pb-[var(--space-3)]">{content}</div>;

  const dimmed = "opacity-[var(--opacity-disabled)]";

  const wayRows = (
    kinds: ProxyKinds,
    onToggle: (kind: ProxyKind, on: boolean) => void,
    locked: boolean,
    parts: { mtproto: ReactNode; web: ReactNode },
  ) => {
    const pressed = change?.pressed;
    // The pressed switch stands where it was moved to until the server has answered.
    const position = (kind: ProxyKind) => (change && pressed === kind ? change.kinds[kind] : kinds[kind]);
    // What cannot be switched on can still be switched off.
    const webBlock = kinds.web ? null : web.block;
    return (
      <>
        <SettingsRow
          label="MTProto"
          description={t("server.service.mtproto.kinds.mtproto")}
          control={
            <RowToggle
              checked={position("mtproto")}
              onChange={(on) => onToggle("mtproto", on)}
              busy={pressed === "mtproto"}
              disabled={pressed !== "mtproto" && locked}
              aria-label="MTProto"
            />
          }
        />
        {parts.mtproto}
        <SettingsRow
          separated
          label="WEB"
          description={
            webBlock ? t(`server.service.mtproto.web.block.${webBlock}`) : t("server.service.mtproto.kinds.web")
          }
          descriptionId={webTextId}
          control={
            <RowToggle
              checked={position("web")}
              onChange={(on) => onToggle("web", on)}
              busy={pressed === "web"}
              disabled={pressed !== "web" && (locked || webBlock !== null)}
              aria-label="WEB"
              aria-describedby={webTextId}
            />
          }
        />
        {parts.web}
      </>
    );
  };

  // D-12 / MTP-04: credit for the method, one line (owner rule 5, 2026-11-12: the long
  // «неофициальная адаптация» sentence was a lecture). «Модифицированный» keeps the wording clear
  // of presenting this as an official MEKO release, which the method's licence requires.
  const creditNote = (
    <p
      className="text-caption"
      style={{ color: "var(--color-text-muted)" }}
      data-testid="mtproto-credit"
    >
      {t("server.service.mtproto.credit_line_before")}
      <button
        type="button"
        aria-label={t("server.service.mtproto.credit_link_aria")}
        onClick={() => void openExternalLink(MEKO_REPOSITORY_URL)}
        className={cn(
          "inline-flex items-center gap-[var(--space-1)] rounded-[var(--radius-sm)]",
          "text-[var(--color-accent-fg)] hover:underline",
          "outline-none focus-visible:shadow-[var(--focus-ring)]",
        )}
      >
        MEKO
        <ExternalLink className="w-3 h-3" aria-hidden="true" />
      </button>
      {t("server.service.mtproto.credit_line_after")}
    </p>
  );

  // The failure of an action is told by the snackbar too, except for a change of the ways: the
  // window is always there to say it. In the install view it stays until the next attempt.
  const failure = state.changeFailure ?? (installed ? null : state.error);
  const failureNotice = failure && (
    <ErrorBanner
      variant="error"
      message={failure.text}
      detail={failure.detail}
      onDismiss={state.dismissFailure}
      data-testid="mtproto-failure"
    />
  );

  const domainBlock = state.domainCheck && (
    <DomainCheckBlock
      mode={installed ? "existing" : "install"}
      result={state.domainCheck.result}
      domain={state.domainCheck.domain}
      suggestedDomain={state.domainCheck.suggestedDomain}
      choice={state.domainChoice}
      onChoiceChange={state.setDomainChoice}
      onRetry={() => void state.checkDomain()}
      onChangeDomain={() => void state.reinstallWithDomain()}
      busy={state.domainBusy}
      disabled={serverBusy && !state.domainBusy}
    />
  );

  // D-05: does the proxy domain work for iPhone? The result never blocks the install; the user's
  // choice (recommended domain or their own) is read by the hook at install. It belongs to MTProto
  // and keeps its place without it.
  const domainRow = (off: boolean) => (
    <div inert={off} className={cn("pb-[var(--space-3)]", off && dimmed)}>
      {domainBlock}
    </div>
  );

  const stepsView = steps && (
    <div className="py-[var(--space-2)]">
      <ChangeSteps
        steps={steps}
        note={stepNote}
        statusLabels={{
          done: t("server.service.camouflage.card.step_state.done"),
          running: t("server.service.camouflage.card.step_state.running"),
          pending: t("server.service.camouflage.card.step_state.pending"),
          failed: t("server.service.camouflage.card.step_state.failed"),
        }}
        aria-label={t("server.service.mtproto.change.steps_label")}
      />
    </div>
  );

  const unreadNotice = (
    <ErrorBanner
      variant="info"
      message={t(checking ? "server.service.mtproto.card.checking" : "server.service.mtproto.card.unread")}
      className="w-full"
      data-testid="mtproto-unread"
    />
  );

  // Stopped proxy: one line, not a lecture. The footer offers «Запустить» for the app's own proxy
  // only; a foreign one is replaced, not started (G-39-46).
  const stoppedNotice = !active && (
    <div
      className="flex items-start gap-2 p-3 rounded-[var(--radius-md)] text-body-sm"
      style={{
        backgroundColor: "var(--color-warning-tint-08)",
        border: "1px solid var(--color-status-connecting-border)",
        color: "var(--color-text-secondary)",
      }}
      data-testid="mtproto-stopped-banner"
    >
      <Square
        className="w-4 h-4 shrink-0 mt-0.5"
        style={{ color: "var(--color-warning-fg)" }}
        aria-hidden="true"
      />
      <span>{t("server.service.mtproto.stopped_line")}</span>
    </div>
  );

  const webNeeds = needsKey(web.needs);
  const installView = (
    <div className="flex flex-col">
      {failureNotice && under(failureNotice)}
      {wayRows(wanted, pickKind, false, {
        mtproto: (
          <>
            {under(
              <>
                <label
                  className={cn("text-caption block mb-1", !wanted.mtproto && dimmed)}
                  style={{ color: "var(--color-text-muted)" }}
                >
                  {t("server.service.mtproto.port_label")}
                </label>
                <NumberInput
                  value={portInput}
                  onChange={setPortInput}
                  min={1024}
                  max={65535}
                  placeholder={t("server.service.mtproto.port_placeholder")}
                  disabled={!wanted.mtproto}
                  aria-label={t("server.service.mtproto.port_label")}
                />
                {portError && wanted.mtproto && (
                  <p
                    className="text-caption mt-1"
                    style={{ color: "var(--color-status-error)" }}
                    role="alert"
                  >
                    {portError}
                  </p>
                )}
              </>,
            )}
            {domainBlock && domainRow(!wanted.mtproto)}
          </>
        ),
        // Said whatever the switch says: the words must not come and go with it.
        web: web.block === null && webNeeds && caption(t(`server.service.mtproto.web.needs.${webNeeds}`)),
      })}
      {creditNote}
    </div>
  );

  // WEB is switched on, but a part of it is gone. The switch gives it up; the button brings it back,
  // unless something stands in its way, and then the notice says what.
  const lostNotice = active && web.lost !== null && !lostNoticeClosed && (
    <ErrorBanner
      variant="warning"
      message={
        web.block
          ? `${t("server.service.mtproto.web.lost.blocked")} ${t(`server.service.mtproto.web.block.${web.block}`)}`
          : t(`server.service.mtproto.web.lost.${web.lost}`)
      }
      action={
        web.block === null && (
          <Button
            variant="secondary"
            size="sm"
            disabled={serverBusy}
            onClick={() => changeKind("web", true)}
            data-testid="mtproto-web-restore-button"
          >
            {t("server.service.mtproto.web.restore")}
          </Button>
        )
      }
      onDismiss={() => setLostNoticeClosed(true)}
      data-testid="mtproto-web-lost"
    />
  );

  const mtprotoPlaceholder = !current.mtproto
    ? "server.service.mtproto.links.mtproto_off"
    : active
      ? "server.service.mtproto.fetching_link"
      : "server.service.mtproto.links.stopped";
  const webPlaceholder = !current.web
    ? "server.service.mtproto.links.web_off"
    : web.on
      ? "server.service.mtproto.links.stopped"
      : "server.service.mtproto.links.web_lost";

  // Connection fix (D-06, G-39-13): one row, the switch in plain sight. A fix that was not applied
  // says why in the row's own description line; the switch turns it on again. It is about the public
  // port, so without MTProto there is nothing for it to do.
  const fixRow = showFix && (
    <div data-testid="mtproto-fix-row">
      <SettingsRow
        separated
        disabled={!current.mtproto}
        label={t("server.service.mtproto.fix.row")}
        description={
          fixState === "not_applied" && fixReason
            ? t(`server.service.mtproto.fix.reason_row.${fixReason}`)
            : t("server.service.mtproto.fix.summary")
        }
        control={
          <RowToggle
            checked={fixState === "on"}
            onChange={(enabled) => void state.setFixEnabled(enabled)}
            busy={state.fixBusy}
            disabled={(serverBusy && !state.fixBusy) || !current.mtproto}
            aria-label={t("server.service.mtproto.fix.row")}
          />
        }
      />
    </div>
  );

  // Port row. D-10 / G-39-13: no server setting helps when the port or IP is blocked, so the row's
  // own description line says so in one sentence and points at the one thing that helps (a new
  // port). Plain text, no port-change control by design. A foreign proxy shows the port alone: the
  // hint is advice about the app's own install (39-UI-SPEC C7).
  const portRow = (separated: boolean, off = false) => (
    <SettingsRow
      separated={separated}
      disabled={off}
      label={t("server.service.mtproto.port_label")}
      description={foreign ? undefined : t("server.service.mtproto.port_hint_line")}
      control={
        <span className={cn("text-mono-sm", off && dimmed)} style={{ color: "var(--color-text-primary)" }}>
          {status?.port}
        </span>
      }
    />
  );

  const installedView = (
    <div className="flex flex-col">
      {/* Status notices first (owner rule 5, 2026-11-12), then the two ways. Phase 39 (D-07): the
          upgrade offer renders nothing for an up-to-date, foreign or fix-off proxy. */}
      <div className="flex flex-col gap-[var(--space-3)] pb-[var(--space-3)] empty:hidden">
        {failureNotice}
        <MtProtoUpgradeNoticeConnected state={state} />
        {stoppedNotice}
        {lostNotice}
      </div>

      {/* A change would switch off a WEB nobody could read. */}
      {wayRows(current, changeKind, serverBusy || !active || web.block === "unread", {
        mtproto: under(
          <CopyLinkField
            value={active && current.mtproto && proxyLink ? proxyLink : null}
            placeholder={t(mtprotoPlaceholder)}
            aria-label={t("server.service.mtproto.links.mtproto")}
            copyLabel={t("server.service.mtproto.links.copy_mtproto")}
            onCopy={() => void handleCopy("mtproto", proxyLink)}
            data-testid="mtproto-proxy-link"
          />,
        ),
        web: (current.web || web.block === null) && (
          <>
            {under(
              <CopyLinkField
                value={web.link}
                placeholder={t(webPlaceholder)}
                aria-label={t("server.service.mtproto.links.web")}
                copyLabel={t("server.service.mtproto.links.copy_web")}
                onCopy={() => void handleCopy("web", web.link ?? "")}
                data-testid="mtproto-web-link"
              />,
            )}
            {caption(t("server.service.mtproto.web.share_note"))}
          </>
        ),
      })}

      {fixRow}
      {portRow(true, !current.mtproto)}
      {domainBlock && domainRow(!current.mtproto)}
      {creditNote}
    </div>
  );

  // A proxy the app did not install (D-09 / G-39-46), or one it only remembers. The window shows
  // what is known of it: one short notice, the link (of an official MTProxy when it is clear,
  // TG-04) and the port.
  const otherProxyView = (
    <div className="flex flex-col gap-[var(--space-3)]">
      {foreign ? (
        <ErrorBanner
          variant="info"
          message={
            status?.legacyMtproxy
              ? t("server.service.mtproto.foreign.legacy.notice")
              : t("server.service.mtproto.foreign.notice")
          }
          className="w-full"
          data-testid="mtproto-foreign"
        />
      ) : (
        unreadNotice
      )}
      {foreign && stoppedNotice}
      {proxyLink && (remembered || status?.legacyMtproxy) && (
        <div>
          <p className="text-caption mb-1" style={{ color: "var(--color-text-muted)" }}>
            {t("server.service.mtproto.proxy_link_label")}
          </p>
          <CopyLinkField
            value={proxyLink}
            aria-label={t("server.service.mtproto.proxy_link_label")}
            copyLabel={t("server.service.mtproto.copy")}
            onCopy={() => void handleCopy("mtproto", proxyLink)}
            data-testid="mtproto-proxy-link"
          />
        </div>
      )}
      {(status?.port ?? 0) > 0 && portRow(false)}
      {!foreign && creditNote}
    </div>
  );

  // T-03: NEVER `if (!isOpen) return null` — Modal primitive owns 200ms exit animation
  return (
    <Modal
      isOpen={isOpen}
      onClose={onClose}
      size="md"
      showCloseButton
      // 18-UAT: keep the corner × VISIBLE but DISABLED while the server is being changed — the
      // app's canonical in-flight pattern. Backdrop-click + Escape are also gated so the window
      // can't be silently abandoned while the backend keeps working on the server.
      closeButtonDisabled={serverBusy}
      closeOnBackdrop={!serverBusy}
      closeOnEscape={!serverBusy}
      // Pinned layout (Phase 37): the header and the footer stay in view, only the body scrolls.
      header={
        <div className="flex items-center gap-2 pr-[var(--space-7)]">
          <Send
            className="w-5 h-5 shrink-0"
            style={{ color: "var(--color-accent-interactive)" }}
            aria-hidden="true"
          />
          <h2 className="text-title">{t("server.service.mtproto.card.title")}</h2>
        </div>
      }
      footer={<ActionRow surface="dialog" actions={footerActions} />}
    >
      {stepsView ??
        (ours ? installedView : installed ? otherProxyView : unread || statusPending ? unreadNotice : installView)}
    </Modal>
  );
}
