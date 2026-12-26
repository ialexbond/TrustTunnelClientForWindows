import { useTranslation } from "react-i18next";
import { Input } from "../../shared/ui/Input";
import { typedPort, type RelayAccessDraft } from "./relayView";
import { SshAuthFields } from "./SshAuthFields";

/**
 * RelayAccessFields — Phase 42 (D-07): the SSH access of the relay's server, laid out like the form
 * that connects to a server. The values live in the window, so a failed try keeps them.
 */

interface RelayAccessFieldsProps {
  draft: RelayAccessDraft;
  onChange: (draft: RelayAccessDraft) => void;
}

export function RelayAccessFields({ draft, onChange }: RelayAccessFieldsProps) {
  const { t } = useTranslation();
  const set = (change: Partial<RelayAccessDraft>) => onChange({ ...draft, ...change });

  return (
    <>
      <div className="flex items-start gap-2">
        <div className="min-w-0 flex-1">
          <Input
            label={t("server.service.relay.fields.host")}
            value={draft.host}
            onChange={(e) => set({ host: e.target.value })}
            placeholder="123.45.67.89" // pii-gate-allow: the placeholder of the SSH form, counted digits
          />
        </div>
        <div className="w-[80px] shrink-0">
          <Input
            label={t("labels.port")}
            value={draft.port}
            onChange={(e) => set({ port: e.target.value.replace(/\D/g, "") })}
            placeholder="22"
            inputMode="numeric"
            error={typedPort(draft.port, 22) === null ? t("server.config.error_port_range") : undefined}
          />
        </div>
      </div>

      <Input
        label={t("labels.username")}
        value={draft.user}
        onChange={(e) => set({ user: e.target.value })}
        placeholder="root"
      />

      <SshAuthFields
        mode={draft.auth}
        onModeChange={(auth) => set({ auth })}
        password={draft.password}
        onPasswordChange={(password) => set({ password })}
        sshKey={draft.sshKey}
        onSshKeyChange={(sshKey) => set({ sshKey })}
      />
    </>
  );
}
