import { SERVER } from "./sceneLayout";

/** The server of the welcome tour: three units with a green lamp each, drawn into an SVG. */
export function ServerRack({ x, y }: { x: number; y: number }) {
  const height = SERVER.unitHeight * SERVER.units;
  return (
    <g transform={`translate(${x} ${y})`}>
      <rect
        width={SERVER.width}
        height={height}
        rx={8}
        fill="var(--color-bg-elevated)"
        stroke="var(--color-border-active)"
      />
      {Array.from({ length: SERVER.units }, (_, i) => (
        <g key={i} transform={`translate(0 ${i * SERVER.unitHeight})`}>
          {i > 0 && <path d={`M0 0h${SERVER.width}`} stroke="var(--color-border-active)" />}
          <circle cx={15} cy={SERVER.unitHeight / 2} r={3} fill="var(--color-success-fg)" />
          <rect
            x={34}
            y={SERVER.unitHeight / 2 - 1.5}
            width={26}
            height={3}
            rx={1.5}
            fill="var(--color-text-muted)"
          />
        </g>
      ))}
    </g>
  );
}
