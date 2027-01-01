import type { MouseEvent, ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";

interface TitleBarProps {
  children?: ReactNode;
}

/** A press anywhere on the bar moves the window; the buttons in it keep their clicks. */
function dragWindow(event: MouseEvent<HTMLElement>) {
  if (event.button !== 0 || (event.target as Element).closest("button")) return;
  // The field in use keeps the focus, and no text is selected on the way.
  event.preventDefault();
  void invoke("drag_window").catch(() => {});
}

/**
 * Compact title bar — brand on the left, spacer (draggable), window controls on the right.
 * 32px height, seamless design.
 *
 * The window is moved by our own command, not by `data-tauri-drag-region`: after a very short press
 * or a tap of a finger the way of Tauri refuses every further move (see window_drag.rs). Windows does
 * the moving in both cases, so snapping works as with any other window.
 */
export function TitleBar({ children }: TitleBarProps) {
  return (
    <div
      className="flex items-center shrink-0 select-none"
      onMouseDown={dragWindow}
      style={{ height: 32 }}
    >
      {/* Brand — compact. Outfit для wordmark + theme-swapped SVG логотип.
          CSS-only swap через .only-dark / .only-light (см. index.css). */}
      <div className="flex items-center gap-1.5 pl-3">
        <img
          src="/logo/shield-dark.svg"
          alt=""
          width={18}
          height={18}
          draggable={false}
          className="only-dark shrink-0 pointer-events-none"
        />
        <img
          src="/logo/shield-light.svg"
          alt=""
          width={18}
          height={18}
          draggable={false}
          className="only-light shrink-0 pointer-events-none"
        />
        <span
          className="text-sm font-semibold"
          style={{
            letterSpacing: "-0.01em",
            fontFamily: "var(--font-family-display)",
          }}
        >
          <span style={{ color: "var(--color-text-primary)" }}>Trust</span>
          <span style={{ color: "var(--color-accent-interactive)" }}>Tunnel</span>
        </span>
        <span
          // PRO badge — тот же stylistic pattern что и хиро «О программе»:
          // accent-tint-10 фон + текст токеном «на тинте» + rounded-sm +
          // font-bold. Масштаб подогнан под 32px TitleBar height:
          // text-xs (12px, strict compliance) + padding pt-[3px]/pb-[2px].
          //
          // ЦВЕТ ТЕКСТА — --color-accent-on-tint, НЕ --color-accent-interactive.
          // Тот же дефект, что нашли на бейдже «О программе», и та же причина:
          // текст акцентом на прозрачной заливке ТОГО ЖЕ оттенка — подложка и
          // буквы сближаются с двух сторон. Замерено в живом Storybook с
          // отключёнными переходами: интерактивным акцентом 5.11:1 в тёмной, но
          // 4.14:1 в светлой — светлая ниже порога 4.5:1. 12px bold — не
          // «крупный текст» по WCAG (крупный от 24px, либо от 18.66px жирного),
          // послабление до 3:1 не применяется. С accent-on-tint: 7.72 / 5.76.
          className="text-xs font-bold px-1.5 pt-[3px] pb-[2px] rounded-[var(--radius-sm)] leading-none"
          style={{
            backgroundColor: "var(--color-accent-tint-10)",
            color: "var(--color-accent-on-tint)",
          }}
        >
          PRO
        </span>
      </div>

      {/* Spacer между brand'ом и WindowControls */}
      <div className="flex-1" />

      {/* Window controls slot */}
      {children}
    </div>
  );
}
