import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import i18n from "../i18n";
import { useDnsWarningGate } from "./useDnsWarningGate";
import { DnsWarningDialog } from "../../components/connection/DnsWarningDialog";
import { activityLogSpy, expectNoSecretLogged, installActivityLogSpy } from "../../test/fixtures";

const invokeMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("./useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const SERVER = "Германия";

function Harness({ proceed, onAddDns }: { proceed: () => void; onAddDns: (id: string) => void }) {
  const { gateConnect, dialogProps } = useDnsWarningGate({ onAddDns });
  return (
    <>
      <button type="button" onClick={() => void gateConnect("a", SERVER, proceed)}>
        go
      </button>
      <DnsWarningDialog {...dialogProps} />
    </>
  );
}

/** get_dns_warning answers `answer`; every other command resolves with nothing. */
function warn(answer: string | null) {
  invokeMock.mockImplementation((cmd: string) =>
    Promise.resolve(cmd === "get_dns_warning" ? answer : undefined),
  );
}

async function press(name: string) {
  fireEvent.click(await screen.findByRole("button", { name }));
}

async function expectClosed() {
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
}

describe("useDnsWarningGate", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockReset();
    installActivityLogSpy();
    i18n.changeLanguage("ru");
  });

  it("proceeds at once and opens nothing when the server has no warning", async () => {
    warn(null);
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(invokeMock).toHaveBeenCalledWith("get_dns_warning", { id: "a" });
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("opens the dialog for router-filter-bypassed and holds the connect back", async () => {
    warn("router-filter-bypassed");
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    const dialog = await screen.findByRole("dialog", { name: "В профиле нет DNS-серверов" });
    expect(dialog).toBeVisible();
    expect(dialog).toHaveTextContent("не из списка «Напрямую»");
    expect(dialog).toHaveTextContent("фильтр DNS на роутере для них работать не будет");
    expect(dialog).not.toHaveTextContent("Сайты могут не открываться");
    expect(proceed).not.toHaveBeenCalled();
  });

  it("«Подключить всё равно» proceeds once and closes", async () => {
    warn("router-filter-bypassed");
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await press("Подключить всё равно");
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    await expectClosed();
    expect(invokeMock).not.toHaveBeenCalledWith("dismiss_dns_warning", expect.anything());
  });

  it("with the box ticked it remembers the choice for that server only, then proceeds", async () => {
    warn("router-filter-bypassed");
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    fireEvent.click(await screen.findByRole("checkbox", { name: "Больше не спрашивать для этого сервера" }));
    await press("Подключить всё равно");
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(invokeMock).toHaveBeenCalledWith("dismiss_dns_warning", { id: "a" });
    const dismissOrder = invokeMock.mock.invocationCallOrder[
      invokeMock.mock.calls.findIndex((c) => c[0] === "dismiss_dns_warning")
    ];
    expect(dismissOrder).toBeLessThan(proceed.mock.invocationCallOrder[0]);
  });

  it("still proceeds when remembering the choice is refused", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "get_dns_warning"
        ? Promise.resolve("router-filter-bypassed")
        : Promise.reject("DNS_WARNING_UNKNOWN_SERVER"),
    );
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    fireEvent.click(await screen.findByRole("checkbox", { name: "Больше не спрашивать для этого сервера" }));
    await press("Подключить всё равно");
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
  });

  it("«Добавить DNS» hands the server to onAddDns, closes and does not connect", async () => {
    warn("router-filter-bypassed");
    const proceed = vi.fn();
    const onAddDns = vi.fn();
    render(<Harness proceed={proceed} onAddDns={onAddDns} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await press("Добавить DNS");
    expect(onAddDns).toHaveBeenCalledWith("a");
    await expectClosed();
    expect(proceed).not.toHaveBeenCalled();
  });

  it("Escape closes the dialog without connecting", async () => {
    warn("router-filter-bypassed");
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await screen.findByRole("dialog");
    fireEvent.keyDown(document, { key: "Escape" });
    await expectClosed();
    expect(proceed).not.toHaveBeenCalled();
  });

  it("a failed read never blocks the connect", async () => {
    invokeMock.mockRejectedValue("boom");
    const proceed = vi.fn();
    render(<Harness proceed={proceed} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    await waitFor(() => expect(proceed).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("says the stronger thing when the system DNS is not changed either", async () => {
    warn("no-dns");
    render(<Harness proceed={vi.fn()} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("Сайты могут не открываться");
    expect(dialog).not.toHaveTextContent("фильтр DNS на роутере");
  });

  it("speaks English when the language is English", async () => {
    i18n.changeLanguage("en");
    warn("router-filter-bypassed");
    render(<Harness proceed={vi.fn()} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    expect(await screen.findByRole("dialog", { name: "The profile has no DNS servers" })).toBeVisible();
    expect(screen.getByRole("button", { name: "Connect anyway" })).toBeVisible();
    expect(screen.getByRole("button", { name: "Add DNS" })).toBeVisible();
  });

  // CONN-DNS-02 is unproven: no text may claim the router's DNS is unavailable under Kill Switch.
  it("keeps the LAN access help free of any claim about the router DNS", () => {
    for (const lng of ["ru", "en"]) {
      const text = i18n.t("tooltips.lan_access_detailed", { lng });
      expect(text).not.toContain("DNS роутера");
      expect(text).not.toContain("router's own DNS");
    }
  });

  it("asks once while a question is open", async () => {
    warn("router-filter-bypassed");
    render(<Harness proceed={vi.fn()} onAddDns={vi.fn()} />);
    const go = screen.getByRole("button", { name: "go" });
    fireEvent.click(go);
    fireEvent.click(go);
    await screen.findByRole("dialog");
    fireEvent.click(go);
    expect(invokeMock.mock.calls.filter((c) => c[0] === "get_dns_warning")).toHaveLength(1);
  });

  it("never lets the server name reach the activity log", async () => {
    warn("router-filter-bypassed");
    render(<Harness proceed={vi.fn()} onAddDns={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "go" }));
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent(SERVER);
    fireEvent.click(screen.getByRole("checkbox", { name: "Больше не спрашивать для этого сервера" }));
    await press("Подключить всё равно");
    await expectClosed();
    expectNoSecretLogged(SERVER);
  });
});
