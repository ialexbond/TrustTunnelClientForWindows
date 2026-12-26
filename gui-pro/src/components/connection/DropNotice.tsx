import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Info, X } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { IconButton } from "../../shared/ui/IconButton";
import { errorBannerVariants } from "../../shared/ui/ErrorBanner";
import { cn } from "../../shared/lib/cn";
import { IncidentReportDialog } from "./IncidentReportDialog";

/** The last handled drop id (saved or dismissed); a handled id never shows again (E-07). */
const DISMISSED_KEY = "tt_drop_notice_dismissed";

/** A drop older than this is history, not news. */
const MAX_AGE_MS = 24 * 3_600_000;

/**
 * A drop the app fixed in place that took less than this without internet stays in the journal and
 * the report's drop list, but raises no notice (E-14). Core self-recovery counts as a drop (D-07),
 * and a notice after every short blip would be notification spam.
 */
const DROP_NOTICE_MIN_GONE_MS = 15000;

export interface DropNoticeProps {
  className?: string;
}

/** The part of a journal entry the notice reads (`get_recent_drops`, newest first). */
interface NoticeDrop {
  id: string;
  at: string;
  kind: "drop" | "planned-restart";
  serverName: string | null;
  action: string | null;
  goneMs: number | null;
}

// An action this build does not know reads as «итог не определён», never as the code itself.
const ACTION_KEYS: Record<string, string> = {
  recovered: "incident.action.recovered",
  "http2-switch": "incident.action.http2-switch",
  failover: "incident.action.failover",
  "gave-up": "incident.action.gave-up",
  "user-disconnected": "incident.action.user-disconnected",
  "user-connected": "incident.action.user-connected",
  "planned-reconnect": "incident.action.planned-reconnect",
};

/** Keeps only well-formed entries; anything else from the journal is dropped, never rendered. */
function parseDrops(value: unknown): NoticeDrop[] {
  if (!Array.isArray(value)) return [];
  const drops: NoticeDrop[] = [];
  for (const raw of value) {
    if (typeof raw !== "object" || raw === null) continue;
    const entry = raw as Record<string, unknown>;
    if (typeof entry.id !== "string" || typeof entry.at !== "string") continue;
    if (entry.kind !== "drop" && entry.kind !== "planned-restart") continue;
    drops.push({
      id: entry.id,
      at: entry.at,
      kind: entry.kind,
      serverName: typeof entry.serverName === "string" ? entry.serverName : null,
      action: typeof entry.action === "string" ? entry.action : null,
      goneMs: typeof entry.goneMs === "number" && Number.isFinite(entry.goneMs) && entry.goneMs >= 0 ? entry.goneMs : null,
    });
  }
  return drops;
}

/** HH:MM in the PC's own zone; the journal stores an instant, the user reads the wall clock. */
function timeLabel(at: string, locale: string): string {
  const date = new Date(at);
  if (Number.isNaN(date.getTime())) return "--:--";
  return new Intl.DateTimeFormat(locale, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }).format(date);
}

/** Drops the app fixed in place, or the user ended or fixed by hand (E-14, refined 2026-10-28). */
const QUIET_WHEN_SHORT = new Set(["recovered", "user-disconnected", "user-connected"]);

/**
 * E-14: only a short drop that ended in place stays quiet: `recovered`, or the user's own
 * disconnect or connect. Every other action, an action this build does not know and a missing
 * duration fail visible: the notice shows.
 */
function worthNotice(drop: NoticeDrop): boolean {
  if (drop.kind !== "drop") return false;
  if (!drop.action || !QUIET_WHEN_SHORT.has(drop.action) || drop.goneMs === null) return true;
  return drop.goneMs >= DROP_NOTICE_MIN_GONE_MS;
}

function isRecent(drop: NoticeDrop): boolean {
  const at = Date.parse(drop.at);
  // A time that cannot be read cannot be shown as «HH:MM» either.
  if (Number.isNaN(at)) return false;
  return Date.now() - at < MAX_AGE_MS;
}

/** The stored id is only compared with entry ids, never rendered; any failure reads as «none». */
function readDismissed(): string | null {
  try {
    const value = localStorage.getItem(DISMISSED_KEY);
    return typeof value === "string" && value !== "" ? value : null;
  } catch {
    return null;
  }
}

function writeDismissed(id: string): void {
  try {
    localStorage.setItem(DISMISSED_KEY, id);
  } catch {
    // Without storage the notice only stays hidden until the window is reopened.
  }
}

function bodyText(drop: NoticeDrop, locale: string, t: TFunction): string {
  const params = {
    time: timeLabel(drop.at, locale),
    server: drop.serverName ?? t("incident.server_unknown"),
    action: t(drop.action ? (ACTION_KEYS[drop.action] ?? "incident.action.unknown") : "incident.action.unknown"),
  };
  // No duration is told as no duration, never as «0 с».
  if (drop.goneMs === null) return t("drop_notice.body_no_seconds", params);
  return t("drop_notice.body", { ...params, seconds: Math.round(drop.goneMs / 1000) });
}

/**
 * The notice that keeps «Сохранить отчёт» one click away after a drop (D-20, E-07).
 *
 * Why a notice and not a snackbar: a snackbar is gone before the user thinks of a report. Why it
 * lives next to the failover-exhausted notice and yields to it (StatusPanel): one persistent banner
 * at a time.
 *
 * The server name is shown on screen only (the owner's D-07 exception); nothing here writes to the
 * activity log or the console (D-29).
 */
export function DropNotice({ className }: DropNoticeProps) {
  const { t, i18n } = useTranslation();
  const [shown, setShown] = useState<NoticeDrop | null>(null);
  const [dialogDropId, setDialogDropId] = useState<string | null>(null);
  // A later read must not overwrite a newer one that finished first.
  const readSeqRef = useRef(0);
  const handledRef = useRef<string | null>(null);

  const markHandled = (id: string) => {
    handledRef.current = id;
    writeDismissed(id);
    setShown(null);
  };

  useEffect(() => {
    let live = true;
    // Read once on mount: this window is the only writer of the key.
    handledRef.current = readDismissed();

    const refresh = () => {
      const seq = ++readSeqRef.current;
      invoke<unknown>("get_recent_drops")
        .then((value) => {
          if (!live || seq !== readSeqRef.current) return;
          // Planned restarts are not drops (E-01). A newest drop that does not qualify leaves a
          // notice that is already on screen alone: it was about something the user has not handled.
          const newest = parseDrops(value).find((entry) => entry.kind === "drop");
          if (newest && newest.id !== handledRef.current && worthNotice(newest) && isRecent(newest)) {
            setShown(newest);
          }
        })
        .catch(() => {
          // The notice is an extra: without the journal the window simply shows nothing.
        });
    };

    refresh();
    // The unlisten function arrives asynchronously; an unmount before that still has to call it.
    const unlistenPromise = listen("drop-recorded", refresh);
    return () => {
      live = false;
      void unlistenPromise.then((unlisten) => unlisten()).catch(() => {});
    };
  }, []);

  return (
    <>
      {shown && (
        <div
          role="status"
          className={cn(errorBannerVariants({ variant: "info" }), className)}
        >
          <Info className="w-4 h-4 shrink-0" aria-hidden="true" />
          <div className="flex-1 min-w-0 flex flex-col items-start gap-2">
            <div className="w-full break-words">
              <p className="font-medium">{t("drop_notice.title")}</p>
              <p className="text-xs">{bodyText(shown, i18n.language, t)}</p>
            </div>
            <Button variant="primary" size="sm" onClick={() => setDialogDropId(shown.id)}>
              {t("drop_notice.save")}
            </Button>
          </div>
          <IconButton
            onClick={() => markHandled(shown.id)}
            className="shrink-0 -mr-1 -mt-1 h-6 w-6"
            aria-label={t("drop_notice.dismiss_aria")}
            tooltip={t("drop_notice.dismiss_aria")}
            icon={<X className="w-3.5 h-3.5" />}
          />
        </div>
      )}
      {/* Mounted only while open: each opening starts fresh and a closed notice costs no hooks. */}
      {dialogDropId !== null && (
        <IncidentReportDialog
          open
          preselectedDropId={dialogDropId}
          onSaved={() => markHandled(dialogDropId)}
          onClose={() => setDialogDropId(null)}
        />
      )}
    </>
  );
}
