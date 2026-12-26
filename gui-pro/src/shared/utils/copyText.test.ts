import { describe, it, expect, vi, afterEach } from "vitest";
import { copyText } from "./copyText";

describe("copyText", () => {
  const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");

  const stubCommand = (impl: (command: string) => boolean) => {
    const execCommand = vi.fn(impl);
    Object.defineProperty(document, "execCommand", { value: execCommand, configurable: true });
    return execCommand;
  };

  const stubClipboard = (writeText: (text: string) => Promise<void>) => {
    const spy = vi.fn(writeText);
    Object.defineProperty(navigator, "clipboard", { value: { writeText: spy }, configurable: true });
    return spy;
  };

  afterEach(() => {
    delete (document as unknown as { execCommand?: unknown }).execCommand;
    if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard);
    else delete (navigator as unknown as { clipboard?: unknown }).clipboard;
    document.body.innerHTML = "";
  });

  it("copies with the copy command and skips the async API when the command works", async () => {
    let copied = "";
    const execCommand = stubCommand(() => {
      copied = (document.activeElement as HTMLTextAreaElement).value;
      return true;
    });
    const writeText = stubClipboard(() => Promise.resolve());
    await expect(copyText("detail")).resolves.toBe(true);
    expect(execCommand).toHaveBeenCalledWith("copy");
    expect(copied).toBe("detail");
    expect(writeText).not.toHaveBeenCalled();
  });

  // The webview can deny the async API ("Write permission denied") while the command works,
  // and a webview without the command still has the async API.
  it("falls back to the async API when the copy command fails", async () => {
    stubCommand(() => false);
    const writeText = stubClipboard(() => Promise.resolve());
    await expect(copyText("detail")).resolves.toBe(true);
    expect(writeText).toHaveBeenCalledWith("detail");
  });

  it("falls back to the async API when the copy command is missing", async () => {
    const writeText = stubClipboard(() => Promise.resolve());
    await expect(copyText("detail")).resolves.toBe(true);
    expect(writeText).toHaveBeenCalledWith("detail");
  });

  it("reports a failure when both ways fail", async () => {
    stubCommand(() => false);
    stubClipboard(() => Promise.reject(new Error("Write permission denied")));
    await expect(copyText("detail")).resolves.toBe(false);
  });

  it("reports a failure when reading the clipboard throws", async () => {
    stubCommand(() => false);
    Object.defineProperty(navigator, "clipboard", {
      get() { throw new Error("no clipboard"); },
      configurable: true,
    });
    await expect(copyText("detail")).resolves.toBe(false);
  });

  it("removes its hidden text area and gives focus back", async () => {
    const button = document.createElement("button");
    document.body.appendChild(button);
    button.focus();
    let hidden: string | null = null;
    stubCommand(() => {
      hidden = (document.activeElement as HTMLElement).getAttribute("aria-hidden");
      return true;
    });
    await copyText("detail");
    expect(hidden).toBe("true");
    expect(document.querySelector("textarea")).toBeNull();
    expect(document.activeElement).toBe(button);
  });
});
