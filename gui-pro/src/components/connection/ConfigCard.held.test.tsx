import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "../../shared/i18n";
import { renderWithProviders } from "../../test/test-utils";
import { ConfigCard } from "./ConfigCard";
import type { ConfigSummary } from "../../shared/hooks/useConfigList";

// 40-14 (S1, S2, D-12..D-14, K6): while the Kill Switch holds the internet closed, the lead card says
// so («Нет связи» / «Интернет закрыт»), offers one «Отключить» that always works, and shows only the
// Wi-Fi hint. The hook module is mocked so the REAL `heldView` still decides when the layout shows.

let mockHeld = false;
vi.mock("../../shared/hooks/useVpnHeld", async (orig) => ({
  ...(await orig<typeof import("../../shared/hooks/useVpnHeld")>()),
  useVpnHeld: () => ({ held: mockHeld }),
}));

const cfg: ConfigSummary = {
  id: "cfg-de-abc12345",
  name: "Германия — Frankfurt",
  host: "de1.example.com",
  display_host: "de1.example.com",
  user: "swift-fox",
  path: "C:/app/TrustTunnel_swift-fox.toml",
  order: 0,
  last_used: true,
};

const HELD_SHORT = "Нет связи";
const HELD_DETAIL = "Интернет закрыт";
const HELD_HINT = "Сервер не отвечает. Чтобы открыть интернет без VPN, нажмите «Отключить»";
const REVERT = { failedName: "Нидерланды", failedPath: "C:/app/nl.toml", name: cfg.name, reason: "sidecar-exit" };

describe("ConfigCard — held layout (40-14)", () => {
  beforeEach(() => {
    mockHeld = false;
    void i18n.changeLanguage("ru");
  });

  it("shows «Нет связи» and «Интернет закрыт» instead of the attempt line, with an enabled «Отключить» even when busy and locked", () => {
    mockHeld = true;
    renderWithProviders(
      <ConfigCard
        config={cfg}
        leadCard
        status="reconnecting"
        busy
        locked
        reconnectProgress={{ attempt: 2, max: 5 }}
        onDisconnect={vi.fn()}
      />,
    );
    expect(screen.getByText(HELD_SHORT)).toBeVisible();
    expect(screen.getByText(HELD_DETAIL)).toBeVisible();
    expect(screen.queryByText(/Попытка/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Отмена" })).not.toBeInTheDocument();
    const disconnect = screen.getByRole("button", { name: "Отключить" });
    expect(disconnect).toBeVisible();
    expect(disconnect).toBeEnabled();
  });

  it("calls onDisconnect once with no dialog, then shows loading and ignores a second press", async () => {
    mockHeld = true;
    const onDisconnect = vi.fn();
    renderWithProviders(
      <ConfigCard config={cfg} leadCard status="reconnecting" busy locked onDisconnect={onDisconnect} />,
    );
    await userEvent.click(screen.getByRole("button", { name: "Отключить" }));
    expect(onDisconnect).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    const pressed = screen.getByRole("button", { name: "Отключить" });
    expect(pressed).toBeDisabled();
    await userEvent.click(pressed);
    expect(onDisconnect).toHaveBeenCalledTimes(1);
  });

  it("swaps the icon for the spinner when pressed: one svg, busy, so the button never grows (40-21)", async () => {
    mockHeld = true;
    renderWithProviders(
      <ConfigCard config={cfg} leadCard status="reconnecting" busy locked onDisconnect={vi.fn()} />,
    );
    await userEvent.click(screen.getByRole("button", { name: "Отключить" }));
    const pressed = screen.getByRole("button", { name: "Отключить" });
    expect(pressed).toHaveAttribute("aria-busy", "true");
    expect(pressed.querySelectorAll("svg")).toHaveLength(1);
  });

  it("shows the Wi-Fi hint as the only banner: the revert notice is not rendered while held", () => {
    mockHeld = true;
    renderWithProviders(
      <ConfigCard config={cfg} leadCard status="reconnecting" revertNotice={REVERT} onDisconnect={vi.fn()} />,
    );
    expect(screen.getByText(HELD_HINT)).toBeVisible();
    expect(screen.queryByTestId("switch-failed-notice")).not.toBeInTheDocument();
  });

  it("shows the same held layout while recovering", () => {
    mockHeld = true;
    renderWithProviders(<ConfigCard config={cfg} leadCard status="recovering" onDisconnect={vi.fn()} />);
    expect(screen.getByText(HELD_SHORT)).toBeVisible();
    expect(screen.getByText(HELD_DETAIL)).toBeVisible();
    expect(screen.getByText(HELD_HINT)).toBeVisible();
    expect(screen.getByRole("button", { name: "Отключить" })).toBeEnabled();
  });

  it("never shows the held layout on a connected card with a stale flag", () => {
    mockHeld = true;
    renderWithProviders(<ConfigCard config={cfg} leadCard status="connected" onDisconnect={vi.fn()} />);
    expect(screen.queryByText(HELD_SHORT)).not.toBeInTheDocument();
    expect(screen.queryByText(HELD_DETAIL)).not.toBeInTheDocument();
    expect(screen.queryByText(HELD_HINT)).not.toBeInTheDocument();
    expect(screen.getByText("Подключен")).toBeVisible();
  });

  it("keeps today's layout without the flag: «Отмена» and the attempt line, no notice", () => {
    renderWithProviders(
      <ConfigCard
        config={cfg}
        leadCard
        status="reconnecting"
        reconnectProgress={{ attempt: 2, max: 5 }}
        revertNotice={REVERT}
        onDisconnect={vi.fn()}
      />,
    );
    expect(screen.getByRole("button", { name: "Отмена" })).toBeVisible();
    expect(screen.getByText(/Попытка/)).toBeVisible();
    expect(screen.queryByText(HELD_SHORT)).not.toBeInTheDocument();
    expect(screen.queryByText(HELD_HINT)).not.toBeInTheDocument();
    expect(screen.getByTestId("switch-failed-notice")).toBeVisible();
  });

  it("leaves a resting card unchanged: «Переключиться» stays", () => {
    mockHeld = true;
    renderWithProviders(
      <ConfigCard config={{ ...cfg, last_used: false }} status="disconnected" activeElsewhere onConnect={vi.fn()} />,
    );
    expect(screen.getByRole("button", { name: "Переключиться" })).toBeVisible();
    expect(screen.queryByText(HELD_SHORT)).not.toBeInTheDocument();
    expect(screen.queryByText(HELD_HINT)).not.toBeInTheDocument();
  });

  it("goes back to the connected layout in the same render when the hold ends by recovery", () => {
    mockHeld = true;
    const { rerender } = renderWithProviders(
      <ConfigCard config={cfg} leadCard status="reconnecting" onDisconnect={vi.fn()} />,
    );
    expect(screen.getByText(HELD_HINT)).toBeVisible();
    mockHeld = false;
    rerender(<ConfigCard config={cfg} leadCard status="connected" onDisconnect={vi.fn()} />);
    expect(screen.getByText("Подключен")).toBeVisible();
    expect(screen.queryByText(HELD_SHORT)).not.toBeInTheDocument();
    expect(screen.queryByText(HELD_HINT)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Отключить" })).toBeEnabled();
  });

  it("resets the pressed state when the hold ends, so a later hold has a fresh enabled button", async () => {
    mockHeld = true;
    const { rerender } = renderWithProviders(
      <ConfigCard config={cfg} leadCard status="reconnecting" onDisconnect={vi.fn()} />,
    );
    await userEvent.click(screen.getByRole("button", { name: "Отключить" }));
    mockHeld = false;
    rerender(<ConfigCard config={cfg} leadCard status="reconnecting" onDisconnect={vi.fn()} />);
    mockHeld = true;
    rerender(<ConfigCard config={cfg} leadCard status="reconnecting" onDisconnect={vi.fn()} />);
    expect(screen.getByRole("button", { name: "Отключить" })).toBeEnabled();
  });
});
