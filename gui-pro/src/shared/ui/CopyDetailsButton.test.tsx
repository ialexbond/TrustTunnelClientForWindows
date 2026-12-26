import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import i18n from "../i18n";
import { CopyDetailsButton } from "./CopyDetailsButton";

describe("CopyDetailsButton", () => {
  const original = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  const copyName = () => i18n.t("errors.copy_details");

  const stubClipboard = (writeText: () => Promise<void>) => {
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
  };

  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    if (original) Object.defineProperty(navigator, "clipboard", original);
    else delete (navigator as unknown as { clipboard?: unknown }).clipboard;
  });

  it("has an empty polite live region before any click", () => {
    stubClipboard(() => Promise.resolve());
    render(<CopyDetailsButton detail="raw" />);
    const live = screen.getByRole("status");
    expect(live).toHaveAttribute("aria-live", "polite");
    expect(live).toBeEmptyDOMElement();
  });

  it("announces a successful copy in the live region", async () => {
    stubClipboard(() => Promise.resolve());
    render(<CopyDetailsButton detail="raw" />);
    const live = screen.getByRole("status");
    fireEvent.click(screen.getByRole("button", { name: copyName() }));
    await act(async () => { await Promise.resolve(); });
    expect(live).toHaveTextContent(i18n.t("errors.details_copied"));
  });

  it("announces a rejected clipboard write as a failure", async () => {
    stubClipboard(() => Promise.reject(new Error("denied")));
    render(<CopyDetailsButton detail="raw" />);
    const live = screen.getByRole("status");
    fireEvent.click(screen.getByRole("button", { name: copyName() }));
    await act(async () => { await Promise.resolve(); });
    expect(live).toHaveTextContent(i18n.t("errors.copy_details_failed"));
    expect(live).not.toHaveTextContent(i18n.t("errors.details_copied"));
  });

  it("announces a failure when reading the clipboard throws", async () => {
    Object.defineProperty(navigator, "clipboard", {
      get() { throw new Error("no clipboard"); },
      configurable: true,
    });
    render(<CopyDetailsButton detail="raw" />);
    const live = screen.getByRole("status");
    fireEvent.click(screen.getByRole("button", { name: copyName() }));
    await act(async () => { await Promise.resolve(); });
    expect(live).toHaveTextContent(i18n.t("errors.copy_details_failed"));
  });

  // Owner UAT 2026-10-25: the app said «Не удалось скопировать подробности»; the webview
  // denied the async API ("Write permission denied") while the copy command still works.
  it("announces a successful copy when the async API is denied but the copy command works", async () => {
    stubClipboard(() => Promise.reject(new Error("Write permission denied")));
    Object.defineProperty(document, "execCommand", { value: () => true, configurable: true });
    try {
      render(<CopyDetailsButton detail="raw" />);
      const live = screen.getByRole("status");
      fireEvent.click(screen.getByRole("button", { name: copyName() }));
      await act(async () => { await Promise.resolve(); });
      expect(live).toHaveTextContent(i18n.t("errors.details_copied"));
    } finally {
      delete (document as unknown as { execCommand?: unknown }).execCommand;
    }
  });

  it("empties the live region again after 3 s", async () => {
    stubClipboard(() => Promise.resolve());
    render(<CopyDetailsButton detail="raw" />);
    const live = screen.getByRole("status");
    fireEvent.click(screen.getByRole("button", { name: copyName() }));
    await act(async () => { await Promise.resolve(); });
    expect(live).not.toBeEmptyDOMElement();
    act(() => { vi.advanceTimersByTime(3000); });
    expect(live).toBeEmptyDOMElement();
  });

  it("sets no state and arms no timer when the write settles after unmount", async () => {
    let resolveWrite: () => void = () => {};
    stubClipboard(() => new Promise<void>(resolve => { resolveWrite = resolve; }));
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    const { unmount } = render(<CopyDetailsButton detail="raw" />);
    fireEvent.click(screen.getByRole("button", { name: copyName() }));
    // jsdom queues its own timers for the copy command's hidden text area; only a timer
    // armed after the write settles would be the component's.
    const timersAfterClick = vi.getTimerCount();
    unmount();
    await act(async () => {
      resolveWrite();
      for (let i = 0; i < 5; i += 1) await Promise.resolve();
    });
    expect(vi.getTimerCount()).toBe(timersAfterClick);
    expect(consoleError).not.toHaveBeenCalled();
  });
});
