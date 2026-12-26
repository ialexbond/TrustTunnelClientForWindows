import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import ru from "../../shared/i18n/locales/ru.json";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { save } from "@tauri-apps/plugin-dialog";
import { GeneralSection } from "./GeneralSection";
import { logArchiveFileName } from "../../shared/utils/logArchiveFileName";
import { GEODATA_AUTO_UPDATE_CHANGED } from "../../shared/utils/geodataAutoUpdateSignal";
import { VpnProvider, useOptionalVpn, RECONNECT_BUSY, RECONNECT_SUPERSEDED, type VpnContextValue, type ReconnectBefore } from "../../shared/context/VpnContext";
import type { VpnStatus } from "../../shared/types";

// No `@tauri-apps/plugin-autostart` module mock anymore — and that absence is the point. The
// autostart row writes through plain Tauri commands (`get_autostart`/`set_autostart`) since the
// 2026-08-26 owner bug fix, so the row is mocked through `invoke` like every other row. The old
// module mock was the thing `restoreMocks: true` kept stripping (the 28-06 trap), which is why no
// test could ever drive a write through this switch.

/**
 * The row element a control belongs to, found WITHOUT naming a CSS class: walk up from the control
 * until the ancestor also carries the row's visible label. `SettingsRow` owns the markup, so a class
 * selector here would break the moment that primitive is restyled — and this file must be able to
 * say «these two things are in the SAME row» without knowing how a row is built.
 */
function rowOf(control: HTMLElement, label: string): HTMLElement {
  let node: HTMLElement | null = control.parentElement;
  while (node) {
    const holdsLabel = Array.from(node.querySelectorAll("*")).some(
      (child) => child.textContent === label
    );
    if (holdsLabel) return node;
    node = node.parentElement;
  }
  throw new Error(`No ancestor of the control carries the label «${label}»`);
}

/** A promise the test resolves by hand, so a write can be held mid-flight and inspected there. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const AUTOSTART = "Запускать вместе с системой";
const START_MINIMIZED = "Запускать в свёрнутом режиме";
const LOGGING = "Собирать логи";
const GEODATA = "Обновлять базу маршрутов автоматически";

describe("GeneralSection", () => {
  // Phase 12 (12-07): the «Автоподключение при запуске» toggle MOVED to «Авто-режим»
  // (AutoModeSettings). GeneralSection now only holds autostart / start-minimized / logging —
  // so the old hasConfig/onAutoConnectChange props (which only fed that toggle) are gone, and
  // the auto-connect assertions live in AutoModeSettings.test.tsx now.
  const defaultProps = {
    onSaved: vi.fn(),
  };

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
    localStorage.clear();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return false;
      if (cmd === "get_start_minimized") return false;
      // Phase 23: the geodata auto-update setting is persisted Rust-side and defaults ON.
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });
  });

  it("renders general section title", async () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getByText("Основные")).toBeInTheDocument();
  });

  it("renders description", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getByText("Запуск, защита DNS и логи")).toBeInTheDocument();
  });

  it("renders autostart toggle", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getByText("Запускать вместе с системой")).toBeInTheDocument();
  });

  it("renders start minimized toggle", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getByText("Запускать в свёрнутом режиме")).toBeInTheDocument();
  });

  // 12-07: the auto-connect toggle MOVED — GeneralSection must NOT render it anymore.
  it("does NOT render the auto-connect toggle (moved to «Авто-режим»)", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.queryByText("Подключаться автоматически")).not.toBeInTheDocument();
  });

  it("renders autostart toggle description", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getByText(/при старте Windows/)).toBeInTheDocument();
  });

  // 28-07 Task 1: these two used to reach the control by its INDEX among the card's switches, which
  // made the row ORDER part of the test's meaning — an assertion that says «the second switch» passes
  // just as happily against the wrong switch once a row moves. The redesign reorders nothing, but
  // it rebuilds every row, so the positional form was retired FIRST, on the unmodified component,
  // where a red result can only mean the migration is wrong. `Toggle` forwards its visible `label`
  // to the switch accessible name (D-03.2), so the name is the stable handle.
  it("calls invoke for start minimized toggle", async () => {
    render(<GeneralSection {...defaultProps} />);
    fireEvent.click(screen.getByRole("switch", { name: "Запускать в свёрнутом режиме" }));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("set_start_minimized", { enabled: true });
    });
  });

  it("calls onSaved when start minimized toggle is changed", async () => {
    render(<GeneralSection {...defaultProps} />);
    fireEvent.click(screen.getByRole("switch", { name: "Запускать в свёрнутом режиме" }));
    await waitFor(() => {
      expect(defaultProps.onSaved).toHaveBeenCalled();
    });
  });

  /**
   * The guard that keeps the migration from being undone by habit: no assertion in this file may
   * reach a switch by its place in the card again.
   */
  it("addresses every switch by its accessible name, never by row index", () => {
    render(<GeneralSection {...defaultProps} />);
    for (const name of [
      "Запускать вместе с системой",
      "Запускать в свёрнутом режиме",
      "Защита от утечек DNS",
      "Собирать логи",
      "Обновлять базу маршрутов автоматически",
    ]) {
      expect(screen.getByRole("switch", { name })).toBeInTheDocument();
    }
  });

  // ─── Owner bug 2026-08-26: the autostart row writes through Tauri commands ───
  //
  // These are the regression tests for «Запуск вместе с системой не работает». On the pre-fix
  // tree they FAIL: the row wrote through a dynamically imported plugin module, so `invoke` was
  // never called with an autostart command — and (the deeper half of the bug) the choice lived
  // only in the registry value the installer deletes on upgrade/uninstall-first installs. The
  // Rust side of the fix (persisted choice + startup re-assert) is covered in autostart.rs and
  // app_settings.rs; what THIS file pins is the contract that makes it reachable: the switch
  // drives `get_autostart`/`set_autostart`.

  it("reads the autostart state through the backend command on mount", async () => {
    render(<GeneralSection {...defaultProps} />);
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("get_autostart");
    });
  });

  it("writes the autostart change through `set_autostart` when flipped on", async () => {
    render(<GeneralSection {...defaultProps} />);
    fireEvent.click(screen.getByRole("switch", { name: AUTOSTART }));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("set_autostart", { enabled: true });
    });
    await waitFor(() => expect(defaultProps.onSaved).toHaveBeenCalledTimes(1));
  });

  /**
   * The write contract the other rows already honour, now testable for THIS row too (the module
   * mock that `restoreMocks` kept stripping is gone): a refused write reverts to the value the
   * backend reports and says so once.
   */
  it("returns the autostart switch to the backend value and reports the failure once", async () => {
    const onSaveFailed = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return false;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_autostart") throw new Error("registry write refused");
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    const target = screen.getByRole("switch", { name: AUTOSTART });
    fireEvent.click(target);

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));
    expect(target).not.toHaveAttribute("aria-busy");
    expect(defaultProps.onSaved).not.toHaveBeenCalled();
    // The backend's own words never reach the screen (T-28-23).
    expect(screen.queryByText(/registry/)).toBeNull();
  });

  /**
   * The read now has three answers, and the row must not render the third one as the second.
   *
   * `get_autostart` returns `Err` when the scheduler could not be asked at all — the service
   * stopped by policy or a tuner, an apartment refused, this process's identity unreadable. The
   * row used to `.catch(() => {})` that and stay on its `false` default, so a user whose task is
   * registered and firing at every logon reads a confident OFF. They then either switch it on
   * again or conclude the setting is broken.
   */
  it("does not render «could not read» as OFF on the autostart row", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") throw new Error("ITaskService::Connect failed");
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);

    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(target).toBeDisabled());
    // The sentence is read out of the shipped bundle, not retyped: a test carrying its own copy
    // of the copy agrees with itself while the product drifts.
    expect(
      screen.getByText(ru.settings.app.autostart_unknown)
    ).toBeInTheDocument();
    // And the ordinary description must be gone — leaving it would be the row claiming two things.
    expect(screen.queryByText(ru.settings.app.autostart_desc)).toBeNull();
    // The backend's own words never reach the screen.
    expect(screen.queryByText(/ITaskService/)).toBeNull();
  });

  it("leaves the autostart row alone when the state reads honestly", async () => {
    render(<GeneralSection {...defaultProps} />);

    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("get_autostart"));
    // The control for the test above. `Ok(false)` — absent or disabled — is a confident answer and
    // must look exactly as it always did: an operable switch with its normal description.
    expect(target).not.toBeDisabled();
    expect(screen.getByText(ru.settings.app.autostart_desc)).toBeInTheDocument();
    expect(screen.queryByText(ru.settings.app.autostart_unknown)).toBeNull();
  });

  // ─── G-32-14: a refusal the app can explain must not arrive as «try again» ───
  //
  // The owner installed into a root-level folder on 2026-09-09 and could not switch autostart back
  // on. The backend refused for a good reason and said so in full; the screen said «Не удалось
  // сохранить настройку. Попробуйте ещё раз» — advice that cannot work, because the folder's
  // permissions are identical on every attempt. Rust now leads its refusal with a stable code and
  // this row maps the code to a sentence of its own; the backend's words still never reach the UI.

  it("turns the «folder anyone can write to» refusal into its own message, not «try again»", async () => {
    const onSaveFailed = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return false;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_autostart")
        throw new Error(
          "AUTOSTART_REFUSED_REPLACEABLE: the install folder is writable by an account that is not an administrator (its directory: S-1-5-11). Reinstall into Program Files."
        );
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    fireEvent.click(screen.getByRole("switch", { name: AUTOSTART }));

    await waitFor(() =>
      expect(onSaveFailed).toHaveBeenCalledWith("messages.settings_autostart_needs_program_files")
    );
    // The backend's own sentence stays in app.log where it belongs (T-28-20).
    expect(screen.queryByText(/S-1-5-11|writable|administrator/)).toBeNull();
  });

  it("maps the «could not check the folder» refusal to its own message too", async () => {
    const onSaveFailed = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return false;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_autostart")
        throw new Error("AUTOSTART_REFUSED_ACL_UNKNOWN: the folder could not be checked (CR-01)");
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    fireEvent.click(screen.getByRole("switch", { name: AUTOSTART }));

    await waitFor(() =>
      expect(onSaveFailed).toHaveBeenCalledWith("messages.settings_autostart_acl_unknown")
    );
  });

  // ─── G-32-15: a stopped «Планировщик задач» must be NAMED, not met with «try again» ───
  //
  // Measured 2026-09-09: the Task Scheduler service stopped, rebooted, and pressing this
  // switch six times in 33 seconds against «Не удалось сохранить настройку. Попробуйте ещё раз».
  // Pressing a switch again cannot start a stopped service, so the advice was unfollowable by
  // construction. Rust now asks the Service Control Manager and leads its refusal with a code.

  it("names the stopped Task Scheduler service instead of saying «try again»", async () => {
    const onSaveFailed = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return false;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_autostart")
        throw new Error(
          "AUTOSTART_REFUSED_SCHEDULER_UNAVAILABLE: the Windows Task Scheduler service is not running. RegisterTaskDefinition: The system cannot find the path specified. (0x80070003)"
        );
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    fireEvent.click(screen.getByRole("switch", { name: AUTOSTART }));

    await waitFor(() =>
      expect(onSaveFailed).toHaveBeenCalledWith(
        "messages.settings_autostart_scheduler_unavailable"
      )
    );
    // T-28-20: the backend's own prose — and the HRESULT — stay in app.log.
    expect(screen.queryByText(/RegisterTaskDefinition|0x80070003/)).toBeNull();
  });

  it("calls the service by the name Windows itself shows in the services list", () => {
    // The owner reads «Планировщик задач» in services.msc. A sentence naming «Планировщик заданий»
    // sends him looking for something that is not in the list — the sort of near-miss that makes a
    // remedy unfollowable while looking perfectly helpful.
    expect(ru.messages.settings_autostart_scheduler_unavailable).toContain("Планировщик задач");
    expect(ru.messages.settings_autostart_scheduler_unavailable).not.toContain(
      "Планировщик заданий"
    );
    // The same slip lives in the row's own «could not read» sentence, which is the OTHER surface
    // this defect shows on — the dim row the read path produces.
    expect(ru.settings.app.autostart_unknown).not.toContain("Планировщик заданий");
  });

  it("records a failed MOUNT read in the activity log, not only a failed refresh", async () => {
    // The instrument gap G-32-15 turned up. `refresh` has logged `settings.autostart.read_failed`
    // since G-32-13; the mount read swallowed its failure with a bare `.catch`, so the very first
    // read of a session — the one that runs before any window focus — left no trace at all. The
    // activity.log for 17:08–17:09 is silent for exactly that reason.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") throw new Error("ITaskService::Connect failed");
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "write_activity_log",
        expect.objectContaining({
          message: expect.stringContaining("settings.autostart.read_failed trigger=mount"),
        })
      )
    );
  });

  // ─── G-32-18: the READ path knows the reason too, and must say it ───
  //
  // Measured 2026-09-10, build `x4nb7d`, with the service really stopped. `app.log` carried
  // «AUTOSTART_REFUSED_SCHEDULER_UNAVAILABLE: the Windows Task Scheduler service («Schedule») is not
  // running…» while `activity.log` carried a bare `settings.autostart.read_failed trigger=tab-poll`
  // every five seconds — and the ROW showed the generic «Не удалось прочитать состояние». The
  // classification existed, crossed the Rust boundary, and died in a `.catch` that took no argument.
  //
  // These assert on what RENDERS, not on an internal flag: the defect was invisible to every flag —
  // `autostartUnreadable` was perfectly correct the whole time — and visible only on screen.

  /** What `task_is_enabled` really rejects with once `explain_scheduler_failure` has classified it. */
  const SCHEDULER_DOWN =
    "AUTOSTART_REFUSED_SCHEDULER_UNAVAILABLE: the Windows Task Scheduler service («Schedule») is " +
    "not running, so no logon task can be registered, read or removed until it is started. " +
    "ITaskFolder::GetFolder: The system cannot find the path specified. (0x80070003)";

  it("names the stopped Task Scheduler service on the ROW, not only in the save message", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      // A bare string, not an `Error`: that is what a Tauri command declared `Result<_, String>`
      // actually rejects with, and the row has to read the code out of that shape.
      if (cmd === "get_autostart") return Promise.reject(SCHEDULER_DOWN);
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    // `active={false}` ISOLATES THE MOUNT READ, and it is here because a mutation said so: with the
    // default `active`, the tab-active refresh fires immediately after mount and its own failure
    // sets the same key — so a mount handler that dropped the reason (which is exactly the defect
    // this round repaired) was covered up within the same tick and this assertion still passed. A
    // test that cannot see the defect it was written for is a test that would have shipped it. The
    // refresh path is not left untested by this: it has its own case, immediately below.
    render(<GeneralSection {...defaultProps} active={false} />);

    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(target).toBeDisabled());
    // The sentence is read out of the shipped bundle, never retyped here.
    await waitFor(() =>
      expect(
        screen.getByText(ru.settings.app.autostart_scheduler_unavailable)
      ).toBeInTheDocument()
    );
    // The generic sentence is what the owner actually read, and it must be gone when the program
    // knows better.
    expect(screen.queryByText(ru.settings.app.autostart_unknown)).toBeNull();
    expect(screen.queryByText(ru.settings.app.autostart_desc)).toBeNull();
    // T-28-20: only the CODE crosses the boundary. The backend's prose, the interface name and the
    // HRESULT stay in app.log.
    expect(screen.queryByText(/AUTOSTART_REFUSED|GetFolder|0x80070003|Schedule/)).toBeNull();
  });

  it("names the service when the scheduler stops while the user is sitting on the tab", async () => {
    // The other half of the same contract, on the path a real log shows firing every five
    // seconds: the first read succeeds, the service stops, and the refresh must carry the reason
    // through exactly as the mount read does.
    let readable = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") {
        if (!readable) return Promise.reject(SCHEDULER_DOWN);
        return true;
      }
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));

    readable = false;
    fireEvent.focus(window);

    await waitFor(() =>
      expect(
        screen.getByText(ru.settings.app.autostart_scheduler_unavailable)
      ).toBeInTheDocument()
    );
    expect(target).toBeDisabled();
  });

  it("puts the code in the read_failed log line, so the next diagnosis is one grep", async () => {
    // `settings.autostart.read_failed trigger=tab-poll` on its own is what two minutes of the
    // activity.log says, twenty-four times, about a cause the program had already named in
    // the other file. The line now carries the code, so the two files can be read as one.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return Promise.reject(SCHEDULER_DOWN);
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "write_activity_log",
        expect.objectContaining({
          message:
            "settings.autostart.read_failed trigger=mount code=AUTOSTART_REFUSED_SCHEDULER_UNAVAILABLE",
        })
      )
    );
  });

  it("logs code=UNCODED rather than a slice of the backend's own sentence", async () => {
    // The `sshErrorCode` vocabulary, for the same reason it exists there: the field is whitelisted
    // by SHAPE, so nothing a backend happens to put in front of the first colon can ride into the
    // user's log inside a field labelled `code=`.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart")
        return Promise.reject(new Error("ITaskService::Connect failed: 0x800706ba"));
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "write_activity_log",
        expect.objectContaining({
          message: "settings.autostart.read_failed trigger=mount code=UNCODED",
        })
      )
    );
  });

  it("keeps the generic sentence for a read that failed for a reason nobody classified", async () => {
    // The control for the two above, and it is not decoration: a mapping that answered «the
    // scheduler is stopped» to every failed read would send people to a service that was running
    // all along — the «левая ошибка» the owner asked to be protected from in G-32-15.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart")
        return Promise.reject(new Error("ITaskService::Connect failed"));
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);

    await waitFor(() =>
      expect(screen.getByText(ru.settings.app.autostart_unknown)).toBeInTheDocument()
    );
    expect(screen.queryByText(ru.settings.app.autostart_scheduler_unavailable)).toBeNull();
  });

  it("calls the service by its services.msc name on the ROW's sentence as well", () => {
    // The same near-miss guarded for the save message: «Планировщик заданий» is not in the list the
    // owner opens, so a remedy naming it is unfollowable while looking perfectly helpful.
    expect(ru.settings.app.autostart_scheduler_unavailable).toContain("Планировщик задач");
    expect(ru.settings.app.autostart_scheduler_unavailable).not.toContain("Планировщик заданий");
    // And it must not end in advice the row cannot take: the switch is disabled while unreadable,
    // so there is nothing here to «попробовать снова».
    expect(ru.settings.app.autostart_scheduler_unavailable).not.toContain("попробуйте снова");
  });

  it("falls back to the generic message for a refusal it has no sentence for", async () => {
    // A failure nobody anticipated is still better shown as «could not save» than as a raw string
    // from a scheduler API — the fallback is the safety net, not a bug.
    const onSaveFailed = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return false;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_autostart") throw new Error("0x80070005 access denied");
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    fireEvent.click(screen.getByRole("switch", { name: AUTOSTART }));

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledWith(undefined));
  });

  // ─── G-32-13: the row re-reads when the window comes back ───
  //
  // Owner bug, 2026-09-09, build `k9tzr4`: he disabled the logon task in Task Scheduler, returned
  // to the app, and the switch still read ON. The read was never the problem — `get_autostart`
  // reports the task's live state — but it happened exactly once per app LAUNCH, because this panel
  // is never unmounted (App.tsx keeps every tab mounted and hides them with opacity/visibility), so
  // `useEffect(…, [])` could not fire again. The answer on screen was hours old.
  //
  // These tests pin the CONTRACT, not the mechanism: after the user has been away — which is the
  // only window in which an outside change can happen — the row shows what the operating system
  // says now. `window.focus` and `visibilitychange` are how that is detected today.

  it("re-reads the autostart state when the window regains focus, and redraws what the OS now says", async () => {
    let taskEnabled = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return taskEnabled;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));

    // The user leaves for Task Scheduler and disables the task there. Nothing in the app is touched.
    taskEnabled = false;
    fireEvent.focus(window);

    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));
  });

  it("re-reads on the native window focus event too, not only the DOM one", async () => {
    // Two triggers on purpose (2026-09-09): `window`'s DOM focus is the document's notion of focus
    // and the webview can hold it while Windows does not consider the window active; `tauri://focus`
    // is the OS-level answer. This test pins the second one by driving the listener the component
    // registers through the mocked window bridge.
    let taskEnabled = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return taskEnabled;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });
    const listen = vi.mocked(getCurrentWindow()).listen;
    listen.mockClear();

    render(<GeneralSection {...defaultProps} />);
    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));

    const call = listen.mock.calls.find(([event]) => event === "tauri://focus");
    expect(call).toBeTruthy();
    const handler = call![1] as () => void;

    taskEnabled = false;
    handler();

    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));
  });

  it("writes the moment the switch and the OS stop agreeing, with the trigger that caught it", async () => {
    // The instrument itself is under test: when the switch and the Task Scheduler disagree on a real
    // machine, the answer has to come from a file rather than from anybody's memory. It logs the
    // DISAGREEMENT, not every read — see the companion test below.
    let taskEnabled = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return taskEnabled;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: AUTOSTART })).toHaveAttribute("aria-checked", "true")
    );

    taskEnabled = false;
    fireEvent.focus(window);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("write_activity_log", {
        tag: "STATE",
        message: "settings.autostart.changed from=true to=false trigger=dom-focus",
        details: "GeneralSection",
      })
    );
  });

  it("logs the disagreement even when the read lands before React flushes its effects", async () => {
    // Root cause of the 2026-09-10 full-suite flake, pinned so it cannot come back silently.
    //
    // Change detection compares the backend's answer against `autostartRef` — «what is on screen
    // right now». That mirror used to be written by a passive effect, and the two clocks involved
    // are not the same one: a read resolves on a MICROTASK, React flushes passive effects in a
    // SCHEDULED task after it. A read landing in that gap compares the operating system's new
    // answer against a mirror still holding the row's mount default, finds no disagreement, and
    // says nothing at all — the instrument goes silent exactly when it has something to report.
    //
    // Alone, this file always won that race and the test above passed 53/53; under the full suite
    // (253 files) the flush lost it and the same test failed twice in a row, with a later `tab-poll`
    // line in the log where the `dom-focus` one should have been. That is what a load-sensitive
    // green looks like: not a slow test, a MISSED observation.
    //
    // Nothing here waits and nothing here is timed. The gap is entered on purpose: the mount read's
    // promise chain is drained with bare microtasks, which gives React no scheduled task to flush
    // in, and the focus arrives inside it. The `act(...)` warnings this prints are the point — the
    // component is deliberately observed between a state update and its flush, which is precisely
    // the state a loaded machine leaves it in.
    let taskEnabled = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return taskEnabled;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    // Let the mount read settle — microtasks only, no timers, no act flush.
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    // The user disabled the task elsewhere and comes back to the window.
    taskEnabled = false;
    fireEvent.focus(window);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("write_activity_log", {
        tag: "STATE",
        message: "settings.autostart.changed from=true to=false trigger=dom-focus",
        details: "GeneralSection",
      })
    );
  });

  it("stays quiet in the log while nothing changes", async () => {
    // A line per return-to-window would bury the user's own log under noise nobody reads, and this
    // row is re-read on a timer while its tab is open.
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return true;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: AUTOSTART })).toHaveAttribute("aria-checked", "true")
    );

    fireEvent.focus(window);
    fireEvent.focus(window);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("get_autostart"));

    const logged = vi
      .mocked(invoke)
      .mock.calls.filter(([cmd]) => cmd === "write_activity_log");
    expect(logged).toHaveLength(0);
  });

  it("re-reads while its tab is the visible one, without waiting for the window to be clicked", async () => {
    // The recorded reading of the log, and the case every focus trigger misses: Settings and Task
    // Scheduler side by side, both visible, neither clicked. Looking at a window is not focusing it.
    vi.useFakeTimers();
    try {
      let taskEnabled = true;
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "get_autostart") return taskEnabled;
        if (cmd === "get_start_minimized") return false;
        if (cmd === "get_geodata_auto_update") return true;
        return null;
      });

      render(<GeneralSection {...defaultProps} active />);
      const target = screen.getByRole("switch", { name: AUTOSTART });
      await vi.waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));

      taskEnabled = false;
      await vi.advanceTimersByTimeAsync(5000);

      await vi.waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not poll while its tab is hidden", async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "get_autostart") return true;
        if (cmd === "get_start_minimized") return false;
        if (cmd === "get_geodata_auto_update") return true;
        return null;
      });

      render(<GeneralSection {...defaultProps} active={false} />);
      await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith("get_autostart"));
      const readsAfterMount = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === "get_autostart").length;

      await vi.advanceTimersByTimeAsync(30_000);

      const readsLater = vi
        .mocked(invoke)
        .mock.calls.filter(([cmd]) => cmd === "get_autostart").length;
      expect(readsLater).toBe(readsAfterMount);
    } finally {
      vi.useRealTimers();
    }
  });

  it("re-reads when the window becomes visible again", async () => {
    let taskEnabled = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") return taskEnabled;
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));

    taskEnabled = false;
    // The window was hidden (minimised to tray) and comes back. jsdom keeps `visibilityState` on
    // the document object, so the value is stubbed for the length of the event.
    const restore = Object.getOwnPropertyDescriptor(Document.prototype, "visibilityState");
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "visible" });
    fireEvent(document, new Event("visibilitychange"));

    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));

    if (restore) Object.defineProperty(document, "visibilityState", restore);
  });

  it("does not read across a write in flight — the handle stays where the user moved it", async () => {
    const write = deferred<null>();
    let reads = 0;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") {
        reads += 1;
        // The stale answer a refresh would redraw if it were allowed to run mid-write.
        return false;
      }
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_autostart") return write.promise;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    const target = screen.getByRole("switch", { name: AUTOSTART });
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("get_autostart"));
    const readsBefore = reads;

    fireEvent.click(target);
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));

    // Focus arrives while the write is still going — Windows raises it when the elevation prompt
    // or any other window closes over the app.
    fireEvent.focus(window);
    expect(reads).toBe(readsBefore);
    expect(target).toHaveAttribute("aria-checked", "true");

    write.resolve(null);
    await waitFor(() => expect(defaultProps.onSaved).toHaveBeenCalledTimes(1));
  });

  it("says «could not read» when the refresh itself cannot ask the scheduler", async () => {
    let readable = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_autostart") {
        if (!readable) throw new Error("ITaskService::Connect failed");
        return true;
      }
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });

    render(<GeneralSection {...defaultProps} />);
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: AUTOSTART })).toHaveAttribute("aria-checked", "true")
    );
    expect(screen.queryByText(ru.settings.app.autostart_unknown)).toBeNull();

    // The Task Scheduler service is stopped while the user is away.
    readable = false;
    fireEvent.focus(window);

    await waitFor(() =>
      expect(screen.getByText(ru.settings.app.autostart_unknown)).toBeInTheDocument()
    );
    // Not silently drawn as OFF: an unknown state is a disabled control with words, exactly as on
    // the mount path.
    expect(screen.getByRole("switch", { name: AUTOSTART })).toBeDisabled();
  });

  // ─── Phase 23: geodata auto-update row (D-12/D-13) ───

  it("renders the geodata auto-update toggle", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getByText("Обновлять базу маршрутов автоматически")).toBeInTheDocument();
  });

  it("reads the persisted geodata auto-update setting on mount", async () => {
    render(<GeneralSection {...defaultProps} />);
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("get_geodata_auto_update");
    });
  });

  it("writes the geodata auto-update setting through when flipped off", async () => {
    render(<GeneralSection {...defaultProps} />);
    // Addressed by accessible name, not by index: the label is forwarded to the switch a11y name
    // (Toggle D-03.2), so a future row appended above cannot silently retarget this assertion.
    const geodataSwitch = await screen.findByRole("switch", {
      name: "Обновлять базу маршрутов автоматически",
    });
    await waitFor(() => expect(geodataSwitch).toHaveAttribute("aria-checked", "true"));
    fireEvent.click(geodataSwitch);
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("set_geodata_auto_update", { enabled: false });
    });
  });

  /**
   * CR-03: the Routing card reads this same setting but is never unmounted, so it only learns
   * about a change if this writer announces it. The broadcast is the contract between the two —
   * asserted here (emitted, and only after a successful write) and consumed in
   * GeoDataStatus.test.tsx.
   */
  it("broadcasts the change so the never-unmounted Routing card re-reads it", async () => {
    const onChanged = vi.fn();
    window.addEventListener(GEODATA_AUTO_UPDATE_CHANGED, onChanged);

    render(<GeneralSection {...defaultProps} />);
    const geodataSwitch = await screen.findByRole("switch", {
      name: "Обновлять базу маршрутов автоматически",
    });
    await waitFor(() => expect(geodataSwitch).toHaveAttribute("aria-checked", "true"));
    fireEvent.click(geodataSwitch);

    await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
    window.removeEventListener(GEODATA_AUTO_UPDATE_CHANGED, onChanged);
  });

  // ─── Phase 28 (28-07): the Phase-27 design ───

  /**
   * The card's rows are `SettingsRow`s now, so «which row is this» is a question about the
   * accessible names IN ORDER — the order itself is the claim, unlike an assertion that reaches a
   * single control by its index.
   */
  it("renders the six rows in the fixed order: autostart, start minimized, DNS leaks, logging, client verbose, geodata", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.getAllByRole("switch").map((el) => el.getAttribute("aria-label"))).toEqual([
      "Запускать вместе с системой",
      "Запускать в свёрнутом режиме",
      "Защита от утечек DNS",
      "Собирать логи",
      "Подробный журнал клиента",
      "Обновлять базу маршрутов автоматически",
    ]);
  });

  /**
   * Every row keeps its explanation — the description is the second, quieter line of the row.
   *
   * The logging description is read from the locale rather than retyped here: since 32-FIX-08 it
   * carries the two-folder sentence, and a copy of that long string in this file would be a second
   * place to keep in step. What this test claims is «every row HAS its description», and the
   * logging one's CONTENT has a test of its own further down.
   */
  it("renders each row's description beneath its label", () => {
    render(<GeneralSection {...defaultProps} />);
    for (const description of [
      "Запускать TrustTunnel при старте Windows",
      "Скрывать окно при запуске, показывать только в трее",
      ru.settings.app.logging_desc,
      ru.settings.app.geodata_auto_update_desc,
    ]) {
      expect(screen.getByText(description)).toBeInTheDocument();
    }
  });

  /**
   * The header glyph sits in a tinted tile — the tab's main «this was redesigned» signal, and the
   * accent counterpart of `SettingsCard`'s warning tile. Asserted on the token pair rather than on
   * a class.
   *
   * (The warning tile had exactly one wearer, «Экспериментальные функции», and that card was
   * removed on 2026-09-03 with the site-blocking feature. The accent side is unchanged.)
   */
  it("paints the header tile from the ACCENT tint/fg pair", () => {
    const { container } = render(<GeneralSection {...defaultProps} />);
    const tile = container.querySelector<HTMLElement>(
      '[style*="--color-accent-tint-10"]'
    );
    expect(tile).not.toBeNull();
    expect(tile!.getAttribute("style")).toContain("--color-accent-fg");
  });

  it("shows no «Показать в папке» affordance while the log is off", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.queryByRole("button", { name: "Показать в папке" })).toBeNull();
  });

  /**
   * The affordance is an ICON with a tooltip inside the logging row's right-hand group — not a
   * bordered labelled button on a line of its own. jsdom has no layout, so «the card's height does
   * not change» is asserted structurally: the icon joins an EXISTING row (it shares that row with
   * the logging switch and appears in no other row) and adds no row of its own.
   */
  it("puts «Показать в папке» inside the logging row, adding no row of its own", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_logging_enabled") return true;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });
    render(<GeneralSection {...defaultProps} />);

    const folder = await screen.findByRole("button", { name: "Показать в папке" });
    const loggingSwitch = screen.getByRole("switch", { name: "Собирать логи" });
    const autostartSwitch = screen.getByRole("switch", { name: "Запускать вместе с системой" });

    // An ICON with a tooltip: the name comes from `aria-label`, and the button carries no visible
    // caption of its own. The bordered labelled button this replaces was rejected on owner review.
    expect(folder.textContent?.trim()).toBe("");
    expect(folder).toHaveAttribute("aria-label", "Показать в папке");

    const loggingRow = rowOf(loggingSwitch, "Собирать логи");
    expect(loggingRow.contains(folder)).toBe(true);
    // Not the whole card: the row that holds the icon must not also hold another setting.
    expect(loggingRow.contains(autostartSwitch)).toBe(false);
    // The card still reads as six rows — the icon widened a right-hand group, it did not add one.
    expect(screen.getAllByRole("switch")).toHaveLength(6);
  });

  it("asks the app to open the log folder when the icon is pressed", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_logging_enabled") return true;
      if (cmd === "get_geodata_auto_update") return true;
      return null;
    });
    render(<GeneralSection {...defaultProps} />);
    fireEvent.click(await screen.findByRole("button", { name: "Показать в папке" }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("open_logs_folder"));
  });

  // ─── «Очистить логи»: an icon beside the folder, behind a confirmation ───

  function withLoggingOn(clear: () => Promise<unknown> = async () => null) {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_logging_enabled") return true;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "clear_log_files") return clear();
      return null;
    });
  }

  it("shows no «Очистить логи» icon while the log is off", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.queryByRole("button", { name: "Очистить логи" })).toBeNull();
  });

  it("puts «Очистить логи» in the logging row and only asks when pressed", async () => {
    withLoggingOn();
    render(<GeneralSection {...defaultProps} />);

    const clear = await screen.findByRole("button", { name: "Очистить логи" });
    const loggingSwitch = screen.getByRole("switch", { name: "Собирать логи" });
    expect(rowOf(loggingSwitch, "Собирать логи").contains(clear)).toBe(true);
    expect(clear.textContent?.trim()).toBe("");

    fireEvent.click(clear);
    expect(await screen.findByText("Очистить логи?")).toBeVisible();
    expect(screen.getByText(ru.settings.app.logging_clear_message)).toBeVisible();
    expect(invoke).not.toHaveBeenCalledWith("clear_log_files");
  });

  it("clears nothing when the question is cancelled", async () => {
    withLoggingOn();
    render(<GeneralSection {...defaultProps} />);
    fireEvent.click(await screen.findByRole("button", { name: "Очистить логи" }));
    fireEvent.click(await screen.findByRole("button", { name: "Отмена" }));

    await waitFor(() => expect(screen.queryByText("Очистить логи?")).toBeNull());
    expect(invoke).not.toHaveBeenCalledWith("clear_log_files");
  });

  it("clears the logs on confirm and says so", async () => {
    withLoggingOn();
    const onSaved = vi.fn();
    render(<GeneralSection onSaved={onSaved} />);
    fireEvent.click(await screen.findByRole("button", { name: "Очистить логи" }));
    fireEvent.click(await screen.findByRole("button", { name: "Очистить" }));

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("clear_log_files"));
    await waitFor(() => expect(onSaved).toHaveBeenCalledWith("messages.logs_cleared"));
    await waitFor(() => expect(screen.queryByText("Очистить логи?")).toBeNull());
  });

  it("reports a failed clear with its own sentence, never the backend's code", async () => {
    withLoggingOn(async () => {
      throw "LOGS_CLEAR_PARTIAL";
    });
    const onSaved = vi.fn();
    const onSaveFailed = vi.fn();
    render(<GeneralSection onSaved={onSaved} onSaveFailed={onSaveFailed} />);
    fireEvent.click(await screen.findByRole("button", { name: "Очистить логи" }));
    fireEvent.click(await screen.findByRole("button", { name: "Очистить" }));

    await waitFor(() =>
      expect(onSaveFailed).toHaveBeenCalledWith("messages.logs_clear_failed")
    );
    expect(onSaved).not.toHaveBeenCalled();
  });

  // ─── «Сохранить логи в архив»: a save dialog, then one ZIP written by the app ───

  it("names the archive by date and time so archives sort", () => {
    expect(logArchiveFileName(new Date(2026, 10, 4, 9, 5))).toBe(
      "TrustTunnel-logs-2026-11-04_09-05.zip"
    );
  });

  it("shows no archive icon while the log is off", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(screen.queryByRole("button", { name: "Сохранить логи в архив" })).toBeNull();
  });

  it("asks where to save, then has the app write the archive there", async () => {
    withLoggingOn();
    vi.mocked(save).mockResolvedValue("C:/Users/x/Desktop/logs.zip");
    const onSaved = vi.fn();
    render(<GeneralSection onSaved={onSaved} />);

    const icon = await screen.findByRole("button", { name: "Сохранить логи в архив" });
    expect(rowOf(screen.getByRole("switch", { name: "Собирать логи" }), "Собирать логи").contains(icon)).toBe(true);
    fireEvent.click(icon);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "save_log_archive",
        expect.objectContaining({ destination: "C:/Users/x/Desktop/logs.zip" })
      )
    );
    const options = vi.mocked(save).mock.calls[0]?.[0];
    expect(String(options?.defaultPath)).toMatch(/TrustTunnel-logs-.*\.zip$/);
    expect(options?.filters).toEqual([{ name: "Архив ZIP", extensions: ["zip"] }]);
    await waitFor(() => expect(onSaved).toHaveBeenCalledWith("messages.logs_archive_saved"));
  });

  it("writes nothing and says nothing when the save dialog is cancelled", async () => {
    withLoggingOn();
    vi.mocked(save).mockResolvedValue(null);
    const onSaved = vi.fn();
    const onSaveFailed = vi.fn();
    render(<GeneralSection onSaved={onSaved} onSaveFailed={onSaveFailed} />);
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить логи в архив" }));

    await waitFor(() => expect(save).toHaveBeenCalled());
    expect(invoke).not.toHaveBeenCalledWith("save_log_archive", expect.anything());
    expect(onSaved).not.toHaveBeenCalled();
    expect(onSaveFailed).not.toHaveBeenCalled();
  });

  it("reports a failed archive with its own sentence", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_logging_enabled") return true;
      if (cmd === "save_log_archive") throw "LOG_ARCHIVE_WRITE_FAILED";
      return null;
    });
    vi.mocked(save).mockResolvedValue("C:/Users/x/Desktop/logs.zip");
    const onSaveFailed = vi.fn();
    render(<GeneralSection onSaveFailed={onSaveFailed} />);
    fireEvent.click(await screen.findByRole("button", { name: "Сохранить логи в архив" }));

    await waitFor(() =>
      expect(onSaveFailed).toHaveBeenCalledWith("messages.logs_archive_failed")
    );
  });

  it("has the clear-logs strings in both languages", () => {
    for (const lang of ["ru", "en"] as const) {
      const t = i18n.getFixedT(lang);
      for (const key of [
        "settings.app.logging_clear",
        "settings.app.logging_clear_title",
        "settings.app.logging_clear_message",
        "settings.app.logging_clear_confirm",
        "messages.logs_cleared",
        "messages.logs_clear_failed",
        "settings.app.logging_archive",
        "messages.logs_archive_saved",
        "messages.logs_archive_failed",
        "common.zip_archive",
      ]) {
        expect(t(key), `${lang}:${key}`).not.toBe(key);
      }
    }
  });

  // ─── Phase 32 (32-FIX-08, gap G-32-2d): where the two folders are ───

  /**
   * `initial-read`: the values are still on their way and the card stands on its defaults. No
   * skeleton and no spinner — a placeholder for a value that arrives in a moment is a longer,
   * noisier way of showing the same card.
   */
  it("shows neither skeleton nor spinner while the values are still on their way", () => {
    const { container } = render(<GeneralSection {...defaultProps} />);
    expect(container.querySelector(".animate-spin")).toBeNull();
    expect(container.querySelector('[aria-busy="true"]')).toBeNull();
    expect(container.querySelector('[role="status"]')).toBeNull();
  });

  /** A `false` seed would flash a wrong OFF on every mount, because the real read is async. */
  it("seeds the geodata switch ON before the persisted value arrives", () => {
    render(<GeneralSection {...defaultProps} />);
    expect(
      screen.getByRole("switch", { name: "Обновлять базу маршрутов автоматически" })
    ).toHaveAttribute("aria-checked", "true");
  });

  /** A failed write must not announce a change that did not happen. */
  it("does NOT broadcast when the backend write fails", async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_geodata_auto_update") throw new Error("disk full");
      return null;
    });
    const onChanged = vi.fn();
    window.addEventListener(GEODATA_AUTO_UPDATE_CHANGED, onChanged);

    render(<GeneralSection {...defaultProps} />);
    const geodataSwitch = await screen.findByRole("switch", {
      name: "Обновлять базу маршрутов автоматически",
    });
    await waitFor(() => expect(geodataSwitch).toHaveAttribute("aria-checked", "true"));
    fireEvent.click(geodataSwitch);

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("set_geodata_auto_update", { enabled: false });
    });
    expect(onChanged).not.toHaveBeenCalled();
    window.removeEventListener(GEODATA_AUTO_UPDATE_CHANGED, onChanged);
  });

  // ─── Phase 28 (28-07) Task 3: `saving` and `write-failed` ───
  //
  // Historical note (28-06, retired 2026-08-26): these used to avoid the autostart switch, because
  // its write went through a dynamically imported plugin module and `restoreMocks: true` stripped
  // that module mock's resolved values before every test — a write driven through it silently
  // never completed. The 2026-08-26 owner-bug fix moved the row onto plain `invoke` commands, so
  // the constraint is gone; the autostart write contract is now asserted in its own block above.

  it("marks ONLY the row being written as busy, and leaves the other three operable", async () => {
    const write = deferred<null>();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_start_minimized") return write.promise;
      return null;
    });
    render(<GeneralSection {...defaultProps} />);

    const target = screen.getByRole("switch", { name: START_MINIMIZED });
    fireEvent.click(target);

    await waitFor(() => expect(target).toHaveAttribute("aria-busy", "true"));
    // The knob stays where the user just moved it — the write is running, not refused.
    expect(target).toHaveAttribute("aria-checked", "true");

    // A section-wide flag would have frozen all four. Only this one is occupied.
    for (const name of [AUTOSTART, LOGGING, GEODATA]) {
      const other = screen.getByRole("switch", { name });
      expect(other).not.toHaveAttribute("aria-busy");
      expect(other).toBeEnabled();
    }

    write.resolve(null);
    await waitFor(() => expect(target).not.toHaveAttribute("aria-busy"));
  });

  /**
   * A dimmed row says «сюда нельзя»; here you can, the app is simply writing. And the control must
   * not be swapped for a standalone spinner: a control that disappears and comes back reads as a
   * second, unrelated thing going wrong.
   */
  it("neither dims the busy row nor removes or adds a control while the write runs", async () => {
    const write = deferred<null>();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_start_minimized") return write.promise;
      return null;
    });
    render(<GeneralSection {...defaultProps} />);

    const target = screen.getByRole("switch", { name: START_MINIMIZED });
    const row = rowOf(target, START_MINIMIZED);
    const controlsBefore = row.querySelectorAll("button").length;

    fireEvent.click(target);
    await waitFor(() => expect(target).toHaveAttribute("aria-busy", "true"));

    expect(row.outerHTML).not.toContain("--opacity-disabled");
    expect(row.querySelectorAll("button")).toHaveLength(controlsBefore);
    expect(screen.getAllByRole("switch")).toHaveLength(6);

    write.resolve(null);
    await waitFor(() => expect(target).not.toHaveAttribute("aria-busy"));
  });

  it("leaves the toggle at the new value and reports the saved outcome once", async () => {
    render(<GeneralSection {...defaultProps} />);
    const target = screen.getByRole("switch", { name: START_MINIMIZED });
    fireEvent.click(target);

    await waitFor(() => expect(defaultProps.onSaved).toHaveBeenCalledTimes(1));
    expect(target).toHaveAttribute("aria-checked", "true");
  });

  /**
   * The honest value after a refusal is the one the APP reports, not the inverse of what was
   * pressed. The mock makes the two differ: the log reads OFF at mount, the user turns it ON, the
   * write refuses, and the re-read now answers ON. Inverting locally would land on OFF.
   */
  it("returns the toggle to the value the backend reports, not to the inverse of the press", async () => {
    const onSaveFailed = vi.fn();
    let readsSoFar = 0;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "get_logging_enabled") {
        readsSoFar += 1;
        return readsSoFar > 1; // mount says OFF; the re-read after the refusal says ON
      }
      if (cmd === "set_logging_enabled") throw new Error("disk is read-only");
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    const target = screen.getByRole("switch", { name: LOGGING });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));

    fireEvent.click(target);

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));
    expect(target).not.toHaveAttribute("aria-busy");
    expect(defaultProps.onSaved).not.toHaveBeenCalled();
    // The backend's own words never reach the screen (T-28-23).
    expect(screen.queryByText(/read-only/)).toBeNull();
  });

  /** The geodata row's own refusal keeps its FAB-05 re-read AND now says why the switch moved back. */
  it("reports the failed outcome once for the geodata row and puts it back on the backend value", async () => {
    const onSaveFailed = vi.fn();
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_start_minimized") return false;
      if (cmd === "get_geodata_auto_update") return true;
      if (cmd === "set_geodata_auto_update") throw new Error("disk full");
      return null;
    });

    render(<GeneralSection {...defaultProps} onSaveFailed={onSaveFailed} />);
    const target = screen.getByRole("switch", { name: GEODATA });
    fireEvent.click(target);

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));
  });
});

// ─── Phase 37.1 (37.1-09): the client verbose switch (D-19) ───

const CLIENT_VERBOSE = "Подробный журнал клиента";

/** A VPN context value in the given status; the three actions are spies the test can inspect. */
function vpnValue(status: VpnStatus): VpnContextValue & { onReconnect: ReturnType<typeof vi.fn> } {
  return {
    status,
    connectedSince: null,
    configPath: "",
    vpnMode: "general",
    onConnect: vi.fn().mockResolvedValue(undefined),
    onDisconnect: vi.fn().mockResolvedValue(undefined),
    onReconnect: vi.fn().mockResolvedValue(undefined),
  };
}

/** Like `vpnValue`, but the reconnect starts: it runs its `before` step as the real one does. */
function startingVpnValue(status: VpnStatus): VpnContextValue & { onReconnect: ReturnType<typeof vi.fn> } {
  return {
    ...vpnValue(status),
    onReconnect: vi.fn(async (_between?: () => Promise<void>, before?: ReconnectBefore) => {
      if (before) await before();
    }),
  };
}

function mockBackend(overrides: Record<string, unknown> = {}) {
  vi.mocked(invoke).mockImplementation(async (cmd: string) => {
    if (cmd in overrides) {
      const answer = overrides[cmd];
      if (answer instanceof Error) throw answer;
      return answer;
    }
    if (cmd === "get_autostart") return false;
    if (cmd === "get_start_minimized") return false;
    if (cmd === "get_geodata_auto_update") return true;
    if (cmd === "get_client_verbose") return false;
    if (cmd === "get_log_retention") return { maxMb: 5, keepDays: 30 };
    return null;
  });
}

function calls(cmd: string) {
  return vi.mocked(invoke).mock.calls.filter(([name]) => name === cmd);
}

describe("GeneralSection: client verbose switch", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
    localStorage.clear();
    mockBackend();
  });

  it("shows the switch on after a restart and keeps a visible note while it is on", async () => {
    mockBackend({ get_client_verbose: true });
    render(<GeneralSection onSaved={vi.fn()} />);

    const target = screen.getByRole("switch", { name: CLIENT_VERBOSE });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));
    expect(screen.getByText("Подробный журнал включён")).toBeVisible();
  });

  it("shows no note while the switch is off", async () => {
    render(<GeneralSection onSaved={vi.fn()} />);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    expect(screen.queryByText("Подробный журнал включён")).toBeNull();
  });

  it("sits right after the logging row", () => {
    render(<GeneralSection onSaved={vi.fn()} />);
    const names = screen.getAllByRole("switch").map((el) => el.getAttribute("aria-label"));
    expect(names.indexOf(CLIENT_VERBOSE)).toBe(names.indexOf(LOGGING) + 1);
  });

  it("writes at once, with no question, when there is no VPN provider", async () => {
    render(<GeneralSection onSaved={vi.fn()} />);
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true })
    );
    expect(calls("set_client_verbose")).toHaveLength(1);
    expect(screen.queryByText("Когда применить настройку?")).toBeNull();
    expect(calls("note_planned_restart")).toHaveLength(0);
  });

  it("writes at once, with no question, while the provider says disconnected", async () => {
    const vpn = vpnValue("disconnected");
    render(
      <VpnProvider value={vpn}>
        <GeneralSection onSaved={vi.fn()} />
      </VpnProvider>
    );
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true })
    );
    expect(screen.queryByText("Когда применить настройку?")).toBeNull();
    expect(vpn.onReconnect).not.toHaveBeenCalled();
  });

  it("puts the switch back and reports through onSaveFailed when the write is refused", async () => {
    mockBackend({ set_client_verbose: new Error("settings file is read-only") });
    const onSaveFailed = vi.fn();
    render(<GeneralSection onSaved={vi.fn()} onSaveFailed={onSaveFailed} />);

    const target = screen.getByRole("switch", { name: CLIENT_VERBOSE });
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(target);

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "false"));
    expect(screen.queryByText(/read-only/)).toBeNull();
    expect(screen.queryByText("Подробный журнал включён")).toBeNull();
  });

  it("useOptionalVpn returns null outside the provider and the value inside it", () => {
    const seen: Array<VpnContextValue | null> = [];
    function Probe() {
      seen.push(useOptionalVpn());
      return null;
    }
    render(<Probe />);
    const vpn = vpnValue("connected");
    render(
      <VpnProvider value={vpn}>
        <Probe />
      </VpnProvider>
    );
    expect(seen[0]).toBeNull();
    expect(seen[seen.length - 1]).toBe(vpn);
  });

  it("has both strings of the new rows in both languages", () => {
    // The user never sees a raw key: every key this plan adds resolves in ru and en.
    for (const lang of ["ru", "en"] as const) {
      const t = i18n.getFixedT(lang);
      for (const key of [
        "settings.app.client_verbose",
        "settings.app.client_verbose_desc",
        "settings.app.client_verbose_on_note",
        "settings.app.dns_inside",
        "settings.app.dns_inside_desc",
        "settings.app.dns_inside_help",
        "settings.app.restart_title",
        "settings.app.restart_message",
        "settings.app.restart_now",
        "settings.app.restart_later",
        "settings.app.restart_next_connect",
        "settings.app.log_size",
        "settings.app.log_size_desc",
        "settings.app.log_keep",
        "settings.app.log_keep_desc",
      ]) {
        expect(t(key), `${lang}:${key}`).not.toBe(key);
      }
    }
  });
});


// ─── 37.1-09 Task 2: the question while the VPN is connected (D-19, E-01, E-04) ───

describe("GeneralSection: client verbose switch on a live connection", () => {
  const TITLE = "Когда применить настройку?";
  const MESSAGE = ru.settings.app.restart_message;
  const RECONNECT_NOW = "Переподключить сейчас";
  const LATER = "При следующем подключении";

  /** The two writes of this plan, in the order the app received them. */
  function writeOrder() {
    return vi
      .mocked(invoke)
      .mock.calls.map(([name]) => name)
      .filter((name) => ["set_client_verbose", "note_planned_restart"].includes(name));
  }

  function renderWith(vpn: VpnContextValue, onSaveFailed?: () => void) {
    return render(
      <VpnProvider value={vpn}>
        <GeneralSection onSaved={vi.fn()} onSaveFailed={onSaveFailed} />
      </VpnProvider>
    );
  }

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
    localStorage.clear();
    mockBackend();
  });

  it("asks before doing anything while connected", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));

    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));

    expect(await screen.findByText(TITLE)).toBeVisible();
    expect(screen.getByText(MESSAGE)).toBeVisible();
    expect(screen.getByRole("button", { name: RECONNECT_NOW })).toBeVisible();
    expect(screen.getByRole("button", { name: LATER })).toBeVisible();
    expect(calls("set_client_verbose")).toHaveLength(0);
    expect(vpn.onReconnect).not.toHaveBeenCalled();
  });

  it("«Переподключить сейчас» saves, then reconnects once with the planned restart as its before step", async () => {
    const vpn = startingVpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(calls("note_planned_restart")).toHaveLength(1));
    expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true });
    expect(invoke).toHaveBeenCalledWith("note_planned_restart", { kind: "client-verbose" });
    expect(writeOrder()).toEqual(["set_client_verbose", "note_planned_restart"]);

    // R2-01: the announcement is the reconnect's own `before` step, made once the reconnect has
    // started, never a call made ahead of a request that can still be dropped.
    const [between, before] = vpn.onReconnect.mock.calls[0];
    expect(between).toBeUndefined();
    expect(typeof before).toBe("function");
    const names = vi.mocked(invoke).mock.calls.map(([name]) => name);
    const noteAt = vi.mocked(invoke).mock.invocationCallOrder[names.indexOf("note_planned_restart")];
    expect(noteAt).toBeGreaterThan(vpn.onReconnect.mock.invocationCallOrder[0]);
    await waitFor(() => expect(screen.queryByText(TITLE)).toBeNull());
  });

  // R2-01: a reconnect that does not start (the DNS question was cancelled, another flow was busy)
  // never runs its `before` step, so nothing is announced and no planned-restart window opens.
  it("announces nothing when the reconnect does not start (cancelled DNS question, busy flow)", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true });
    expect(calls("note_planned_restart")).toHaveLength(0);
  });

  // R3-01: the reconnect was dropped because another connection flow is busy, so the step never ran.
  // The setting is saved; the user is told in plain words when it takes effect, not left to think
  // the core already logs verbosely.
  it("tells the user the setting applies on the next connect when a busy flow dropped the reconnect", async () => {
    const vpn = vpnValue("connected");
    vpn.onReconnect.mockRejectedValue(new Error(RECONNECT_BUSY));
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    expect(
      await screen.findByText("Сохранено. Настройка применится при следующем подключении"),
    ).toBeVisible();
    expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true });
    expect(calls("note_planned_restart")).toHaveLength(0);
    expect(screen.queryByText(/RECONNECT_BUSY/)).toBeNull();
  });

  it("says the same in English", async () => {
    i18n.changeLanguage("en");
    const vpn = vpnValue("connected");
    vpn.onReconnect.mockRejectedValue(new Error(RECONNECT_BUSY));
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: "Client verbose log" }));
    fireEvent.click(await screen.findByRole("button", { name: "Reconnect now" }));

    expect(
      await screen.findByText("Saved. The setting applies the next time you connect"),
    ).toBeVisible();
  });

  // The cancelled DNS question resolves the call without running the step too; that silence is
  // chosen by the user, so no sentence is added.
  it("adds no sentence when the reconnect resolves without running (the DNS question)", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByText(TITLE)).toBeNull());
    expect(screen.queryByText(/применится при следующем подключении/)).toBeNull();
  });

  // R2-02: the session moved on while the announcement ran and the reconnect stopped before its
  // teardown, so the announcement is taken back. The setting stays saved.
  it("withdraws the announcement when the reconnect stops after it", async () => {
    const vpn = vpnValue("connected");
    vpn.onReconnect.mockImplementation(
      async (_between?: () => Promise<void>, before?: ReconnectBefore) => {
        const undo = await before?.();
        if (typeof undo === "function") await undo();
        throw new Error(RECONNECT_SUPERSEDED);
      },
    );
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    await waitFor(() => expect(calls("withdraw_planned_restart")).toHaveLength(1));
    expect(calls("withdraw_planned_restart")[0][1]).toEqual({ kind: "client-verbose" });
    expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true });
    expect(screen.queryByText(/RECONNECT_SUPERSEDED/)).toBeNull();
    // The switch is free again for the next change.
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: CLIENT_VERBOSE })).not.toHaveAttribute("aria-busy"),
    );
  });

  it("still reconnects when the planned-restart entry cannot be written", async () => {
    mockBackend({ note_planned_restart: new Error("journal is not writable") });
    const vpn = startingVpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    expect(screen.queryByText(/journal/)).toBeNull();
  });

  it("does not reconnect when the setting itself was refused", async () => {
    mockBackend({ set_client_verbose: new Error("read-only") });
    const onSaveFailed = vi.fn();
    const vpn = vpnValue("connected");
    renderWith(vpn, onSaveFailed);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    expect(vpn.onReconnect).not.toHaveBeenCalled();
    expect(calls("note_planned_restart")).toHaveLength(0);
  });

  it("«Позже» saves the setting only", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    fireEvent.click(await screen.findByRole("button", { name: LATER }));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: true })
    );
    expect(vpn.onReconnect).not.toHaveBeenCalled();
    expect(calls("note_planned_restart")).toHaveLength(0);
    await waitFor(() => expect(screen.queryByText(TITLE)).toBeNull());
    expect(screen.getByRole("switch", { name: CLIENT_VERBOSE })).toHaveAttribute(
      "aria-checked",
      "true"
    );
  });

  // Owner UAT (2026-10-28): the question had no way back, so every switch was a saved change.
  it.each([
    ["«Отмена»", () => fireEvent.click(screen.getByRole("button", { name: "Отмена" }))],
    ["Escape", () => fireEvent.keyDown(document, { key: "Escape" })],
  ])("%s saves nothing and leaves the switch as it was", async (_label, dismiss) => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    await screen.findByText(TITLE);
    dismiss();

    await waitFor(() => expect(screen.queryByText(TITLE)).toBeNull());
    expect(calls("set_client_verbose")).toHaveLength(0);
    expect(vpn.onReconnect).not.toHaveBeenCalled();
    expect(screen.getByRole("switch", { name: CLIENT_VERBOSE })).toHaveAttribute(
      "aria-checked",
      "false"
    );
  });

  it("the question has a close cross that saves nothing", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));
    await screen.findByText(TITLE);
    expect(screen.getByRole("button", { name: "Отмена" })).toBeVisible();
    expect(screen.getByRole("button", { name: LATER })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: ru.buttons.close }));

    await waitFor(() => expect(screen.queryByText(TITLE)).toBeNull());
    expect(calls("set_client_verbose")).toHaveLength(0);
  });

  it.each(["connecting", "reconnecting", "recovering", "disconnecting"] as const)(
    "applies from the next connect with no question while %s",
    async (status) => {
      const vpn = vpnValue(status);
      renderWith(vpn);
      await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
      fireEvent.click(screen.getByRole("switch", { name: CLIENT_VERBOSE }));

      await waitFor(() => expect(calls("set_client_verbose")).toHaveLength(1));
      expect(screen.queryByText(TITLE)).toBeNull();
      expect(vpn.onReconnect).not.toHaveBeenCalled();
      expect(calls("note_planned_restart")).toHaveLength(0);
    }
  );

  it("gives one question and at most one reconnect for a double click", async () => {
    const vpn = startingVpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    const target = screen.getByRole("switch", { name: CLIENT_VERBOSE });
    fireEvent.click(target);
    fireEvent.click(target);

    expect(await screen.findAllByText(TITLE)).toHaveLength(1);
    const confirm = screen.getByRole("button", { name: RECONNECT_NOW });
    fireEvent.click(confirm);
    fireEvent.click(confirm);

    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    expect(calls("set_client_verbose")).toHaveLength(1);
    expect(calls("note_planned_restart")).toHaveLength(1);
  });

  it("asks the same question when switching off", async () => {
    mockBackend({ get_client_verbose: true });
    const vpn = vpnValue("connected");
    renderWith(vpn);
    const target = screen.getByRole("switch", { name: CLIENT_VERBOSE });
    await waitFor(() => expect(target).toHaveAttribute("aria-checked", "true"));
    fireEvent.click(target);

    expect(await screen.findByText(TITLE)).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: RECONNECT_NOW }));
    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    expect(invoke).toHaveBeenCalledWith("set_client_verbose", { enabled: false });
  });

  it("can ask again after the first question was answered", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    await waitFor(() => expect(calls("get_client_verbose")).toHaveLength(1));
    const target = screen.getByRole("switch", { name: CLIENT_VERBOSE });
    fireEvent.click(target);
    fireEvent.click(await screen.findByRole("button", { name: LATER }));
    await waitFor(() => expect(screen.queryByText(TITLE)).toBeNull());
    await waitFor(() => expect(target).not.toHaveAttribute("aria-busy"));

    fireEvent.click(target);
    expect(await screen.findByText(TITLE)).toBeVisible();
  });
});


// ─── The switch against DNS leaks: one for every connection, read by the core at its start ───

describe("GeneralSection: DNS leak protection", () => {
  const DNS = "Защита от утечек DNS";
  const TITLE = "Когда применить настройку?";
  const RECONNECT_NOW = "Переподключить сейчас";
  const LATER = "При следующем подключении";

  function renderWith(vpn: VpnContextValue) {
    return render(
      <VpnProvider value={vpn}>
        <GeneralSection onSaved={vi.fn()} />
      </VpnProvider>
    );
  }

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
    localStorage.clear();
    mockBackend({ get_dns_inside: false });
  });

  it("is off until the user presses it, and shows a stored choice", async () => {
    const { unmount } = render(<GeneralSection onSaved={vi.fn()} />);
    await waitFor(() => expect(calls("get_dns_inside")).toHaveLength(1));
    expect(screen.getByRole("switch", { name: DNS })).toHaveAttribute("aria-checked", "false");
    unmount();

    mockBackend({ get_dns_inside: true });
    render(<GeneralSection onSaved={vi.fn()} />);
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: DNS })).toHaveAttribute("aria-checked", "true")
    );
  });

  it("is saved at once while nothing is connected", async () => {
    const vpn = vpnValue("disconnected");
    renderWith(vpn);
    fireEvent.click(screen.getByRole("switch", { name: DNS }));

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("set_dns_inside", { enabled: true }));
    expect(screen.queryByText(TITLE)).toBeNull();
    expect(vpn.onReconnect).not.toHaveBeenCalled();
  });

  it("asks on a live connection, then reconnects once and announces nothing to the drop journal", async () => {
    const vpn = startingVpnValue("connected");
    renderWith(vpn);
    fireEvent.click(screen.getByRole("switch", { name: DNS }));
    expect(await screen.findByText(TITLE)).toBeVisible();
    expect(calls("set_dns_inside")).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: RECONNECT_NOW }));
    await waitFor(() => expect(vpn.onReconnect).toHaveBeenCalledTimes(1));
    expect(vpn.onReconnect).toHaveBeenCalledWith(undefined, undefined);
    expect(invoke).toHaveBeenCalledWith("set_dns_inside", { enabled: true });
    expect(calls("note_planned_restart")).toHaveLength(0);
    // The question of one switch never writes the other one.
    expect(calls("set_client_verbose")).toHaveLength(0);
  });

  it("can wait for the next connect", async () => {
    const vpn = vpnValue("connected");
    renderWith(vpn);
    fireEvent.click(screen.getByRole("switch", { name: DNS }));
    fireEvent.click(await screen.findByRole("button", { name: LATER }));

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("set_dns_inside", { enabled: true }));
    expect(vpn.onReconnect).not.toHaveBeenCalled();
  });

  it("says in its own row that a busy flow put it off", async () => {
    const vpn = vpnValue("connected");
    vpn.onReconnect.mockRejectedValue(new Error(RECONNECT_BUSY));
    renderWith(vpn);
    fireEvent.click(screen.getByRole("switch", { name: DNS }));
    fireEvent.click(await screen.findByRole("button", { name: RECONNECT_NOW }));

    expect(
      await screen.findAllByText("Сохранено. Настройка применится при следующем подключении")
    ).toHaveLength(1);
  });

  it("goes back when the app refuses to store it", async () => {
    mockBackend({ get_dns_inside: false, set_dns_inside: new Error("read-only") });
    const onSaveFailed = vi.fn();
    render(<GeneralSection onSaved={vi.fn()} onSaveFailed={onSaveFailed} />);
    const target = screen.getByRole("switch", { name: DNS });
    fireEvent.click(target);

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    expect(onSaveFailed).toHaveBeenCalledWith();
    expect(target).toHaveAttribute("aria-checked", "false");
  });
});


// ─── 37.1-09 Task 3: log size and age (D-13) ───

describe("GeneralSection: log retention selects", () => {
  const SIZE = "Размер логов";
  const KEEP = "Хранить логи";

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
    localStorage.clear();
    mockBackend({ get_logging_enabled: true });
  });

  /** Open a select by its accessible name and pick an option by its visible text. */
  function choose(selectName: string, optionText: string) {
    fireEvent.click(screen.getByRole("combobox", { name: selectName }));
    fireEvent.click(screen.getByRole("option", { name: new RegExp(optionText) }));
  }

  it("shows both selects with the stored values while logging is on", async () => {
    mockBackend({ get_logging_enabled: true, get_log_retention: { maxMb: 20, keepDays: 90 } });
    render(<GeneralSection onSaved={vi.fn()} />);

    const size = await screen.findByRole("combobox", { name: SIZE });
    const keep = screen.getByRole("combobox", { name: KEEP });
    await waitFor(() => expect(size).toHaveTextContent("20 МБ"));
    await waitFor(() => expect(keep).toHaveTextContent("90 дней"));
  });

  it("offers exactly the allowed sizes and ages, with the right plural forms", async () => {
    mockBackend({ get_logging_enabled: true, get_log_retention: { maxMb: 5, keepDays: 7 } });
    render(<GeneralSection onSaved={vi.fn()} />);

    fireEvent.click(await screen.findByRole("combobox", { name: SIZE }));
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "5 МБ",
      "20 МБ",
      "50 МБ",
    ]);
    fireEvent.keyDown(screen.getByRole("combobox", { name: SIZE }), { key: "Escape" });

    fireEvent.click(screen.getByRole("combobox", { name: KEEP }));
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "7 дней",
      "30 дней",
      "90 дней",
    ]);
  });

  it("falls back to 5 МБ and 30 дней when the app answers nothing", async () => {
    mockBackend({ get_logging_enabled: true, get_log_retention: null });
    render(<GeneralSection onSaved={vi.fn()} />);

    expect(await screen.findByRole("combobox", { name: SIZE })).toHaveTextContent("5 МБ");
    expect(screen.getByRole("combobox", { name: KEEP })).toHaveTextContent("30 дней");
  });

  it("saves the new size with the current age, once", async () => {
    mockBackend({ get_logging_enabled: true, get_log_retention: { maxMb: 5, keepDays: 90 } });
    const onSaved = vi.fn();
    render(<GeneralSection onSaved={onSaved} />);
    await waitFor(() =>
      expect(screen.getByRole("combobox", { name: KEEP })).toHaveTextContent("90 дней")
    );

    choose(SIZE, "20 МБ");

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_log_retention", { maxMb: 20, keepDays: 90 })
    );
    expect(calls("set_log_retention")).toHaveLength(1);
    await waitFor(() => expect(onSaved).toHaveBeenCalled());
    expect(screen.getByRole("combobox", { name: SIZE })).toHaveTextContent("20 МБ");
  });

  it("saves the new age with the current size, once", async () => {
    mockBackend({ get_logging_enabled: true, get_log_retention: { maxMb: 50, keepDays: 30 } });
    render(<GeneralSection onSaved={vi.fn()} />);
    await waitFor(() =>
      expect(screen.getByRole("combobox", { name: SIZE })).toHaveTextContent("50 МБ")
    );

    choose(KEEP, "7 дней");

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_log_retention", { maxMb: 50, keepDays: 7 })
    );
    expect(calls("set_log_retention")).toHaveLength(1);
  });

  it("restores the previous value and reports a refused write", async () => {
    mockBackend({
      get_logging_enabled: true,
      get_log_retention: { maxMb: 5, keepDays: 30 },
      set_log_retention: new Error("settings file is read-only"),
    });
    const onSaveFailed = vi.fn();
    render(<GeneralSection onSaved={vi.fn()} onSaveFailed={onSaveFailed} />);
    await waitFor(() => expect(calls("get_log_retention")).toHaveLength(1));

    choose(SIZE, "50 МБ");

    await waitFor(() => expect(onSaveFailed).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(screen.getByRole("combobox", { name: SIZE })).toHaveTextContent("5 МБ")
    );
    expect(screen.queryByText(/read-only/)).toBeNull();
  });

  it("does not render the selects while logging is off", async () => {
    mockBackend({ get_logging_enabled: false });
    render(<GeneralSection onSaved={vi.fn()} />);
    await waitFor(() => expect(calls("get_logging_enabled")).toHaveLength(1));

    expect(screen.queryByRole("combobox", { name: SIZE })).toBeNull();
    expect(screen.queryByRole("combobox", { name: KEEP })).toBeNull();
  });

  it("shows them as soon as logging is switched on", async () => {
    mockBackend({ get_logging_enabled: false });
    render(<GeneralSection onSaved={vi.fn()} />);
    await waitFor(() => expect(calls("get_logging_enabled")).toHaveLength(1));

    fireEvent.click(screen.getByRole("switch", { name: LOGGING }));

    expect(await screen.findByRole("combobox", { name: SIZE })).toBeVisible();
    expect(screen.getByRole("combobox", { name: KEEP })).toBeVisible();
  });
});
