import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { ActionRow, type ActionRowItem } from "./ActionRow";

// jsdom has no layout: the two widths the wrap rule compares are mocked on the prototype, and the
// ResizeObserver is a stub whose callbacks the test can fire to simulate a window resize.
let areaWidth = 0;
let naturalWidth = 0;
let resizeCallbacks: ResizeObserverCallback[] = [];

const originalOffsetWidth = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetWidth");

beforeAll(() => {
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get: () => areaWidth,
  });
  Object.defineProperty(HTMLElement.prototype, "offsetWidth", {
    configurable: true,
    get: () => naturalWidth,
  });
});

afterAll(() => {
  // clientWidth lives on Element.prototype in jsdom, so removing the shadow restores it.
  delete (HTMLElement.prototype as unknown as Record<string, unknown>).clientWidth;
  if (originalOffsetWidth) Object.defineProperty(HTMLElement.prototype, "offsetWidth", originalOffsetWidth);
});

beforeEach(() => {
  areaWidth = 0;
  naturalWidth = 0;
  resizeCallbacks = [];
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(callback: ResizeObserverCallback) {
        resizeCallbacks.push(callback);
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
});

const THREE: ActionRowItem[] = [
  { key: "discard", label: "Discard", variant: "ghost" },
  { key: "save", label: "Save", variant: "secondary" },
  { key: "reconnect", label: "Save and reconnect", variant: "primary" },
];

const buttonNames = () => screen.getAllByRole("button").map((b) => b.textContent);
const actionsGroup = () => screen.getByTestId("action-row-actions");

describe("ActionRow wrap rule (UI-01, UI-19)", () => {
  it.each([
    [500, 499],
    [500, 500],
  ])("keeps one row when the area is %i and the buttons need %i", (area, natural) => {
    areaWidth = area;
    naturalWidth = natural;
    render(<ActionRow surface="overlay" actions={THREE} />);
    expect(actionsGroup().className).toContain("ml-auto");
    expect(actionsGroup()).toHaveAttribute("data-layout", "single");
    expect(buttonNames()).toEqual(["Discard", "Save", "Save and reconnect"]);
  });

  it("keeps one row while the width is not measured yet", () => {
    render(<ActionRow surface="dialog" actions={THREE} />);
    expect(actionsGroup()).toHaveAttribute("data-layout", "single");
  });

  it("overlay: switches to equal-width rows when the buttons need 501 of 500", () => {
    areaWidth = 500;
    naturalWidth = 501;
    render(<ActionRow surface="overlay" actions={THREE} />);
    const group = actionsGroup();
    expect(group).toHaveAttribute("data-layout", "fill");
    expect(group.className).toContain("basis-full");
    expect(group.className).toContain("w-full");
    expect(group.className).toContain("flex-wrap");
    for (const button of screen.getAllByRole("button")) {
      expect(button.className).toContain("flex-1");
      expect(button.className).toContain("min-w-max");
    }
    expect(buttonNames()).toEqual(["Discard", "Save", "Save and reconnect"]);
  });

  it("dialog: switches to a full-width column with the DOM order unchanged", () => {
    areaWidth = 500;
    naturalWidth = 501;
    render(<ActionRow surface="dialog" actions={THREE} />);
    const group = actionsGroup();
    expect(group).toHaveAttribute("data-layout", "stack");
    expect(group.className).toContain("flex-col-reverse");
    for (const button of screen.getAllByRole("button")) {
      expect(button.className).toContain("w-full");
    }
    // DOM and Tab order stay dismissive first, primary last; only the paint order is reversed.
    expect(buttonNames()).toEqual(["Discard", "Save", "Save and reconnect"]);
    const buttons = screen.getAllByRole("button");
    expect(buttons[buttons.length - 1]).toHaveAttribute("data-variant", "primary");
  });

  it("re-evaluates when the observed size changes", () => {
    areaWidth = 800;
    naturalWidth = 500;
    render(<ActionRow surface="overlay" actions={THREE} />);
    expect(actionsGroup()).toHaveAttribute("data-layout", "single");
    areaWidth = 400;
    act(() => {
      for (const callback of resizeCallbacks) callback([], {} as ResizeObserver);
    });
    expect(actionsGroup()).toHaveAttribute("data-layout", "fill");
  });
});

describe("ActionRow items", () => {
  it("renders the note, wires click, disabled, loading, test id and type", () => {
    const onClick = vi.fn();
    render(
      <ActionRow
        surface="overlay"
        note={<span>note text</span>}
        actions={[
          { key: "a", label: "Alpha", variant: "ghost", onClick, testId: "alpha-btn", type: "submit" },
          { key: "b", label: "Beta", variant: "primary", disabled: true },
          { key: "c", label: "Gamma", variant: "danger", loading: true },
        ]}
      />,
    );
    expect(screen.getByText("note text")).toBeInTheDocument();
    const alpha = screen.getByTestId("alpha-btn");
    expect(alpha).toHaveAttribute("type", "submit");
    fireEvent.click(alpha);
    expect(onClick).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "Beta" })).toBeDisabled();
    // The loading button keeps its label so its width does not jump.
    const gamma = screen.getByRole("button", { name: "Gamma" });
    expect(gamma).toBeDisabled();
    expect(gamma).toHaveTextContent("Gamma");
  });

  it("points a button at the line that explains it, on the real button only", () => {
    render(
      <>
        <p id="why">Restarts the server.</p>
        <ActionRow
          surface="dialog"
          actions={[{ key: "go", label: "Go", variant: "primary", describedBy: "why" }]}
        />
      </>,
    );
    expect(screen.getByRole("button", { name: "Go" })).toHaveAccessibleDescription("Restarts the server.");
    expect(document.querySelector('[aria-hidden="true"] button')).not.toHaveAttribute("aria-describedby");
  });

  it("hides the measuring copy from assistive technology and the tab order", () => {
    render(<ActionRow surface="overlay" actions={THREE} />);
    // Only the three real buttons are exposed; the invisible copy is aria-hidden.
    expect(screen.getAllByRole("button")).toHaveLength(3);
    const hidden = document.querySelectorAll('[aria-hidden="true"] button');
    expect(hidden).toHaveLength(3);
    for (const copy of hidden) expect(copy).toHaveAttribute("tabindex", "-1");
  });

  it("keeps each label in the DOM once: the measuring copy carries its text in a pseudo-element", () => {
    render(<ActionRow surface="overlay" actions={THREE} />);
    expect(screen.getAllByText("Save and reconnect")).toHaveLength(1);
    const copy = document.querySelector('[aria-hidden="true"] button') as HTMLElement;
    expect(copy).toHaveTextContent("");
    expect(copy.querySelector("[data-label]")).toHaveAttribute("data-label", "Discard");
  });
});
