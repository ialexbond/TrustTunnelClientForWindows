import { createContext, useContext, useCallback, useState, type ReactNode } from "react";
import { SnackBar } from "./SnackBar";
import type { SnackMessage } from "../hooks/useSuccessQueue";
import { usePresentError, type PresentOptions } from "../utils/presentError";

export interface PushOptions {
  /** Redacted raw error text; shown only through the «Скопировать подробности» button. */
  detail?: string;
}

type PushFn = (msg: string, type?: "success" | "error" | "warning", options?: PushOptions) => void;

const Ctx = createContext<PushFn | null>(null);

export function SnackBarProvider({ children }: { children: ReactNode }) {
  const [queue, setQueue] = useState<SnackMessage[]>([]);

  const push = useCallback<PushFn>((msg, type = "success", options) => {
    setQueue(prev => [
      ...prev,
      options?.detail ? { text: msg, type, detail: options.detail } : { text: msg, type },
    ]);
  }, []);

  const shift = useCallback(() => {
    setQueue(prev => prev.slice(1));
  }, []);

  return (
    <Ctx.Provider value={push}>
      {children}
      <SnackBar messages={queue} onShown={shift} />
    </Ctx.Provider>
  );
}

// eslint-disable-next-line react-refresh/only-export-components
export function useSnackBar(): PushFn {
  const push = useContext(Ctx);
  if (!push) throw new Error("useSnackBar must be used within SnackBarProvider");
  return push;
}

/**
 * Present a caught error through the boundary: the user sees the action sentence, the
 * redacted raw text rides along as the snackbar's copyable detail (D-09, E-09).
 */
// eslint-disable-next-line react-refresh/only-export-components
export function useErrorReporter(): (
  e: unknown,
  actionKey: string,
  opts?: PresentOptions,
) => void {
  const push = useSnackBar();
  const present = usePresentError();
  return useCallback(
    (e, actionKey, opts) => {
      const { text, detail } = present(e, actionKey, opts);
      push(text, "error", detail ? { detail } : undefined);
    },
    [push, present],
  );
}
