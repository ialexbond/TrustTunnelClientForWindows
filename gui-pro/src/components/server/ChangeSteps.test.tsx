import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, within } from "@testing-library/react";
import * as changeStepsModule from "./ChangeSteps";
import { ChangeSteps, type ChangeStep } from "./ChangeSteps";

const STATUS_LABELS = {
  done: "готово",
  running: "выполняется",
  pending: "ожидает",
  failed: "ошибка",
} as const;

const STEPS: ChangeStep[] = [
  { key: "check", label: "Проверяем сервер", status: "done" },
  { key: "install", label: "Ставим веб-сервер", status: "running" },
  { key: "page", label: "Готовим страницу", status: "pending" },
  { key: "verify", label: "Проверяем сайт", status: "failed" },
];

function renderSteps(props: Partial<React.ComponentProps<typeof ChangeSteps>> = {}) {
  return render(
    <ChangeSteps
      aria-label="Шаги изменения"
      steps={STEPS}
      statusLabels={STATUS_LABELS}
      {...props}
    />,
  );
}

describe("ChangeSteps list", () => {
  it("is an ordered list with the given aria-label and one row per step", () => {
    renderSteps();
    const list = screen.getByRole("list", { name: "Шаги изменения" });
    expect(list.tagName).toBe("OL");
    expect(within(list).getAllByRole("listitem")).toHaveLength(4);
  });

  it("shows each label with a visually hidden status word", () => {
    renderSteps();
    const rows = screen.getAllByRole("listitem");
    expect(rows[0]).toHaveTextContent("Проверяем сервер");
    expect(within(rows[0]).getByText("готово")).toHaveClass("sr-only");
    expect(within(rows[1]).getByText("выполняется")).toHaveClass("sr-only");
    expect(within(rows[2]).getByText("ожидает")).toHaveClass("sr-only");
    expect(within(rows[3]).getByText("ошибка")).toHaveClass("sr-only");
  });

  it("marks the running row with aria-current=step", () => {
    renderSteps();
    const rows = screen.getAllByRole("listitem");
    expect(rows[1]).toHaveAttribute("aria-current", "step");
    expect(rows[0]).not.toHaveAttribute("aria-current");
  });
});

describe("ChangeSteps exports", () => {
  it("exports the component only; the time formatter lives in shared/utils", () => {
    expect(changeStepsModule).not.toHaveProperty("formatElapsed");
  });
});

describe("ChangeSteps stages only", () => {
  const NOW = new Date("2026-11-12T10:00:00Z").getTime();
  // Props an older caller might still pass; the list must ignore them (owner rule 7, G-39-19).
  const LEGACY_TIME_PROPS = { runningSince: NOW - 65_000, elapsedLabel: (t: string) => `прошло ${t}` };

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(NOW);
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("shows no timer on any row, even when a legacy start time is passed", () => {
    renderSteps(LEGACY_TIME_PROPS as object);
    expect(screen.queryByRole("timer")).toBeNull();
    expect(screen.queryByText(/^\d+:\d{2}$/)).toBeNull();
  });

  it("runs no interval and changes nothing as time passes", () => {
    const spy = vi.spyOn(globalThis, "setInterval");
    renderSteps(LEGACY_TIME_PROPS as object);
    const before = document.body.innerHTML;
    vi.advanceTimersByTime(5000);
    expect(spy).not.toHaveBeenCalled();
    expect(vi.getTimerCount()).toBe(0);
    expect(document.body.innerHTML).toBe(before);
    spy.mockRestore();
  });
});

describe("ChangeSteps note", () => {
  it("renders the note once, under the running row", () => {
    renderSteps({ note: "Это может занять до минуты" });
    expect(screen.getAllByText("Это может занять до минуты")).toHaveLength(1);
    const running = screen.getAllByRole("listitem")[1];
    expect(within(running).getByText("Это может занять до минуты")).toBeInTheDocument();
  });

  it("does not show the note when no step is running", () => {
    renderSteps({
      note: "Это может занять до минуты",
      steps: STEPS.map((s) => ({ ...s, status: "done" as const })),
    });
    expect(screen.queryByText("Это может занять до минуты")).toBeNull();
  });
});
