import { describe, it, expect, vi, beforeEach, afterEach, type Mock } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { UnsavedChangesDialog } from "./UnsavedChangesDialog";
import i18n from "../i18n";

describe("UnsavedChangesDialog (D-15, D-16, UI-19)", () => {
  let onSave: Mock<() => void>;
  let onDiscard: Mock<() => void>;
  let onCancel: Mock<() => void>;

  beforeEach(() => {
    i18n.changeLanguage("ru");
    onSave = vi.fn<() => void>();
    onDiscard = vi.fn<() => void>();
    onCancel = vi.fn<() => void>();
  });

  const renderDialog = (props: Partial<React.ComponentProps<typeof UnsavedChangesDialog>> = {}) =>
    render(
      <UnsavedChangesDialog
        isOpen
        variant="switch"
        onSave={onSave}
        onDiscard={onDiscard}
        onCancel={onCancel}
        {...props}
      />,
    );

  const buttons = () => screen.getAllByRole("button");

  describe("variant switch", () => {
    it("is a dialog named by the question and explains the switch", () => {
      renderDialog();
      expect(screen.getByRole("dialog", { name: "Сохранить изменения?" })).toBeInTheDocument();
      expect(
        screen.getByText("Вы меняете активное подключение, а в текущем есть несохранённые изменения."),
      ).toBeInTheDocument();
    });

    it("lists cancel, discard, save in DOM order with the save button focused", () => {
      renderDialog();
      expect(buttons().map((b) => b.textContent)).toEqual(["Отмена", "Не сохранять", "Сохранить"]);
      expect(buttons().map((b) => b.getAttribute("data-variant"))).toEqual(["ghost", "secondary", "primary"]);
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Сохранить" }));
    });
  });

  describe("variant quit", () => {
    it("asks before quitting with the owner's labels", () => {
      renderDialog({ variant: "quit" });
      expect(screen.getByRole("dialog", { name: "Сохранить изменения перед выходом?" })).toBeInTheDocument();
      expect(buttons().map((b) => b.textContent)).toEqual([
        "Отмена",
        "Выйти без сохранения",
        "Сохранить и выйти",
      ]);
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Сохранить и выйти" }));
    });
  });

  it("calls each handler once from its own button", () => {
    renderDialog();
    fireEvent.click(screen.getByRole("button", { name: "Отмена" }));
    fireEvent.click(screen.getByRole("button", { name: "Не сохранять" }));
    fireEvent.click(screen.getByRole("button", { name: "Сохранить" }));
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(onDiscard).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  it("maps Escape to cancel, never to discard or save (T-37-11)", () => {
    renderDialog();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(onDiscard).not.toHaveBeenCalled();
    expect(onSave).not.toHaveBeenCalled();
  });

  describe("saving", () => {
    it("shows loading on save, disables the other buttons and ignores Escape", () => {
      renderDialog({ saving: true });
      const save = screen.getByRole("button", { name: "Сохранить" });
      expect(save).toBeDisabled();
      expect(save.querySelector("svg.animate-spin")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Отмена" })).toBeDisabled();
      expect(screen.getByRole("button", { name: "Не сохранять" })).toBeDisabled();
      fireEvent.keyDown(document, { key: "Escape" });
      expect(onCancel).not.toHaveBeenCalled();
    });

    it("stays open with every button enabled after a failed save", () => {
      const { rerender } = renderDialog({ saving: true });
      rerender(
        <UnsavedChangesDialog
          isOpen
          variant="switch"
          saving={false}
          onSave={onSave}
          onDiscard={onDiscard}
          onCancel={onCancel}
        />,
      );
      expect(screen.getByRole("dialog", { name: "Сохранить изменения?" })).toBeVisible();
      for (const button of buttons()) expect(button).toBeEnabled();
    });
  });

  describe("narrow window (UI-19)", () => {
    let area = 0;
    let natural = 0;

    beforeEach(() => {
      area = 300;
      natural = 520;
      vi.spyOn(Element.prototype, "clientWidth", "get").mockImplementation(() => area);
      vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockImplementation(() => natural);
    });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    it("stacks the three buttons full width, primary on top, DOM order unchanged", () => {
      renderDialog({ variant: "quit" });
      const group = screen.getByTestId("action-row-actions");
      expect(group).toHaveAttribute("data-layout", "stack");
      expect(group.className).toContain("flex-col-reverse");
      for (const button of buttons()) expect(button.className).toContain("w-full");
      expect(buttons()[2]).toHaveTextContent("Сохранить и выйти");
    });
  });
});
