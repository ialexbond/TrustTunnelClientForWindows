import { useEffect, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Waypoints } from "lucide-react";
import { cn } from "../../shared/lib/cn";
import { ActionRow, type ActionRowItem } from "../../shared/ui/ActionRow";
import { Button } from "../../shared/ui/Button";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { Input } from "../../shared/ui/Input";
import { Modal } from "../../shared/ui/Modal";
import { ProgressBar } from "../../shared/ui/ProgressBar";
import { Select } from "../../shared/ui/Select";
import { SettingsRow } from "../../shared/ui/SettingsRow";
import { ChangeSteps } from "./ChangeSteps";
import { ForgetHostKeyButton } from "./ForgetHostKeyButton";
import { RelayAccessFields } from "./RelayAccessFields";
import { deriveRelayView, EMPTY_ACCESS, isBroken, typedAccess, typedPort, type RelayView } from "./relayView";
import type { RelayState } from "./useRelayState";

/**
 * RelayModal — Phase 42 (RELAY-02, RELAY-03, D-05, D-07, D-12, D-14).
 *
 * The window of the «Релей» card holds the whole service: the fields of a new relay, the steps
 * of a running change, and for a relay that exists its address, the connection on this PC and the
 * ways to check, repair and remove it. The access to the relay's server is asked for again only
 * when the app has none that works.
 *
 * D-29: the typed password and the relay's address go to the hook and nowhere else.
 */

export interface RelayModalProps {
  isOpen: boolean;
  onClose: () => void;
  state: RelayState;
}

/** The forget button ignores clicks for a moment after it appears (see SshConnectForm). */
const FORGET_ARM_DELAY_MS = 1000;
const DEFAULT_PORT = 443;

/** What is wrong with a state, and what to do about it. */
const MESSAGE_KEY: Partial<Record<RelayView, string>> = {
  unread: "server.service.relay.card.unread",
  unfinished: "server.service.relay.modal.unfinished",
  relay_silent: "server.service.relay.modal.relay_silent",
  main_silent: "server.service.relay.modal.main_silent",
  bad_certificate: "server.service.relay.modal.bad_certificate",
  foreign_certificate: "server.service.relay.modal.foreign_certificate",
  no_tunnel: "server.service.relay.modal.no_tunnel",
  unknown: "server.service.relay.modal.unknown",
};

export function RelayModal({ isOpen, onClose, state }: RelayModalProps) {
  const { t } = useTranslation();
  const { status, saved, users, loading, busy, operation, failure, adding, cancellable, cancelling } = state;
  const view = deriveRelayView(state);

  const [draft, setDraft] = useState(EMPTY_ACCESS);
  const [domain, setDomain] = useState("");
  const [port, setPort] = useState(String(DEFAULT_PORT));
  const [user, setUser] = useState("");
  // A repair or a removal the app has no access for: the window asks for it first.
  const [asked, setAsked] = useState<"repair" | "remove" | null>(null);
  // The failure whose forget button may be pressed: a new one starts without it.
  const [armedFor, setArmedFor] = useState<RelayState["failure"]>(null);

  // A closed window keeps no password. The exit animation runs first.
  useEffect(() => {
    if (isOpen) return;
    const timer = setTimeout(() => {
      setDraft(EMPTY_ACCESS);
      setAsked(null);
    }, 200);
    return () => clearTimeout(timer);
  }, [isOpen]);

  useEffect(() => {
    if (!failure?.hostKey) return;
    const timer = setTimeout(() => setArmedFor(failure), FORGET_ARM_DELAY_MS);
    return () => clearTimeout(timer);
  }, [failure]);

  const access = typedAccess(draft);
  const relayPort = typedPort(port, DEFAULT_PORT);
  const exists = view !== "off" && view !== "unavailable" && status !== null;
  // A started change has its access. What it ends with decides whether it is asked for again.
  if (busy && asked !== null) setAsked(null);
  // The fields stay while the reason is a refused access, also after the action was tried.
  const asking = exists ? (failure?.needsAccess && failure.operation !== "setup" ? failure.operation : asked) : null;
  const chosenUser = users.includes(user) ? user : (users[0] ?? "");
  const waiting = busy || loading || adding;

  const start = (action: "repair" | "remove") => {
    if (asking !== action && !saved) {
      setAsked(action);
      return;
    }
    void state[action](asking === action ? access : null);
  };

  /** The sentence above the fields, as in the other windows that set something up. */
  const intro = (text: string) => (
    <p className="text-body-sm" style={{ color: "var(--color-text-secondary)" }}>
      {text}
    </p>
  );
  const caption = (text: string) => (
    <p className="text-caption break-words" style={{ color: "var(--color-text-muted)" }}>
      {text}
    </p>
  );

  // One message at a time: the reason of the last failed change, else what is wrong with the state.
  const messageKey = MESSAGE_KEY[view];
  const message = failure ?? (messageKey ? { message: t(messageKey), detail: undefined } : null);
  const banner = message && (
    <ErrorBanner variant="warning" message={message.message} detail={message.detail} data-testid="relay-message" />
  );
  const hostKey = failure?.hostKey;
  const forgetKey = hostKey && (
    <ForgetHostKeyButton
      host={hostKey.host}
      port={hostKey.port}
      disabled={waiting}
      armed={armedFor === failure}
      onForgotten={state.clearFailure}
    />
  );

  const actions: ActionRowItem[] = [];
  const removeAction: ActionRowItem = {
    key: "remove",
    label: t("server.service.relay.modal.remove"),
    variant: "danger-outline",
    disabled: waiting || (asking === "remove" && !access),
    onClick: () => start("remove"),
    testId: "relay-remove-button",
  };
  const checkAction: ActionRowItem = {
    key: "check",
    label: t("server.service.relay.modal.check"),
    variant: "secondary",
    loading,
    disabled: waiting,
    onClick: () => void state.refresh(),
    testId: "relay-check-button",
  };
  const repairAction: ActionRowItem = {
    key: "repair",
    label:
      view === "unfinished"
        ? t("server.service.relay.modal.finish")
        : t("server.service.relay.modal.repair"),
    variant: "primary",
    disabled: waiting || (asking === "repair" && !access),
    onClick: () => start("repair"),
    testId: "relay-repair-button",
  };

  // A window with fields keeps the distance of the form that connects to a server.
  const hasFields = view === "off" || asking !== null;
  let body: ReactNode;
  if (view === "applying") {
    if (operation === "setup") {
      actions.push({
        key: "cancel",
        label: cancelling
          ? t("server.service.relay.modal.cancelling")
          : t("server.service.relay.modal.cancel"),
        variant: "danger-outline",
        loading: cancelling,
        disabled: !cancelling && !cancellable,
        onClick: () => void state.cancel(),
        testId: "relay-cancel-button",
      });
    }
    body = (
      <ChangeSteps
        steps={state.steps}
        note={operation === "remove" ? undefined : t("server.service.relay.modal.slow_note")}
        statusLabels={{
          done: t("server.service.camouflage.card.step_state.done"),
          running: t("server.service.camouflage.card.step_state.running"),
          pending: t("server.service.camouflage.card.step_state.pending"),
          failed: t("server.service.camouflage.card.step_state.failed"),
        }}
        aria-label={t("server.service.relay.modal.steps_label")}
      />
    );
  } else if (view === "loading") {
    body = (
      <ProgressBar
        indeterminate
        value={0}
        size="sm"
        color="accent"
        label={t("server.service.relay.card.checking")}
      />
    );
  } else if (view === "unread") {
    actions.push(checkAction);
    body = banner;
  } else if (view === "unavailable") {
    body = caption(t("server.service.relay.modal.unavailable"));
  } else if (view === "off") {
    actions.push({
      key: "setup",
      label: t("server.service.relay.modal.setup"),
      variant: "primary",
      disabled: waiting || !access || !domain.trim() || relayPort === null,
      onClick: () => {
        if (access && relayPort !== null) void state.setup(access, domain.trim(), relayPort);
      },
      testId: "relay-setup-button",
    });
    body = (
      <>
        {/* The reason of a failed try takes the place of the introduction: at the end it would lie below the fold. */}
        {banner ?? intro(t("server.service.relay.modal.about"))}
        {forgetKey}
        <RelayAccessFields draft={draft} onChange={setDraft} />
        <div>
          <div className="flex items-start gap-2">
            <div className="min-w-0 flex-1">
              <Input
                label={t("server.service.relay.fields.domain")}
                value={domain}
                onChange={(e) => setDomain(e.target.value)}
                placeholder="relay.example.com"
              />
            </div>
            <div className="w-[80px] shrink-0">
              <Input
                label={t("server.service.relay.fields.port")}
                value={port}
                onChange={(e) => setPort(e.target.value.replace(/\D/g, ""))}
                placeholder={String(DEFAULT_PORT)}
                inputMode="numeric"
                error={relayPort === null ? t("server.config.error_port_range") : undefined}
              />
            </div>
          </div>
          <div className="mt-[var(--space-1)]">{caption(t("server.service.relay.fields.domain_hint"))}</div>
        </div>
      </>
    );
  } else if (asking) {
    // Only the access is missing: the domain and the port are known from the main server.
    actions.push({
      key: "back",
      label: t("server.service.relay.modal.back"),
      variant: "ghost",
      disabled: waiting,
      onClick: () => {
        setAsked(null);
        state.clearFailure();
      },
    });
    if (asking === "remove") {
      actions.push({
        key: "remove-main",
        label: t("server.service.relay.modal.remove_main_only"),
        variant: "secondary",
        disabled: waiting,
        onClick: () => void state.remove(null, true),
        testId: "relay-remove-main-button",
      });
    }
    actions.push(asking === "remove" ? removeAction : repairAction);
    body = (
      <>
        {/* Not the message about the state: it names buttons that are not here. */}
        {failure ? banner : intro(t("server.service.relay.modal.access"))}
        {forgetKey}
        <RelayAccessFields draft={draft} onChange={setDraft} />
      </>
    );
  } else {
    actions.push(removeAction);
    if (view !== "unfinished") actions.push(checkAction);
    if (view === "unfinished" || isBroken(view)) actions.push(repairAction);
    body = (
      <>
        {banner}
        <div className="flex flex-col">
          <SettingsRow
            label={status?.domain ?? ""}
            description={t("server.service.relay.modal.address", {
              address: status?.address ?? "",
              port: status?.port ?? DEFAULT_PORT,
            })}
            control={null}
          />
          {view === "on" && (
            <>
              {users.length > 1 && (
                <SettingsRow
                  separated
                  label={t("server.service.relay.modal.user")}
                  control={
                    <Select
                      fullWidth={false}
                      className="w-40"
                      aria-label={t("server.service.relay.modal.user")}
                      options={users.map((name) => ({ value: name, label: name }))}
                      value={chosenUser}
                      onChange={(e) => setUser(e.target.value)}
                      disabled={waiting}
                    />
                  }
                />
              )}
              <SettingsRow
                separated
                label={t("server.service.relay.modal.connection")}
                description={t("server.service.relay.modal.connection_hint")}
                control={
                  <Button
                    variant="secondary"
                    size="sm"
                    loading={adding}
                    disabled={waiting || !chosenUser}
                    onClick={() => void state.addConnection(chosenUser)}
                    data-testid="relay-add-connection"
                  >
                    {t("server.service.relay.modal.add")}
                  </Button>
                }
              />
            </>
          )}
        </div>
        {view === "on" && caption(t("server.service.relay.modal.links_hint"))}
      </>
    );
  }

  return (
    <Modal
      isOpen={isOpen}
      onClose={onClose}
      size="md"
      showCloseButton
      // The window cannot be left while the servers are being changed (as the camouflage window).
      closeButtonDisabled={busy}
      closeOnBackdrop={!busy}
      closeOnEscape={!busy}
      footer={actions.length > 0 ? <ActionRow surface="dialog" actions={actions} /> : null}
      header={
        <div className="flex items-center gap-2 pr-[var(--space-7)]">
          <Waypoints
            className="w-5 h-5 shrink-0"
            style={{ color: "var(--color-accent-interactive)" }}
            aria-hidden="true"
          />
          <h2 className="text-title">{t("server.service.relay.title")}</h2>
        </div>
      }
    >
      <div
        aria-busy={busy || undefined}
        className={cn("flex flex-col py-[var(--space-2)]", hasFields ? "gap-[var(--space-4)]" : "gap-[var(--space-3)]")}
      >
        {body}
      </div>
    </Modal>
  );
}
