import type { ClipboardEvent, ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { open } from "@tauri-apps/plugin-dialog";
import { FileKey, Key } from "lucide-react";
import { cn } from "../../shared/lib/cn";
import { Button } from "../../shared/ui/Button";
import { Input } from "../../shared/ui/Input";
import { PasswordInput } from "../../shared/ui/PasswordInput";
import { NO_KEY, type SshAuthMode, type SshKeyInput } from "./sshKey";

/**
 * SshAuthFields — how to log in to a server over SSH: the method, then the password or the key.
 *
 * The one block of every screen that asks for an SSH login (the connection form of a server, the
 * relay's window), so these screens cannot drift apart. It renders a fragment: the distance
 * between the fields belongs to the form around it.
 *
 * Both methods take the same height, a label and one 32 px line, and a chosen key adds nothing
 * under it: a switch of the method moves no other field and not the button under the form.
 */

interface SshAuthFieldsProps {
  mode: SshAuthMode;
  onModeChange: (mode: SshAuthMode) => void;
  password: string;
  onPasswordChange: (password: string) => void;
  sshKey: SshKeyInput;
  onSshKeyChange: (key: SshKeyInput) => void;
}

const SEGMENTS: { id: SshAuthMode; icon: ReactNode; labelKey: string }[] = [
  { id: "password", icon: <Key className="w-3 h-3" aria-hidden="true" />, labelKey: "control.auth_password" },
  { id: "key", icon: <FileKey className="w-3 h-3" aria-hidden="true" />, labelKey: "control.auth_key" },
];

export function SshAuthFields({
  mode,
  onModeChange,
  password,
  onPasswordChange,
  sshKey,
  onSshKeyChange,
}: SshAuthFieldsProps) {
  const { t } = useTranslation();

  const pickKey = async () => {
    try {
      const picked = await open({
        title: t("control.select_key_title"),
        filters: [{ name: t("common.all_files"), extensions: ["*"] }],
        multiple: false,
      });
      if (typeof picked === "string") onSshKeyChange({ path: picked, text: "" });
    } catch {
      // The window of the system did not open: the field stays as it was.
    }
  };

  // The text is taken from the clipboard and never stands in the field: a line of input would drop
  // its line breaks, and a private key has no business on the screen.
  const pasteKey = (event: ClipboardEvent<HTMLInputElement>) => {
    event.preventDefault();
    const text = event.clipboardData.getData("text");
    if (text.trim()) onSshKeyChange({ path: "", text });
  };
  const chosen = sshKey.text ? t("control.key_pasted") : (sshKey.path.split(/[/\\]/).pop() ?? "");

  return (
    <>
      <div>
        <span className="block text-sm font-medium mb-1.5 text-[var(--color-text-secondary)]">
          {t("control.auth_method")}
        </span>
        <div
          role="group"
          aria-label={t("control.auth_method")}
          className="flex rounded-[var(--radius-md)] border border-[var(--color-border)] overflow-hidden"
        >
          {SEGMENTS.map((segment) => (
            <button
              key={segment.id}
              type="button"
              aria-pressed={mode === segment.id}
              onClick={() => onModeChange(segment.id)}
              className={cn(
                "flex-1 flex items-center justify-center gap-1.5 py-1.5 text-xs font-medium transition-colors",
                "border-r border-[var(--color-border)] last:border-r-0",
                mode === segment.id
                  ? "bg-[var(--color-accent-interactive)] text-[var(--color-on-accent)]"
                  : "bg-[var(--color-input-bg)] text-[var(--color-text-muted)] hover:text-[var(--color-text-primary)] hover:bg-[var(--color-bg-hover)]",
              )}
            >
              {segment.icon}
              {t(segment.labelKey)}
            </button>
          ))}
        </div>
      </div>

      {mode === "password" ? (
        <PasswordInput
          label={t("labels.password")}
          value={password}
          onChange={(e) => onPasswordChange(e.target.value)}
          placeholder={t("control.password_placeholder")}
          showPasswordAriaLabel={t("common.show_password")}
          hidePasswordAriaLabel={t("common.hide_password")}
        />
      ) : (
        <div className="flex items-end gap-1.5">
          <div className="min-w-0 flex-1">
            <Input
              label={t("control.key_label")}
              icon={<FileKey size={14} />}
              value={chosen}
              // Typing does nothing in the empty field; any edit of a chosen key takes it out.
              onChange={(e) => {
                if (chosen || !e.target.value) onSshKeyChange(NO_KEY);
              }}
              onPaste={pasteKey}
              placeholder={t("control.key_placeholder")}
              clearable
              // The whole path is in the tooltip: a line of its own under the field moved the form.
              title={sshKey.path || undefined}
              autoComplete="off"
              spellCheck={false}
            />
          </div>
          <Button variant="ghost" size="sm" onClick={() => void pickKey()}>
            {t("control.browse")}
          </Button>
        </div>
      )}
    </>
  );
}
