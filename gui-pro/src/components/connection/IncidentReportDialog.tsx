import { useEffect, useId, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { invoke } from "@tauri-apps/api/core";
import { desktopDir, join } from "@tauri-apps/api/path";
import { Modal } from "../../shared/ui/Modal";
import { Button } from "../../shared/ui/Button";
import { Checkbox } from "../../shared/ui/Checkbox";
import { Radio } from "../../shared/ui/Radio";
import { errorBannerVariants } from "../../shared/ui/ErrorBanner";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { cn } from "../../shared/lib/cn";
import { saveFileDialog } from "../../shared/utils/saveFileDialog";
import { errorLogCode, presentError } from "../../shared/utils/presentError";

/** What the report covers; the shape both report commands read. */
export type ReportPeriod =
  | { kind: "drop"; dropId: string }
  | { kind: "last-hour" | "last6h" | "last24h" };

/** One journal entry as `get_recent_drops` returns it (newest first). Only what the list shows. */
export interface DropView {
  id: string;
  at: string;
  kind: "drop" | "planned-restart" | "near-drop";
  serverName: string | null;
  cause: string;
  /** How long the probes failed, in ms; the near-drop label shows it in whole seconds. */
  goneMs?: number | null;
}

/** A server the report can take a journal from. */
interface ReportTarget {
  configId: string;
  name: string;
  hasSshAccess: boolean;
}

/** What the report command returns. The text is already redacted in Rust. */
interface ReportResult {
  text: string;
  fullLogsOff: boolean;
  fileName: string;
}

export interface IncidentReportDialogProps {
  open: boolean;
  onClose: () => void;
  /** The drop the dialog starts on (the drop notice passes the drop it is about). */
  preselectedDropId?: string | null;
  /** Called once after the report file was written. */
  onSaved?: () => void;
}

const DROP_PREFIX = "drop:";

/** The ready periods, in the order the dialog lists them. */
const READY_PERIODS: ReadonlyArray<{ kind: "last-hour" | "last6h" | "last24h"; labelKey: string }> = [
  { kind: "last-hour", labelKey: "incident.period_last_hour" },
  { kind: "last6h", labelKey: "incident.period_6h" },
  { kind: "last24h", labelKey: "incident.period_24h" },
];

// A cause this build does not know reads as «причина не определена», never as the code itself.
const CAUSE_KEYS: Record<string, string> = {
  "tunnel-lost": "incident.cause.tunnel-lost",
  "internet-lost": "incident.cause.internet-lost",
  "core-recovery": "incident.cause.core-recovery",
  "server-restarted": "incident.cause.server-restarted",
  "core-exited": "incident.cause.core-exited",
  "names-lost": "incident.cause.names-lost",
  "client-verbose": "incident.cause.client-verbose",
  "server-verbose": "incident.cause.server-verbose",
};

/** A radio's value is a string: `drop:<id>` for a journal entry, the period kind otherwise. */
function periodFromKey(key: string): ReportPeriod {
  if (key.startsWith(DROP_PREFIX)) return { kind: "drop", dropId: key.slice(DROP_PREFIX.length) };
  return { kind: key as "last-hour" | "last6h" | "last24h" };
}

/** What is selected before the user touches anything (D-21). */
function defaultKey(drops: DropView[] | null, preselectedDropId?: string | null): string | null {
  if (drops === null) return null;
  const preselected = preselectedDropId ? drops.find((entry) => entry.id === preselectedDropId) : undefined;
  // A planned restart is not a drop (E-01): the default is the newest real drop, and with none the
  // last hour. A planned restart stays listed and is chosen only on purpose or by id.
  const start = preselected ?? drops.find((entry) => entry.kind === "drop");
  return start ? `${DROP_PREFIX}${start.id}` : "last-hour";
}

/** The build label of a test build; releases have none. */
function buildLabel(): string | null {
  return __BUILD_HASH__ || null;
}

function parseDrops(value: unknown): DropView[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (entry): entry is DropView =>
      typeof entry === "object" && entry !== null && typeof (entry as DropView).id === "string",
  );
}

function parseTargets(value: unknown): ReportTarget[] {
  return Array.isArray(value) ? (value as ReportTarget[]) : [];
}

function parseResult(value: unknown): ReportResult {
  const result = value as Partial<ReportResult> | null;
  if (!result || typeof result.text !== "string" || typeof result.fileName !== "string") {
    // A shape this build does not know is a failure of the build step, never shown raw.
    throw new Error("REPORT_BAD_RESULT");
  }
  return { text: result.text, fileName: result.fileName, fullLogsOff: result.fullLogsOff === true };
}

/** HH:MM in the PC's own zone; the journal stores an instant, the user reads the wall clock. */
function timeLabel(at: string, locale: string): string {
  const date = new Date(at);
  if (Number.isNaN(date.getTime())) return "--:--";
  return new Intl.DateTimeFormat(locale, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }).format(date);
}

function dropLabel(entry: DropView, locale: string, t: TFunction): string {
  const time = timeLabel(entry.at, locale);
  const server = entry.serverName ?? t("incident.server_unknown");
  // Exhaustive on purpose (Pitfall 13): a kind added to DropView without a label here fails typecheck.
  switch (entry.kind) {
    case "planned-restart":
      // E-01: a planned restart is not a failure, so it is never labelled «Сбой».
      return t("incident.period_planned", { time, server });
    case "near-drop": {
      // D-06: the session survived, so this is never worded as a drop; the cause is not shown.
      const secs =
        typeof entry.goneMs === "number" && Number.isFinite(entry.goneMs) ? Math.round(entry.goneMs / 1000) : "?";
      return t("incident.period_near_drop", { time, server, secs });
    }
    case "drop":
      return t("incident.period_drop", {
        time,
        server,
        cause: t(CAUSE_KEYS[entry.cause] ?? "incident.cause.unknown"),
      });
    default: {
      const unlabelled: never = entry.kind;
      return unlabelled;
    }
  }
}

/** The Desktop is where people look first; without it the dialog picks its own folder. */
async function defaultSavePath(fileName: string): Promise<string> {
  try {
    return await join(await desktopDir(), fileName);
  } catch {
    return fileName;
  }
}

type Phase = "idle" | "building" | "saving";

/**
 * «Отчёт о сбое» (D-20 to D-22, D-24): the user picks one drop or a ready period, sees whether the
 * server journal and the full logs will be in it, and saves one redacted text file.
 *
 * The report text is built and redacted in Rust. It only travels from there to the file: it is not
 * kept in state, not shown and not logged. The activity log gets fixed codes only (D-29, E-08).
 * Server names appear on screen only.
 */
export function IncidentReportDialog({ open, onClose, preselectedDropId, onSaved }: IncidentReportDialogProps) {
  const { t, i18n } = useTranslation();
  const pushSnack = useSnackBar();
  const { log: activityLog } = useActivityLog();
  const titleId = useId();
  const periodLabelId = useId();
  const radioGroupName = useId();

  const [drops, setDrops] = useState<DropView[] | null>(null);
  const [choice, setChoice] = useState<string | null>(null);
  const [targets, setTargets] = useState<ReportTarget[] | null>(null);
  // The period the last targets answer belongs to. While it differs from the selected one, Save
  // waits; the previous answer stays on screen so the checkbox row does not vanish and come back
  // under the user's click (owner UAT 2026-10-28: the dialog jumped on every period change).
  const [targetsFor, setTargetsFor] = useState<string | null>(null);
  const [journalChoice, setJournalChoice] = useState<boolean | null>(null);
  const [logsOff, setLogsOff] = useState(false);
  const [turningOn, setTurningOn] = useState(false);
  const [phase, setPhase] = useState<Phase>("idle");
  // State lags a render; the refs are what stop a fast second press from running twice.
  const inFlightRef = useRef(false);
  const turningOnRef = useRef(false);

  // Each opening starts fresh: no stale answer or choice from the last time.
  const [wasOpen, setWasOpen] = useState(open);
  if (open !== wasOpen) {
    setWasOpen(open);
    if (open) {
      setDrops(null);
      setChoice(null);
      setTargets(null);
      setTargetsFor(null);
      setJournalChoice(null);
      setLogsOff(false);
    }
  }

  useEffect(() => {
    if (!open) return;
    let live = true;
    invoke<unknown>("get_recent_drops")
      .then((value) => {
        if (live) setDrops(parseDrops(value));
      })
      .catch(() => {
        // No journal to read is the same as no drops: the ready periods still work.
        if (live) setDrops([]);
      });
    invoke<unknown>("get_logging_enabled")
      .then((value) => {
        // Only a plain «off» shows the offer; an unknown answer says nothing.
        if (live) setLogsOff(value === false);
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [open]);

  const selectedKey = choice ?? defaultKey(drops, preselectedDropId);

  useEffect(() => {
    if (!open || selectedKey === null) return;
    let live = true;
    invoke<unknown>("report_journal_targets", { period: periodFromKey(selectedKey) })
      .then((value) => {
        if (!live) return;
        setTargets(parseTargets(value));
        setTargetsFor(selectedKey);
      })
      .catch(() => {
        // The checkbox falls back to «no saved access»; the report itself does not need it.
        if (!live) return;
        setTargets([]);
        setTargetsFor(selectedKey);
      });
    return () => {
      live = false;
    };
  }, [open, selectedKey]);

  const anySsh = targets?.some((target) => target.hasSshAccess) ?? false;
  const includeServerJournal = anySsh && (journalChoice ?? true);
  const busy = phase !== "idle";

  const choosePeriod = (key: string) => {
    if (key === selectedKey) return;
    setChoice(key);
    // The servers involved depend on the period; Save waits for the new answer (`targetsFor`).
  };

  const turnOnLogs = async () => {
    if (turningOnRef.current) return;
    turningOnRef.current = true;
    setTurningOn(true);
    try {
      await invoke("set_logging_enabled", { enabled: true });
      setLogsOff(false);
    } catch (e) {
      activityLog("ERROR", `report.logs_failed code=${errorLogCode(e)}`);
      const presented = presentError(e, t, "incident.logs_turn_on_failed");
      pushSnack(presented.text, "error", presented.detail ? { detail: presented.detail } : undefined);
    } finally {
      turningOnRef.current = false;
      setTurningOn(false);
    }
  };

  const save = async () => {
    if (inFlightRef.current || selectedKey === null) return;
    inFlightRef.current = true;
    setPhase("building");
    let stage: "build" | "save" = "build";
    try {
      const result = parseResult(
        await invoke<unknown>("build_incident_report", {
          request: { period: periodFromKey(selectedKey), includeServerJournal, buildLabel: buildLabel() },
        }),
      );
      stage = "save";
      setPhase("saving");
      const destination = await saveFileDialog({
        defaultPath: await defaultSavePath(result.fileName),
        filters: [{ name: t("common.text_file"), extensions: ["txt"] }],
      });
      // Cancelling is a choice, not a failure: nothing is written and nothing is said.
      if (!destination) return;
      await invoke("write_string_to_path", { content: result.text, destination });
      activityLog("STATE", "report.saved");
      pushSnack(t("incident.saved"));
      onSaved?.();
      onClose();
    } catch (e) {
      // D-29: the code only. The report text is not in the error and is never logged.
      activityLog("ERROR", `report.failed code=${errorLogCode(e)}`);
      const presented = presentError(e, t, stage === "build" ? "incident.failed" : "incident.save_failed");
      pushSnack(presented.text, "error", presented.detail ? { detail: presented.detail } : undefined);
    } finally {
      inFlightRef.current = false;
      setPhase("idle");
    }
  };

  const optionClass = cn(
    "flex items-center gap-[var(--space-2)] rounded-[var(--radius-md)] px-[var(--space-2)] py-[var(--space-1)]",
    "text-sm text-[var(--color-text-primary)] cursor-pointer hover:bg-[var(--color-bg-hover)]",
  );

  const option = (key: string, label: string) => (
    <label key={key} className={optionClass}>
      <Radio
        name={radioGroupName}
        value={key}
        checked={selectedKey === key}
        onChange={() => choosePeriod(key)}
        disabled={busy}
      />
      <span className="min-w-0 break-words">{label}</span>
    </label>
  );

  return (
    <Modal
      isOpen={open}
      onClose={onClose}
      size="md"
      role="dialog"
      ariaLabelledby={titleId}
      ariaModal
      showCloseButton
      closeButtonDisabled={busy}
      closeOnBackdrop={!busy}
      closeOnEscape={!busy}
      header={
        <h2
          id={titleId}
          className="text-lg font-semibold pr-[var(--space-7)]"
          style={{ color: "var(--color-text-primary)" }}
        >
          {t("incident.title")}
        </h2>
      }
      footer={
        <>
          <Button variant="secondary" size="sm" onClick={onClose} disabled={busy}>
            {t("buttons.cancel")}
          </Button>
          <Button
            variant="primary"
            size="sm"
            onClick={() => void save()}
            loading={busy}
            disabled={targets === null || targetsFor !== selectedKey}
            aria-busy={busy}
          >
            {phase === "building" ? t("incident.building") : t("incident.save")}
          </Button>
        </>
      }
    >
      <div className="space-y-[var(--space-4)] text-left">
        <p className="text-sm leading-relaxed text-[var(--color-text-secondary)]">{t("incident.intro")}</p>

        <div className="space-y-[var(--space-1)]">
          <p id={periodLabelId} className="text-sm font-medium text-[var(--color-text-primary)]">
            {t("incident.period_label")}
          </p>
          {drops === null && (
            <p role="status" className="text-xs text-[var(--color-text-muted)]">
              {t("incident.loading")}
            </p>
          )}
          {drops !== null && drops.length === 0 && (
            <p className="text-xs text-[var(--color-text-muted)]">{t("incident.no_drops")}</p>
          )}
          <div role="radiogroup" aria-labelledby={periodLabelId} className="flex flex-col">
            {(drops ?? []).map((entry) => option(`${DROP_PREFIX}${entry.id}`, dropLabel(entry, i18n.language, t)))}
            {READY_PERIODS.map((period) => option(period.kind, t(period.labelKey)))}
          </div>
        </div>

        <div className="space-y-[var(--space-1)]">
          <Checkbox
            checked={includeServerJournal}
            onChange={setJournalChoice}
            disabled={!anySsh}
            label={t("incident.server_journal")}
          />
          {targets !== null && !anySsh && (
            <p className="text-xs pl-6 text-[var(--color-text-muted)]">{t("incident.server_journal_none")}</p>
          )}
        </div>

        {logsOff && (
          <div role="status" className={cn(errorBannerVariants({ variant: "warning" }), "flex-col")}>
            <span className="w-full break-words">{t("incident.logs_off")}</span>
            <Button variant="secondary" size="sm" onClick={() => void turnOnLogs()} loading={turningOn}>
              {t("incident.logs_turn_on")}
            </Button>
          </div>
        )}
      </div>
    </Modal>
  );
}
