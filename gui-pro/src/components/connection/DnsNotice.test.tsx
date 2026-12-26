import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { __resetDnsFlagsStoreForTests } from "../../shared/hooks/useDnsFlags";
import { DnsNotice } from "./DnsNotice";

const { listenMock } = vi.hoisted(() => ({ listenMock: vi.fn() }));

vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock, emit: vi.fn() }));

let handlers = new Map<string, (event: { payload: unknown }) => void>();
const unlistenMock = vi.fn();

async function fire(payload: unknown) {
  await act(async () => {
    handlers.get("vpn-dns-notice")?.({ payload });
  });
}

describe("DnsNotice", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    handlers = new Map();
    __resetDnsFlagsStoreForTests();
    i18n.changeLanguage("ru");
    listenMock.mockImplementation(async (name: string, handler: (event: { payload: unknown }) => void) => {
      handlers.set(name, handler);
      return unlistenMock;
    });
  });

  it("listens on the DNS notice channel and shows nothing until it is raised", async () => {
    render(<DnsNotice status="connected" />);
    await act(async () => {});
    expect(listenMock).toHaveBeenCalledWith("vpn-dns-notice", expect.any(Function));
    expect(screen.queryByText("DNS не отвечает: сайты могут не открываться")).not.toBeInTheDocument();
  });

  it("shows the Russian notice while a connected session has it raised, and clears it on the all-clear", async () => {
    render(<DnsNotice status="connected" />);
    await act(async () => {});

    await fire({ active: true });
    expect(await screen.findByText("DNS не отвечает: сайты могут не открываться")).toBeVisible();

    await fire({ active: false });
    expect(screen.queryByText("DNS не отвечает: сайты могут не открываться")).not.toBeInTheDocument();
  });

  it("names AdGuard as the cause when the backend says it runs", async () => {
    render(<DnsNotice status="connected" />);
    await act(async () => {});

    await fire({ active: true, adguard: true });
    expect(
      await screen.findByText(
        "DNS не отвечает. Проверьте, выключена ли DNS-защита в AdGuard",
      ),
    ).toBeVisible();
    expect(screen.queryByText("DNS не отвечает: сайты могут не открываться")).not.toBeInTheDocument();
  });

  it("says that no website answers when nothing has come back through the VPN, then what is left", async () => {
    render(<DnsNotice status="connected" />);
    await act(async () => {});

    await fire({ active: true, adguard: true, no_answer: true });
    const text = "Сайты через этот сервер пока не отвечают. Если так и останется, выберите другой сервер";
    expect(await screen.findByText(text)).toBeVisible();
    expect(screen.queryByText(/DNS не отвечает/)).not.toBeInTheDocument();

    // an answer came, but names are still silent
    await fire({ active: true });
    expect(screen.queryByText(text)).not.toBeInTheDocument();
    expect(screen.getByText("DNS не отвечает: сайты могут не открываться")).toBeVisible();

    await fire({ active: true, no_answer: true });
    await userEvent.click(screen.getByRole("button", { name: "Закрыть" }));
    expect(screen.queryByText(text)).not.toBeInTheDocument();
  });

  it("is still there when its panel comes back after another tab", async () => {
    // the «Подключение» panel stays mounted and keeps the store; the other panels come and go
    render(<DnsNotice status="connected" />);
    const other = render(<DnsNotice status="connected" />);
    await act(async () => {});
    await fire({ active: true });
    other.unmount();

    render(<DnsNotice status="connected" />);
    expect(screen.getAllByText("DNS не отвечает: сайты могут не открываться")).toHaveLength(2);
  });

  it("closes on every panel and shows again only when it is raised again", async () => {
    render(<DnsNotice status="connected" />);
    render(<DnsNotice status="connected" />);
    await act(async () => {});
    await fire({ active: true, adguard: true });
    const text = "DNS не отвечает. Проверьте, выключена ли DNS-защита в AdGuard";
    expect(screen.getAllByText(text)).toHaveLength(2);

    await userEvent.click(screen.getAllByRole("button", { name: "Закрыть" })[0]);
    expect(screen.queryByText(text)).not.toBeInTheDocument();

    await fire({ active: true });
    expect(screen.getAllByText("DNS не отвечает: сайты могут не открываться")).toHaveLength(2);
  });

  it("says it in English when the language is English", async () => {
    i18n.changeLanguage("en");
    render(<DnsNotice status="connected" />);
    await act(async () => {});

    await fire({ active: true });
    expect(await screen.findByText("DNS is not answering: websites may not open")).toBeVisible();
  });

  it("is hidden outside a connected session and does not come back with the next one", async () => {
    const { rerender } = render(<DnsNotice status="connected" />);
    await act(async () => {});
    await fire({ active: true });
    expect(await screen.findByText("DNS не отвечает: сайты могут не открываться")).toBeVisible();

    rerender(<DnsNotice status="reconnecting" />);
    expect(screen.queryByText("DNS не отвечает: сайты могут не открываться")).not.toBeInTheDocument();

    // the next connected session starts clean: the old flag is gone
    rerender(<DnsNotice status="connected" />);
    expect(screen.queryByText("DNS не отвечает: сайты могут не открываться")).not.toBeInTheDocument();
  });

  it("ignores a payload that is not an explicit active flag", async () => {
    render(<DnsNotice status="connected" />);
    await act(async () => {});
    await fire({ active: "yes" });
    await fire({ host: "x" });
    await fire(null);
    expect(screen.queryByText("DNS не отвечает: сайты могут не открываться")).not.toBeInTheDocument();
  });

  it("releases its listener on unmount", async () => {
    const { unmount } = render(<DnsNotice status="connected" />);
    await act(async () => {});
    unmount();
    await act(async () => {});
    expect(unlistenMock).toHaveBeenCalled();
  });
});
