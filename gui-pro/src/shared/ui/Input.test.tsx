import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { Input } from "./Input";
import { FormField } from "./FormField";

describe("Input", () => {
  it("renders with placeholder", () => {
    render(<Input placeholder="Enter value" />);
    expect(screen.getByPlaceholderText("Enter value")).toBeInTheDocument();
  });

  it("controlled: value + onChange works", () => {
    const onChange = vi.fn();
    render(<Input value="hello" onChange={onChange} />);
    const input = screen.getByDisplayValue("hello");
    fireEvent.change(input, { target: { value: "world" } });
    expect(onChange).toHaveBeenCalledTimes(1);
  });

  it("disabled state", () => {
    render(<Input disabled placeholder="disabled" />);
    expect(screen.getByPlaceholderText("disabled")).toBeDisabled();
  });

  it("applies error styling when error prop is set", () => {
    render(<Input error="Required field" placeholder="err" />);
    const input = screen.getByPlaceholderText("err");
    expect(input.className).toContain("border-[var(--color-danger-fg)]");
    expect(screen.getByText("Required field")).toBeInTheDocument();
  });

  it("counterMax renders an in-field N/max character counter that tracks value (char count)", () => {
    const { rerender } = render(<Input value="" counterMax={64} onChange={() => {}} placeholder="name" />);
    expect(screen.getByText("0/64")).toBeInTheDocument();
    // Multi-byte (Cyrillic) counts by CHARACTERS, not UTF-16 units.
    rerender(<Input value="Тест" counterMax={64} onChange={() => {}} placeholder="name" />);
    expect(screen.getByText("4/64")).toBeInTheDocument();
  });

  it("no counter is rendered when counterMax is omitted", () => {
    render(<Input value="abc" onChange={() => {}} placeholder="no-counter" />);
    expect(screen.queryByText(/\/\d+$/)).not.toBeInTheDocument();
  });

  it("passes extra HTML attributes (type, name)", () => {
    render(<Input type="email" name="user-email" placeholder="email" />);
    const input = screen.getByPlaceholderText("email");
    expect(input).toHaveAttribute("type", "email");
    expect(input).toHaveAttribute("name", "user-email");
  });

  it("renders helperText when provided", () => {
    render(<Input helperText="Helpful hint" placeholder="with helper" />);
    expect(screen.getByText("Helpful hint")).toBeInTheDocument();
  });

  it("does not render helperText when error is present", () => {
    render(
      <Input
        error="Error message"
        helperText="Helper message"
        placeholder="test"
      />
    );
    expect(screen.getByText("Error message")).toBeInTheDocument();
    expect(screen.queryByText("Helper message")).not.toBeInTheDocument();
  });

  it("shows clearable button when value is non-empty and clearable is true", () => {
    render(
      <Input
        clearable
        value="some text"
        onChange={vi.fn()}
        placeholder="clearable"
      />
    );
    expect(screen.getByRole("button", { name: /clear/i })).toBeInTheDocument();
  });

  it("does not show clearable button when value is empty", () => {
    render(
      <Input
        clearable
        value=""
        onChange={vi.fn()}
        placeholder="clearable empty"
      />
    );
    expect(screen.queryByRole("button", { name: /clear/i })).not.toBeInTheDocument();
  });

  it("clearable button calls onChange with empty string", () => {
    const onChange = vi.fn();
    render(
      <Input
        clearable
        value="some text"
        onChange={onChange}
        placeholder="clearable"
      />
    );
    const clearBtn = screen.getByRole("button", { name: /clear/i });
    fireEvent.click(clearBtn);
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange.mock.calls[0][0].target.value).toBe("");
  });

  it("clear button stays VISIBLE but is disabled (not hidden) on a disabled input", () => {
    // A disabled field must not be wipeable, but the clear-× should not vanish either
    // (that would shift the field's layout) — it stays visible and greyed/disabled.
    const onChange = vi.fn();
    render(
      <Input
        clearable
        disabled
        value="some text"
        onChange={onChange}
        placeholder="disabled clearable"
      />
    );
    const clearBtn = screen.getByRole("button", { name: /clear/i });
    expect(clearBtn).toBeInTheDocument();
    expect(clearBtn).toBeDisabled();
    fireEvent.click(clearBtn);
    expect(onChange).not.toHaveBeenCalled();
  });

  it("error text rendered with error prop", () => {
    render(<Input error="Something went wrong" placeholder="test" />);
    expect(screen.getByText("Something went wrong")).toBeInTheDocument();
  });

  // A11Y-03: label and input must be programmatically associated so screen
  // readers announce the label on focus and getByLabelText can resolve them.
  it("associates label with input (getByLabelText returns the input)", () => {
    render(<Input label="Server name" placeholder="srv" />);
    const input = screen.getByLabelText("Server name");
    expect(input).toBe(screen.getByPlaceholderText("srv"));
  });

  it("respects an explicit id prop for the label association", () => {
    render(<Input id="custom-id" label="Port" placeholder="port" />);
    const input = screen.getByLabelText("Port");
    expect(input).toHaveAttribute("id", "custom-id");
  });
});

describe("FormField", () => {
  // A11Y-03: FormField's child is opaque, so it associates via aria-labelledby
  // (the label carries an id the child references) — the lowest-risk linkage.
  it("associates its label with the child via aria-labelledby", () => {
    render(
      <FormField label="Gateway">
        <input placeholder="gw" />
      </FormField>
    );
    const input = screen.getByLabelText("Gateway");
    expect(input).toBe(screen.getByPlaceholderText("gw"));
  });
});

describe("Input aria-invalid", () => {
  // Phase 37 (D-14 groundwork): a pinned footer finds the first invalid field by [aria-invalid="true"].
  it("marks the input invalid and described by the error text when there is an error", () => {
    render(<Input error="x" placeholder="bad" />);
    const input = screen.getByPlaceholderText("bad");
    expect(input).toHaveAttribute("aria-invalid", "true");
    expect(input).toHaveAccessibleDescription("x");
  });

  it("leaves the attribute out without an error", () => {
    render(<Input placeholder="ok" helperText="hint" />);
    const input = screen.getByPlaceholderText("ok");
    expect(input).not.toHaveAttribute("aria-invalid");
    expect(input).not.toHaveAttribute("aria-describedby");
  });

  it("keeps a caller's aria-describedby next to the error id", () => {
    render(<Input error="x" placeholder="both" aria-describedby="mine" />);
    const ids = (screen.getByPlaceholderText("both").getAttribute("aria-describedby") ?? "").split(" ");
    expect(ids).toContain("mine");
    expect(ids).toHaveLength(2);
  });
});
