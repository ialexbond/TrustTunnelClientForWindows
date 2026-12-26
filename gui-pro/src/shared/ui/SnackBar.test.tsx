import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { StrictMode } from "react";
import { render, screen, act, fireEvent } from "@testing-library/react";
import { SnackBar } from "./SnackBar";
import i18n from "../i18n";

const closeName = () => i18n.t("buttons.close");

describe("SnackBar", () => {
  let onShown: () => void;

  beforeEach(() => {
    vi.useFakeTimers();
    onShown = vi.fn();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it.each(["enter", "replace", "dismiss"] as const)(
    "ignores pending %s animation after the window closes",
    phase => {
      const { unmount } = render(
        <SnackBar
          messages={phase === "replace" ? ["First", "Second"] : [
            { text: "Pending", type: "error" },
          ]}
          onShown={onShown}
        />,
      );
      if (phase === "dismiss") {
        act(() => { vi.advanceTimersByTime(50); });
        fireEvent.click(screen.getByRole("button", { name: closeName() }));
      }
      unmount();

      // Model a disposed webview: React's update scheduler can no longer read window.
      const windowDescriptor = Object.getOwnPropertyDescriptor(globalThis, "window")!;
      Object.defineProperty(globalThis, "window", { configurable: true, value: undefined });
      try {
        expect(() => vi.runAllTimers()).not.toThrow();
      } finally {
        Object.defineProperty(globalThis, "window", windowDescriptor);
      }
      expect(onShown).toHaveBeenCalledTimes(phase === "replace" ? 2 : 1);
    },
  );

  it("keeps notifications working after StrictMode replays mount effects", () => {
    render(
      <StrictMode>
        <SnackBar messages={["Saved!"]} onShown={onShown} />
      </StrictMode>,
    );
    act(() => { vi.advanceTimersByTime(50); });
    expect(screen.getByRole("status")).toHaveTextContent("Saved!");
    expect(screen.getByRole("status")).toHaveStyle({ opacity: 1 });
  });

  it("renders nothing when messages array is empty", () => {
    const { container } = render(<SnackBar messages={[]} onShown={onShown} />);
    // SnackBar returns null when items is empty
    expect(container.innerHTML).toBe("");
  });

  it("shows a message from messages array", () => {
    render(<SnackBar messages={["Saved!"]} onShown={onShown} />);

    // After enter phase (30ms), item becomes visible
    act(() => {
      vi.advanceTimersByTime(50);
    });

    expect(screen.getByText("Saved!")).toBeInTheDocument();
  });

  // UAT-F08 (replace-not-stack): two DIFFERENT success texts arriving in
  // sequence must NOT stack — the newer one replaces the older. At most one
  // success snackbar is visible at a time.
  it("replaces (does not stack) a second different success message", () => {
    render(
      <SnackBar messages={["First", "Second"]} onShown={onShown} />,
    );

    act(() => {
      vi.advanceTimersByTime(50);
    });

    // The newer success is visible…
    expect(screen.getByText("Second")).toBeInTheDocument();
    // …and the older one has been pushed to exit (no longer in the DOM after
    // its 400ms exit window).
    act(() => {
      vi.advanceTimersByTime(450);
    });
    expect(screen.queryByText("First")).not.toBeInTheDocument();
    // Exactly one live region (the surviving "Second").
    expect(screen.getByText("Second")).toBeInTheDocument();
  });

  // UAT-F08 (dedup): the SAME success text fired twice while still showing
  // must NOT add a second item — the timer resets but only one item exists.
  it("dedupes an identical success text fired twice while showing", () => {
    const { rerender } = render(
      <SnackBar messages={["Saved!"]} onShown={onShown} />,
    );

    act(() => {
      vi.advanceTimersByTime(50);
    });
    expect(screen.getAllByText("Saved!")).toHaveLength(1);

    // Fire the same text again while the first is still visible.
    rerender(<SnackBar messages={["Saved!", "Saved!"]} onShown={onShown} />);
    act(() => {
      vi.advanceTimersByTime(50);
    });

    // Still a single item — the duplicate only reset the dismiss timer.
    expect(screen.getAllByText("Saved!")).toHaveLength(1);
  });

  // UAT-F08 (preserve): an arriving success still dismisses existing errors.
  it("an arriving success dismisses an existing error snackbar", () => {
    const { rerender } = render(
      <SnackBar
        messages={[{ text: "Boom", type: "error" }]}
        onShown={onShown}
      />,
    );
    act(() => { vi.advanceTimersByTime(50); });
    expect(screen.getByText("Boom")).toBeInTheDocument();

    rerender(
      <SnackBar
        messages={[{ text: "Boom", type: "error" }, { text: "OK now", type: "success" }]}
        onShown={onShown}
      />,
    );
    act(() => { vi.advanceTimersByTime(500); });

    expect(screen.queryByText("Boom")).not.toBeInTheDocument();
    expect(screen.getByText("OK now")).toBeInTheDocument();
  });

  it("calls onShown after messages are consumed", () => {
    render(<SnackBar messages={["Hello"]} onShown={onShown} />);

    // onShown is called via a 100ms timeout for each message
    act(() => {
      vi.advanceTimersByTime(150);
    });

    expect(onShown).toHaveBeenCalled();
  });

  it("auto-dismisses items after duration", () => {
    render(
      <SnackBar messages={["Bye"]} onShown={onShown} duration={1000} />,
    );

    // Make visible
    act(() => {
      vi.advanceTimersByTime(50);
    });
    expect(screen.getByText("Bye")).toBeInTheDocument();

    // Advance past duration (1000ms) + exit animation (400ms)
    act(() => {
      vi.advanceTimersByTime(1500);
    });

    // After exit phase clears items, snackbar returns null
    expect(screen.queryByText("Bye")).not.toBeInTheDocument();
  });

  it("calls onShown for each message in batch", () => {
    render(
      <SnackBar messages={["A", "B", "C"]} onShown={onShown} />,
    );

    act(() => {
      vi.advanceTimersByTime(150);
    });

    // onShown called once per message in the batch
    expect(onShown).toHaveBeenCalledTimes(3);
  });

  it("error snackbar uses color-status-error token (not broken orange fallback)", () => {
    render(
      <SnackBar
        messages={[{ text: "Something failed", type: "error" }]}
        onShown={onShown}
      />,
    );

    act(() => { vi.advanceTimersByTime(50); });

    // The error icon should be styled with --color-status-error, not #f97316
    const icon = document.querySelector("svg.lucide-triangle-alert");
    // The icon's parent or itself should NOT have orange (#f97316) color
    const allElements = document.querySelectorAll("[style]");
    const hasOrangeFallback = Array.from(allElements).some((el) =>
      (el as HTMLElement).style.color.includes("#f97316") ||
      (el as HTMLElement).style.color.includes("f97316"),
    );
    expect(hasOrangeFallback).toBe(false);
    // The icon element exists (error message is rendered)
    expect(icon).toBeTruthy();
  });

  // D-03.3: the toast must be an announced live region so screen readers read
  // it out. Success toasts are polite (role="status"), error toasts are
  // assertive (role="alert"). These FAIL on pre-fix code (no role at all) and
  // PASS after the live-region role is added to the toast item.
  it("success toast is an announced polite live region (role=status)", () => {
    render(<SnackBar messages={["Saved!"]} onShown={onShown} />);
    act(() => { vi.advanceTimersByTime(50); });
    expect(screen.getByRole("status")).toHaveTextContent("Saved!");
  });

  // 38-04 review #24: the forget-key toast ends with an instruction to compare the new
  // fingerprint. Cut to one line in a narrow window, that instruction never reached the user.
  it("a long success wraps in full instead of being cut to one line", () => {
    const text = i18n.t("server.forgetHostKey.done");
    render(<SnackBar messages={[text]} onShown={onShown} />);
    act(() => { vi.advanceTimersByTime(50); });
    const toast = screen.getByRole("status");
    const label = screen.getByText(text);
    expect(label).toBeVisible();
    expect(label).not.toHaveClass("truncate");
    expect(label).not.toHaveStyle({ whiteSpace: "nowrap" });
    expect(label).toHaveClass("break-words");
    // One line while it fits, wrapped at the cap; not squeezed to the stack's shrink-to-fit width.
    expect(toast.style.width).toBe("max-content");
    expect(toast.style.maxWidth).toBe("90vw");
  });

  it("error toast is an announced assertive live region (role=alert)", () => {
    render(
      <SnackBar
        messages={[{ text: "Something failed", type: "error" }]}
        onShown={onShown}
      />,
    );
    act(() => { vi.advanceTimersByTime(50); });
    expect(screen.getByRole("alert")).toHaveTextContent("Something failed");
  });

  it("uses z-snackbar token for stacking", () => {
    const { container } = render(
      <SnackBar messages={["Test"]} onShown={onShown} />,
    );

    act(() => { vi.advanceTimersByTime(50); });

    const wrapper = container.firstChild as HTMLElement;
    expect(wrapper.style.zIndex).toBe("var(--z-snackbar)");
  });

  // Phase 37 (UI-09): the stack rises by the unsaved bar's published height, so it never covers the bar.
  it("sits above the tab strip and lifts by --unsaved-bar-height with a token transition", () => {
    const { container } = render(
      <SnackBar messages={["Test"]} onShown={onShown} />,
    );

    act(() => { vi.advanceTimersByTime(50); });

    const wrapper = container.firstChild as HTMLElement;
    expect(wrapper.style.bottom).toBe("calc(80px + var(--unsaved-bar-height, 0px))");
    expect(wrapper.style.transition).toContain("bottom");
    expect(wrapper.style.transition).toContain("var(--transition-normal)");
    expect(wrapper.style.transition).toContain("var(--ease-out)");
  });

  // E-09: an error that carries details is the only place the user can copy them from, so it
  // stays until closed.
  describe("persistent errors with details (E-09)", () => {
    let writeText: ReturnType<typeof vi.fn>;

    const err = (text: string, detail?: string) => ({ text, type: "error" as const, detail });
    const settle = () => act(() => { vi.advanceTimersByTime(50); });

    beforeEach(() => {
      writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        value: { writeText },
        configurable: true,
      });
    });

    describe("a sentence the clamp cut", () => {
      const own = (name: "scrollHeight" | "clientHeight") =>
        Object.getOwnPropertyDescriptor(HTMLElement.prototype, name);
      let scroll: PropertyDescriptor | undefined;
      let client: PropertyDescriptor | undefined;
      beforeEach(() => {
        scroll = own("scrollHeight");
        client = own("clientHeight");
        Object.defineProperty(HTMLElement.prototype, "scrollHeight", { configurable: true, get: () => 120 });
        Object.defineProperty(HTMLElement.prototype, "clientHeight", { configurable: true, get: () => 40 });
      });
      afterEach(() => {
        if (scroll) Object.defineProperty(HTMLElement.prototype, "scrollHeight", scroll);
        if (client) Object.defineProperty(HTMLElement.prototype, "clientHeight", client);
      });

      // IN-25 (whole-phase review): the copy icon of a truncated error says whether the copy
      // worked, like «Скопировать подробности» does.
      it("the copy icon of a truncated error says when the copy failed", async () => {
        writeText.mockRejectedValueOnce(new Error("denied"));
        render(<SnackBar messages={[err("A long failure sentence")]} onShown={onShown} />);
        settle();
        fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_text") }));
        await act(async () => { await Promise.resolve(); });
        expect(screen.getByText(i18n.t("errors.copy_failed"))).toBeVisible();
      });

      // Owner, 2026-11-20 (build z3nkip): the SSH key message showed two equal copy icons.
      it("has one copy action when the item carries details, and it copies both", () => {
        render(<SnackBar messages={[err("A long failure sentence", "raw detail")]} onShown={onShown} />);
        settle();
        expect(screen.queryByRole("button", { name: i18n.t("errors.copy_text") })).toBeNull();
        fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
        expect(writeText).toHaveBeenCalledWith("A long failure sentence\nraw detail");
      });
    });

    // WR-20 (whole-phase review): the duplicate decision used to be read back from a setState
    // updater that React may run later, so a batch of the same error without and then with a
    // detail lost the detail's "stays until closed" rule and vanished after 5 s.
    it("stays when the same error arrives without and then with a detail in one batch", () => {
      render(<SnackBar messages={[err("Failed"), err("Failed", "d")]} onShown={onShown} />);
      settle();
      act(() => { vi.advanceTimersByTime(8000); });
      expect(screen.getByRole("alert")).toBeVisible();
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
    });

    it("stays after 60 s and disappears only through the close button", () => {
      render(<SnackBar messages={[err("Failed", "raw detail")]} onShown={onShown} />);
      settle();
      act(() => { vi.advanceTimersByTime(60000); });
      expect(screen.getByRole("alert")).toBeVisible();

      fireEvent.click(screen.getByRole("button", { name: closeName() }));
      act(() => { vi.advanceTimersByTime(500); });
      expect(screen.queryByRole("alert")).toBeNull();
    });

    it("labels the close control with the localized «Закрыть», never English", async () => {
      await i18n.changeLanguage("ru");
      try {
        render(<SnackBar messages={[err("Failed", "raw detail")]} onShown={onShown} />);
        settle();
        const close = screen.getByRole("button", { name: "Закрыть" });
        expect(close).toBeVisible();
        expect(close).toHaveAttribute("title", "Закрыть");
        expect(screen.queryByRole("button", { name: "Close notification" })).toBeNull();
      } finally {
        await i18n.changeLanguage("en");
      }
    });

    it("is not replaced by a later success snackbar", () => {
      const { rerender } = render(
        <SnackBar messages={[err("Failed", "raw detail")]} onShown={onShown} />,
      );
      settle();
      rerender(<SnackBar messages={[err("Failed", "raw detail"), "Saved!"]} onShown={onShown} />);
      settle();
      act(() => { vi.advanceTimersByTime(1000); });
      expect(screen.getByRole("alert")).toBeVisible();
      // The error's copy button carries its own (empty) live region, so pick the toast by text.
      expect(screen.getByText("Saved!").closest('[role="status"]')).toBeVisible();
    });

    it("still lets a success replace a plain error without details", () => {
      const { rerender } = render(
        <SnackBar messages={[err("Plain failure")]} onShown={onShown} />,
      );
      settle();
      rerender(<SnackBar messages={[err("Plain failure"), "Saved!"]} onShown={onShown} />);
      settle();
      act(() => { vi.advanceTimersByTime(1000); });
      expect(screen.queryByRole("alert")).toBeNull();
    });

    it("auto-dismisses an error without details after 5 s as before", () => {
      render(<SnackBar messages={[err("Plain failure")]} onShown={onShown} />);
      settle();
      expect(screen.getByRole("alert")).toBeVisible();
      act(() => { vi.advanceTimersByTime(5500); });
      expect(screen.queryByRole("alert")).toBeNull();
    });

    it("merges the same error text into one item that copies the newest detail", () => {
      const { rerender } = render(
        <SnackBar messages={[err("Failed", "first")]} onShown={onShown} />,
      );
      settle();
      rerender(<SnackBar messages={[err("Failed", "first"), err("Failed", "second")]} onShown={onShown} />);
      settle();

      expect(screen.getAllByRole("alert")).toHaveLength(1);
      fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
      expect(writeText).toHaveBeenCalledWith("Failed\nsecond");
    });

    it("says the details could not be copied when the clipboard rejects, and keeps the error", async () => {
      writeText.mockRejectedValue(new Error("denied"));
      render(<SnackBar messages={[err("Failed", "raw detail")]} onShown={onShown} />);
      settle();

      const copy = screen.getByRole("button", { name: i18n.t("errors.copy_details") });
      fireEvent.click(copy);
      await act(async () => { await Promise.resolve(); });

      expect(screen.getByText(i18n.t("errors.copy_details_failed"))).toBeInTheDocument();
      expect(copy).toHaveAttribute("title", i18n.t("errors.copy_details_failed"));
      expect(screen.getByRole("alert")).toBeVisible();
    });

    it("confirms a successful copy", async () => {
      render(<SnackBar messages={[err("Failed", "raw detail")]} onShown={onShown} />);
      settle();

      const copy = screen.getByRole("button", { name: i18n.t("errors.copy_details") });
      fireEvent.click(copy);
      await act(async () => { await Promise.resolve(); });

      expect(screen.getByText(i18n.t("errors.details_copied"))).toBeInTheDocument();
      expect(copy).toHaveAttribute("title", i18n.t("errors.details_copied"));
    });

    // Owner UAT 2026-10-25 (build sibzw8): the text button «Скопировать подробности» overflowed
    // the snackbar and lay over the close button, so a click on × copied instead of closing.
    // The snackbar copies through an icon; its result shows in the icon and its title.
    it("copies the details through an icon, so the close button stays free", () => {
      render(<SnackBar messages={[err("Failed", "raw detail")]} onShown={onShown} />);
      settle();

      const copy = screen.getByRole("button", { name: i18n.t("errors.copy_details") });
      expect(copy.textContent).toBe("");
      expect(copy).toHaveAttribute("title", i18n.t("errors.copy_details"));

      fireEvent.click(screen.getByRole("button", { name: closeName() }));
      act(() => { vi.advanceTimersByTime(500); });
      expect(screen.queryByRole("alert")).toBeNull();
    });

    it("offers the copy button only when a detail exists", () => {
      render(<SnackBar messages={[err("Plain failure")]} onShown={onShown} />);
      settle();
      expect(screen.queryByRole("button", { name: i18n.t("errors.copy_details") })).toBeNull();
    });

    it("keeps several different errors in the order they were pushed", () => {
      render(
        <SnackBar
          messages={[err("Error A", "a"), err("Error B", "b"), err("Error C", "c")]}
          onShown={onShown}
        />,
      );
      settle();
      const texts = screen.getAllByRole("alert").map(el => el.textContent ?? "");
      expect(texts[0]).toContain("Error A");
      expect(texts[1]).toContain("Error B");
      expect(texts[2]).toContain("Error C");
    });
  });
  // D-05: a calm amber notice (polite, warning tokens) that stays with copyable details.
  describe("warning type (D-05)", () => {
    const warn = (text: string, detail?: string) => ({ text, type: "warning" as const, detail });
    const settle = () => act(() => { vi.advanceTimersByTime(50); });
    // The item itself is the live region that holds the text; the copy button has its own.
    const item = (text: string) => screen.getByText(text).closest("[aria-live]") as HTMLElement;

    it("renders a polite status item with copy and close buttons", () => {
      render(<SnackBar messages={[warn("Heads up", "CODE|x")]} onShown={onShown} />);
      settle();
      const el = item("Heads up");
      expect(el).toHaveAttribute("role", "status");
      expect(el).toHaveAttribute("aria-live", "polite");
      expect(el).toBeVisible();
      expect(screen.queryByRole("alert")).toBeNull();
      expect(screen.getByRole("button", { name: i18n.t("errors.copy_details") })).toBeVisible();
      expect(screen.getByRole("button", { name: closeName() })).toBeVisible();
    });

    it("stays after 10 s when it has a detail and goes when closed", () => {
      render(<SnackBar messages={[warn("Heads up", "CODE|x")]} onShown={onShown} />);
      settle();
      act(() => { vi.advanceTimersByTime(10000); });
      expect(screen.getByText("Heads up")).toBeVisible();
      fireEvent.click(screen.getByRole("button", { name: closeName() }));
      act(() => { vi.advanceTimersByTime(500); });
      expect(screen.queryByText("Heads up")).toBeNull();
    });

    it("goes after 5 s without a detail", () => {
      render(<SnackBar messages={[warn("Heads up")]} onShown={onShown} />);
      settle();
      expect(screen.getByText("Heads up")).toBeVisible();
      act(() => { vi.advanceTimersByTime(5500); });
      expect(screen.queryByText("Heads up")).toBeNull();
    });

    it("is not replaced by a later success while it has a detail", () => {
      const { rerender } = render(
        <SnackBar messages={[warn("Heads up", "CODE|x")]} onShown={onShown} />,
      );
      settle();
      rerender(<SnackBar messages={[warn("Heads up", "CODE|x"), "Saved!"]} onShown={onShown} />);
      settle();
      act(() => { vi.advanceTimersByTime(1000); });
      expect(item("Heads up")).toBeVisible();
      expect(screen.getByText("Saved!")).toBeVisible();
    });

    it("shows two identical warnings as one item", () => {
      render(
        <SnackBar messages={[warn("Heads up", "CODE|x"), warn("Heads up", "CODE|x")]} onShown={onShown} />,
      );
      settle();
      expect(screen.getAllByText("Heads up")).toHaveLength(1);
    });

    it.each(["dark", "light"] as const)("uses the warning token and no hex colour in the %s theme", theme => {
      document.documentElement.setAttribute("data-theme", theme);
      try {
        render(<SnackBar messages={[warn("Heads up", "CODE|x")]} onShown={onShown} />);
        settle();
        const el = item("Heads up");
        const styled = [el, ...Array.from(el.querySelectorAll<HTMLElement>("[style]"))];
        const css = styled.map(n => n.getAttribute("style") ?? "").join(";");
        expect(css).toContain("var(--color-status-warning)");
        expect(css).not.toMatch(/#[0-9a-fA-F]{3,8}\b/);
        expect(el.className).not.toMatch(/#[0-9a-fA-F]{3,8}\b/);
      } finally {
        document.documentElement.removeAttribute("data-theme");
      }
    });
  });
});
