import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { __resetDnsFlagsStoreForTests } from "../../shared/hooks/useDnsFlags";
import { AdguardDnsHint } from "./AdguardDnsHint";

const { listenMock } = vi.hoisted(() => ({ listenMock: vi.fn() }));

vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock, emit: vi.fn() }));

let handlers = new Map<string, (event: { payload: unknown }) => void>();

async function fire(payload: unknown) {
  await act(async () => {
    handlers.get("vpn-adguard-dns")?.({ payload });
  });
}

const TEXT =
  "DNS-защита AdGuard отвечает вместо VPN, поэтому список «Напрямую» может работать неточно. Выключите её в AdGuard";

describe("AdguardDnsHint", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    handlers = new Map();
    __resetDnsFlagsStoreForTests();
    i18n.changeLanguage("ru");
    listenMock.mockImplementation(async (name: string, handler: (event: { payload: unknown }) => void) => {
      handlers.set(name, handler);
      return vi.fn();
    });
  });

  it("listens on its own channel, politely says who answers, and goes away when names are seen again", async () => {
    render(<AdguardDnsHint status="connected" />);
    await act(async () => {});
    expect(listenMock).toHaveBeenCalledWith("vpn-adguard-dns", expect.any(Function));
    expect(screen.queryByRole("status")).not.toBeInTheDocument();

    await fire({ active: true });
    expect(screen.getByRole("status")).toBeVisible();
    expect(screen.getByText(TEXT)).toBeVisible();

    await fire({ active: false });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  it("is hidden outside a connected session and does not come back with the next one", async () => {
    const { rerender } = render(<AdguardDnsHint status="connected" />);
    await act(async () => {});
    await fire({ active: true });

    rerender(<AdguardDnsHint status="reconnecting" />);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    rerender(<AdguardDnsHint status="connected" />);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  it("closes on every panel at once", async () => {
    render(<AdguardDnsHint status="connected" />);
    render(<AdguardDnsHint status="connected" />);
    await act(async () => {});
    await fire({ active: true });
    expect(screen.getAllByText(TEXT)).toHaveLength(2);

    await userEvent.click(screen.getAllByRole("button")[0]);
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  it("stays closed for good once the user closes it", async () => {
    const { unmount } = render(<AdguardDnsHint status="connected" />);
    await act(async () => {});
    await fire({ active: true });
    await userEvent.click(screen.getByRole("button"));
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
    unmount();
    __resetDnsFlagsStoreForTests(); // a new start of the app

    render(<AdguardDnsHint status="connected" />);
    await act(async () => {});
    await fire({ active: true });
    expect(screen.queryByText(TEXT)).not.toBeInTheDocument();
  });

  it("speaks English when the language is English", async () => {
    i18n.changeLanguage("en");
    render(<AdguardDnsHint status="connected" />);
    await act(async () => {});
    await fire({ active: true });
    expect(screen.getByText(/AdGuard's DNS protection answers instead of the VPN/)).toBeVisible();
  });
});
