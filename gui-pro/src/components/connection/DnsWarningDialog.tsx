import { useId, useRef, useState, type RefObject } from "react";
import { useTranslation } from "react-i18next";
import { Modal } from "../../shared/ui/Modal";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import type { DnsWarningDialogProps, DnsWarningVariant } from "../../shared/hooks/useDnsWarningGate";

/**
 * The warning before a window connect to a server with Kill Switch on and no DNS (D-17). It says what
 * really happens: the DNS requests for sites outside the Direct list go through the VPN, so the
 * router's DNS filter does not apply to them (or, with the system DNS left alone, sites may not open). It offers to add a
 * DNS server, to connect anyway, and to stop asking for this one server. Closing it (Esc, the cross,
 * the backdrop) connects nothing.
 */
export function DnsWarningDialog({
  open,
  variant,
  serverName,
  onConnectAnyway,
  onAddDns,
  onClose,
}: DnsWarningDialogProps) {
  const titleId = useId();
  // The primary action takes the initial focus; without this the Modal would pick the close cross.
  const primaryRef = useRef<HTMLButtonElement>(null);
  return (
    <Modal
      isOpen={open}
      onClose={onClose}
      size="md"
      role="dialog"
      ariaLabelledby={titleId}
      ariaModal
      showCloseButton
      initialFocusRef={primaryRef}
    >
      <DnsWarningBody
        titleId={titleId}
        primaryRef={primaryRef}
        variant={variant}
        serverName={serverName}
        onConnectAnyway={onConnectAnyway}
        onAddDns={onAddDns}
      />
    </Modal>
  );
}

interface BodyProps {
  titleId: string;
  primaryRef: RefObject<HTMLButtonElement | null>;
  variant: DnsWarningVariant;
  serverName: string;
  onConnectAnyway: (dontAskAgain: boolean) => void;
  onAddDns: () => void;
}

// Mounted by the Modal only while it is open, so the checkbox starts unticked on every opening.
function DnsWarningBody({ titleId, primaryRef, variant, serverName, onConnectAnyway, onAddDns }: BodyProps) {
  const { t } = useTranslation();
  const [dontAskAgain, setDontAskAgain] = useState(false);
  return (
    <div className="space-y-[var(--space-4)]">
      <h2
        id={titleId}
        className="pr-[var(--space-6)] text-base font-semibold text-left"
        style={{ color: "var(--color-warning-fg)" }}
      >
        {t("dnsWarning.title")}
      </h2>
      <p className="text-sm text-left leading-relaxed text-[var(--color-text-secondary)]">
        {variant === "no-dns"
          ? t("dnsWarning.body_nodns", { server: serverName })
          : t("dnsWarning.body_router", { server: serverName })}
      </p>
      <Checkbox checked={dontAskAgain} onChange={setDontAskAgain} label={t("dnsWarning.dont_ask")} />
      <div className="flex flex-wrap gap-[var(--space-3)] items-center justify-end">
        <Button variant="secondary" size="sm" onClick={onAddDns}>
          {t("dnsWarning.add_dns")}
        </Button>
        <Button ref={primaryRef} variant="primary" size="sm" onClick={() => onConnectAnyway(dontAskAgain)}>
          {t("dnsWarning.connect_anyway")}
        </Button>
      </div>
    </div>
  );
}
