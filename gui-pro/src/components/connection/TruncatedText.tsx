import { useLayoutEffect, useRef, useState } from "react";
import { Tooltip } from "../../shared/ui/Tooltip";

/** Tooltip width for the full-text reveal — wide so a long name/host reads on 1–2 lines. */
const FULL_TEXT_TOOLTIP_W = 600;

/**
 * A single-line text that clips with «…» AND reveals its FULL value in the Tooltip on
 * hover, but ONLY when it is actually clipped (measured via ResizeObserver). Used for every
 * truncatable datum on the card so the full text is always reachable at the 672px card
 * width (Pitfall 7). Needs a width-bounded parent (min-w-0 cell), which all call-sites give.
 */
export function TruncatedText({ text, className }: { text: string; className?: string }) {
  const ref = useRef<HTMLSpanElement>(null);
  const [clipped, setClipped] = useState(false);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    // Measure once up-front (also the only measurement in jsdom, which lacks
    // ResizeObserver), then observe width changes when the API is available.
    const measure = () => setClipped(el.scrollWidth > el.clientWidth + 1);
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [text]);

  return (
    <Tooltip text={text} maxWidth={FULL_TEXT_TOOLTIP_W} disabled={!clipped} className="flex min-w-0 max-w-full">
      <span ref={ref} className={`block w-full select-none truncate ${className ?? ""}`}>
        {text}
      </span>
    </Tooltip>
  );
}
