import { useEffect, useRef } from "react";

/**
 * True once the component is gone. A change on a server can end after the user has left it: what the
 * card would read next logs in again with the access that was just taken back, and nobody sees the
 * answer. Call it before the effect that reads first.
 */
export function useLeftRef() {
  const leftRef = useRef(false);
  useEffect(() => {
    leftRef.current = false;
    return () => {
      leftRef.current = true;
    };
  }, []);
  return leftRef;
}
