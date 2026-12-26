import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
import i18n from "../i18n";
import { ErrorBanner } from "./ErrorBanner";

describe("ErrorBanner", () => {
  it("renders the error message", () => {
    render(<ErrorBanner message="Something went wrong" />);
    expect(screen.getByText("Something went wrong")).toBeInTheDocument();
  });

  it("renders an alert icon", () => {
    const { container } = render(<ErrorBanner message="Error" />);
    expect(container.querySelector("svg")).toBeInTheDocument();
  });

  it("shows dismiss button when onDismiss is provided", () => {
    const onDismiss = vi.fn();
    render(<ErrorBanner message="Error" onDismiss={onDismiss} />);
    const buttons = screen.getAllByRole("button");
    expect(buttons.length).toBe(1);
  });

  it("does not show dismiss button when onDismiss is not provided", () => {
    render(<ErrorBanner message="Error" />);
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("calls onDismiss when dismiss button is clicked", () => {
    const onDismiss = vi.fn();
    render(<ErrorBanner message="Error" onDismiss={onDismiss} />);
    fireEvent.click(screen.getByRole("button"));
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("applies error variant classes by default", () => {
    const { container } = render(<ErrorBanner message="Error" />);
    const banner = container.firstChild as HTMLElement;
    expect(banner.className).toContain("bg-[var(--color-status-error-bg)]");
    expect(banner.className).toContain("text-[var(--color-status-error)]");
  });

  it("applies warning variant classes", () => {
    const { container } = render(<ErrorBanner message="Warning" variant="warning" />);
    const banner = container.firstChild as HTMLElement;
    expect(banner.className).toContain("bg-[var(--color-status-connecting-bg)]");
    expect(banner.className).toContain("text-[var(--color-status-connecting)]");
  });

  it("applies info variant classes", () => {
    const { container } = render(<ErrorBanner message="Info" variant="info" />);
    const banner = container.firstChild as HTMLElement;
    expect(banner.className).toContain("bg-[var(--color-status-info-bg)]");
    expect(banner.className).toContain("text-[var(--color-status-info)]");
  });

  it("displays message text within a span", () => {
    render(<ErrorBanner message="Test message content" />);
    const span = screen.getByText("Test message content");
    expect(span.tagName).toBe("SPAN");
  });

  // F09 — the dismiss button's accessible name comes from the localized buttons.close
  // key, NOT a hardcoded English "Dismiss". The test i18n boots in English, so the
  // resolved label is «Close» (ru source «Закрыть»); the point is it flows through t().
  it("labels the dismiss button with the localized close text", () => {
    render(<ErrorBanner message="Error" onDismiss={vi.fn()} />);
    const dismiss = screen.getByRole("button");
    expect(dismiss).toHaveAccessibleName("Close");
    expect(dismiss).not.toHaveAccessibleName("Dismiss");
  });

  // F10 — error + warning interrupt assertively (role="alert"), info is polite
  // (role="status"), mirroring SnackBar.
  it("uses role=alert + aria-live=assertive for error", () => {
    const { container } = render(<ErrorBanner message="Error" variant="error" />);
    const banner = container.firstChild as HTMLElement;
    expect(banner).toHaveAttribute("role", "alert");
    expect(banner).toHaveAttribute("aria-live", "assertive");
  });

  it("uses role=alert + aria-live=assertive for warning", () => {
    const { container } = render(<ErrorBanner message="Warn" variant="warning" />);
    const banner = container.firstChild as HTMLElement;
    expect(banner).toHaveAttribute("role", "alert");
    expect(banner).toHaveAttribute("aria-live", "assertive");
  });

  it("uses role=status + aria-live=polite for info", () => {
    const { container } = render(<ErrorBanner message="Info" variant="info" />);
    const banner = container.firstChild as HTMLElement;
    expect(banner).toHaveAttribute("role", "status");
    expect(banner).toHaveAttribute("aria-live", "polite");
  });

  // The computed defaults are overridable: an explicit role / aria-live wins because
  // {...props} is spread after the defaults.
  it("lets an explicit role / aria-live prop override the computed default", () => {
    const { container } = render(
      <ErrorBanner message="Info" variant="error" role="status" aria-live="polite" />
    );
    const banner = container.firstChild as HTMLElement;
    expect(banner).toHaveAttribute("role", "status");
    expect(banner).toHaveAttribute("aria-live", "polite");
  });

  // FIX-03 / D-09: an inline error can carry the redacted raw text for the clipboard.
  describe("detail (copy details)", () => {
    let writeText: ReturnType<typeof vi.fn>;
    const copyName = () => i18n.t("errors.copy_details");

    beforeEach(() => {
      writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        value: { writeText },
        configurable: true,
      });
    });

    it("shows a copy button that writes the detail to the clipboard", () => {
      render(<ErrorBanner message="X" detail="Y" />);
      const button = screen.getByRole("button", { name: copyName() });
      expect(button).toBeVisible();
      fireEvent.click(button);
      expect(writeText).toHaveBeenCalledWith("Y");
    });

    it("renders no copy button without a detail", () => {
      render(<ErrorBanner message="X" />);
      expect(screen.queryByRole("button", { name: copyName() })).toBeNull();
    });

    it("never prints the detail itself", () => {
      render(<ErrorBanner message="X" detail="raw backend text" />);
      expect(screen.queryByText("raw backend text")).toBeNull();
    });

    it("confirms a successful copy", async () => {
      render(<ErrorBanner message="X" detail="Y" />);
      fireEvent.click(screen.getByRole("button", { name: copyName() }));
      await act(async () => { await Promise.resolve(); });
      expect(screen.getByText(i18n.t("errors.details_copied"))).toBeVisible();
    });

    it("says the copy failed when the clipboard rejects", async () => {
      writeText.mockRejectedValue(new Error("denied"));
      render(<ErrorBanner message="X" detail="Y" />);
      fireEvent.click(screen.getByRole("button", { name: copyName() }));
      await act(async () => { await Promise.resolve(); });
      expect(screen.getByText(i18n.t("errors.copy_details_failed"))).toBeVisible();
      expect(screen.getByRole("alert")).toBeVisible();
    });

    it("keeps the dismiss button next to the copy button", () => {
      render(<ErrorBanner message="X" detail="Y" onDismiss={vi.fn()} />);
      expect(screen.getAllByRole("button")).toHaveLength(2);
    });

    it("puts an action under the message, ahead of the copy button", () => {
      render(<ErrorBanner message="X" detail="Y" action={<button type="button">Fix it</button>} onDismiss={vi.fn()} />);
      const names = screen.getAllByRole("button").map((b) => b.textContent || b.getAttribute("aria-label"));
      expect(names).toEqual(["Fix it", copyName(), "Close"]);
      expect(screen.getByText("X").parentElement).toContainElement(screen.getByText("Fix it"));
    });

    // G-35-8: sharing one row with the bordered button squeezed the message into short
    // lines in narrow modals, so the action now sits under the message, in its column.
    it("puts the copy button under the message, in the message column", () => {
      const { container } = render(<ErrorBanner message="X" detail="Y" onDismiss={vi.fn()} />);
      const banner = container.firstChild as HTMLElement;
      const column = screen.getByText("X").parentElement as HTMLElement;
      const copy = screen.getByRole("button", { name: copyName() });
      expect(column).not.toBe(banner);
      expect(column).toContainElement(copy);
      expect(screen.getByRole("button", { name: "Close" }).parentElement).toBe(banner);
    });
  });
});
