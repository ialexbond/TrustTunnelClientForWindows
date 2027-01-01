import { describe, it, expect, vi, beforeEach, type Mock } from "vitest";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import {
  MtProtoUpgradeNotice,
  MtProtoUpgradeNoticeConnected,
} from "./MtProtoUpgradeNotice";
import {
  useMtProtoState,
  type MtProtoState,
  type MtProtoStatus,
  type SshParams,
} from "./useMtProtoState";

// D-29: the activity log must never receive the tg:// link or the secret.
const activityLogSpy = vi.fn();
vi.mock("../../shared/hooks/useActivityLog", () => ({
  useActivityLog: () => ({ log: activityLogSpy }),
}));

const mockInvoke = vi.mocked(invoke) as unknown as Mock;
const mockListen = vi.mocked(listen) as unknown as Mock;

const SSH: SshParams = {
  host: "203.0.113.7",
  port: 22,
  user: "root",
  password: "ssh-pass-Q9",
  keyPath: "",
};

const SECRET = "ee00112233445566778899aabbccddeeff";
const LINK = `tg://proxy?server=203.0.113.7&port=8443&secret=${SECRET}`;

function status(over?: Partial<MtProtoStatus>): MtProtoStatus {
  return {
    installed: true,
    active: true,
    port: 8443,
    secret: SECRET,
    proxy_link: LINK,
    managedByUs: true,
    legacyMtproxy: false,
    telemtVersion: "3.0.0",
    fixState: "unknown",
    fixReason: null,
    needsUpgrade: true,
    tlsDomain: "example.org",
    mtprotoOn: true,
    web: { on: false, link: null, block: null, needs: [], lost: null },
    ...over,
  };
}

const serverChanged = vi.fn();

function Harness() {
  const push = useSnackBar();
  const state = useMtProtoState(SSH, push, serverChanged);
  return <MtProtoUpgradeNoticeConnected state={state} />;
}

let stepHandler: ((e: { payload: { step: string; status: string } }) => void) | null = null;
let pending: { resolve: (v: MtProtoStatus) => void; reject: (e: unknown) => void } | null = null;

/** The next mtproto_upgrade call stays open until the test settles it. */
function holdUpgrade() {
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === "mtproto_get_status") return Promise.resolve(status());
    if (cmd === "mtproto_upgrade") {
      return new Promise<MtProtoStatus>((resolve, reject) => {
        pending = { resolve, reject };
      });
    }
    return Promise.resolve(null);
  });
}

function failUpgrade(code: string) {
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === "mtproto_get_status") return Promise.resolve(status());
    if (cmd === "mtproto_upgrade") return Promise.reject(code);
    if (cmd === "mtproto_reinstall_clean") return Promise.resolve(status({ needsUpgrade: false }));
    return Promise.resolve(null);
  });
}

beforeEach(() => {
  vi.clearAllMocks();
  activityLogSpy.mockClear();
  localStorage.clear();
  stepHandler = null;
  pending = null;
  void i18n.changeLanguage("ru");
  mockListen.mockImplementation(async (name: string, cb: typeof stepHandler) => {
    if (name === "mtproto-upgrade-step") stepHandler = cb;
    return () => {};
  });
});

async function clickUpgrade() {
  const button = await screen.findByRole("button", { name: "Обновить прокси" });
  await act(async () => {
    fireEvent.click(button);
  });
}

// Owner rule 10 (2026-11-12): one short body under either title.
const BODY = "Порт, ключ и ссылки tg:// не изменятся.";

describe("MtProtoUpgradeNotice: title follows the reason (G-39-15, owner rule 10)", () => {
  it("fix reason (and no reason): «Доступно исправление подключения» with the one body", () => {
    const { unmount } = render(<MtProtoUpgradeNotice variant="card" reason="fix" onAction={() => {}} />);
    expect(screen.getByText("Доступно исправление подключения")).toBeVisible();
    expect(screen.getByText(BODY)).toBeVisible();
    unmount();
    render(<MtProtoUpgradeNotice variant="card" onAction={() => {}} />);
    expect(screen.getByText("Доступно исправление подключения")).toBeVisible();
    expect(screen.getByText(BODY)).toBeVisible();
  });

  it("version reason: «Доступна новая версия прокси» with the same body", () => {
    render(<MtProtoUpgradeNotice variant="card" reason="version" onAction={() => {}} />);
    expect(screen.getByText("Доступна новая версия прокси")).toBeVisible();
    expect(screen.getByText(BODY)).toBeVisible();
    expect(screen.queryByText("Доступно исправление подключения")).not.toBeInTheDocument();
  });

  it("the offer never calls the version «проверенная»", () => {
    render(<MtProtoUpgradeNotice variant="card" reason="version" onAction={() => {}} />);
    expect(screen.getByTestId("mtproto-upgrade-notice")).not.toHaveTextContent(/провер/i);
  });

  it("English: the version title and the body are proofread", async () => {
    await i18n.changeLanguage("en");
    render(<MtProtoUpgradeNotice variant="card" reason="version" onAction={() => {}} />);
    expect(screen.getByText("A new proxy version is available")).toBeVisible();
    expect(
      screen.getByText("The port, key and tg:// links stay the same."),
    ).toBeVisible();
    await i18n.changeLanguage("ru");
  });

  it("the connected notice asks for the version reason when the fix already works", () => {
    const base = {
      upgradeBusy: false,
      anyBusy: false,
      upgradeStep: null,
      upgradeFailure: null,
      upgrade: vi.fn(),
      forceReinstall: vi.fn(),
    };
    const { unmount } = render(
      <MtProtoUpgradeNoticeConnected state={{ ...base, status: status({ fixState: "on" }) } as unknown as MtProtoState} />,
    );
    expect(screen.getByText("Доступна новая версия прокси")).toBeVisible();
    unmount();
    for (const fixState of ["off", "not_applied", "unknown"] as const) {
      const view = render(
        <MtProtoUpgradeNoticeConnected state={{ ...base, status: status({ fixState }) } as unknown as MtProtoState} />,
      );
      expect(screen.getByText("Доступно исправление подключения")).toBeVisible();
      view.unmount();
    }
  });
});

describe("MtProtoUpgradeNotice: one box, one column (G-39-15)", () => {
  // 39-UI-SPEC C3 (G-39-44): the title has its own full-width row; the description and the
  // one button share the row below it, the button after the text, centred on it.
  it("offer: the title is on its own row; «Обновить прокси» sits after the description in the row below", () => {
    render(<MtProtoUpgradeNotice variant="card" onAction={() => {}} />);
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box.className).toContain("flex-col");
    const [titleRow, textRow] = Array.from(box.children) as HTMLElement[];
    const title = screen.getByText("Доступно исправление подключения");
    const body = screen.getByText(BODY);
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    expect(titleRow.contains(title)).toBe(true);
    expect(titleRow.contains(button)).toBe(false);
    expect(titleRow.contains(body)).toBe(false);
    expect(titleRow.querySelector("svg")).not.toBeNull();
    expect(textRow.contains(body) && textRow.contains(button)).toBe(true);
    expect(textRow.contains(title)).toBe(false);
    expect(body.compareDocumentPosition(button) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(textRow.className).toContain("items-center");
    // Nothing else under the rows while idle: no actions row, no progress.
    expect(box.children).toHaveLength(2);
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
  });

  it("offer: the title of a new version is on a row that holds no button", () => {
    render(<MtProtoUpgradeNotice variant="card" reason="version" onAction={() => {}} />);
    const title = screen.getByText("Доступна новая версия прокси");
    const row = title.parentElement as HTMLElement;
    expect(within(row).queryByRole("button")).not.toBeInTheDocument();
    expect(row).toBe(screen.getByTestId("mtproto-upgrade-notice").firstElementChild);
  });

  it("busy: the description stays; the bar and its step label are the last row, under the text and the button", () => {
    render(
      <MtProtoUpgradeNotice variant="card" busy progress={0.4} stepLabel="Сохраняем копию" onAction={() => {}} />,
    );
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box).toHaveAttribute("aria-busy", "true");
    expect(screen.getByText("Доступно исправление подключения")).toBeVisible();
    const body = screen.getByText(BODY);
    expect(body).toBeVisible();
    const bar = screen.getByRole("progressbar");
    expect(bar).toHaveAttribute("aria-valuenow", "40");
    expect(body.compareDocumentPosition(bar) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(box.children).toHaveLength(3);
    const last = box.lastElementChild as HTMLElement;
    expect(last.contains(bar)).toBe(true);
    expect(within(last).getByText("Сохраняем копию")).toBeVisible();
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    expect((box.children[1] as HTMLElement).contains(button)).toBe(true);
    expect(button).toHaveAttribute("aria-busy", "true");
    expect(button.querySelector("svg.animate-spin")).not.toBeNull();
  });

  it("busy: starting the run keeps the title row and the text row as they were; the bar is added below", () => {
    const { rerender } = render(<MtProtoUpgradeNotice variant="card" onAction={() => {}} />);
    const box = screen.getByTestId("mtproto-upgrade-notice");
    const titleRow = box.children[0] as HTMLElement;
    const textRow = box.children[1] as HTMLElement;
    const title = screen.getByText("Доступно исправление подключения");
    const body = screen.getByText(BODY);
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    const titleRowHtml = titleRow.outerHTML;
    const descriptionHtml = textRow.firstElementChild?.outerHTML;
    rerender(
      <MtProtoUpgradeNotice variant="card" busy progress={0.1} stepLabel="Проверяем файл" onAction={() => {}} />,
    );
    expect(box.children[0]).toBe(titleRow);
    expect(box.children[1]).toBe(textRow);
    expect(titleRow.outerHTML).toBe(titleRowHtml);
    expect(screen.getByText("Доступно исправление подключения")).toBe(title);
    expect(screen.getByText(BODY)).toBe(body);
    expect(screen.getByRole("button", { name: "Обновить прокси" })).toBe(button);
    expect(textRow.children).toHaveLength(2);
    expect(textRow.firstElementChild?.outerHTML).toBe(descriptionHtml);
    expect(box.children).toHaveLength(3);
    // The spinner widens a button; a minimum width (the loading width) keeps the text column, and so
    // the wrapping of the description, the same when the run starts.
    expect(button.className).toContain("min-w-[10.5rem]");
  });

  it("busy: the bar sits on the tinted surface so its unfilled track is visible (owner rule 9)", () => {
    render(<MtProtoUpgradeNotice variant="card" busy progress={0.4} stepLabel="Сохраняем копию" onAction={() => {}} />);
    const bar = screen.getByRole("progressbar");
    expect(bar.className).toContain("--color-progress-track-tinted");
    expect(bar.className).not.toContain("--color-bg-elevated");
  });

  it("busy: «Обновить прокси» is disabled and dimmed like a disabled button, with no full-opacity override", () => {
    render(<MtProtoUpgradeNotice variant="card" busy onAction={() => {}} />);
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    expect(button).toBeDisabled();
    expect(button).toHaveAttribute("aria-busy", "true");
    expect(button.className).toContain("disabled:opacity-[var(--opacity-disabled)]");
    expect(button.className).not.toMatch(/(^|\s)(disabled:)?opacity-(100|\[1\])/);
  });

  it("busy: the pressed button does not start a second update", () => {
    const onAction = vi.fn();
    render(<MtProtoUpgradeNotice variant="card" busy onAction={onAction} />);
    fireEvent.click(screen.getByRole("button", { name: "Обновить прокси" }));
    expect(onAction).not.toHaveBeenCalled();
  });
});

describe("MtProtoUpgradeNotice: actions sit on the right (owner rule 4)", () => {
  const rowOf = (name: string) => screen.getByRole("button", { name }).parentElement as HTMLElement;

  it("the offer: the one button is the right-hand cell of the text row, which is the last row of the idle box", () => {
    render(<MtProtoUpgradeNotice variant="card" onAction={() => {}} />);
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    const box = screen.getByTestId("mtproto-upgrade-notice");
    const row = box.children[1] as HTMLElement;
    expect(row.lastElementChild).toBe(button.parentElement);
    expect(button.parentElement?.className).toContain("shrink-0");
    expect(box.lastElementChild).toBe(row);
  });

  it("the busy box keeps the button in the text row", () => {
    render(<MtProtoUpgradeNotice variant="card" busy onAction={() => {}} />);
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect((box.children[1] as HTMLElement).contains(screen.getByRole("button", { name: "Обновить прокси" }))).toBe(true);
  });

  it.each([
    ["restore_failed without detail", { kind: "restore_failed", detail: "" }],
    ["restored without detail", { kind: "restored", partKey: "restart", detail: "" }],
    ["unchanged without detail", { kind: "unchanged", partKey: "download", detail: "" }],
    ["connection_lost without detail", { kind: "connection_lost", partKey: "connection", detail: "" }],
  ] as const)("failure %s: the one button sits in the text row, under the title row", (_name, failure) => {
    render(<MtProtoUpgradeNotice variant="card" failure={failure} onAction={() => {}} />);
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box.children).toHaveLength(2);
    expect((box.children[1] as HTMLElement).contains(screen.getByRole("button", { name: "Обновить прокси" }))).toBe(true);
    expect((box.children[0] as HTMLElement).querySelector("button")).toBeNull();
  });

  it.each([
    ["fix_only", { kind: "fix_only", partKey: "fix", detail: "d" }],
    ["restore_failed", { kind: "restore_failed", detail: "boom" }],
    ["connection_lost", { kind: "connection_lost", partKey: "connection", detail: "x" }],
    ["restored", { kind: "restored", partKey: "restart", detail: "d" }],
    ["unchanged", { kind: "unchanged", partKey: "download", detail: "d" }],
  ] as const)("failure %s with two or more buttons: a right-aligned row under the text", (_name, failure) => {
    render(<MtProtoUpgradeNotice variant="card" failure={failure} onAction={() => {}} onForce={() => {}} />);
    const box = screen.getByTestId("mtproto-upgrade-notice");
    const row = screen.getByRole("button", { name: "Обновить прокси" }).parentElement as HTMLElement;
    expect(row.className).toContain("justify-end");
    expect(row.className).toContain("flex-wrap");
    expect(box.lastElementChild).toBe(row);
    // Title row, description row without a button, then the button row.
    expect(box.children).toHaveLength(3);
    expect((box.children[0] as HTMLElement).contains(row)).toBe(false);
    expect((box.children[1] as HTMLElement).querySelector("button")).toBeNull();
    for (const button of within(row).getAllByRole("button")) expect(button.parentElement).toBe(row);
  });

  it("the forced button and the copy button share the right-aligned row of the retry", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "fix_only", partKey: "fix", detail: "d" }}
        onAction={() => {}}
        onForce={() => {}}
      />,
    );
    const row = rowOf("Обновить прокси");
    expect(row.className).toContain("justify-end");
    expect(within(row).getByRole("button", { name: "Обновить прокси принудительно" })).toBeVisible();
    expect(within(row).getByRole("button", { name: "Скопировать подробности" })).toBeVisible();
  });
});

describe("MtProtoUpgradeNotice: every failure is one box without a banner (G-39-16)", () => {
  const noBanner = () => {
    expect(screen.getAllByTestId("mtproto-upgrade-notice")).toHaveLength(1);
    expect(screen.queryByTestId("mtproto-upgrade-failure")).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-upgrade-force-offer")).not.toBeInTheDocument();
  };

  it("restored: title plus the part sentence, and the retry button", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "restored", partKey: "restart", detail: "" }}
        onAction={() => {}}
      />,
    );
    noBanner();
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(within(box).getByText("Обновление не удалось")).toBeVisible();
    expect(box).toHaveTextContent(
      "Прокси не запустился после обновления, и приложение вернуло прежнюю версию. Порт, ключ и ссылки не изменились.",
    );
    expect(within(box).getByRole("button", { name: "Обновить прокси" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Обновить прокси принудительно" })).not.toBeInTheDocument();
  });

  it("unchanged: «Обновление не начато» and the part sentence, never the restored claim", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "unchanged", partKey: "download", detail: "" }}
        onAction={() => {}}
      />,
    );
    noBanner();
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(within(box).getByText("Обновление не начато")).toBeVisible();
    expect(box).toHaveTextContent(
      "Не удалось получить или проверить файл обновления. Сервер и прокси не изменены. Повторите позже.",
    );
    expect(box).not.toHaveTextContent("вернулся к прежней работе");
  });

  it("fix_only: the fix-only story with both buttons; the forced one calls onForce", () => {
    const onForce = vi.fn();
    const onAction = vi.fn();
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "fix_only", partKey: "fix", detail: "d" }}
        onAction={onAction}
        onForce={onForce}
      />,
    );
    noBanner();
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(within(box).getByText("Исправление не применилось")).toBeVisible();
    expect(box).toHaveTextContent("Прокси вернулся к прежней работе, ссылки не изменились.");
    fireEvent.click(within(box).getByRole("button", { name: "Обновить прокси" }));
    expect(onAction).toHaveBeenCalledTimes(1);
    fireEvent.click(within(box).getByRole("button", { name: "Обновить прокси принудительно" }));
    expect(onForce).toHaveBeenCalledTimes(1);
    expect(within(box).getByRole("button", { name: "Скопировать подробности" })).toBeVisible();
  });

  it("fix_only without an onForce handler offers no forced button", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "fix_only", partKey: "fix", detail: "" }}
        onAction={() => {}}
      />,
    );
    expect(screen.queryByRole("button", { name: "Обновить прокси принудительно" })).not.toBeInTheDocument();
  });

  it("restore_failed: error colouring through the status-error tokens, the restore sentence, retry and copy", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "restore_failed", detail: "boom" }}
        onAction={() => {}}
        onForce={() => {}}
      />,
    );
    noBanner();
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box.style.background).toBe("var(--color-status-error-bg)");
    expect(box.style.borderColor).toBe("var(--color-status-error-border)");
    expect(within(box).getByText("Прежний прокси не вернулся")).toBeVisible();
    expect(box).toHaveTextContent(
      "Не удалось автоматически вернуть прежний прокси. Его копия осталась на сервере: нажмите «Обновить прокси», и приложение сначала вернёт её.",
    );
    expect(within(box).getByRole("button", { name: "Обновить прокси" })).toBeEnabled();
    expect(within(box).getByRole("button", { name: "Скопировать подробности" })).toBeVisible();
    expect(screen.queryByRole("button", { name: "Обновить прокси принудительно" })).not.toBeInTheDocument();
  });

  it("keeps the test id and the «Обновить прокси» button in idle, busy and every failure (the modal relies on both)", () => {
    const failures = [
      null,
      { kind: "restored", partKey: "verify", detail: "" },
      { kind: "unchanged", partKey: "config", detail: "" },
      { kind: "fix_only", partKey: "fix", detail: "" },
      { kind: "restore_failed", detail: "" },
      { kind: "connection_lost", partKey: "connection", detail: "" },
    ] as const;
    for (const failure of failures) {
      const { unmount } = render(
        <MtProtoUpgradeNotice variant="card" failure={failure} onAction={() => {}} onForce={() => {}} />,
      );
      const box = screen.getByTestId("mtproto-upgrade-notice");
      expect(within(box).getByRole("button", { name: "Обновить прокси" })).toBeVisible();
      unmount();
    }
    render(<MtProtoUpgradeNotice variant="card" busy onAction={() => {}} />);
    expect(
      within(screen.getByTestId("mtproto-upgrade-notice")).getByRole("button", { name: "Обновить прокси" }),
    ).toBeVisible();
  });
});

// ─── Phase 39-43 (G-39-16): a cut connection is one honest box ───

describe("MtProtoUpgradeNotice: lost connection", () => {
  it("shows one box with the cut-connection story, the retry button and the copy button, and no forced reinstall", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "connection_lost", partKey: "connection", detail: "channel closed" }}
        onAction={() => {}}
        onForce={() => {}}
      />,
    );
    const boxes = screen.getAllByTestId("mtproto-upgrade-notice");
    expect(boxes).toHaveLength(1);
    const box = boxes[0];
    expect(within(box).getByText("Связь с сервером прервалась")).toBeVisible();
    expect(box).toHaveTextContent("Прокси вернулся к прежней работе");
    expect(within(box).getByRole("button", { name: "Обновить прокси" })).toBeEnabled();
    expect(within(box).getByRole("button", { name: "Скопировать подробности" })).toBeVisible();
    expect(screen.queryByTestId("mtproto-upgrade-force-offer")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Обновить прокси принудительно" })).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("no detail: no copy button", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "connection_lost", partKey: "connection", detail: "" }}
        onAction={() => {}}
      />,
    );
    expect(screen.queryByRole("button", { name: "Скопировать подробности" })).not.toBeInTheDocument();
  });

  it("a failed restore after a cut connection says the old proxy did not come back", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "restore_failed", partKey: "connection", detail: "x" }}
        onAction={() => {}}
      />,
    );
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box).toHaveTextContent("Связь с сервером прервалась, и приложение не смогло вернуть прежний прокси");
    expect(within(box).getByRole("button", { name: "Обновить прокси" })).toBeVisible();
  });
});

describe("MtProtoUpgradeNotice", () => {
  it("one click calls mtproto_upgrade once, shows the step progress and the success snack", async () => {
    holdUpgrade();
    render(<Harness />);

    expect(await screen.findByText("Доступно исправление подключения")).toBeVisible();
    expect(screen.getByText(BODY)).toBeVisible();

    await clickUpgrade();

    expect(mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_upgrade")).toHaveLength(1);
    expect(screen.getByTestId("mtproto-upgrade-notice")).toHaveAttribute("aria-busy", "true");

    await act(async () => {
      stepHandler?.({ payload: { step: "backup", status: "running" } });
    });
    expect(
      screen.getByRole("progressbar", { name: "Сохраняем копию текущего прокси" }),
    ).toBeVisible();

    await act(async () => {
      pending?.resolve(status({ needsUpgrade: false, fixState: "on" }));
    });
    // The snackbar fades in, so it is in the document before it is opaque.
    expect(
      await screen.findByText("Прокси обновлён. Порт, ключ и ссылки не изменились."),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
    expect(serverChanged).toHaveBeenCalledTimes(1);
  });

  it("a restart failure restores the old proxy, says so, and offers the update again", async () => {
    failUpgrade("MTPROTO_UPGRADE_FAILED|restart");
    render(<Harness />);
    await clickUpgrade();

    expect(await screen.findByText("Обновление не удалось")).toBeVisible();
    expect(screen.getByTestId("mtproto-upgrade-notice")).toHaveTextContent(
      "Прокси не запустился после обновления, и приложение вернуло прежнюю версию. Порт, ключ и ссылки не изменились.",
    );
    expect(screen.getByRole("button", { name: "Обновить прокси" })).toBeVisible();
    expect(screen.queryByText(/MTPROTO_UPGRADE/)).not.toBeInTheDocument();
  });

  it("a failure before any change says the server is unchanged", async () => {
    failUpgrade("MTPROTO_UPGRADE_FAILED|download");
    render(<Harness />);
    await clickUpgrade();

    expect(await screen.findByText("Обновление не начато")).toBeVisible();
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box).toHaveTextContent(
      "Не удалось получить или проверить файл обновления. Сервер и прокси не изменены. Повторите позже.",
    );
    expect(box).not.toHaveTextContent("вернулся к прежней работе");
  });

  it("a fix-only failure offers the forced update, which asks first and runs only on confirm", async () => {
    failUpgrade("MTPROTO_UPGRADE_FIX_FAILED");
    render(<Harness />);
    await clickUpgrade();

    expect(await screen.findByText("Исправление не применилось")).toBeVisible();
    expect(screen.getAllByTestId("mtproto-upgrade-notice")).toHaveLength(1);
    const force = screen.getByRole("button", { name: "Обновить прокси принудительно" });

    // Cancel: nothing runs.
    await act(async () => {
      fireEvent.click(force);
    });
    expect(await screen.findByText("Обновить принудительно?")).toBeVisible();
    // Owner rule 8: the decline is the dialog's own «Отмена», not a word of the force-update flow.
    expect(screen.queryByRole("button", { name: "Оставить как есть" })).not.toBeInTheDocument();
    const keep = screen.getByRole("button", { name: "Отмена" });
    await waitFor(() => expect(keep).toHaveFocus());
    await act(async () => {
      fireEvent.click(keep);
    });
    expect(mockInvoke.mock.calls.some((c) => c[0] === "mtproto_reinstall_clean")).toBe(false);
    await waitFor(() =>
      expect(screen.queryByText("Обновить принудительно?")).not.toBeInTheDocument(),
    );

    // Confirm: the clean reinstall runs with the current port and domain.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Обновить прокси принудительно" }));
    });
    await screen.findByText("Обновить принудительно?");
    const confirmButtons = screen.getAllByRole("button", { name: "Обновить прокси принудительно" });
    await act(async () => {
      fireEvent.click(confirmButtons[confirmButtons.length - 1]);
    });
    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith(
        "mtproto_reinstall_clean",
        expect.objectContaining({ mtprotoPort: 8443, tlsDomain: "example.org" }),
      ),
    );
  });

  it("a failed restore shows the error box and keeps the one «Обновить прокси» button (gap 2)", async () => {
    failUpgrade("MTPROTO_UPGRADE_RESTORE_FAILED");
    render(<Harness />);
    await clickUpgrade();

    expect(await screen.findByText("Прежний прокси не вернулся")).toBeVisible();
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box).toHaveTextContent(
      "Не удалось автоматически вернуть прежний прокси. Его копия осталась на сервере: нажмите «Обновить прокси», и приложение сначала вернёт её.",
    );
    expect(within(box).getByRole("button", { name: "Скопировать подробности" })).toBeVisible();
    expect(screen.getByRole("button", { name: "Обновить прокси" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Обновить прокси принудительно" })).not.toBeInTheDocument();
  });

  it("the failed-restore box stays when the re-read says the proxy no longer needs the upgrade", async () => {
    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === "mtproto_get_status") {
        return Promise.resolve(mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_upgrade").length > 0
          ? status({ needsUpgrade: false })
          : status());
      }
      if (cmd === "mtproto_upgrade") return Promise.reject("MTPROTO_UPGRADE_RESTORE_FAILED");
      return Promise.resolve(null);
    });
    render(<Harness />);
    await clickUpgrade();
    await screen.findByText("Прежний прокси не вернулся");
    await waitFor(() =>
      expect(mockInvoke.mock.calls.filter((c) => c[0] === "mtproto_get_status").length).toBeGreaterThan(1),
    );
    expect(screen.getByText("Прежний прокси не вернулся")).toBeVisible();
  });

  it("a cut connection shows one box, closes the pool, and leaves the offer to try again", async () => {
    failUpgrade("MTPROTO_UPGRADE_FAILED|connection");
    render(<Harness />);
    await clickUpgrade();

    expect(await screen.findByText("Связь с сервером прервалась")).toBeVisible();
    expect(screen.getAllByTestId("mtproto-upgrade-notice")).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "Обновить прокси принудительно" })).not.toBeInTheDocument();
    expect(mockInvoke).toHaveBeenCalledWith("ssh_drop_connection");
  });

  it("never writes the link or the secret to the activity log", async () => {
    failUpgrade("MTPROTO_UPGRADE_FAILED|restart");
    render(<Harness />);
    await clickUpgrade();
    await screen.findByText("Обновление не удалось");

    const logged = JSON.stringify(activityLogSpy.mock.calls);
    expect(logged).not.toContain(SECRET);
    expect(logged).not.toContain("tg://");
    expect(logged).not.toContain(SSH.password);
  });

  it("the strip variant is a status line that only opens the Service tab", () => {
    const open = vi.fn();
    render(<MtProtoUpgradeNotice variant="strip" onAction={open} />);

    const strip = screen.getByRole("status");
    expect(strip).toHaveTextContent("Доступно обновление прокси для Telegram");
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Открыть «Сервис»" }));
    expect(open).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "Обновить прокси" })).not.toBeInTheDocument();
  });
});

// ─── Phase 39-25 (UI-WR-03): the notice follows the window's busy flag ───

describe("MtProtoUpgradeNotice disabled (UI-WR-03)", () => {
  const spinner = (el: HTMLElement) => el.querySelector("svg.animate-spin");

  it("disabled turns «Обновить прокси» off without the loading look", () => {
    render(<MtProtoUpgradeNotice variant="card" disabled onAction={() => {}} />);
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    expect(button).toBeDisabled();
    expect(spinner(button)).toBeNull();
  });

  it("disabled also turns the forced update off", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        disabled
        failure={{ kind: "fix_only", partKey: "fix", detail: "" }}
        onAction={() => {}}
        onForce={() => {}}
      />,
    );
    expect(screen.getByRole("button", { name: "Обновить прокси принудительно" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Обновить прокси" })).toBeDisabled();
  });

  it("busy keeps the loading look", () => {
    render(<MtProtoUpgradeNotice variant="card" busy onAction={() => {}} />);
    const button = screen.getByRole("button", { name: "Обновить прокси" });
    expect(button).toBeDisabled();
    expect(spinner(button)).not.toBeNull();
  });

  it("the strip button stays enabled: it changes nothing", () => {
    render(<MtProtoUpgradeNotice variant="strip" disabled onAction={() => {}} />);
    expect(screen.getByRole("button", { name: "Открыть «Сервис»" })).toBeEnabled();
  });

  it("a failed restore keeps the action button, and disabled applies to it", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        disabled
        failure={{ kind: "restore_failed", detail: "boom" }}
        onAction={() => {}}
      />,
    );
    expect(screen.getByText("Прежний прокси не вернулся")).toBeVisible();
    expect(screen.getByRole("button", { name: "Обновить прокси" })).toBeDisabled();
  });

  // 39-28: an unreadable telemt.toml stops the upgrade before anything changes; the sentence must
  // not claim the update file was the problem.
  it("an unreadable proxy configuration reads as its own sentence, not as a bad update file", () => {
    render(
      <MtProtoUpgradeNotice
        variant="card"
        failure={{ kind: "unchanged", partKey: "config", detail: "" }}
        onAction={() => {}}
      />,
    );
    const box = screen.getByTestId("mtproto-upgrade-notice");
    expect(box).toHaveTextContent(
      "Не удалось прочитать настройки прокси на сервере, поэтому обновление не начато. Прокси работает как раньше.",
    );
    expect(box).not.toHaveTextContent("файл обновления");
  });

  describe("MtProtoUpgradeNoticeConnected", () => {
    function connected(over: Record<string, unknown>) {
      return {
        status: status(),
        upgradeBusy: false,
        anyBusy: false,
        upgradeStep: null,
        upgradeFailure: null,
        upgrade: vi.fn(),
        forceReinstall: vi.fn(),
        ...over,
      } as unknown as MtProtoState;
    }

    it("another running change disables the button", () => {
      render(<MtProtoUpgradeNoticeConnected state={connected({ anyBusy: true })} />);
      const button = screen.getByRole("button", { name: "Обновить прокси" });
      expect(button).toBeDisabled();
      expect(spinner(button)).toBeNull();
    });

    it("the upgrade's own run shows the loading look, not the disabled one", () => {
      render(<MtProtoUpgradeNoticeConnected state={connected({ anyBusy: true, upgradeBusy: true })} />);
      expect(spinner(screen.getByRole("button", { name: "Обновить прокси" }))).not.toBeNull();
    });

    it("nothing running: the button is enabled", () => {
      render(<MtProtoUpgradeNoticeConnected state={connected({})} />);
      expect(screen.getByRole("button", { name: "Обновить прокси" })).toBeEnabled();
    });

    // R2-UI-WR-01: the failed-restore card is about the app-installed proxy on the server.
    describe("the failed-restore card needs an installed app-owned proxy (R2-UI-WR-01)", () => {
      const restoreFailed = { kind: "restore_failed", detail: "MTPROTO_UPGRADE_RESTORE_FAILED" };

      it("an installed proxy of the app: the card and its button show even when not due", () => {
        render(
          <MtProtoUpgradeNoticeConnected
            state={connected({
              status: status({ needsUpgrade: false }),
              upgradeFailure: restoreFailed,
            })}
          />,
        );
        expect(screen.getByText("Прежний прокси не вернулся")).toBeVisible();
        expect(screen.getByRole("button", { name: "Обновить прокси" })).toBeEnabled();
      });

      it("no proxy on the server: nothing renders", () => {
        render(
          <MtProtoUpgradeNoticeConnected
            state={connected({
              status: status({ installed: false, active: false, managedByUs: false, needsUpgrade: false }),
              upgradeFailure: restoreFailed,
            })}
          />,
        );
        expect(screen.queryByTestId("mtproto-upgrade-notice")).not.toBeInTheDocument();
        expect(screen.queryByText("Прежний прокси не вернулся")).not.toBeInTheDocument();
        expect(screen.queryByRole("button", { name: "Обновить прокси" })).not.toBeInTheDocument();
      });

      it("a proxy the app did not install: nothing renders", () => {
        render(
          <MtProtoUpgradeNoticeConnected
            state={connected({
              status: status({ managedByUs: false, needsUpgrade: false }),
              upgradeFailure: restoreFailed,
            })}
          />,
        );
        expect(screen.queryByText("Прежний прокси не вернулся")).not.toBeInTheDocument();
        expect(screen.queryByRole("button", { name: "Обновить прокси" })).not.toBeInTheDocument();
      });

      it("the status is not read yet: nothing renders", () => {
        render(
          <MtProtoUpgradeNoticeConnected state={connected({ status: null, upgradeFailure: restoreFailed })} />,
        );
        expect(screen.queryByText("Прежний прокси не вернулся")).not.toBeInTheDocument();
      });

      it("after a failed restore and a successful uninstall the card is gone", async () => {
        let removed = false;
        mockInvoke.mockImplementation((cmd: string) => {
          if (cmd === "mtproto_get_status") {
            return Promise.resolve(
              removed ? status({ installed: false, active: false, managedByUs: false, needsUpgrade: false }) : status(),
            );
          }
          if (cmd === "mtproto_upgrade") return Promise.reject("MTPROTO_UPGRADE_RESTORE_FAILED");
          if (cmd === "mtproto_uninstall") {
            removed = true;
            return Promise.resolve(null);
          }
          return Promise.resolve(null);
        });
        function UninstallHarness() {
          const push = useSnackBar();
          const state = useMtProtoState(SSH, push, serverChanged);
          return (
            <>
              <MtProtoUpgradeNoticeConnected state={state} />
              <button type="button" onClick={() => void state.requestUninstall()}>
                uninstall-now
              </button>
            </>
          );
        }
        render(<UninstallHarness />);
        await clickUpgrade();
        expect(await screen.findByText("Прежний прокси не вернулся")).toBeVisible();
        await act(async () => {
          fireEvent.click(screen.getByRole("button", { name: "uninstall-now" }));
        });
        await screen.findByText("Удалить прокси для Telegram?");
        await act(async () => {
          fireEvent.click(screen.getByRole("button", { name: "Удалить" }));
        });
        await waitFor(() => expect(screen.queryByText("Прежний прокси не вернулся")).not.toBeInTheDocument());
        expect(screen.queryByRole("button", { name: "Обновить прокси" })).not.toBeInTheDocument();
      });
    });
  });
});
