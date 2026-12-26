import { describe, it, expect, vi, beforeEach } from "vitest";
import { createRef, useState } from "react";
import { render, screen, fireEvent, waitFor, within, act } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { renderWithProviders } from "../../test/test-utils";
import { DnsWarningDialog } from "./DnsWarningDialog";
import { ConnectionPanel, type ConnectionPanelHandle } from "./ConnectionPanel";
import type { ConfigSummary } from "../../shared/hooks/useConfigList";
import appSource from "../../App.tsx?raw";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

const SERVER = "Германия";
const CHECKBOX = "Больше не спрашивать для этого сервера";

/** The dialog opened by a trigger button, so focus return can be observed. */
function Opener({
  variant = "router-filter-bypassed",
  onConnectAnyway = vi.fn(),
  onAddDns = vi.fn(),
}: {
  variant?: "router-filter-bypassed" | "no-dns";
  onConnectAnyway?: (dontAskAgain: boolean) => void;
  onAddDns?: () => void;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        trigger
      </button>
      <DnsWarningDialog
        open={open}
        variant={variant}
        serverName={SERVER}
        onConnectAnyway={onConnectAnyway}
        onAddDns={onAddDns}
        onClose={() => setOpen(false)}
      />
    </>
  );
}

async function openDialog() {
  const trigger = screen.getByRole("button", { name: "trigger" });
  trigger.focus();
  fireEvent.click(trigger);
  return screen.findByRole("dialog");
}

describe("DnsWarningDialog", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    i18n.changeLanguage("ru");
  });

  it("is labelled by its title and names the server in the router-filter text", async () => {
    render(<Opener />);
    const dialog = await openDialog();
    const labelledBy = dialog.getAttribute("aria-labelledby");
    expect(labelledBy).toBeTruthy();
    expect(document.getElementById(labelledBy as string)).toHaveTextContent("В профиле нет DNS-серверов");
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(dialog).toHaveTextContent(`У сервера «${SERVER}» включён Kill Switch`);
    expect(dialog).toHaveTextContent("не из списка «Напрямую»");
    expect(dialog).toHaveTextContent("фильтр DNS на роутере для них работать не будет");
    expect(dialog).not.toHaveTextContent("публичн");
  });

  it("renders the stronger variant when the system DNS is left alone too", async () => {
    render(<Opener variant="no-dns" />);
    const dialog = await openDialog();
    expect(dialog).toHaveTextContent(`У сервера «${SERVER}» включён Kill Switch`);
    expect(dialog).toHaveTextContent("Сайты могут не открываться");
    expect(dialog).not.toHaveTextContent("фильтр DNS на роутере");
  });

  it("puts focus on the primary action, not on the close cross", async () => {
    render(<Opener />);
    await openDialog();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Подключить всё равно" })).toHaveFocus(),
    );
  });

  it("keeps Tab inside the dialog and returns focus to the trigger on close", async () => {
    render(<Opener />);
    const dialog = await openDialog();
    const primary = screen.getByRole("button", { name: "Подключить всё равно" });
    await waitFor(() => expect(primary).toHaveFocus());
    // Tab from the last control wraps to the first one (the close cross), never out of the dialog.
    fireEvent.keyDown(primary, { key: "Tab" });
    expect(within(dialog).getByRole("button", { name: i18n.t("buttons.close") })).toHaveFocus();

    fireEvent.click(within(dialog).getByRole("button", { name: i18n.t("buttons.close") }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(screen.getByRole("button", { name: "trigger" })).toHaveFocus();
  });

  it("passes the checkbox to «Подключить всё равно», unticked and ticked", async () => {
    const onConnectAnyway = vi.fn();
    render(<Opener onConnectAnyway={onConnectAnyway} />);
    await openDialog();
    fireEvent.click(screen.getByRole("button", { name: "Подключить всё равно" }));
    expect(onConnectAnyway).toHaveBeenLastCalledWith(false);
    fireEvent.click(screen.getByRole("checkbox", { name: CHECKBOX }));
    expect(screen.getByRole("checkbox", { name: CHECKBOX })).toBeChecked();
    fireEvent.click(screen.getByRole("button", { name: "Подключить всё равно" }));
    expect(onConnectAnyway).toHaveBeenLastCalledWith(true);
  });

  it("starts with the box unticked on every opening", async () => {
    render(<Opener />);
    await openDialog();
    fireEvent.click(screen.getByRole("checkbox", { name: CHECKBOX }));
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await openDialog();
    expect(screen.getByRole("checkbox", { name: CHECKBOX })).not.toBeChecked();
  });

  it("«Добавить DNS» calls onAddDns and nothing else", async () => {
    const onConnectAnyway = vi.fn();
    const onAddDns = vi.fn();
    render(<Opener onConnectAnyway={onConnectAnyway} onAddDns={onAddDns} />);
    await openDialog();
    fireEvent.click(screen.getByRole("button", { name: "Добавить DNS" }));
    expect(onAddDns).toHaveBeenCalledTimes(1);
    expect(onConnectAnyway).not.toHaveBeenCalled();
  });
});

describe("«Добавить DNS» opens the server's edit view", () => {
  const CONFIGS: ConfigSummary[] = [
    { id: "cfg-a", name: "Германия", host: "de1.example.com", display_host: "de1.example.com", user: "swift-fox", path: "C:/app/a.toml", order: 0, last_used: true },
    { id: "cfg-b", name: "Нидерланды", host: "nl1.example.com", display_host: "nl1.example.com", user: "calm-owl", path: "C:/app/b.toml", order: 1, last_used: false },
  ];

  function renderPanel() {
    invokeMock.mockReset();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "list_configs") return Promise.resolve(CONFIGS);
      if (cmd === "read_client_config") return Promise.resolve({ endpoint: {}, listener: { tun: {} } });
      if (cmd === "ping_config_endpoint") return Promise.resolve({ status: "no-data" });
      return Promise.resolve(null);
    });
    const ref = createRef<ConnectionPanelHandle>();
    const onConnect = vi.fn();
    const onSwitchTo = vi.fn();
    renderWithProviders(
      <ConnectionPanel
        ref={ref}
        onImport={vi.fn()}
        status="disconnected"
        activeConfigPath=""
        onConnect={onConnect}
        onDisconnect={vi.fn().mockResolvedValue(undefined)}
        onSwitchTo={onSwitchTo}
        onReconnect={vi.fn().mockResolvedValue(undefined)}
      />,
    );
    return { ref, onConnect, onSwitchTo };
  }

  it("openEdit(path) opens that server's settings and connects nothing", async () => {
    const { ref, onConnect, onSwitchTo } = renderPanel();
    await screen.findByText("Нидерланды");
    act(() => ref.current!.openEdit("C:/app/b.toml"));
    const dialog = await screen.findByRole("dialog", { name: i18n.t("connection.editView.title") });
    expect(dialog).toHaveTextContent("Нидерланды");
    expect(onConnect).not.toHaveBeenCalled();
    expect(onSwitchTo).not.toHaveBeenCalled();
  });

  it("finds the server through another spelling of the same path", async () => {
    const { ref } = renderPanel();
    await screen.findByText("Нидерланды");
    act(() => ref.current!.openEdit("C:\\app\\b.toml"));
    expect(await screen.findByRole("dialog", { name: i18n.t("connection.editView.title") })).toHaveTextContent(
      "Нидерланды",
    );
  });

  it("does nothing for a path the list does not hold", async () => {
    const { ref } = renderPanel();
    await screen.findByText("Нидерланды");
    act(() => ref.current!.openEdit("C:/app/gone.toml"));
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});

describe("every window connect path asks first (source guard)", () => {
  // Built at runtime so this file never matches its own needle.
  const GATE = ["gate", "Connect("].join("");

  /** Text of a top-level `const name = useCallback(...)` in App.tsx, up to the next top-level declaration. */
  function declaration(name: string): string {
    const start = appSource.indexOf(`const ${name} = useCallback(`);
    expect(start, `${name} is declared in App.tsx`).toBeGreaterThan(-1);
    const rest = appSource.slice(start + 1);
    const next = rest.search(/\n {2}(const|function) /);
    return next === -1 ? rest : rest.slice(0, next);
  }

  it("a card's connect and switch, and the HTTP/3 step after a failure, go through the gate", () => {
    expect(declaration("connectPastDnsWarning")).toContain(GATE);
    expect(declaration("handleConnectConfig")).toContain("connectPastDnsWarning(");
    expect(declaration("handleTryHttp3")).toContain("connectPastDnsWarning(");
    // What they lead to has no other callers.
    expect(appSource.match(/\b(?:void|await) performSwitch\(/g)).toHaveLength(2);
    expect(appSource.match(/\benableHttp3AndConnect\(/g)).toHaveLength(1);
  });

  it("handleConnectActive goes through the gate", () => {
    expect(declaration("handleConnectActive")).toContain(GATE);
  });

  it("handleReconnectGuarded, the save-and-reconnect of the live server, goes through the gate", () => {
    expect(declaration("handleReconnectGuarded")).toContain(GATE);
  });

  it("the raw reconnect is called from one place only, the ungated body behind the gated handler", () => {
    // The body forwards the optional server-side step and the before step (D-18, FE-03). Any call of
    // the raw handler is counted, with or without arguments.
    expect(declaration("reconnectNow")).toMatch(/await handleReconnect\(between, before\)/);
    expect(appSource.match(/\bhandleReconnect\(/g)).toHaveLength(1);
  });

  it("the save-and-reconnect consumers receive the gated handler, never the raw one", () => {
    expect(appSource).not.toMatch(/onReconnect[:=]\{?\s*handleReconnect\b(?!Guarded)/);
    expect(appSource.match(/onReconnect=\{handleReconnectGuarded\}/g)?.length).toBeGreaterThanOrEqual(2);
    expect(appSource).toMatch(/onReconnect: handleReconnectGuarded/);
  });

  // Phase 37 puts the unsaved-changes question in front of the gated handler; the handler itself
  // (and so the DNS gate) still runs for every confirmed switch.
  it("the panel's onConnect and onSwitchTo both reach the gated handler", () => {
    const viaSwitchGuard = (prop: string) =>
      new RegExp(`${prop}=\\{\\(path\\) => requestServerSwitch\\(path, \\(\\) => handleConnectConfig\\(path\\)\\)\\}`);
    expect(appSource).toMatch(viaSwitchGuard("onConnect"));
    expect(appSource).toMatch(viaSwitchGuard("onSwitchTo"));
  });

  it("the dialog is rendered once at App level", () => {
    expect(appSource.match(/<DnsWarningDialog /g)).toHaveLength(1);
  });
});
