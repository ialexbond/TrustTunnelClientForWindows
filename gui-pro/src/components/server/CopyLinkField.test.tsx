import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { CopyLinkField } from "./CopyLinkField";

const LINK = "tg://proxy?server=proxy.example.com&port=8443&secret=ee00";

describe("CopyLinkField", () => {
  it("shows the whole link, selects it on focus and hands the copying to the caller", () => {
    const onCopy = vi.fn();
    render(<CopyLinkField value={LINK} aria-label="Ссылка MTProto" copyLabel="Скопировать" onCopy={onCopy} />);
    const field = screen.getByRole<HTMLInputElement>("textbox", { name: "Ссылка MTProto" });
    expect(field).toHaveValue(LINK);
    expect(field).toHaveAttribute("readonly");
    fireEvent.focus(field);
    expect(field.value.slice(field.selectionStart ?? 0, field.selectionEnd ?? 0)).toBe(LINK);

    fireEvent.click(screen.getByRole("button", { name: "Скопировать" }));
    expect(onCopy).toHaveBeenCalledTimes(1);
  });

  it("without a link keeps its place, says why, and has nothing to copy", () => {
    render(
      <CopyLinkField
        value={null}
        placeholder="Включите WEB, и здесь появится ссылка"
        aria-label="Ссылка WEB"
        copyLabel="Скопировать"
        onCopy={vi.fn()}
      />,
    );
    expect(screen.getByRole("textbox", { name: "Ссылка WEB" })).toBeDisabled();
    expect(screen.getByPlaceholderText("Включите WEB, и здесь появится ссылка")).toBeVisible();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });
});
