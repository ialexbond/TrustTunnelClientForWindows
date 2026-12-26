import { describe, it, expect } from "vitest";
import { render, screen } from "@testing-library/react";
import { ActionPasswordInput } from "./ActionPasswordInput";

describe("ActionPasswordInput", () => {
  it("keeps the eye in the keyboard tab order so the password can be revealed without a mouse", () => {
    render(
      <ActionPasswordInput
        placeholder="Enter password..."
        showPasswordAriaLabel="Показать пароль"
        hidePasswordAriaLabel="Скрыть пароль"
      />,
    );
    const eye = screen.getByRole("button", { name: "Показать пароль" });
    expect(eye).not.toHaveAttribute("tabindex", "-1");
    expect(eye.tabIndex).toBe(0);
  });
});
