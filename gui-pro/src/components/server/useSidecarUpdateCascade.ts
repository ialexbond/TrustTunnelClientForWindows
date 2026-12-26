import { useCallback, useEffect, useMemo, useState } from "react";
import { useSidecarVersions } from "./useSidecarVersions";
import { newestUpdateOf } from "../../shared/utils/serverVersion";
import { type SshCredentials } from "./SshConnectForm";

// ═══════════════════════════════════════════════════════
// useSidecarUpdateCascade — SINGLE owner of "the server has an update"
// (PANEL-02/04, D-05)
// ═══════════════════════════════════════════════════════
//
// It drives the dot on «Панель управления», the arrow on Overview Card #8 and the dot on the
// «Сервис» tab. Call it exactly once, in `useControlPanelOrchestrator`: every call would fetch
// GitHub's list on its own.
//
// What the server runs, and what the app itself can install there, comes from the panel's own
// probe (`check_server_installation`), lifted by `ServerPanel`. After an update the panel probes
// again, so these marks follow the card without a second way to ask the server.

interface CascadeParams {
  /** SSH credentials from the orchestrator, `null` while disconnected. */
  creds: SshCredentials | null;
  /** Tells `App` whether the tab bar shows the dot on «Панель управления». */
  onSidecarUpdateChange?: (hasUpdate: boolean) => void;
}

interface KnownServer {
  version: string;
  shipped: string[];
}

const NO_SERVER: KnownServer = { version: "", shipped: [] };

const dismissKey = (version: string) => `tt_dismissed_update_${version}`;

function isDismissed(version: string): boolean {
  return (
    typeof sessionStorage !== "undefined" && sessionStorage.getItem(dismissKey(version)) === "true"
  );
}

export function useSidecarUpdateCascade({ creds, onSidecarUpdateChange }: CascadeParams) {
  const [server, setServer] = useState<KnownServer>(NO_SERVER);
  const setServerInfoVersion = useCallback((version: string, shipped: string[] = []) => {
    setServer({ version, shipped });
  }, []);

  // E-10 (Plan 09-13): a disconnect or a switch to another host forgets the version of the server
  // the user has just left, so a dot never bleeds across servers.
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- reset on a prop edge: the value is pushed in by ServerPanel's onServerInfoVersionChange, so there is nothing to derive it from at render time (E-10).
    if (!creds) setServer(NO_SERVER);
  }, [creds]);

  const sshParams = useMemo(
    () =>
      creds
        ? {
            host: creds.host,
            port: parseInt(creds.port, 10),
            user: creds.user,
            password: creds.password,
            keyPath: creds.keyPath,
          }
        : null,
    [creds],
  );
  const { versions: released } = useSidecarVersions(sshParams);

  const newest = newestUpdateOf(server.version, [
    ...server.shipped,
    ...released.map((release) => release.version),
  ]);
  const localSidecarAvailable = newest !== "";

  // UAT-2 / owner 6.8: the dot nudges once per launch, so the mark lives in sessionStorage. The
  // state only makes this hook read it again.
  const [, setDismissed] = useState("");
  const handleSidecarUpdateSeen = useCallback(() => {
    if (!newest) return;
    sessionStorage.setItem(dismissKey(newest), "true");
    setDismissed(newest);
  }, [newest]);
  const sidecarUpdateVisible = localSidecarAvailable && !isDismissed(newest);

  useEffect(() => {
    onSidecarUpdateChange?.(sidecarUpdateVisible);
  }, [sidecarUpdateVisible, onSidecarUpdateChange]);

  return {
    setServerInfoVersion,
    localSidecarAvailable,
    sidecarUpdateVisible,
    handleSidecarUpdateSeen,
  };
}

export type SidecarUpdateCascade = ReturnType<typeof useSidecarUpdateCascade>;
