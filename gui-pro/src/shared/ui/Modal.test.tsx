import { useRef } from "react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { Modal } from "./Modal";

describe("Modal", () => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let onClose: any;

  beforeEach(() => {
    onClose = vi.fn();
  });

  it("renders children when isOpen=true", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <p>Modal content</p>
      </Modal>
    );
    expect(screen.getByText("Modal content")).toBeInTheDocument();
  });

  it("renders children when open=true (legacy prop)", () => {
    render(
      <Modal open onClose={onClose}>
        <p>Legacy content</p>
      </Modal>
    );
    expect(screen.getByText("Legacy content")).toBeInTheDocument();
  });

  it("renders nothing when isOpen=false", () => {
    render(
      <Modal isOpen={false} onClose={onClose}>
        <p>Modal content</p>
      </Modal>
    );
    expect(screen.queryByText("Modal content")).not.toBeInTheDocument();
  });

  it("renders title when provided", () => {
    render(
      <Modal isOpen title="My Title" onClose={onClose}>
        <p>Content</p>
      </Modal>
    );
    expect(screen.getByText("My Title")).toBeInTheDocument();
  });

  it("calls onClose when overlay is clicked (full mousedown+mouseup gesture)", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <p>Inside</p>
      </Modal>
    );
    // Overlay is the parent of the panel
    const panel = screen.getByText("Inside").closest("div[class*='max-w']")!;
    const overlay = panel.parentElement!;
    // FIX-J: close fires only when both mousedown AND mouseup land on backdrop.
    fireEvent.mouseDown(overlay);
    fireEvent.mouseUp(overlay);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("does NOT call onClose when mousedown starts inside panel then releases on overlay (drag-select)", () => {
    // FIX-J regression test — the original bug: user starts text-drag inside
    // the modal, releases outside → modal was closing mid-edit and lost data.
    render(
      <Modal isOpen onClose={onClose}>
        <p>Inside</p>
      </Modal>
    );
    const inside = screen.getByText("Inside");
    const panel = inside.closest("div[class*='max-w']")!;
    const overlay = panel.parentElement!;
    fireEvent.mouseDown(inside);
    fireEvent.mouseUp(overlay);
    expect(onClose).not.toHaveBeenCalled();
  });

  it("does not call onClose when panel content is clicked", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <p>Inside</p>
      </Modal>
    );
    fireEvent.click(screen.getByText("Inside"));
    expect(onClose).not.toHaveBeenCalled();
  });

  it("does not call onClose on overlay click when closeOnBackdrop=false", () => {
    render(
      <Modal isOpen onClose={onClose} closeOnBackdrop={false}>
        <p>Inside</p>
      </Modal>
    );
    const panel = screen.getByText("Inside").closest("div[class*='max-w']")!;
    const overlay = panel.parentElement!;
    fireEvent.mouseDown(overlay);
    fireEvent.mouseUp(overlay);
    expect(onClose).not.toHaveBeenCalled();
  });

  it("calls onClose on Escape key", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <p>Inside</p>
      </Modal>
    );
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("does not call onClose on Escape when closeOnEscape=false", () => {
    render(
      <Modal isOpen onClose={onClose} closeOnEscape={false}>
        <p>Inside</p>
      </Modal>
    );
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
  });

  it("applies sm size class", () => {
    render(
      <Modal isOpen size="sm" onClose={onClose}>
        <p>Small</p>
      </Modal>
    );
    const panel = screen.getByText("Small").closest("div[class*='max-w']")!;
    expect(panel.className).toContain("max-w-sm");
  });

  it("applies md size class by default", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <p>Medium</p>
      </Modal>
    );
    const panel = screen.getByText("Medium").closest("div[class*='max-w']")!;
    expect(panel.className).toContain("max-w-md");
  });

  it("applies lg size class", () => {
    render(
      <Modal isOpen size="lg" onClose={onClose}>
        <p>Large</p>
      </Modal>
    );
    const panel = screen.getByText("Large").closest("div[class*='max-w']")!;
    expect(panel.className).toContain("max-w-lg");
  });

  it("overlay uses z-[var(--z-modal)] class (not hardcoded 9000)", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <p>Check z</p>
      </Modal>
    );
    const panel = screen.getByText("Check z").closest("div[class*='max-w']")!;
    const overlay = panel.parentElement!;
    expect(overlay.className).toContain("z-[var(--z-modal)]");
    expect(overlay.className).not.toContain("9000");
  });

  // ── Lifecycle contract: exit animation must render for 200ms ──
  // Guards the rule documented in known-issues.md #10 + Modal.tsx JSDoc:
  // Modal manages its own mount/unmount timing. When isOpen flips true→false,
  // the DOM must stay mounted for 200ms so the fade/scale/translate transition
  // can play. Caller MUST NOT `if (!isOpen) return null` before <Modal> — that
  // would unmount the tree instantly and kill the exit animation.
  it("keeps DOM mounted during 200ms exit transition (lifecycle contract)", async () => {
    vi.useFakeTimers();
    const { rerender } = render(
      <Modal isOpen onClose={onClose}>
        <p>Will fade out</p>
      </Modal>
    );
    expect(screen.getByText("Will fade out")).toBeInTheDocument();

    // Close the modal — DOM must stay mounted during exit animation.
    rerender(
      <Modal isOpen={false} onClose={onClose}>
        <p>Will fade out</p>
      </Modal>
    );

    // Immediately after close: panel still mounted (fade-out in progress)
    expect(screen.queryByText("Will fade out")).toBeInTheDocument();

    // Advance by 100ms — still within exit animation
    act(() => { vi.advanceTimersByTime(100); });
    expect(screen.queryByText("Will fade out")).toBeInTheDocument();

    // After 200ms — Modal unmounts
    act(() => { vi.advanceTimersByTime(100); });
    expect(screen.queryByText("Will fade out")).not.toBeInTheDocument();

    vi.useRealTimers();
  });

  // ── Focus management (A11Y-01 / A4) ──
  // The dialog must trap keyboard focus while open and return focus to the
  // trigger when closed. Asserted purely via document.activeElement / roles —
  // never via CSS classes. Recipe: 09-RESEARCH-designsystem.md §3.1.

  it("moves focus into the dialog content box on open (initial-focus)", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <button type="button">First action</button>
        <button type="button">Second action</button>
      </Modal>
    );
    const panel = screen.getByText("First action").closest("div[class*='max-w']")!;
    // Focus landed on the first focusable inside the dialog content box.
    expect(panel.contains(document.activeElement)).toBe(true);
    expect(document.activeElement).toBe(
      screen.getByRole("button", { name: "First action" })
    );
  });

  it("moves focus to initialFocusRef instead of the first focusable when one is given", () => {
    function WithInitialFocus() {
      const secondRef = useRef<HTMLButtonElement>(null);
      return (
        <Modal isOpen onClose={onClose} showCloseButton initialFocusRef={secondRef}>
          <button type="button">First action</button>
          <button type="button" ref={secondRef}>
            Second action
          </button>
        </Modal>
      );
    }
    render(<WithInitialFocus />);
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Second action" }));
  });

  it("wraps Tab from the last focusable to the first (focus-trap)", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <button type="button">First action</button>
        <button type="button">Last action</button>
      </Modal>
    );
    const first = screen.getByRole("button", { name: "First action" });
    const last = screen.getByRole("button", { name: "Last action" });
    const panel = first.closest("div[class*='max-w']")!;

    // Move focus to the last element, then Tab forward → wraps to first.
    last.focus();
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(panel, { key: "Tab" });
    expect(document.activeElement).toBe(first);
  });

  it("wraps Shift+Tab from the first focusable to the last (focus-trap)", () => {
    render(
      <Modal isOpen onClose={onClose}>
        <button type="button">First action</button>
        <button type="button">Last action</button>
      </Modal>
    );
    const first = screen.getByRole("button", { name: "First action" });
    const last = screen.getByRole("button", { name: "Last action" });
    const panel = first.closest("div[class*='max-w']")!;

    first.focus();
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(panel, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
  });

  it("restores focus to the trigger element when closed (focus-restore)", () => {
    // The trigger button lives outside the modal and is focused before open.
    const Harness = ({ open }: { open: boolean }) => (
      <>
        <button type="button">Trigger</button>
        <Modal isOpen={open} onClose={onClose}>
          <button type="button">Inside action</button>
        </Modal>
      </>
    );
    const trigger = (() => {
      const { rerender } = render(<Harness open={false} />);
      const t = screen.getByRole("button", { name: "Trigger" });
      t.focus();
      expect(document.activeElement).toBe(t);
      // Open the modal — focus moves inside.
      rerender(<Harness open />);
      expect(document.activeElement).not.toBe(t);
      // Close the modal — focus returns to the trigger.
      rerender(<Harness open={false} />);
      return t;
    })();
    expect(document.activeElement).toBe(trigger);
  });

  // ── Opt-in close button + header slot (A-1) ──

  it("does not render a close button by default (byte-stable opt-out)", () => {
    render(
      <Modal isOpen onClose={onClose} title="Plain">
        <p>Body</p>
      </Modal>
    );
    expect(
      screen.queryByRole("button", { name: /close|закрыть/i })
    ).not.toBeInTheDocument();
  });

  it("renders an opt-in close button that fires onClose", () => {
    render(
      <Modal
        isOpen
        onClose={onClose}
        showCloseButton
        role="dialog"
        ariaLabelledby="dlg-title"
      >
        <h2 id="dlg-title">Accessible dialog</h2>
        <p>Body</p>
      </Modal>
    );
    const closeBtn = screen.getByRole("button", { name: /close|закрыть/i });
    fireEvent.click(closeBtn);
    expect(onClose).toHaveBeenCalledTimes(1);
    // Dialog has an accessible name via aria-labelledby.
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveAccessibleName("Accessible dialog");
  });

  it("disables the close button (and blocks onClose) when closeButtonDisabled", () => {
    // 09-23: surfaces that block close during an in-flight op (UserConfigModal
    // download, UserModal submit) pass closeButtonDisabled so the canonical
    // button is a faithful drop-in for their hand-rolled disabled <X>.
    render(
      <Modal isOpen onClose={onClose} showCloseButton closeButtonDisabled>
        <p>Body</p>
      </Modal>
    );
    const closeBtn = screen.getByRole("button", { name: /close|закрыть/i });
    expect(closeBtn).toBeDisabled();
    fireEvent.click(closeBtn);
    expect(onClose).not.toHaveBeenCalled();
  });

  it("exposes the close button under an opt-in test id", () => {
    // 09-23: lets a migrated modal keep a stable data-testid its suite queries
    // (e.g. UserModal's user-modal-close) instead of querying by SVG/class.
    render(
      <Modal
        isOpen
        onClose={onClose}
        showCloseButton
        closeButtonTestId="my-close"
      >
        <p>Body</p>
      </Modal>
    );
    expect(screen.getByTestId("my-close")).toBeInTheDocument();
  });

  it("renders the optional header slot above children", () => {
    render(
      <Modal isOpen onClose={onClose} header={<span>Header slot</span>}>
        <p>Child body</p>
      </Modal>
    );
    expect(screen.getByText("Header slot")).toBeInTheDocument();
    // Header precedes the child content in DOM order.
    const header = screen.getByText("Header slot");
    const child = screen.getByText("Child body");
    expect(
      header.compareDocumentPosition(child) & Node.DOCUMENT_POSITION_FOLLOWING
    ).toBeTruthy();
  });

  // ── Phase 37 UI-01 / D-18: opt-in pinned layout through the footer prop ──

  // Captured from the component BEFORE the footer prop existed (animation settled, size md, title
  // given). A modal that does not pass `footer` must keep rendering exactly this.
  const OLD_PANEL_CLASS =
    "w-full max-w-md mx-4 bg-[var(--color-bg-surface)] border border-[var(--color-border)] rounded-[var(--radius-lg)] shadow-[var(--shadow-lg)] p-[var(--space-6)] max-h-[calc(100vh-var(--space-8))] overflow-y-auto scroll-visible transition-all duration-200 ease-out opacity-100 scale-100 translate-y-0";
  const OLD_TITLE_HTML =
    '<h2 class="text-lg font-semibold mb-[var(--space-4)]" style="color: var(--color-text-primary);">T</h2><p>x</p>';

  const panelOf = (el: HTMLElement) => el.closest("div[class*='max-w']") as HTMLElement;

  describe("pinned layout (footer prop)", () => {
    let resizeCallbacks: ResizeObserverCallback[] = [];

    beforeEach(() => {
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

    afterEach(() => {
      vi.unstubAllGlobals();
    });

    it("keeps the exact old panel class string and DOM without a footer (showCloseButton false)", () => {
      render(
        <Modal isOpen onClose={onClose} title="T">
          <p>x</p>
        </Modal>,
      );
      const panel = panelOf(screen.getByText("x"));
      expect(panel.className).toBe(OLD_PANEL_CLASS);
      expect(panel.innerHTML).toBe(OLD_TITLE_HTML);
    });

    it("keeps the exact old panel class string with showCloseButton and no footer", () => {
      render(
        <Modal isOpen onClose={onClose} title="T" showCloseButton>
          <p>x</p>
        </Modal>,
      );
      const panel = panelOf(screen.getByText("x"));
      expect(panel.className).toBe(`${OLD_PANEL_CLASS} relative`);
      expect(panel.querySelector("[data-testid='modal-footer']")).toBeNull();
      expect(panel.querySelector("[data-testid='modal-body']")).toBeNull();
    });

    it("pins header and footer and scrolls only the body when a footer is given", () => {
      render(
        <Modal isOpen onClose={onClose} title="T" footer={<button type="button">Save</button>}>
          <p>x</p>
        </Modal>,
      );
      const panel = panelOf(screen.getByText("x"));
      expect(panel.className).toContain("flex");
      expect(panel.className).toContain("flex-col");
      expect(panel.className).toContain("overflow-hidden");
      expect(panel.className).toContain("p-0");
      expect(panel.className).toContain("relative");
      expect(panel.className).not.toContain("overflow-y-auto");
      expect(panel.className).not.toContain("p-[var(--space-6)]");
      // the existing max-height cap still bounds the panel
      expect(panel.className).toContain("max-h-[calc(100vh-var(--space-8))]");

      const body = screen.getByTestId("modal-body");
      expect(body.className).toContain("overflow-y-auto");
      expect(body.className).toContain("min-h-16");
      expect(body.className).toContain("[scrollbar-gutter:stable]");
      expect(body).toContainElement(screen.getByText("x"));

      const footer = screen.getByTestId("modal-footer");
      expect(footer).toContainElement(screen.getByRole("button", { name: "Save" }));
      expect(footer.className).toContain("shrink-0");
      expect(footer.className).toContain("justify-end");
      // footer is a sibling after the body, not inside it and not sticky
      expect(body.nextElementSibling).toBe(footer);
      expect(footer.className).not.toContain("sticky");
    });

    it("keeps the pinned layout but renders no footer region for footer={null}", () => {
      render(
        <Modal isOpen onClose={onClose} title="T" footer={null}>
          <p>x</p>
        </Modal>,
      );
      expect(panelOf(screen.getByText("x")).className).toContain("overflow-hidden");
      expect(screen.getByTestId("modal-body")).toBeInTheDocument();
      expect(screen.queryByTestId("modal-footer")).toBeNull();
    });

    it("puts the title in the header with right padding for the close button when pinned", () => {
      render(
        <Modal isOpen onClose={onClose} title="Long title" showCloseButton footer={<span>f</span>}>
          <p>x</p>
        </Modal>,
      );
      const header = screen.getByTestId("modal-header");
      const title = screen.getByRole("heading", { name: "Long title" });
      expect(header).toContainElement(title);
      expect(title.className).toContain("pr-[var(--space-7)]");
      expect(title.className).not.toContain("mb-[var(--space-4)]");
      expect(header.className).toContain("shrink-0");
    });

    it("keeps mb-[var(--space-4)] on the title when not pinned", () => {
      render(
        <Modal isOpen onClose={onClose} title="Plain title">
          <p>x</p>
        </Modal>,
      );
      const title = screen.getByRole("heading", { name: "Plain title" });
      expect(title.className).toContain("mb-[var(--space-4)]");
      expect(title.className).not.toContain("pr-[var(--space-7)]");
    });

    it("shows the header hairline only after the body has scrolled", () => {
      render(
        <Modal isOpen onClose={onClose} title="T" footer={<span>f</span>}>
          <p>x</p>
        </Modal>,
      );
      const header = screen.getByTestId("modal-header");
      const body = screen.getByTestId("modal-body");
      expect(header.className).toContain("border-transparent");
      fireEvent.scroll(body, { target: { scrollTop: 10 } });
      expect(header.className).toContain("border-[var(--color-border)]");
      expect(header.className).not.toContain("border-transparent");
      fireEvent.scroll(body, { target: { scrollTop: 0 } });
      expect(header.className).toContain("border-transparent");
    });

    it("tab order is close, body fields, footer buttons and wraps through the footer", () => {
      render(
        <Modal
          isOpen
          onClose={onClose}
          title="T"
          showCloseButton
          footer={
            <>
              <button type="button">Cancel</button>
              <button type="button">Save</button>
            </>
          }
        >
          <input aria-label="one" />
          <input aria-label="two" />
        </Modal>,
      );
      const close = screen.getByRole("button", { name: /close|закрыть/i });
      const one = screen.getByLabelText("one");
      const two = screen.getByLabelText("two");
      const cancel = screen.getByRole("button", { name: "Cancel" });
      const save = screen.getByRole("button", { name: "Save" });
      const order = [close, one, two, cancel, save];
      for (let i = 0; i < order.length - 1; i++) {
        expect(order[i].compareDocumentPosition(order[i + 1]) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
      }
      const panel = panelOf(save);
      save.focus();
      fireEvent.keyDown(panel, { key: "Tab" });
      expect(document.activeElement).toBe(close);
      fireEvent.keyDown(panel, { key: "Tab", shiftKey: true });
      expect(document.activeElement).toBe(save);
    });

    it("makes an overflowing body a focusable named region, and only while it overflows", () => {
      render(
        <Modal isOpen onClose={onClose} title="T" role="dialog" ariaLabelledby="t-id" footer={<span>f</span>}>
          <p>x</p>
        </Modal>,
      );
      const body = screen.getByTestId("modal-body");
      expect(body).not.toHaveAttribute("tabindex");
      expect(body).not.toHaveAttribute("role");

      Object.defineProperty(body, "scrollHeight", { configurable: true, value: 400 });
      Object.defineProperty(body, "clientHeight", { configurable: true, value: 200 });
      act(() => {
        resizeCallbacks.forEach((cb) => cb([], {} as ResizeObserver));
      });
      expect(body).toHaveAttribute("tabindex", "0");
      expect(body).toHaveAttribute("role", "region");
      expect(body).toHaveAttribute("aria-labelledby", "t-id");

      Object.defineProperty(body, "scrollHeight", { configurable: true, value: 100 });
      act(() => {
        resizeCallbacks.forEach((cb) => cb([], {} as ResizeObserver));
      });
      expect(body).not.toHaveAttribute("tabindex");
    });

    it("names an overflowing body from the title when ariaLabelledby is absent (IN-02)", () => {
      const scrollHeight = vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockReturnValue(400);
      const clientHeight = vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(200);
      render(
        <Modal isOpen onClose={onClose} title="Process list" footer={<span>f</span>}>
          <p>x</p>
        </Modal>,
      );
      const body = screen.getByTestId("modal-body");
      expect(body).toHaveAttribute("tabindex", "0");
      expect(screen.getByRole("region", { name: "Process list" })).toBe(body);
      scrollHeight.mockRestore();
      clientHeight.mockRestore();
    });

    it("keeps the first control, not the scroll region, as initial focus when the body overflows", () => {
      // jsdom has no layout: every region reports an overflowing body from the first measurement.
      const scrollHeight = vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockReturnValue(400);
      const clientHeight = vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(200);
      render(
        <Modal isOpen onClose={onClose} title="T" role="dialog" ariaLabelledby="t-id" footer={<span>f</span>}>
          <input aria-label="first" />
        </Modal>,
      );
      expect(screen.getByTestId("modal-body")).toHaveAttribute("tabindex", "0");
      expect(document.activeElement).toBe(screen.getByLabelText("first"));
      scrollHeight.mockRestore();
      clientHeight.mockRestore();
    });

    it("ignores hidden measuring copies when choosing the focus-trap ends", () => {
      render(
        <Modal isOpen onClose={onClose} title="T" showCloseButton footer={<span>f</span>}>
          <button type="button">Real</button>
          <div aria-hidden="true">
            <button type="button" tabIndex={-1}>
              ghost
            </button>
          </div>
        </Modal>,
      );
      const real = screen.getByRole("button", { name: "Real" });
      const close = screen.getByRole("button", { name: /close|закрыть/i });
      real.focus();
      fireEvent.keyDown(panelOf(real), { key: "Tab" });
      expect(document.activeElement).toBe(close);
    });
  });

  // ── Scope of D-16 / D-17 groundwork: Escape reaches only the modal opened last ──

  describe("Escape with stacked modals", () => {
    it("reaches only the modal opened last, then the one below once it closed", () => {
      const closeA = vi.fn();
      const closeB = vi.fn();
      const Harness = ({ bOpen }: { bOpen: boolean }) => (
        <>
          <Modal isOpen onClose={closeA}>
            <p>A</p>
          </Modal>
          <Modal isOpen={bOpen} onClose={closeB}>
            <p>B</p>
          </Modal>
        </>
      );
      const { rerender } = render(<Harness bOpen={false} />);
      // a single open modal behaves as before
      fireEvent.keyDown(document, { key: "Escape" });
      expect(closeA).toHaveBeenCalledTimes(1);

      closeA.mockClear();
      rerender(<Harness bOpen />);
      fireEvent.keyDown(document, { key: "Escape" });
      expect(closeB).toHaveBeenCalledTimes(1);
      expect(closeA).not.toHaveBeenCalled();

      rerender(<Harness bOpen={false} />);
      fireEvent.keyDown(document, { key: "Escape" });
      expect(closeA).toHaveBeenCalledTimes(1);
      expect(closeB).toHaveBeenCalledTimes(1);
    });
  });
});

// G-39-39b: the open-window marker the file-drop hook reads.
describe("Modal open-window marker", () => {
  it("marks the portal root while open and drops the marker once closed", () => {
    const { rerender } = render(
      <Modal isOpen onClose={vi.fn()}>
        <p>content</p>
      </Modal>
    );
    expect(document.querySelectorAll("[data-modal-open]")).toHaveLength(1);

    rerender(
      <Modal isOpen={false} onClose={vi.fn()}>
        <p>content</p>
      </Modal>
    );
    expect(document.querySelectorAll("[data-modal-open]")).toHaveLength(0);
  });

  it("carries no drop opt-in by default", () => {
    render(
      <Modal isOpen onClose={vi.fn()}>
        <p>content</p>
      </Modal>
    );
    expect(document.querySelector("[data-modal-open]")).not.toHaveAttribute("data-accepts-file-drop");
  });

  it("adds the drop opt-in marker when acceptsFileDrop is set, and only while open", () => {
    const { rerender } = render(
      <Modal isOpen acceptsFileDrop onClose={vi.fn()}>
        <p>content</p>
      </Modal>
    );
    expect(document.querySelector("[data-modal-open]")).toHaveAttribute("data-accepts-file-drop");

    rerender(
      <Modal isOpen={false} acceptsFileDrop onClose={vi.fn()}>
        <p>content</p>
      </Modal>
    );
    expect(document.querySelector("[data-accepts-file-drop]")).toBeNull();
  });
});
