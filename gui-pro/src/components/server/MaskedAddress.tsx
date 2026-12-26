import type { CSSProperties } from "react";
import { cn } from "../../shared/lib/cn";
import { IpDustOverlay } from "../../shared/ui/IpDustOverlay";

/**
 * A server address that stays covered until the user uncovers it.
 *
 * IP masking: when hidden the address is NOT rendered (opacity 0) and an animated dust
 * field (IpDustOverlay) covers it; revealing CROSS-FADES the value IN as the dust fades
 * OUT (400ms ease-out). The dust is sized to the ADDRESS, not the whole card — a relative
 * inline-block wrapper sized to the value, with the dust as its absolute inset-0 child.
 * Replaced the old blur(6px) (readable silhouette + hard halo edge). The value reserves
 * its width in both states → no layout shift on toggle.
 */
export function MaskedAddress({ value, revealed, style, wrap = false }: {
  value: string;
  revealed: boolean;
  style?: CSSProperties;
  /** Let a long address go on in the next line instead of widening the card. */
  wrap?: boolean;
}) {
  const breaking = wrap ? "break-all" : "whitespace-nowrap";
  return (
    <span className={cn("relative inline-block", breaking)} style={style}>
      <span
        className={cn("font-mono", breaking)}
        style={{
          opacity: revealed ? 1 : 0,
          transition: "opacity 400ms var(--ease-out)",
          // While hidden the value is transparent but still occupies its box, and the dust
          // canvas above is pointer-events:none — so a hover lands on this text and the UA
          // paints a text/I-beam cursor over the invisible characters. Suppress it (default
          // arrow + no text selection) while masked; revealed → normal selectable IP for copy.
          cursor: revealed ? undefined : "default",
          userSelect: revealed ? undefined : "none",
        }}
      >
        {value}
      </span>
      <span
        className="absolute inset-0"
        style={{ opacity: revealed ? 0 : 1, transition: "opacity 400ms var(--ease-out)", pointerEvents: "none" }}
      >
        <IpDustOverlay active={!revealed} />
      </span>
    </span>
  );
}
