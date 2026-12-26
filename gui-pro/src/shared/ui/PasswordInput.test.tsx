import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { PasswordInput as BasePasswordInput } from "./PasswordInput";
import type { ComponentProps } from "react";

// The eye labels are required (WR-06): shared/ui carries no English default, so every test
// render supplies translated ones, like a real caller.
const SHOW = "Показать пароль";
const HIDE = "Скрыть пароль";
function PasswordInput(props: Omit<ComponentProps<typeof BasePasswordInput>, "showPasswordAriaLabel" | "hidePasswordAriaLabel"> &
  Partial<Pick<ComponentProps<typeof BasePasswordInput>, "showPasswordAriaLabel" | "hidePasswordAriaLabel">>) {
  return <BasePasswordInput showPasswordAriaLabel={SHOW} hidePasswordAriaLabel={HIDE} {...props} />;
}

describe("PasswordInput", () => {
  it("default type is password", () => {
    render(<PasswordInput placeholder="pwd" />);
    expect(screen.getByPlaceholderText("pwd")).toHaveAttribute("type", "password");
  });

  it("toggle button switches type to text and back", () => {
    render(<PasswordInput placeholder="pwd" />);
    const input = screen.getByPlaceholderText("pwd");
    const toggleBtn = screen.getByRole("button", { name: SHOW });
    expect(toggleBtn).toHaveAttribute("aria-pressed", "false");

    // Click to show
    fireEvent.click(toggleBtn);
    expect(input).toHaveAttribute("type", "text");

    // Click to hide
    fireEvent.click(toggleBtn);
    expect(input).toHaveAttribute("type", "password");
  });

  it("onChange callback works", () => {
    const onChange = vi.fn();
    render(<PasswordInput placeholder="pwd" onChange={onChange} />);
    fireEvent.change(screen.getByPlaceholderText("pwd"), { target: { value: "secret" } });
    expect(onChange).toHaveBeenCalledTimes(1);
  });

  it("disabled state", () => {
    render(<PasswordInput placeholder="pwd" disabled />);
    expect(screen.getByPlaceholderText("pwd")).toBeDisabled();
  });

  describe("controlled visibility", () => {
    it("asks the parent and keeps the type until the visible prop changes", () => {
      const onVisibleChange = vi.fn();
      const { rerender } = render(
        <PasswordInput placeholder="pwd" visible={false} onVisibleChange={onVisibleChange} />,
      );
      const input = screen.getByPlaceholderText("pwd");

      fireEvent.click(screen.getByRole("button"));
      expect(onVisibleChange).toHaveBeenCalledTimes(1);
      expect(onVisibleChange).toHaveBeenLastCalledWith(true);
      // A pending or failed read must not switch the field to text.
      expect(input).toHaveAttribute("type", "password");

      rerender(<PasswordInput placeholder="pwd" visible onVisibleChange={onVisibleChange} />);
      expect(input).toHaveAttribute("type", "text");

      fireEvent.click(screen.getByRole("button"));
      expect(onVisibleChange).toHaveBeenCalledTimes(2);
      expect(onVisibleChange).toHaveBeenLastCalledWith(false);
      expect(input).toHaveAttribute("type", "text");
    });

    it("does not leak the controlled props onto the input element", () => {
      render(<PasswordInput placeholder="pwd" visible={false} onVisibleChange={() => {}} />);
      expect(screen.getByPlaceholderText("pwd")).not.toHaveAttribute("visible");
    });
  });

  it("keeps the eye enabled when the input is disabled or read-only", () => {
    const { rerender } = render(<PasswordInput placeholder="pwd" disabled />);
    expect(screen.getByRole("button")).toBeEnabled();
    rerender(<PasswordInput placeholder="pwd" readOnly />);
    expect(screen.getByRole("button")).toBeEnabled();
    fireEvent.click(screen.getByRole("button"));
    expect(screen.getByPlaceholderText("pwd")).toHaveAttribute("type", "text");
  });

  describe("helper text live region", () => {
    it("controlled mode: the helper sits in a polite status region that exists before the text", () => {
      const { rerender } = render(<PasswordInput placeholder="pwd" visible={false} onVisibleChange={() => {}} />);
      const region = screen.getByRole("status");
      expect(region).toBeEmptyDOMElement();

      rerender(
        <PasswordInput placeholder="pwd" visible={false} onVisibleChange={() => {}} helperText="Пароль не сохранён" />,
      );
      // The same node got the text, so assistive technology announces the change.
      expect(screen.getByRole("status")).toBe(region);
      expect(region).toHaveTextContent("Пароль не сохранён");
      expect(screen.getByText("Пароль не сохранён")).toBeVisible();
    });

    it("uncontrolled mode: a static helper is plain text, not announced", () => {
      render(<PasswordInput placeholder="pwd" helperText="Не короче 8 символов" />);
      expect(screen.getByText("Не короче 8 символов")).toBeVisible();
      expect(screen.queryByRole("status")).not.toBeInTheDocument();
    });
  });

  describe("eye accessibility", () => {
    it("keeps one constant accessible name and reports the state with aria-pressed only", () => {
      render(
        <PasswordInput
          placeholder="pwd"
          showPasswordAriaLabel="Показать пароль"
          hidePasswordAriaLabel="Скрыть пароль"
        />,
      );
      const eye = screen.getByRole("button", { name: "Показать пароль" });
      expect(eye).toBeVisible();
      expect(eye).toHaveAttribute("aria-pressed", "false");

      fireEvent.click(eye);
      // Same name, flipped state: a flipping name next to aria-pressed reads as a double toggle.
      const pressed = screen.getByRole("button", { name: "Показать пароль" });
      expect(pressed).toBe(eye);
      expect(pressed).toHaveAttribute("aria-pressed", "true");
      expect(screen.queryByRole("button", { name: "Скрыть пароль" })).not.toBeInTheDocument();
    });

    it("keeps the eye in the keyboard tab order so the password can be revealed without a mouse", () => {
      render(<PasswordInput placeholder="pwd" />);
      const eye = screen.getByRole("button", { name: SHOW });
      expect(eye).not.toHaveAttribute("tabindex", "-1");
      expect(eye.tabIndex).toBe(0);
    });

    it("uses the supplied labels only, with no English default", () => {
      render(<PasswordInput placeholder="pwd" />);
      fireEvent.click(screen.getByRole("button", { name: SHOW }));
      expect(screen.getByRole("button", { name: SHOW })).toHaveAttribute("aria-pressed", "true");
      expect(screen.queryByRole("button", { name: /password/i })).not.toBeInTheDocument();
    });

    it("shows the hide label as the tooltip while the password is shown", async () => {
      render(<PasswordInput placeholder="pwd" visible onVisibleChange={() => {}} />);
      const eye = screen.getByRole("button", { name: SHOW });
      fireEvent.mouseEnter(eye.parentElement as HTMLElement);
      fireEvent.focus(eye);
      expect(await screen.findByRole("tooltip")).toHaveTextContent(HIDE);
    });

    it("keeps the label props off the input element", () => {
      render(<PasswordInput placeholder="pwd" showPasswordAriaLabel="Показать" />);
      expect(screen.getByPlaceholderText("pwd")).not.toHaveAttribute("showPasswordAriaLabel");
    });
  });
});
