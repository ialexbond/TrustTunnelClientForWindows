import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, fireEvent, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { ForgetHostKeyButton } from "./ForgetHostKeyButton";
import { renderWithProviders as render } from "../../test/test-utils";

describe("ForgetHostKeyButton", () => {
  const buttonName = () => i18n.t("server.forgetHostKey.button");
  const forgetCalls = () => vi.mocked(invoke).mock.calls.filter((c) => c[0] === "forget_ssh_host_key");

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("is enabled for a host and a valid port", () => {
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    expect(screen.getByRole("button", { name: buttonName() })).toBeEnabled();
  });

  it.each([
    ["an empty host", "", 22],
    ["a blank host", "   ", 22],
    ["port 0", "vpn.example.com", 0],
    ["port 70000", "vpn.example.com", 70000],
    ["a missing port", "vpn.example.com", null],
    ["a fractional port", "vpn.example.com", 22.5],
  ])("is disabled for %s", (_label, host, port) => {
    render(<ForgetHostKeyButton host={host} port={port} />);
    const button = screen.getByRole("button", { name: buttonName() });
    expect(button).toBeVisible();
    expect(button).toBeDisabled();
    fireEvent.click(button);
    expect(forgetCalls()).toHaveLength(0);
  });

  it("is disabled while the parent form is busy", () => {
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} disabled />);
    expect(screen.getByRole("button", { name: buttonName() })).toBeDisabled();
  });

  it("never forgets anything on mount", () => {
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    expect(forgetCalls()).toHaveLength(0);
  });

  it("does not start a second call while the first one is pending", async () => {
    let finish: () => void = () => {};
    vi.mocked(invoke).mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          finish = () => resolve();
        }),
    );
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    const button = screen.getByRole("button", { name: buttonName() });

    fireEvent.click(button);
    await waitFor(() => {
      expect(button).toBeDisabled();
    });
    fireEvent.click(button);
    expect(forgetCalls()).toHaveLength(1);

    finish();
    await waitFor(() => {
      expect(button).toBeEnabled();
    });
    expect(forgetCalls()).toHaveLength(1);
  });

  it("tells the parent only after the key is really forgotten, and which server it was", async () => {
    const onForgotten = vi.fn();
    vi.mocked(invoke).mockRejectedValueOnce("IO");
    render(<ForgetHostKeyButton host=" vpn.example.com " port={22} onForgotten={onForgotten} />);
    const button = screen.getByRole("button", { name: buttonName() });

    fireEvent.click(button);
    await waitFor(() => {
      expect(forgetCalls()).toHaveLength(1);
    });
    await waitFor(() => {
      expect(button).toBeEnabled();
    });
    expect(onForgotten).not.toHaveBeenCalled();

    vi.mocked(invoke).mockResolvedValue(undefined);
    fireEvent.click(button);
    await waitFor(() => {
      expect(onForgotten).toHaveBeenCalledTimes(1);
    });
    expect(onForgotten).toHaveBeenCalledWith({ host: "vpn.example.com", port: 22 });
  });

  // The SSH form keeps the button unarmed for a moment after it was moved under the pointer.
  it("ignores clicks while unarmed, keeps its focus and reports aria-disabled", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    const user = userEvent.setup();
    const { rerender } = render(<ForgetHostKeyButton host="vpn.example.com" port={22} armed={false} />);
    const button = screen.getByRole("button", { name: buttonName() });
    expect(button).toHaveAttribute("aria-disabled", "true");
    // Not natively disabled: a focused button keeps its focus.
    expect(button).not.toHaveAttribute("disabled");
    button.focus();
    expect(button).toHaveFocus();
    fireEvent.click(button);
    // A real key press on the focused button (user-event turns Enter and Space into its click;
    // a bare keydown event does not, so it would prove nothing).
    await user.keyboard("{Enter}");
    await user.keyboard(" ");
    expect(forgetCalls()).toHaveLength(0);

    rerender(<ForgetHostKeyButton host="vpn.example.com" port={22} armed />);
    expect(button).not.toHaveAttribute("aria-disabled");
    expect(button).toHaveFocus();
    // The same key press now forgets the key, so the one above reached the button.
    await user.keyboard("{Enter}");
    await waitFor(() => {
      expect(forgetCalls()).toEqual([["forget_ssh_host_key", { host: "vpn.example.com", port: 22 }]]);
    });
  });

  // 800x600 measurement: the error snackbar never closes on its own and its stack starts exactly
  // where the SSH form's reveal leaves the button, so it covered the button after a failed forget.
  it("explains a rejected forget on a line under the button, with no snackbar, and keeps the host out of the detail", async () => {
    vi.mocked(invoke).mockRejectedValue("permission denied writing known_hosts for vpn.example.com");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    const onFailed = vi.fn();
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} onFailed={onFailed} />);
    const button = screen.getByRole("button", { name: buttonName() });

    fireEvent.click(button);
    const line = await screen.findByRole("alert");
    expect(line).toHaveTextContent(i18n.t("errors.action.forget_host_key"));
    expect(line).toBeVisible();
    // The one report: no snackbar repeats it.
    expect(screen.getAllByRole("alert")).toEqual([line]);
    expect(button.parentElement).toContainElement(line);
    expect(button.compareDocumentPosition(line) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(button).toHaveAccessibleDescription(i18n.t("errors.action.forget_host_key"));
    expect(onFailed).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: i18n.t("errors.copy_details") }));
    await waitFor(() => {
      expect(writeText).toHaveBeenCalled();
    });
    const copied = String(writeText.mock.calls[0][0]);
    expect(copied).toContain("permission denied");
    expect(copied).not.toContain("vpn.example.com");
  });

  it.each(["ru", "en"])("words the failure line in the UI language (%s)", async (lng) => {
    await i18n.changeLanguage(lng);
    vi.mocked(invoke).mockRejectedValue("IO");
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    fireEvent.click(screen.getByRole("button", { name: buttonName() }));
    expect(await screen.findByRole("alert")).toHaveTextContent(i18n.t("errors.action.forget_host_key"));
  });

  it("keeps the failure line through the next try, shows it only for its server and drops it once the key is forgotten", async () => {
    vi.mocked(invoke).mockRejectedValueOnce("IO");
    const { rerender } = render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    const button = screen.getByRole("button", { name: buttonName() });
    fireEvent.click(button);
    await screen.findByRole("alert");

    rerender(<ForgetHostKeyButton host="other.example.net" port={22} />);
    expect(screen.queryByRole("alert")).toBeNull();
    rerender(<ForgetHostKeyButton host="vpn.example.com" port={2222} />);
    expect(screen.queryByRole("alert")).toBeNull();
    rerender(<ForgetHostKeyButton host=" vpn.example.com " port={22} />);
    const first = screen.getByRole("alert");
    expect(first).toBeVisible();

    // A repeated failure: the line stays while the try runs, then a new one is announced.
    let fail: () => void = () => {};
    vi.mocked(invoke).mockImplementationOnce(
      () =>
        new Promise<void>((_resolve, reject) => {
          fail = () => reject("IO");
        }),
    );
    fireEvent.click(button);
    await waitFor(() => {
      expect(button).toBeDisabled();
    });
    expect(screen.getByRole("alert")).toBe(first);
    fail();
    await waitFor(() => {
      expect(screen.getByRole("alert")).not.toBe(first);
    });

    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    fireEvent.click(button);
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
    expect(button).not.toHaveAttribute("aria-describedby");
  });

  it("is armed unless told otherwise", () => {
    render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    expect(screen.getByRole("button", { name: buttonName() })).not.toHaveAttribute("aria-disabled");
  });

  // UAT 38 (owner, gmql6u): the button could be pressed again after the key was already forgotten.
  it("locks after a successful forget for that server and says the key is forgotten", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    const { rerender } = render(<ForgetHostKeyButton host="vpn.example.com" port={22} />);
    fireEvent.click(screen.getByRole("button", { name: buttonName() }));

    const done = await screen.findByRole("button", { name: i18n.t("server.forgetHostKey.forgotten") });
    expect(done).toBeVisible();
    expect(done).toHaveAttribute("aria-disabled", "true");
    fireEvent.click(done);
    await waitFor(() => {
      expect(forgetCalls()).toHaveLength(1);
    });

    // Another server is a new question: the button is usable again.
    rerender(<ForgetHostKeyButton host="other.example.com" port={22} />);
    const again = screen.getByRole("button", { name: buttonName() });
    expect(again).toBeEnabled();
    expect(again).not.toHaveAttribute("aria-disabled");
  });

  it("sends the trimmed host", async () => {
    vi.mocked(invoke).mockResolvedValue(undefined);
    render(<ForgetHostKeyButton host="  vpn.example.com " port={2222} />);
    fireEvent.click(screen.getByRole("button", { name: buttonName() }));
    await waitFor(() => {
      expect(forgetCalls()).toEqual([["forget_ssh_host_key", { host: "vpn.example.com", port: 2222 }]]);
    });
  });
});
