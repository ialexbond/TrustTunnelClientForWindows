import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Send } from "lucide-react";
import { Button } from "../../shared/ui/Button";
import { MtProtoModal } from "./MtProtoModal";
import { kindsOf } from "./proxyKinds";
import { ServiceCard } from "./ServiceCard";
import {
  isForeignProxy,
  proxyUnread,
  upgradeNoticeVisible,
  type MtProtoState,
  type SshParams,
} from "./useMtProtoState";

/**
 * MtProtoSection — Phase 17 Plan 04 (D-4.1).
 *
 * Card preview for «Прокси для Telegram» in the Service tab: what the proxy does right now and the
 * button «Установить» / «Настроить». Everything else is in MtProtoModal.
 *
 * Phase 39 (G-39-25, owner rules 2 and 3, 2026-11-12): an available update is only a dot on the
 * «Настроить» button. The notice with the offer lives in the MTProto window alone, so one update is
 * explained once; the Overview strip and the Service tab dot (D-07 main-screen mark) are unchanged.
 *
 * Pattern: identical to SecuritySection Card-1 (Firewall) — Phase 16.
 */

interface MtProtoSectionProps {
  state: MtProtoState;
  sshParams: SshParams;
}

export function MtProtoSection({ state, sshParams }: MtProtoSectionProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);

  const installed = state.status?.installed ?? false;
  const active = state.status?.active ?? false;

  // E-12 (09-08): loading gate. The hook rehydrates from localStorage with a
  // hardcoded active:false (useMtProtoState.ts:111-124). Without this gate the
  // card flashed the cached «Установлен, не запущен» (warning) on every tab
  // open while the real mtproto_get_status probe was still in flight. Mirror
  // BBR's `loading` handling: while loading, show a neutral state instead of
  // the stale cached active:false guess. Once the probe resolves the real
  // status (installed/active or installed/stopped) renders authoritatively.
  const loading = state.loading || !state.statusSettled;

  // D-09: a proxy the app did not install is named as such (info, not a warning): it works, the
  // app just does not manage it. The remembered cache guess does not count as foreign.
  const foreign = isForeignProxy(state.status);
  // G-39-36: the official MTProxy is named before any install; only its port is known.
  const legacy = foreign && Boolean(state.status?.legacyMtproxy);
  const port = state.status?.port ?? 0;

  // What a running proxy of the app does (phase 47), and whether all of it works.
  const kinds = state.status ? kindsOf(state.status) : { mtproto: false, web: false };
  const webLost = Boolean(state.status?.web.lost);
  // Without MTProto all it does is WEB: when that could not be read, nothing is known.
  const webUnread = active && !foreign && !kinds.mtproto && state.status?.web.block === "unread";
  const unread = proxyUnread(state) || webUnread;
  const works = !webLost && (kinds.mtproto || kinds.web);
  const running = webLost
    ? t(kinds.mtproto ? "server.service.mtproto.card.web_lost" : "server.service.mtproto.card.web_lost_alone")
    : kinds.mtproto
      ? t(kinds.web ? "server.service.mtproto.card.on_both" : "server.service.mtproto.card.on_mtproto", { port })
      : t(kinds.web ? "server.service.mtproto.card.on_web" : "server.service.mtproto.card.none_on");

  // StatusIndicator: neutral while loading or unread; otherwise info = installed outside the app,
  // success = it runs and works, warning = it does not, danger = !installed
  const indicatorStatus: "success" | "warning" | "danger" | "neutral" | "info" = loading || unread
    ? "neutral"
    : foreign
      ? "info"
      : installed && active && works
        ? "success"
        : installed
          ? "warning"
          : "danger";

  // Subtitle label describing current state (neutral loading label while probing)
  const subtitleLabel = loading
    ? t("server.service.mtproto.card.checking")
    : unread
      ? t("server.service.mtproto.card.unread")
      : legacy
        ? port > 0
          ? t("server.service.mtproto.foreign.legacy.subtitle", { port })
          : t("server.service.mtproto.foreign.legacy.subtitle_no_port")
        : foreign
          ? t("server.service.mtproto.foreign.subtitle")
          : installed && active
            ? running
            : installed
              ? t("server.service.mtproto.card.installed_inactive")
              : t("server.service.mtproto.card.not_installed");

  // The dot shows under the same condition that used to show the card notice, so a due, running or
  // failed-restore update is still marked here; the window explains it.
  const updateDot = upgradeNoticeVisible(state);
  return (
    <>
      <ServiceCard
        data-testid="mtproto-section-card"
        icon={<Send />}
        title={t("server.service.mtproto.card.title")}
        subtitle={subtitleLabel}
        indicator={{ variant: indicatorStatus, label: subtitleLabel }}
        actionIndicator={updateDot ? { label: t("tabs.service_mtproto_fix_dot") } : undefined}
        action={
          unread && !installed ? (
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void state.load()}
              loading={loading}
              data-testid="mtproto-retry-button"
            >
              {t("server.service.mtproto.retry")}
            </Button>
          ) : (
            <Button
              variant={installed ? "secondary" : "primary"}
              size="sm"
              onClick={() => setOpen(true)}
              data-testid="mtproto-open-button"
            >
              {installed
                ? t("server.service.mtproto.configure")
                : t("server.service.mtproto.install")}
            </Button>
          )
        }
      />

      {/* MtProtoModal always in JSX tree — T-03: NEVER {open && <MtProtoModal />} */}
      <MtProtoModal
        isOpen={open}
        onClose={() => setOpen(false)}
        state={state}
        sshParams={sshParams}
      />
    </>
  );
}
