import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { ConfirmDialog } from "./ConfirmDialog";
import i18n from "../../shared/i18n";

describe("ConfirmDialog", () => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let onConfirm: any;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let onCancel: any;

  const defaults = {
    isOpen: true,
    title: "Delete item?",
    message: "This action cannot be undone.",
    onConfirm: vi.fn(),
    onCancel: vi.fn(),
  };

  beforeEach(() => {
    i18n.changeLanguage("ru");
    onConfirm = vi.fn();
    onCancel = vi.fn();
    defaults.onConfirm = onConfirm;
    defaults.onCancel = onCancel;
  });

  it("renders title and message", () => {
    render(<ConfirmDialog {...defaults} />);
    expect(screen.getByText("Delete item?")).toBeInTheDocument();
    expect(screen.getByText("This action cannot be undone.")).toBeInTheDocument();
  });

  it("DELMODAL (16-12): title + body are LEFT-aligned and the buttons are RIGHT-aligned (not centered)", () => {
    render(<ConfirmDialog {...defaults} />);
    const title = screen.getByText("Delete item?");
    const body = screen.getByText("This action cannot be undone.");
    // Title + body are left-aligned (no text-center).
    expect(title.className).toContain("text-left");
    expect(title.className).not.toContain("text-center");
    expect(body.className).toContain("text-left");
    expect(body.className).not.toContain("text-center");
    // The buttons live in a right-aligned footer row (Отмена + confirm), not centered.
    const footer = screen.getByText("Подтвердить").closest("div") as HTMLElement;
    expect(footer.className).toContain("justify-end");
    expect(footer.className).not.toContain("justify-center");
    // Cancel comes before confirm (Отмена left of the danger action within the right group).
    expect(footer.textContent).toBe("ОтменаПодтвердить");
  });

  it("renders default confirm text 'Подтвердить'", () => {
    render(<ConfirmDialog {...defaults} />);
    expect(screen.getByText("Подтвердить")).toBeInTheDocument();
  });

  it("renders default cancel text 'Отмена'", () => {
    render(<ConfirmDialog {...defaults} />);
    expect(screen.getByText("Отмена")).toBeInTheDocument();
  });

  it("renders custom confirmText", () => {
    render(<ConfirmDialog {...defaults} confirmText="Yes, delete" />);
    expect(screen.getByText("Yes, delete")).toBeInTheDocument();
  });

  it("renders custom confirmLabel (legacy)", () => {
    render(<ConfirmDialog {...defaults} confirmLabel="Confirm label" />);
    expect(screen.getByText("Confirm label")).toBeInTheDocument();
  });

  it("calls onConfirm when confirm button clicked", () => {
    render(<ConfirmDialog {...defaults} />);
    fireEvent.click(screen.getByText("Подтвердить"));
    expect(onConfirm).toHaveBeenCalledTimes(1);
  });

  it("calls onCancel when cancel button clicked", () => {
    render(<ConfirmDialog {...defaults} />);
    fireEvent.click(screen.getByText("Отмена"));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("renders nothing when isOpen=false", () => {
    render(<ConfirmDialog {...defaults} isOpen={false} />);
    expect(screen.queryByText("Delete item?")).not.toBeInTheDocument();
  });

  it("works with legacy open prop", () => {
    render(
      <ConfirmDialog
        open={true}
        title="Legacy"
        message="Legacy message"
        onConfirm={onConfirm}
        onCancel={onCancel}
      />
    );
    expect(screen.getByText("Legacy")).toBeInTheDocument();
  });

  it("applies danger variant styling to title", () => {
    render(<ConfirmDialog {...defaults} variant="danger" />);
    const title = screen.getByText("Delete item?");
    expect(title.style.color).toContain("danger");
  });

  it("applies warning variant styling to title", () => {
    render(<ConfirmDialog {...defaults} variant="warning" />);
    const title = screen.getByText("Delete item?");
    expect(title.style.color).toContain("warning");
  });

  // ══════════════════════════════════════════════════════
  // Phase 14 post-install additions
  // ══════════════════════════════════════════════════════

  it("body text is text-sm (14px), not text-xs (12px)", () => {
    // Regression guard for the typography critique — body должен быть
    // читаемым (14px), не caption-size (12px).
    render(<ConfirmDialog {...defaults} />);
    const body = screen.getByText("This action cannot be undone.");
    expect(body.className).toContain("text-sm");
    expect(body.className).not.toContain("text-xs");
  });

  it("body supports \\n via whitespace-pre-line (2-line message splitting)", () => {
    render(
      <ConfirmDialog {...defaults} message={"First line.\nSecond line."} />,
    );
    const body = screen.getByText(/First line\./);
    expect(body.className).toContain("whitespace-pre-line");
    // textContent contains the \n raw, CSS handles rendering
    expect(body.textContent).toContain("\n");
  });

  it("size prop defaults to 'md' (was 'sm' before Phase 14 post-install)", () => {
    render(<ConfirmDialog {...defaults} />);
    // Modal panel has max-w-md class (via sizeClasses map in Modal.tsx).
    const panel = screen.getByText("Delete item?").closest("div[class*='max-w']");
    expect(panel?.className).toContain("max-w-md");
  });

  it("size prop accepts 'sm' for super-short confirmations", () => {
    render(<ConfirmDialog {...defaults} size="sm" />);
    const panel = screen.getByText("Delete item?").closest("div[class*='max-w']");
    expect(panel?.className).toContain("max-w-sm");
  });

  it("loading=true disables Cancel button + shows Confirm spinner", () => {
    render(<ConfirmDialog {...defaults} loading={true} />);
    const cancel = screen.getByRole("button", { name: /Отмена/i });
    const confirm = screen.getByRole("button", { name: /Подтвердить/i });
    expect(cancel).toBeDisabled();
    expect(confirm).toBeDisabled();
    // Button primitive renders Loader2 with animate-spin when loading
    expect(confirm.querySelector("svg.animate-spin")).toBeInTheDocument();
  });

  // ══════════════════════════════════════════════════════
  // Phase 37 (UI-19): the footer goes through ActionRow surface dialog
  // ══════════════════════════════════════════════════════

  describe("footer buttons (UI-19)", () => {
    let area = 0;
    let natural = 0;

    beforeEach(() => {
      area = 0;
      natural = 0;
      // jsdom has no layout: the two widths the wrap rule compares are mocked.
      vi.spyOn(Element.prototype, "clientWidth", "get").mockImplementation(() => area);
      vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockImplementation(() => natural);
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    // The close cross is on every dialog now; the footer order assertions are about the answers.
    const buttons = () =>
      screen.getAllByRole("button").filter((b) => b.getAttribute("aria-label") !== i18n.t("buttons.close"));

    it("lists cancel then confirm: cancel ghost, confirm danger by default", () => {
      render(<ConfirmDialog {...defaults} />);
      expect(buttons().map((b) => b.textContent)).toEqual(["Отмена", "Подтвердить"]);
      expect(buttons()[0]).toHaveAttribute("data-variant", "ghost");
      expect(buttons()[1]).toHaveAttribute("data-variant", "danger");
    });

    it("uses a primary confirm for the warning variant", () => {
      render(<ConfirmDialog {...defaults} variant="warning" />);
      expect(buttons()[1]).toHaveAttribute("data-variant", "primary");
    });

    it("disables confirm alone for confirmDisabled", () => {
      render(<ConfirmDialog {...defaults} confirmDisabled />);
      expect(buttons()[0]).toBeEnabled();
      expect(buttons()[1]).toBeDisabled();
    });

    it("keeps backdrop and Escape from cancelling while loading", () => {
      render(<ConfirmDialog {...defaults} loading />);
      fireEvent.keyDown(document, { key: "Escape" });
      expect(onCancel).not.toHaveBeenCalled();
    });

    it("puts the first focus on the real cancel button, not on the hidden measuring copy", () => {
      render(<ConfirmDialog {...defaults} />);
      expect(document.activeElement).toBe(buttons()[0]);
      expect(document.activeElement).toHaveTextContent("Отмена");
    });

    it("keeps one right-aligned row while the buttons fit", () => {
      area = 400;
      natural = 300;
      render(<ConfirmDialog {...defaults} />);
      const group = screen.getByTestId("action-row-actions");
      expect(group).toHaveAttribute("data-layout", "single");
      expect(group.className).toContain("justify-end");
    });

    it("stacks the buttons full width with the primary on top when they do not fit", () => {
      area = 300;
      natural = 420;
      render(<ConfirmDialog {...defaults} />);
      const group = screen.getByTestId("action-row-actions");
      expect(group).toHaveAttribute("data-layout", "stack");
      expect(group.className).toContain("flex-col-reverse");
      for (const button of buttons()) expect(button.className).toContain("w-full");
      // DOM and Tab order stay dismissive first
      expect(buttons().map((b) => b.textContent)).toEqual(["Отмена", "Подтвердить"]);
    });

    it("lets a long message wrap while the labels stay on one line", () => {
      render(<ConfirmDialog {...defaults} message={"word ".repeat(80)} confirmText="Закрыть без сохранения" />);
      const body = screen.getByText(/word/);
      expect(body.className).toContain("whitespace-pre-line");
      expect(body.className).not.toContain("truncate");
      expect(screen.getByRole("button", { name: "Закрыть без сохранения" }).className).toContain("whitespace-nowrap");
    });
  });

  // Review 2026-10-28: the three-answer form (the verbose-log question) — Escape and the cross
  // take nothing, only the third button runs its own answer.
  describe("three answers with a close cross", () => {
    function renderThree(onSecondary: () => void) {
      render(
        <ConfirmDialog
          {...defaults}
          confirmText="Переподключить сейчас"
          secondaryLabel="При следующем подключении"
          onSecondary={onSecondary}
        />,
      );
    }

    it("shows all three answers and the cross", () => {
      renderThree(vi.fn());
      for (const name of ["Отмена", "При следующем подключении", "Переподключить сейчас"]) {
        expect(screen.getByRole("button", { name })).toBeVisible();
      }
      expect(screen.getByRole("button", { name: i18n.t("buttons.close") })).toBeVisible();
    });

    it("the cross calls onCancel, never onSecondary", () => {
      const onSecondary = vi.fn();
      renderThree(onSecondary);
      fireEvent.click(screen.getByRole("button", { name: i18n.t("buttons.close") }));
      expect(onCancel).toHaveBeenCalledTimes(1);
      expect(onSecondary).not.toHaveBeenCalled();
      expect(onConfirm).not.toHaveBeenCalled();
    });

    it("Escape calls onCancel, never onSecondary", () => {
      const onSecondary = vi.fn();
      renderThree(onSecondary);
      fireEvent.keyDown(document, { key: "Escape" });
      expect(onCancel).toHaveBeenCalledTimes(1);
      expect(onSecondary).not.toHaveBeenCalled();
    });

    it("the third button runs only its own answer", () => {
      const onSecondary = vi.fn();
      renderThree(onSecondary);
      fireEvent.click(screen.getByRole("button", { name: "При следующем подключении" }));
      expect(onSecondary).toHaveBeenCalledTimes(1);
      expect(onCancel).not.toHaveBeenCalled();
      expect(onConfirm).not.toHaveBeenCalled();
    });
  });

  // Owner rule 8 (39-UAT G-39-19): one confirmation rule in the primitive. Every dialog has the
  // close cross and the decline button «Отмена»; the SSH host-key question is the one marked
  // exemption because «Отклонить» is a security answer, not a cancel.
  describe("close cross and decline word (owner rule 8)", () => {
    const cross = () => screen.getByRole("button", { name: i18n.t("buttons.close") });

    it("shows the close cross and «Отмена» without any prop", () => {
      render(<ConfirmDialog {...defaults} />);
      expect(cross()).toBeVisible();
      expect(screen.getByRole("button", { name: "Отмена" })).toBeVisible();
    });

    it("the cross declines: onCancel once, never onConfirm", () => {
      render(<ConfirmDialog {...defaults} />);
      fireEvent.click(cross());
      expect(onCancel).toHaveBeenCalledTimes(1);
      expect(onConfirm).not.toHaveBeenCalled();
    });

    it("disables the cross and the decline button while loading, and the cross does nothing", () => {
      render(<ConfirmDialog {...defaults} loading />);
      expect(cross()).toBeDisabled();
      expect(screen.getByRole("button", { name: "Отмена" })).toBeDisabled();
      fireEvent.click(cross());
      fireEvent.keyDown(document, { key: "Escape" });
      expect(onCancel).not.toHaveBeenCalled();
    });

    it("keeps the first focus on the decline button, not on the cross", () => {
      render(<ConfirmDialog {...defaults} />);
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Отмена" }));
    });

    it("host-key exemption: shows the given decline label, and both it and the cross call onCancel", () => {
      render(<ConfirmDialog {...defaults} cancelLabel="Отклонить" confirmLabel="Доверять" />);
      expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
      expect(cross()).toBeVisible();
      fireEvent.click(screen.getByRole("button", { name: "Отклонить" }));
      expect(onCancel).toHaveBeenCalledTimes(1);
      fireEvent.click(cross());
      expect(onCancel).toHaveBeenCalledTimes(2);
      expect(onConfirm).not.toHaveBeenCalled();
    });
  });

  // Source guard (T-39-196): the rule erodes if one caller brings its own decline word back.
  describe("source guard: no per-caller decline words", () => {
    const sources = import.meta.glob("../../**/*.{ts,tsx}", {
      query: "?raw",
      import: "default",
      eager: true,
    }) as Record<string, string>;

    const scanned = Object.entries(sources).filter(([path]) => !path.includes(".test."));

    // The only places the host-key-only decline label may appear: its caller, the primitive that
    // declares it and the story that shows the exemption.
    const HOST_KEY_LABEL_FILES = ["/App.tsx", "/ConfirmDialog.tsx", "/ConfirmDialog.stories.tsx"];

    it("scans the sources it is meant to scan", () => {
      expect(scanned.length).toBeGreaterThan(100);
      expect(scanned.some(([path]) => path.endsWith("/App.tsx"))).toBe(true);
    });

    it("no file passes or declares the removed cancelText decline word", () => {
      const offenders = scanned.filter(([, text]) => /\bcancelText\??\s*[:=]/.test(text)).map(([path]) => path);
      expect(offenders).toEqual([]);
    });

    it("only the host-key question (and its story) uses the cancelLabel exemption", () => {
      const offenders = scanned
        .filter(([, text]) => /\bcancelLabel\??\s*[:=]/.test(text))
        .map(([path]) => path)
        .filter((path) => !HOST_KEY_LABEL_FILES.some((allowed) => path.endsWith(allowed)));
      expect(offenders).toEqual([]);
    });

    it("no ConfirmDialog passes the removed cross switch (the cross is always on)", () => {
      const offenders = scanned
        .filter(([, text]) =>
          (text.match(/<ConfirmDialog\b[\s\S]*?\/>/g) ?? []).some((block) => /\bshowCloseButton\b/.test(block)),
        )
        .map(([path]) => path);
      expect(offenders).toEqual([]);
    });
  });
});
