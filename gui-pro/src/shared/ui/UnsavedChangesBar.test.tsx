import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, within } from "@testing-library/react";
import i18n from "../i18n";
import en from "../i18n/locales/en.json";
import ru from "../i18n/locales/ru.json";
import { UnsavedChangesBar } from "./UnsavedChangesBar";
import { UnsavedChangesNote } from "./UnsavedChangesNote";

// jsdom has no ResizeObserver. The stub records every observer so a test can fire a resize and
// check that all of them are disconnected on unmount (T-37-05).
interface FakeObserver {
  callback: ResizeObserverCallback;
  disconnected: boolean;
}
let observers: FakeObserver[] = [];

beforeEach(() => {
  i18n.changeLanguage("ru");
  observers = [];
  vi.stubGlobal(
    "ResizeObserver",
    class {
      private readonly record: FakeObserver;
      constructor(callback: ResizeObserverCallback) {
        this.record = { callback, disconnected: false };
        observers.push(this.record);
      }
      observe() {}
      unobserve() {}
      disconnect() {
        this.record.disconnected = true;
      }
    },
  );
});

const handlers = () => ({ onDiscard: vi.fn(), onSave: vi.fn(), onReconnect: vi.fn() });

function renderBar(props: Partial<React.ComponentProps<typeof UnsavedChangesBar>> = {}) {
  const fns = handlers();
  render(
    <UnsavedChangesBar
      visible
      mode="pending"
      showReconnect={false}
      saving={null}
      {...fns}
      {...props}
    />,
  );
  return fns;
}

const barButtons = () => screen.getAllByRole("button");

describe("UnsavedChangesBar rendering (D-07, D-08, UI-12)", () => {
  it("shows the group with its accessible name and the discard and save buttons in DOM order", () => {
    renderBar();
    expect(screen.getByRole("group", { name: "Несохранённые изменения" })).toBeVisible();
    expect(barButtons().map((b) => b.textContent)).toEqual(["Отменить изменения", "Сохранить"]);
    expect(screen.getByRole("button", { name: "Сохранить" })).toHaveAttribute("data-variant", "primary");
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toHaveAttribute("data-variant", "ghost");
  });

  it("offers reconnect last and primary, with save demoted to secondary", () => {
    renderBar({ showReconnect: true });
    expect(barButtons().map((b) => b.textContent)).toEqual([
      "Отменить изменения",
      "Сохранить",
      "Сохранить и переподключить",
    ]);
    expect(screen.getByRole("button", { name: "Сохранить и переподключить" })).toHaveAttribute(
      "data-variant",
      "primary",
    );
    expect(screen.getByRole("button", { name: "Сохранить" })).toHaveAttribute("data-variant", "secondary");
  });

  it("calls each handler once", () => {
    const fns = renderBar({ showReconnect: true });
    fireEvent.click(screen.getByRole("button", { name: "Отменить изменения" }));
    fireEvent.click(screen.getByRole("button", { name: "Сохранить" }));
    fireEvent.click(screen.getByRole("button", { name: "Сохранить и переподключить" }));
    expect(fns.onDiscard).toHaveBeenCalledTimes(1);
    expect(fns.onSave).toHaveBeenCalledTimes(1);
    expect(fns.onReconnect).toHaveBeenCalledTimes(1);
  });

  it("does not carry a live role (UI-18: the host owns the single live region)", () => {
    renderBar();
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("renders the bar through the overlay action row", () => {
    renderBar();
    expect(screen.getByTestId("action-row-actions")).toHaveAttribute("data-layout", "single");
  });
});

describe("UnsavedChangesNote (D-07, UI-12)", () => {
  it("pending: an aria-hidden dot and the unsaved text", () => {
    render(<UnsavedChangesNote mode="pending" />);
    expect(screen.getByText("Есть несохранённые изменения")).toBeVisible();
    expect(screen.getByTestId("unsaved-note-dot")).toHaveAttribute("aria-hidden", "true");
  });

  it("invalid: the fix-the-error text and no dot", () => {
    render(<UnsavedChangesNote mode="invalid" />);
    expect(screen.getByText("Исправьте ошибку, чтобы сохранить")).toBeVisible();
    expect(screen.queryByTestId("unsaved-note-dot")).toBeNull();
  });

  it("locked: the pending text plus the hint line carrying the given id", () => {
    render(<UnsavedChangesNote mode="locked" hintId="note-hint" />);
    expect(screen.getByText("Есть несохранённые изменения")).toBeVisible();
    const hint = screen.getByText("Дождитесь подключения, чтобы сохранить");
    expect(hint).toHaveAttribute("id", "note-hint");
  });

  it("pending: no hint line", () => {
    render(<UnsavedChangesNote mode="pending" />);
    expect(screen.queryByText("Дождитесь подключения, чтобы сохранить")).toBeNull();
  });
});

describe("Phase 37 locale keys", () => {
  const KEYS = [
    "unsaved.note",
    "unsaved.bar_aria",
    "unsaved.invalid",
    "unsaved.first_connect_hint",
    "unsaved.saved_applies_next",
    "unsaved.auto_saved_on_failover",
    "unsaved.auto_saved",
    "unsaved.dot_aria",
    "unsaved.close.title",
    "unsaved.close.message",
    "unsaved.close.confirm",
    "unsaved.switch.title",
    "unsaved.switch.message",
    "unsaved.switch.discard",
    "unsaved.quit.title",
    "unsaved.quit.message",
    "unsaved.quit.save",
    "unsaved.quit.discard",
    "unsaved.quit.editor_refused",
    "buttons.discard_changes",
  ];

  const lookup = (bundle: unknown, key: string): unknown =>
    key.split(".").reduce<unknown>((node, part) => (node as Record<string, unknown> | undefined)?.[part], bundle);

  it.each(KEYS)("%s exists as non-empty text in ru and en", (key) => {
    expect(typeof lookup(ru, key)).toBe("string");
    expect(lookup(ru, key) as string).not.toBe("");
    expect(typeof lookup(en, key)).toBe("string");
    expect(lookup(en, key) as string).not.toBe("");
  });

  it("carries the owner-locked Russian copy", () => {
    expect(lookup(ru, "buttons.discard_changes")).toBe("Отменить изменения");
    expect(lookup(ru, "unsaved.first_connect_hint")).toBe("Дождитесь подключения, чтобы сохранить");
    expect(lookup(ru, "unsaved.quit.save")).toBe("Сохранить и выйти");
    expect(lookup(ru, "unsaved.quit.discard")).toBe("Выйти без сохранения");
  });
});

describe("UnsavedChangesBar lifecycle (D-05, D-13, UI-09)", () => {
  type BarProps = React.ComponentProps<typeof UnsavedChangesBar>;
  const baseProps: BarProps = {
    visible: true,
    mode: "pending",
    showReconnect: false,
    saving: null,
    onDiscard: () => {},
    onSave: () => {},
    onReconnect: () => {},
  };
  const bar = (props: Partial<BarProps> = {}) => <UnsavedChangesBar {...baseProps} {...props} />;

  let frames: FrameRequestCallback[] = [];
  const flushFrame = () => {
    const run = frames;
    frames = [];
    act(() => {
      for (const cb of run) cb(0);
    });
  };
  const advance = (ms: number) =>
    act(() => {
      vi.advanceTimersByTime(ms);
    });
  const anyGroup = () => screen.queryByRole("group", { hidden: true });
  const actionButtons = () =>
    within(screen.getByTestId("action-row-actions"))
      .getAllByRole("button", { hidden: true })
      .map((b) => b.textContent);
  const heightVar = () => document.documentElement.style.getPropertyValue("--unsaved-bar-height");

  let realRaf: typeof requestAnimationFrame;
  let realCaf: typeof cancelAnimationFrame;

  beforeEach(() => {
    frames = [];
    realRaf = globalThis.requestAnimationFrame;
    realCaf = globalThis.cancelAnimationFrame;
    vi.useFakeTimers();
    // Assigned directly (not vi.stubGlobal): the shared setup file installs these two as plain globals.
    globalThis.requestAnimationFrame = (cb: FrameRequestCallback) => {
      frames.push(cb);
      return frames.length;
    };
    globalThis.cancelAnimationFrame = () => {};
    document.documentElement.style.setProperty("--transition-normal", "200ms");
    document.documentElement.style.removeProperty("--unsaved-bar-height");
  });

  afterEach(() => {
    // Real timers first: uninstalling the fake clock also resets the two frame functions.
    vi.useRealTimers();
    globalThis.requestAnimationFrame = realRaf;
    globalThis.cancelAnimationFrame = realCaf;
    document.documentElement.style.removeProperty("--transition-normal");
    document.documentElement.style.removeProperty("--unsaved-bar-height");
  });

  it("mounts off-screen and transparent, and slides in after two animation frames", () => {
    render(bar());
    const group = screen.getByRole("group");
    expect(group.style.opacity).toBe("0");
    expect(group.style.transform).toContain("translateY(calc(100%");
    flushFrame();
    expect(group.style.opacity).toBe("0");
    flushFrame();
    expect(group.style.opacity).toBe("1");
    expect(group.style.transform).toBe("translateY(0)");
    expect(group.style.transition).toContain("var(--transition-normal)");
    expect(group.style.transition).toContain("var(--ease-out)");
  });

  it("stays mounted, inert and aria-hidden for the exit duration, then unmounts", () => {
    const { rerender } = render(bar());
    flushFrame();
    flushFrame();
    rerender(bar({ visible: false }));
    const group = anyGroup();
    expect(group).not.toBeNull();
    expect(group).toHaveAttribute("inert");
    expect(group).toHaveAttribute("aria-hidden", "true");
    expect(actionButtons()).toEqual(["Отменить изменения", "Сохранить"]);
    advance(199);
    expect(anyGroup()).not.toBeNull();
    advance(1);
    expect(anyGroup()).toBeNull();
  });

  it("with --transition-normal at 0ms (reduced motion) unmounts on the next timer tick", () => {
    document.documentElement.style.setProperty("--transition-normal", "0ms");
    const { rerender } = render(bar());
    flushFrame();
    flushFrame();
    rerender(bar({ visible: false }));
    advance(0);
    expect(anyGroup()).toBeNull();
  });

  it("appears again during the exit without unmounting", () => {
    const { rerender } = render(bar());
    flushFrame();
    flushFrame();
    rerender(bar({ visible: false }));
    advance(100);
    rerender(bar({ visible: true }));
    advance(500);
    const group = screen.getByRole("group");
    expect(group).not.toHaveAttribute("inert");
    expect(group).not.toHaveAttribute("aria-hidden");
  });

  it("freezes the content at the last visible view while leaving", () => {
    const { rerender } = render(bar({ showReconnect: false }));
    rerender(bar({ visible: false, showReconnect: true }));
    expect(actionButtons()).toEqual(["Отменить изменения", "Сохранить"]);
  });

  it("locked: discard and save are disabled, no reconnect, and the hint describes the group", () => {
    render(bar({ mode: "locked", showReconnect: true }));
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Сохранить" })).toBeDisabled();
    expect(screen.queryByRole("button", { name: "Сохранить и переподключить" })).toBeNull();
    const hintId = screen.getByRole("group").getAttribute("aria-describedby");
    expect(hintId).toBeTruthy();
    expect(document.getElementById(hintId!)).toHaveTextContent("Дождитесь подключения, чтобы сохранить");
  });

  it("pending: the group has no describedby", () => {
    render(bar());
    expect(screen.getByRole("group")).not.toHaveAttribute("aria-describedby");
  });

  it("saving: the clicked button shows a spinner and keeps its label, the others are disabled, the group is busy", () => {
    render(bar({ showReconnect: true, saving: "save" }));
    const save = screen.getByRole("button", { name: "Сохранить" });
    expect(save).toBeDisabled();
    expect(save.querySelector(".animate-spin")).not.toBeNull();
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Сохранить и переподключить" })).toBeDisabled();
    expect(screen.getByRole("group")).toHaveAttribute("aria-busy", "true");
  });

  it("not saving: the group is not marked busy", () => {
    render(bar());
    expect(screen.getByRole("group")).not.toHaveAttribute("aria-busy");
  });

  it("invalid: shows the invalid text and keeps every button enabled", () => {
    render(bar({ mode: "invalid", showReconnect: true }));
    flushFrame();
    flushFrame();
    expect(screen.getByText("Исправьте ошибку, чтобы сохранить")).toBeVisible();
    for (const button of screen.getAllByRole("button")) expect(button).toBeEnabled();
  });

  it("failed save: returning saving to null enables the buttons again and the bar stays", () => {
    const { rerender } = render(bar({ saving: "save" }));
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toBeDisabled();
    rerender(bar({ saving: null }));
    flushFrame();
    flushFrame();
    expect(screen.getByRole("button", { name: "Отменить изменения" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Сохранить" })).toBeEnabled();
    expect(screen.getByRole("group")).toBeVisible();
  });

  it("renders nothing and no empty-state copy when it was never visible", () => {
    const { container } = render(bar({ visible: false }));
    expect(container).toBeEmptyDOMElement();
    expect(heightVar()).toBe("");
  });

  it("publishes its height plus 8px while mounted and resets to 0px on unmount", () => {
    const rect = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({ height: 48 } as DOMRect);
    const { unmount } = render(bar());
    expect(heightVar()).toBe("56px");
    rect.mockReturnValue({ height: 100 } as DOMRect);
    act(() => {
      for (const o of observers.filter((x) => !x.disconnected)) o.callback([], {} as ResizeObserver);
    });
    expect(heightVar()).toBe("108px");
    unmount();
    expect(heightVar()).toBe("0px");
    expect(observers.every((o) => o.disconnected)).toBe(true);
  });

  it("resets the height variable once the exit finished", () => {
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({ height: 48 } as DOMRect);
    const { rerender } = render(bar());
    expect(heightVar()).toBe("56px");
    rerender(bar({ visible: false }));
    // Still mounted while sliding out, so the room stays reserved until the bar is gone.
    expect(heightVar()).toBe("56px");
    advance(200);
    expect(heightVar()).toBe("0px");
  });

  it("a non-floating bar (story gallery) neither slides nor touches the page variable", () => {
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({ height: 48 } as DOMRect);
    render(bar({ floating: false }));
    const group = screen.getByRole("group");
    expect(group.style.transform).toBe("");
    expect(heightVar()).toBe("");
  });

  it("never moves focus when it appears", () => {
    const outside = document.createElement("button");
    document.body.appendChild(outside);
    outside.focus();
    render(bar());
    flushFrame();
    flushFrame();
    expect(document.activeElement).toBe(outside);
    outside.remove();
  });
});
