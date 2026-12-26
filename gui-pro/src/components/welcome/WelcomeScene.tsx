import { useState, type CSSProperties, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ServerRack } from "./ServerRack";
import {
  LAPTOP,
  LAPTOP_MIDDLE,
  PROVIDER,
  PROVIDER_MIDDLE,
  SCENE_WIDTH,
  SERVER,
  SERVER_MIDDLE,
  SITE,
  SITE_MIDDLE,
  TAG,
  TUNNEL_HEIGHT,
  sceneFor,
  type SceneRows,
  type SceneStep,
} from "./sceneLayout";
import { motionFor, type Beat } from "./sceneMotion";

const LABEL_FONT = "var(--text-button)";

/** In parts of the token (300 ms), which is zero when the system asks for less motion. */
const time = (ms: number) => `calc(var(--transition-slow) * ${ms / 300})`;
const move = ({ wait, last }: Beat, ...properties: string[]) =>
  properties.map((name) => `${name} ${time(last)} var(--ease-in-out) ${time(wait)}`).join(", ");
/** Not with `--ease-out`: it does half of its way in the first frames, so a part would just be there. */
const shown = (visible: boolean, beat: Beat): CSSProperties => ({
  opacity: visible ? 1 : 0,
  transition: move(beat, "opacity"),
});
/** The shield grows while it comes: with it the VPN goes on. */
const grown = (visible: boolean, beat: Beat): CSSProperties => ({
  ...shown(visible, beat),
  transform: visible ? "none" : "scale(0.6)",
  transformBox: "fill-box",
  transformOrigin: "center",
  transition: move(beat, "opacity", "transform"),
});

/** From the edge of the tunnel to its middle; the outer bands let the background through less and less. */
const TUNNEL_BANDS = [22, 42, 68, 100];
const BAND = 4;

/** Small pages without words: what they are is written next to them. */
const PAGES: ReactNode[] = [
  // A video
  <>
    <rect width="60" height="31" fill="var(--color-bg-active)" />
    <path d="M26 9.5v12l10-6z" fill="var(--color-text-muted)" />
    <rect x="6" y="34.5" width="48" height="2" rx="1" fill="var(--color-bg-active)" />
    <rect x="6" y="34.5" width="18" height="2" rx="1" fill="var(--color-text-muted)" />
  </>,
  // A chat
  <>
    <circle cx="11" cy="11" r="4" fill="var(--color-text-muted)" />
    <rect x="19" y="8" width="30" height="6" rx="3" fill="var(--color-bg-active)" />
    <circle cx="11" cy="20" r="4" fill="var(--color-bg-active)" />
    <rect x="19" y="17" width="20" height="6" rx="3" fill="var(--color-bg-active)" />
    <circle cx="11" cy="29" r="4" fill="var(--color-text-muted)" />
    <rect x="19" y="26" width="26" height="6" rx="3" fill="var(--color-bg-active)" />
  </>,
  // A photo with a caption
  <>
    <rect x="7" y="7" width="26" height="26" rx="3" fill="var(--color-bg-active)" />
    <path d="M7 28l8-9 7 7 4-4 7 7v1a3 3 0 0 1-3 3H10a3 3 0 0 1-3-3z" fill="var(--color-text-muted)" />
    <rect x="39" y="9" width="14" height="3" rx="1.5" fill="var(--color-text-muted)" />
    <rect x="39" y="16" width="14" height="3" rx="1.5" fill="var(--color-bg-active)" />
    <rect x="39" y="22" width="10" height="3" rx="1.5" fill="var(--color-bg-active)" />
  </>,
  // A bank card
  <>
    <rect x="11" y="8" width="38" height="24" rx="3" fill="var(--color-bg-active)" />
    <rect x="11" y="13" width="38" height="4" fill="var(--color-text-muted)" />
    <rect x="16" y="24" width="10" height="3" rx="1.5" fill="var(--color-text-muted)" />
  </>,
  // A form
  <>
    <rect x="8" y="7" width="20" height="4" rx="2" fill="var(--color-text-muted)" />
    <rect x="8" y="15" width="44" height="5" rx="2.5" fill="var(--color-bg-active)" />
    <rect x="8" y="23" width="44" height="5" rx="2.5" fill="var(--color-bg-active)" />
    <rect x="38" y="31" width="14" height="4" rx="2" fill="var(--color-text-muted)" />
  </>,
];

interface WelcomeSceneProps {
  step: SceneStep;
  rows: SceneRows;
  className?: string;
}

/**
 * The computer, the provider, the server and five sites, on the first three steps of the tour.
 * Between two steps the parts go to their new places one after another (`sceneMotion.ts`); with the
 * system's «reduce motion» the transition tokens are zero and the picture just changes.
 */
export function WelcomeScene({ step, rows, className }: WelcomeSceneProps) {
  const { t } = useTranslation();
  // Which change is on the screen. A window of another height is no change of the step: the picture
  // stands at once where it belongs.
  const [change, setChange] = useState({ from: step, to: step, rows });
  if (change.to !== step) setChange({ from: change.to, to: step, rows });
  else if (change.rows !== rows) setChange({ from: step, to: step, rows });
  const motion = motionFor(change.from, change.to);
  const scene = sceneFor(step, rows);
  const { axis } = scene;
  const vpn = step > 0;
  const siteNames = [
    t("routing.presets.tile_youtube"),
    t("routing.presets.tile_discord"),
    t("routing.presets.tile_social"),
    t("app.welcome.scene.bank"),
    t("app.welcome.scene.state_services"),
  ];
  const pictures = [
    t("app.welcome.scene.picture_plain"),
    t("app.welcome.scene.picture_vpn"),
    t("app.welcome.scene.picture_rules"),
  ];
  const screenTop = axis - LAPTOP.screenHeight / 2;

  return (
    <svg
      role="img"
      aria-label={pictures[step]}
      viewBox={`0 0 ${SCENE_WIDTH} ${scene.height}`}
      className={className}
      data-testid="welcome-scene"
      data-step={step}
    >
      {/* The provider: how much of the picture its plate covers is what it sees. */}
      <rect
        x={PROVIDER.x}
        y={scene.provider.y}
        width={PROVIDER.width}
        height={scene.provider.height}
        rx={8}
        fill="var(--color-bg-surface)"
        stroke="var(--color-border-hover)"
        style={{
          y: `${scene.provider.y}px`,
          height: `${scene.provider.height}px`,
          transition: move(motion.plate, "y", "height"),
        } as CSSProperties}
      />
      <Caption x={PROVIDER_MIDDLE} y={scene.provider.captionY} beat={motion.plate}>
        {t("app.welcome.scene.provider")}
      </Caption>

      {scene.sites.map((site, i) => (
        <path
          key={i}
          d={site.path}
          fill="none"
          strokeWidth={2}
          strokeLinecap="round"
          data-testid="welcome-scene-line"
          data-direct={site.direct}
          style={{
            d: `path("${site.path}")`,
            stroke: site.direct
              ? "color-mix(in srgb, var(--color-text-muted) 80%, var(--color-bg-primary))"
              : "var(--color-accent-interactive)",
            transition: move(motion.front, "d", "stroke"),
          } as CSSProperties}
        />
      ))}

      {/* The computer */}
      <rect
        x={LAPTOP.x + 9}
        y={screenTop}
        width={LAPTOP.width - 18}
        height={LAPTOP.screenHeight + 4}
        rx={8}
        fill="var(--color-bg-secondary)"
        stroke="var(--color-bg-active)"
        strokeWidth={2}
      />
      <path
        d={`M${LAPTOP.x} ${axis + LAPTOP.screenHeight / 2}h${LAPTOP.width}v2a6 6 0 0 1-6 6h-${LAPTOP.width - 12}a6 6 0 0 1-6-6z`}
        fill="var(--color-bg-active)"
      />
      <Caption x={LAPTOP_MIDDLE} y={scene.captionY}>
        {t("app.welcome.scene.computer")}
      </Caption>
      <g style={shown(!vpn, motion.page)} transform={`translate(${LAPTOP.x + 19} ${screenTop + 11})`}>
        <rect width="70" height="7" rx="3.5" fill="var(--color-bg-active)" />
        <rect y="15" width="32" height="37" rx="3" fill="var(--color-bg-active)" />
        <rect x="39" y="15" width="31" height="5" rx="2.5" fill="var(--color-bg-active)" />
        <rect x="39" y="25" width="31" height="5" rx="2.5" fill="var(--color-bg-active)" />
        <rect x="39" y="35" width="20" height="5" rx="2.5" fill="var(--color-bg-active)" />
      </g>

      {/* The tunnel grows out of the shield on the screen and ends inside the server. */}
      {TUNNEL_BANDS.map((share, i) => (
        <rect
          key={share}
          x={LAPTOP_MIDDLE}
          y={axis - TUNNEL_HEIGHT / 2 + i * BAND}
          width={scene.tunnelLength}
          height={TUNNEL_HEIGHT - 2 * i * BAND}
          fill={`color-mix(in srgb, var(--color-accent-interactive) ${share}%, var(--color-bg-primary))`}
          style={{ width: `${scene.tunnelLength}px`, transition: move(motion.front, "width") }}
        />
      ))}
      <g style={grown(vpn, motion.shield)}>
        <image
          className="only-dark"
          href="/logo/shield-dark.svg"
          x={LAPTOP_MIDDLE - 30}
          y={axis - 31}
          width={60}
          height={60}
        />
        <image
          className="only-light"
          href="/logo/shield-light.svg"
          x={LAPTOP_MIDDLE - 30}
          y={axis - 31}
          width={60}
          height={60}
        />
      </g>
      <g style={shown(vpn, motion.server)}>
        <ServerRack x={SERVER.x} y={axis - (SERVER.unitHeight * SERVER.units) / 2} />
        <Caption x={SERVER_MIDDLE} y={scene.captionY}>
          {t("app.welcome.scene.server")}
        </Caption>
      </g>

      {/* White on the tunnel: it must not show before the tunnel is there. */}
      <text
        x={PROVIDER_MIDDLE}
        y={axis}
        dominantBaseline="central"
        textAnchor="middle"
        fill="var(--color-on-accent)"
        style={{ font: LABEL_FONT, ...shown(vpn, motion.ordinarySite) }}
      >
        {t("app.welcome.scene.ordinary_site")}
      </text>

      <Caption x={SITE_MIDDLE} y={scene.sitesCaptionY}>
        {t("app.welcome.scene.sites")}
      </Caption>
      {scene.sites.map((site, i) => (
        <svg
          key={i}
          x={SITE.x}
          y={site.y - SITE.height / 2}
          width={SITE.width}
          height={SITE.height}
          viewBox="0 0 60 40"
        >
          <rect x="0.5" y="0.5" width="59" height="39" rx="4" fill="var(--color-bg-surface)" />
          {PAGES[i]}
          <rect x="0.5" y="0.5" width="59" height="39" rx="4" fill="none" stroke="var(--color-border-hover)" />
        </svg>
      ))}

      {scene.sites.map((site, i) => (
        <g
          key={i}
          style={{
            transform: `translate(${site.tagX}px, ${site.y}px)`,
            transition: move(motion.front, "transform"),
          }}
        >
          <rect
            x={-TAG.width / 2}
            y={-TAG.height / 2}
            width={TAG.width}
            height={TAG.height}
            rx={TAG.height / 2}
            fill="var(--color-bg-elevated)"
            stroke="var(--color-border-hover)"
          />
          <text
            dominantBaseline="central"
            textAnchor="middle"
            fill="var(--color-text-primary)"
            style={{ font: LABEL_FONT }}
          >
            {siteNames[i]}
          </text>
        </g>
      ))}

      {/* «напрямую» on every line that goes past the VPN, below the server. */}
      <g style={shown(step === 2, motion.directly)}>
        {scene.sites.map(
          (site, i) =>
            i > 2 && (
              <g key={i} transform={`translate(${SERVER_MIDDLE} ${site.y})`}>
                <rect x={-42} y={-10} width={84} height={20} fill="var(--color-bg-primary)" />
                <text
                  dominantBaseline="central"
                  textAnchor="middle"
                  fill="var(--color-text-secondary)"
                  style={{ font: LABEL_FONT }}
                >
                  {t("app.welcome.scene.directly")}
                </text>
              </g>
            ),
        )}
      </g>
    </svg>
  );
}

function Caption({ x, y, beat, children }: { x: number; y: number; beat?: Beat; children: ReactNode }) {
  return (
    <text
      textAnchor="middle"
      fill="var(--color-text-secondary)"
      style={{
        font: LABEL_FONT,
        transform: `translate(${x}px, ${y}px)`,
        transition: beat && move(beat, "transform"),
      }}
    >
      {children}
    </text>
  );
}
