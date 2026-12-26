import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

/**
 * Why a profile has no password to connect with, in the codes of a refused connect: there is none on
 * this computer (D-06), or the stored one was saved for another server than the file names now, so
 * the file was changed outside the app (SEC-BIND-01).
 */
export type PasswordProblem = "profile-password-missing" | "profile-endpoint-changed";

/** Asks the backend about one profile. `null`: it has a password. Only the two known codes count. */
export async function askPasswordProblem(configPath: string): Promise<PasswordProblem | null> {
  const answer = await invoke<string | null>("endpoint_password_problem", { configPath });
  return answer === "profile-password-missing" || answer === "profile-endpoint-changed" ? answer : null;
}

/**
 * What is wrong with the stored password of the profile at `configPath`.
 *
 * Asks once each time `enabled` turns on (and again if the path changes while it is on), the same
 * read-once-per-entry shape as the failover walk report. Turning `enabled` off drops the answer, so
 * a later error never shows a stale one. A rejection leaves it `null`: without an answer there is no
 * «Ввести пароль», and the error text alone is still true. Only a code comes back over IPC and
 * nothing is logged (D-29).
 *
 * `refreshKey` asks again while `enabled` stays on: a save of the profile bumps it, so a password
 * typed in the editor takes the block away without waiting for a new connect. The previous answer
 * stays until the new one arrives, so a save that changed nothing about the password does not make
 * the block blink.
 *
 * Shared by the StatusPanel strip (Settings, About, Control Panel, Routing) and the «Подключение»
 * tab, which has no StatusPanel.
 */
export function useEndpointPasswordProblem(
  enabled: boolean,
  configPath: string | null | undefined,
  refreshKey = 0,
): PasswordProblem | null {
  const [problem, setProblem] = useState<PasswordProblem | null>(null);
  const ask = enabled && !!configPath;

  // Leaving the state, or moving to another profile, drops the answer.
  useEffect(() => {
    if (!ask) return;
    return () => setProblem(null);
  }, [ask, configPath]);

  useEffect(() => {
    if (!ask) return;
    let cancelled = false;
    askPasswordProblem(configPath)
      .then((answer) => {
        if (!cancelled) setProblem(answer);
      })
      .catch(() => {
        // Without an answer there is no button; nothing is logged (D-29).
        if (!cancelled) setProblem(null);
      });
    return () => {
      cancelled = true;
    };
  }, [ask, configPath, refreshKey]);

  return ask ? problem : null;
}
