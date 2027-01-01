import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Package, RefreshCw, Loader2 } from "lucide-react";
import { Card } from "../../shared/ui/Card";
import { Button } from "../../shared/ui/Button";
import { Badge } from "../../shared/ui/Badge";
import { Skeleton } from "../../shared/ui/Skeleton";
import { Select } from "../../shared/ui/Select";
import { useConfirm } from "../../shared/ui/useConfirm";
import { UpdateProgressModal } from "../update/UpdateProgressModal";
import type { WebKnown } from "./useMtProtoState";
import { useSidecarVersions, type SshParams } from "./useSidecarVersions";
import { compareSemver } from "../../shared/utils/compareSemver";
import { latestSemver } from "../../shared/utils/latestSemver";
import { isOwnBuild, isUpdateOf, newestUpdateOf } from "../../shared/utils/serverVersion";

/**
 * The version of the server program: which one runs, and the way to another one (Phase 19, 43).
 *
 * One list holds everything the server can run: the installed version, the official releases (the
 * pinned one is always there, the last three come from GitHub) and our own build. «Install» works
 * in every direction, so the way back from our build is the same button.
 *
 * The parts of the card:
 *   - the title with the refresh button,
 *   - the installed version, with a badge when its line has an update,
 *   - the list and the button; placeholders while nothing is known or an update runs,
 *   - one line about our build, when the list has it.
 *
 * T-03: `UpdateProgressModal` is always mounted, it owns its exit animation.
 *
 * D-29: neither the password nor a download address of GitHub's list is ever rendered or logged.
 */

export interface ProtocolUpdateSectionProps {
  sshParams: SshParams;
  /** What the server runs: "unknown" when its program does not say, "" while it is being read. */
  currentVersion: string;
  /**
   * What the app can install on this server without asking GitHub (`ServerInfo.shippedVersions`):
   * the list works when GitHub does not answer.
   */
  shippedVersions?: string[];
  /** WEB of the Telegram proxy works only with our build, so the way back asks unless it is off. */
  proxyWeb?: WebKnown;
  /**
   * Called after a successful update. The panel reads the server again; the progress window stays
   * open until the returned promise settles, so it closes over the new version.
   */
  onSidecarUpdateApplied?: () => void | Promise<void>;
}

const NONE: string[] = [];

export function ProtocolUpdateSection({
  sshParams,
  currentVersion,
  shippedVersions = NONE,
  proxyWeb = "off",
  onSidecarUpdateApplied,
}: ProtocolUpdateSectionProps) {
  const { t } = useTranslation();
  const confirm = useConfirm();
  const { versions: released, loading, error, refresh } = useSidecarVersions(sshParams);

  const isUnknown = currentVersion === "unknown";
  const isCurrentLoading = !currentVersion;
  const installed = isUnknown ? "" : currentVersion;

  // Newest first.
  const options = useMemo(() => {
    const all = new Set([
      ...(installed ? [installed] : []),
      ...shippedVersions,
      ...released.slice(0, 3).map((release) => release.version),
    ]);
    return [...all].sort((a, b) => compareSemver(b, a));
  }, [installed, shippedVersions, released]);

  // E-16: a pick belongs to the installed version it was made under. A refresh of the list keeps
  // it, an update drops it. Without a pick the list stands on the installed version, and on the
  // newest official release when there is none.
  const [pick, setPick] = useState({ under: "", version: "" });
  const selected =
    pick.version && pick.under === currentVersion
      ? pick.version
      : installed || latestSemver(options.filter((version) => !isOwnBuild(version)));

  const [modalOpen, setModalOpen] = useState(false);
  // The versions of the run, fixed when it starts: the re-read at its end moves both the installed
  // version and the pick while the window is still open, and it would show «1.3.1 → 1.3.1».
  const [run, setRun] = useState({ from: "", to: "" });
  const [refreshing, setRefreshing] = useState(false);

  // E-7: only a version of the list can be installed, never "unknown" or an empty pick.
  const isSelectedInstalled = !!installed && selected === installed;
  const installEnabled = options.includes(selected) && !isSelectedInstalled && !modalOpen;

  const handleRefresh = useCallback(async () => {
    if (refreshing || loading) return;
    setRefreshing(true);
    try {
      await refresh();
    } finally {
      setRefreshing(false);
    }
  }, [refreshing, loading, refresh]);

  const handleInstall = async () => {
    if (!installEnabled) return;
    if (proxyWeb !== "off" && !isOwnBuild(selected)) {
      const ok = await confirm({
        title: t("server.service.mtproto.web.back.title"),
        message:
          proxyWeb === "on"
            ? t("server.service.mtproto.web.back.message")
            : t("server.service.mtproto.web.back.message_unknown"),
        variant: "warning",
        confirmText: t("server.service.mtproto.web.back.confirm"),
      });
      if (!ok) return;
    }
    setRun({ from: installed, to: selected });
    setModalOpen(true);
  };

  const handleModalClose = useCallback(() => {
    setModalOpen(false);
  }, []);

  const handleModalSuccess = useCallback(async () => {
    void refresh();
    await onSidecarUpdateApplied?.();
  }, [refresh, onSidecarUpdateApplied]);

  const optionLabel = (version: string): string => {
    const own = isOwnBuild(version);
    let suffix = own ? t("server.service.protocol.label_own") : "";
    if (version === installed) {
      suffix = own
        ? t("server.service.protocol.label_own_installed")
        : t("server.service.protocol.current_label_suffix_active");
    } else if (installed && isUpdateOf(version, installed)) {
      suffix = own
        ? t("server.service.protocol.label_own_new")
        : t("server.service.protocol.current_label_suffix_new");
    }
    return suffix ? `${version} ${suffix}` : version;
  };

  // The first read of GitHub's list, with nothing to show yet, and a running update.
  const showPlaceholders = (loading && options.length === 0) || modalOpen;
  const nothingToOffer = !!error && options.length === 0;

  return (
    <Card data-testid="protocol-update-card">
      <div className="flex items-start justify-between gap-3 mb-3">
        <div className="flex items-center gap-3 flex-1 min-w-0">
          <Package
            className="w-5 h-5 shrink-0"
            style={{ color: "var(--color-accent-interactive)" }}
            aria-hidden="true"
          />
          <h3 className="text-subtitle">
            {t("server.service.protocol.title")}
          </h3>
        </div>
        <button
          type="button"
          onClick={() => void handleRefresh()}
          disabled={loading || refreshing}
          aria-label={t("server.service.protocol.check_update_aria")}
          className="shrink-0 w-8 h-8 flex items-center justify-center rounded-[var(--radius-md)] hover:bg-[var(--color-bg-hover)] focus-visible:shadow-[var(--focus-ring)] transition-colors disabled:opacity-[var(--opacity-disabled)] disabled:cursor-not-allowed"
          data-testid="protocol-refresh-button"
        >
          {loading || refreshing ? (
            <Loader2
              className="w-4 h-4 animate-spin"
              style={{ color: "var(--color-text-secondary)" }}
            />
          ) : (
            <RefreshCw
              className="w-4 h-4"
              style={{ color: "var(--color-text-secondary)" }}
            />
          )}
        </button>
      </div>

      {/* The badge stands next to the version it speaks about, not in the title. It stays until the
          update is installed, unlike the dots, which go out once the user has been here. */}
      <div className="text-caption flex items-center flex-wrap gap-x-2 gap-y-1 mb-3">
        {isUnknown ? (
          <span style={{ color: "var(--color-text-muted)" }}>
            {t("server.service.protocol.unknown_label")}
          </span>
        ) : (
          <>
            <span style={{ color: "var(--color-text-muted)" }}>
              {t("server.service.protocol.current_label_prefix")}
            </span>
            {isCurrentLoading ? (
              <Skeleton className="h-4 w-16" />
            ) : (
              <span
                className="text-mono-sm"
                style={{ color: "var(--color-text-primary)" }}
              >
                {currentVersion}
              </span>
            )}
            {newestUpdateOf(installed, options) && (
              <Badge
                variant="success"
                size="sm"
                // The default capitals with wide tracking are too loud next to a caption.
                className="normal-case tracking-normal"
                data-testid="protocol-update-badge"
              >
                {t("server.service.protocol.update_available_badge")}
              </Badge>
            )}
          </>
        )}
      </div>

      {showPlaceholders ? (
        <div className="flex items-center gap-3">
          <Skeleton className="flex-1 h-8" />
          <Skeleton className="w-[120px] h-8" />
        </div>
      ) : nothingToOffer ? (
        <span
          className="text-caption"
          style={{ color: "var(--color-text-muted)" }}
        >
          {t("server.service.protocol.no_versions")}
        </span>
      ) : (
        <div className="flex items-center gap-3">
          <div
            className="flex-1 min-w-0"
            role="group"
            aria-label={t("server.service.protocol.dropdown_label")}
            data-testid="protocol-version-select"
          >
            <Select
              value={selected}
              onChange={(e) => setPick({ under: currentVersion, version: e.target.value })}
              options={options.map((version) => ({ value: version, label: optionLabel(version) }))}
            />
          </div>

          <Button
            variant="primary"
            size="sm"
            onClick={() => void handleInstall()}
            disabled={!installEnabled}
            className="shrink-0"
            title={
              isSelectedInstalled
                ? t("server.service.protocol.install_disabled_current")
                : undefined
            }
            data-testid="protocol-install-button"
          >
            {t("server.service.protocol.install_button")}
          </Button>
        </div>
      )}

      {options.some(isOwnBuild) && (
        <p className="text-caption mt-3" style={{ color: "var(--color-text-muted)" }}>
          {t("server.service.protocol.own_note")}
        </p>
      )}

      <UpdateProgressModal
        isOpen={modalOpen}
        onClose={handleModalClose}
        sshParams={sshParams}
        fromVersion={run.from}
        toVersion={run.to}
        onSuccess={handleModalSuccess}
      />
    </Card>
  );
}
