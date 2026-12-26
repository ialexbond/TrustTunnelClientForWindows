import { useState, useCallback } from "react";

export type SnackMessage = { text: string; type?: "success" | "error" | "warning"; detail?: string };

export function useSuccessQueue() {
  const [successQueue, setSuccessQueue] = useState<SnackMessage[]>([]);
  const pushSuccess = useCallback(
    (msg: string, type: "success" | "error" | "warning" = "success", options?: { detail?: string }) => {
      setSuccessQueue(prev => [
        ...prev,
        options?.detail ? { text: msg, type, detail: options.detail } : { text: msg, type },
      ]);
    },
    [],
  );
  const shiftSuccess = useCallback(() => {
    setSuccessQueue(prev => prev.slice(1));
  }, []);
  return { successQueue, pushSuccess, shiftSuccess };
}
