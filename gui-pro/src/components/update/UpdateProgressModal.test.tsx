import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  act,
  render,
  screen,
  waitFor,
  fireEvent,
  cleanup,
} from "@testing-library/react";
import i18n from "../../shared/i18n";
import { UpdateProgressModal } from "./UpdateProgressModal";

// ─── Tauri API mocks ───────────────────────────────────────
const listeners = new Map<
  string,
  (event: { payload: unknown }) => void
>();
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(
    async (
      eventName: string,
      cb: (event: { payload: unknown }) => void
    ) => {
      listeners.set(eventName, cb);
      return vi.fn(() => listeners.delete(eventName));
    }
  ),
}));

const invokeMock = vi.fn();
/** The lines of the activity log, apart from the commands: a start writes one before its command. */
const logMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, payload?: unknown) =>
    cmd === "write_activity_log" ? Promise.resolve(logMock(payload)) : invokeMock(cmd, payload),
}));

const sshParams = {
  host: "1.2.3.4",
  port: 22,
  user: "root",
  password: "MySecretPassw0rd!",
};

function emit(payload: {
  step: string;
  status: string;
  percent: number;
  message: string;
}) {
  const handler = listeners.get("update-protocol-step");
  if (handler) handler({ payload });
}

describe("UpdateProgressModal", () => {
  beforeEach(async () => {
    cleanup();
    listeners.clear();
    invokeMock.mockReset();
    logMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    await i18n.changeLanguage("ru");
  });

  it("renders active title + linear progress bar при isOpen=true", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    await waitFor(() =>
      expect(screen.getByText(/Обновление протокола/)).toBeInTheDocument()
    );
    const progressbar = screen.getByRole("progressbar");
    expect(progressbar).toHaveAttribute("aria-valuemin", "0");
    expect(progressbar).toHaveAttribute("aria-valuemax", "100");
  });

  it("aria-dialog wrapper + labelledby applied", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(dialog).toHaveAttribute("aria-labelledby", "update-modal-title");
  });

  it("backend progress event обновляет UI step + percent", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    await waitFor(() =>
      expect(listeners.has("update-protocol-step")).toBe(true)
    );
    emit({ step: "swap", status: "running", percent: 65, message: "" });

    await waitFor(() => {
      const bar = screen.getByRole("progressbar");
      expect(bar).toHaveAttribute("aria-valuenow", "65");
    });
    // Step label «Применение» (apply UI step)
    const labelEl = screen.getByTestId("update-modal-current-step-label");
    expect(labelEl).toHaveTextContent("Применение");
  });

  it("complete success event → onSuccess + onClose через 300ms", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    const onSuccess = vi.fn();
    const onClose = vi.fn();
    render(
      <UpdateProgressModal
        isOpen
        onClose={onClose}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={onSuccess}
      />
    );

    await waitFor(() =>
      expect(listeners.has("update-protocol-step")).toBe(true)
    );
    emit({ step: "complete", status: "completed", percent: 100, message: "" });

    await waitFor(() => expect(onSuccess).toHaveBeenCalled(), {
      timeout: 1000,
    });
    expect(onClose).toHaveBeenCalled();
    // The log says when the server got another program, and which one.
    expect(logMock.mock.calls.map(([line]) => line.message)).toEqual([
      "server.update.start from=3.0.0 to=1.0.33",
      "server.update.done",
    ]);
  });

  // Owner, 2026-11-20 (build z3nkip): the window closed two seconds before the card knew the new
  // version, so the card offered the update that had just been installed.
  describe("the window waits for the caller to show the new version", () => {
    const versions = { fromVersion: "1.1.0", toVersion: "1.3.1" };
    async function finishedRun(onSuccess: () => void | Promise<void>, onClose: () => void) {
      invokeMock.mockResolvedValueOnce(undefined);
      const props = { isOpen: true, sshParams, ...versions };
      const view = render(
        <UpdateProgressModal {...props} onClose={onClose} onSuccess={onSuccess} />,
      );
      // The server answers, then the 300 ms the finished bar stays on screen.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(300);
      });
      return {
        /** New callbacks, as the caller hands them over after its re-read. */
        renew: (again: () => void | Promise<void>) =>
          view.rerender(<UpdateProgressModal {...props} onClose={onClose} onSuccess={again} />),
      };
    }
    beforeEach(() => {
      vi.useFakeTimers();
    });
    afterEach(() => {
      vi.useRealTimers();
    });

    it("closes when the promise of onSuccess settles, not before", async () => {
      let shown!: () => void;
      const onSuccess = vi.fn(() => new Promise<void>((resolve) => { shown = resolve; }));
      const onClose = vi.fn();
      await finishedRun(onSuccess, onClose);
      expect(onSuccess).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(4000);
      });
      expect(onClose).not.toHaveBeenCalled();
      expect(screen.getByTestId("update-progress-modal")).toBeVisible();

      await act(async () => {
        shown();
      });
      expect(onClose).toHaveBeenCalledTimes(1);
    });

    it("closes when the read failed", async () => {
      const onClose = vi.fn();
      await finishedRun(() => Promise.reject(new Error("no answer")), onClose);
      expect(onClose).toHaveBeenCalledTimes(1);
    });

    it("closes by itself after 15 s when the read never ends", async () => {
      const onClose = vi.fn();
      await finishedRun(() => new Promise<void>(() => {}), onClose);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(14_000);
      });
      expect(onClose).not.toHaveBeenCalled();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_500);
      });
      expect(onClose).toHaveBeenCalledTimes(1);
    });

    it("does not read again when the caller renews its callbacks during the wait", async () => {
      const onSuccess = vi.fn(() => new Promise<void>(() => {}));
      const again = vi.fn(() => new Promise<void>(() => {}));
      const run = await finishedRun(onSuccess, vi.fn());
      run.renew(again);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(onSuccess).toHaveBeenCalledTimes(1);
      expect(again).not.toHaveBeenCalled();
    });
  });

  // Phase 43: most failures change nothing on the server, so the window may not speak of a way back
  // that never happened.
  it.each([
    ["UPDATE_DOWNLOAD_FAILED", /не смог скачать.*ничего не изменилось/],
    ["UPDATE_HASH_MISMATCH", /повреждён или подменён.*ничего не изменилось/],
    ["UPDATE_CANNOT_RUN", /не запускается на сервере/],
    ["UPDATE_BUSY", /ещё не закончилась/],
    ["UPDATE_ROLLED_BACK", /Вернули прежнюю, 1\.1\.0\./],
    ["UPDATE_SERVER_DOWN", /сервер не запустился/],
    ["UPDATE_CONNECTION_LOST", /во время замены.*проверьте версию/],
    ["SSH_AUTH_FAILED", /логин|парол/i],
    ["SOMETHING_ELSE", /^Подключитесь к серверу снова и проверьте версию\.$/],
  ])("error state: %s is told in its own words", async (code, words) => {
    invokeMock.mockRejectedValueOnce(code);
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="1.1.0"
        toVersion="1.3.1"
        onSuccess={vi.fn()}
      />
    );

    expect(await screen.findByText(/Не удалось обновить протокол/)).toBeVisible();
    expect(screen.getByText(words)).toBeVisible();
    expect(document.body).not.toHaveTextContent(code);
    // Two «Закрыть» affordances now: the footer button AND the Modal corner X
    // (owner UAT dup affordance). Assert the footer button by its testid.
    expect(screen.getByTestId("update-modal-close")).toBeInTheDocument();
  });

  it("a failure ends the update in the activity log with its code, without the detail", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "update_sidecar") throw "SSH_CONNECT_FAILED|203.0.113.10: broken pipe";
      return null;
    });
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="1.1.0"
        toVersion="1.3.1"
        onSuccess={vi.fn()}
      />
    );
    await waitFor(() => expect(logMock).toHaveBeenCalledTimes(2));
    expect(logMock.mock.calls.map(([line]) => [line.tag, line.message])).toEqual([
      ["USER", "server.update.start from=1.1.0 to=1.3.1"],
      ["ERROR", "ui.error action=app.update.modal.title_error code=SSH_CONNECT_FAILED"],
    ]);
  });

  it("the first installation names only the new version", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion=""
        toVersion="1.3.1"
        onSuccess={vi.fn()}
      />
    );
    expect(await screen.findByText("v1.3.1")).toBeVisible();
  });

  it("error state: clicking Закрыть calls onClose", async () => {
    invokeMock.mockRejectedValueOnce("UPDATE_DOWNLOAD_FAILED");
    const onClose = vi.fn();
    render(
      <UpdateProgressModal
        isOpen
        onClose={onClose}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    const closeBtn = await screen.findByTestId("update-modal-close");
    fireEvent.click(closeBtn);
    expect(onClose).toHaveBeenCalled();
  });

  it("active state: no Закрыть/Отменить footer button visible (UI-SPEC D-DECISION-UI-4.1)", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    await waitFor(() =>
      expect(screen.getByText(/Обновление протокола/)).toBeInTheDocument()
    );
    // Per UI-SPEC D-DECISION-UI-4.1: no Cancel + no Close button в active state
    expect(
      screen.queryByRole("button", { name: /Закрыть|Отменить/ })
    ).toBeNull();
    expect(screen.queryByTestId("update-modal-footer")).toBeNull();
  });

  // ── D-29 spy assertion 1: sshPassword не появляется в DOM ни в одном phase ──
  it("D-29 spy: sshPassword не появляется в DOM ни в одном phase", async () => {
    invokeMock.mockRejectedValueOnce("SSH_AUTH_FAILED");
    const { container } = render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    await waitFor(() =>
      expect(
        screen.getByText(/Не удалось обновить протокол/)
      ).toBeInTheDocument()
    );
    const allText = container.textContent ?? "";
    expect(allText).not.toContain(sshParams.password);
  });

  // ── D-29 spy assertion 2: backend message с .bak / paths не leaks ──
  it("D-29 spy: backend message с suspicious tokens не renders unescaped", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const { container } = render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    await waitFor(() =>
      expect(listeners.has("update-protocol-step")).toBe(true)
    );
    // Simulate hypothetical backend bug — message containing path.
    // Modal MUST NOT render this verbatim (Modal только показывает t() keys).
    emit({
      step: "backup",
      status: "running",
      percent: 35,
      message: "/opt/trusttunnel/trusttunnel_endpoint.bak",
    });

    await waitFor(() =>
      expect(
        screen.getByTestId("update-modal-current-step-label")
      ).toHaveTextContent("Резервная копия")
    );
    const allText = container.textContent ?? "";
    // Strict assertion — .bak substring не должен leak в DOM
    expect(allText).not.toContain(".bak");
    expect(allText).not.toContain("trusttunnel_endpoint.bak");
  });

  // ── D-29 spy assertion 3: console.warn calls не leak sshPassword ──
  it("D-29 spy: console.warn calls не содержат sshPassword", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    invokeMock.mockRejectedValueOnce("SOMETHING_FAILED");
    render(
      <UpdateProgressModal
        isOpen
        onClose={vi.fn()}
        sshParams={sshParams}
        fromVersion="3.0.0"
        toVersion="1.0.33"
        onSuccess={vi.fn()}
      />
    );

    await waitFor(() =>
      expect(
        screen.getByText(/Не удалось обновить протокол/)
      ).toBeInTheDocument()
    );

    for (const call of warnSpy.mock.calls) {
      for (const arg of call) {
        expect(String(arg)).not.toContain(sshParams.password);
      }
    }
    warnSpy.mockRestore();
  });
});
