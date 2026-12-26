import { describe, it, expect } from "vitest";
import { render, screen } from "@testing-library/react";
import { ProgressBar } from "./ProgressBar";

describe("ProgressBar", () => {
  it("determinate bar exposes its value and fills that percentage", () => {
    render(<ProgressBar value={40} label="Загрузка" />);
    const bar = screen.getByRole("progressbar", { name: "Загрузка" });
    expect(bar).toHaveAttribute("aria-valuenow", "40");
    expect(bar).not.toHaveAttribute("aria-busy");
    const fill = bar.firstElementChild as HTMLElement;
    expect(fill.style.width).toBe("40%");
  });

  it("indeterminate bar is announced as busy and has no value", () => {
    render(<ProgressBar value={0} indeterminate label="Обновление" />);
    const bar = screen.getByRole("progressbar", { name: "Обновление" });
    expect(bar).not.toHaveAttribute("aria-valuenow");
    expect(bar).toHaveAttribute("aria-busy", "true");
  });

  it("indeterminate stripe runs the progress-indeterminate keyframes", () => {
    render(<ProgressBar value={0} indeterminate label="Обновление" />);
    const stripe = screen.getByRole("progressbar").firstElementChild as HTMLElement;
    expect(stripe.className).toContain("progress-indeterminate");
  });

  it("indeterminate stripe stops and stays visible under reduced motion", () => {
    render(<ProgressBar value={0} indeterminate label="Обновление" />);
    const stripe = screen.getByRole("progressbar").firstElementChild as HTMLElement;
    const classes = stripe.className.split(/\s+/);
    // The animation is removed and the stripe is pinned to a static part of the track.
    expect(classes).toContain("motion-reduce:animate-none");
    expect(classes).toContain("motion-reduce:left-0");
    expect(classes.some((c) => c.startsWith("motion-reduce:right-"))).toBe(true);
  });

  describe("surface", () => {
    it("tinted: the determinate track uses the tinted-notice track token", () => {
      render(<ProgressBar value={40} surface="tinted" label="Прокси" />);
      const bar = screen.getByRole("progressbar", { name: "Прокси" });
      expect(bar.className).toContain("--color-progress-track-tinted");
      expect(bar.className).not.toContain("--color-bg-elevated");
    });

    it("tinted: the indeterminate track uses it too", () => {
      render(<ProgressBar value={0} indeterminate surface="tinted" label="Прокси" />);
      const bar = screen.getByRole("progressbar", { name: "Прокси" });
      expect(bar.className).toContain("--color-progress-track-tinted");
      expect(bar.className).not.toContain("--color-bg-elevated");
    });

    it("default surface keeps the elevated track, with or without the prop", () => {
      render(
        <>
          <ProgressBar value={40} label="A" />
          <ProgressBar value={40} surface="default" label="B" />
        </>
      );
      for (const name of ["A", "B"]) {
        const bar = screen.getByRole("progressbar", { name });
        expect(bar.className).toContain("bg-[var(--color-bg-elevated)]");
        expect(bar.className).not.toContain("--color-progress-track-tinted");
      }
    });
  });
});
