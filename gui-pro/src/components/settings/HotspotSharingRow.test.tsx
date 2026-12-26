import { StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import i18n from "../../shared/i18n";
import { HOTSPOT_SHARING_EVENT } from "../../shared/ipc/events";
import { HotspotSharingRow, type HotspotSharingRowProps } from "./HotspotSharingRow";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

const LABEL = "Раздавать VPN через хот-спот";
const DESCRIPTION = "Когда VPN подключён, устройства хот-спота Windows выходят в интернет через него";

/** What the backend answers, set by each test. */
let stored: () => Promise<unknown>;
let write: () => Promise<unknown>;
let state: () => Promise<unknown>;
let listeners: Set<(event: { payload: unknown }) => void>;

beforeEach(async () => {
  vi.clearAllMocks();
  await i18n.changeLanguage("ru");
  stored = async () => true;
  write = async () => undefined;
  state = async () => words("supported");
  listeners = new Set();
  vi.mocked(listen).mockImplementation(async (name, callback) => {
    expect(name).toBe(HOTSPOT_SHARING_EVENT);
    const listener = callback as (event: { payload: unknown }) => void;
    listeners.add(listener);
    return () => listeners.delete(listener);
  });
  vi.mocked(invoke).mockImplementation(async (cmd: string) => {
    if (cmd === "hotspot_sharing") return stored();
    if (cmd === "set_hotspot_sharing") return write();
    if (cmd === "hotspot_share_state") return state();
    throw new Error(`unexpected command ${cmd}`);
  });
});

const words = (support: string, trouble: string | null = null) => ({ support, trouble });
const toggle = () => screen.getByRole("switch", { name: LABEL });
const calls = (command: string) =>
  vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === command);

async function settle() {
  await act(async () => {
    for (let i = 0; i < 8; i++) await Promise.resolve();
  });
}

async function show(props: HotspotSharingRowProps = {}) {
  const view = render(<HotspotSharingRow {...props} />);
  await settle();
  return view;
}

async function press() {
  await act(async () => {
    fireEvent.click(toggle());
  });
  await settle();
}

async function emit(payload: unknown) {
  await act(async () => {
    listeners.forEach((listener) => listener({ payload }));
  });
}

/** A call the test answers by hand. */
function deferred() {
  let resolve!: (value: unknown) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<unknown>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("HotspotSharingRow — the setting", () => {
  it("cannot be pressed before the backend has answered", async () => {
    const answer = deferred();
    stored = () => answer.promise;
    await show();

    expect(toggle()).toBeDisabled();
    expect(toggle()).toHaveAttribute("aria-checked", "false");
    expect(toggle()).toHaveAccessibleDescription(DESCRIPTION);
    await press();
    expect(calls("set_hotspot_sharing")).toEqual([]);

    await act(async () => {
      answer.resolve(true);
    });
    await settle();
    expect(toggle()).toBeEnabled();
    expect(toggle()).toHaveAttribute("aria-checked", "true");
  });

  it("shows the stored value", async () => {
    stored = async () => false;
    await show();

    expect(toggle()).toHaveAttribute("aria-checked", "false");
  });

  it.each([
    ["a failed read", () => Promise.reject(new Error("boom"))],
    ["no answer", async () => null],
    ["a word", async () => "false"],
  ])("is on, as after a fresh install, after %s", async (_name, answer) => {
    stored = answer;
    await show();

    expect(toggle()).toHaveAttribute("aria-checked", "true");
    expect(toggle()).toBeEnabled();
  });

  it("keeps the value it knows when a later read fails", async () => {
    stored = async () => false;
    const { rerender } = await show({ active: false });

    stored = () => Promise.reject(new Error("boom"));
    rerender(<HotspotSharingRow active />);
    await settle();

    expect(toggle()).toHaveAttribute("aria-checked", "false");
  });

  it("moves at once, stays busy while writing and confirms only after the write", async () => {
    const pending = deferred();
    write = () => pending.promise;
    const onSaved = vi.fn();
    await show({ onSaved });

    await press();
    expect(toggle()).toHaveAttribute("aria-checked", "false");
    expect(toggle()).toHaveAttribute("aria-busy", "true");
    expect(calls("set_hotspot_sharing")).toEqual([["set_hotspot_sharing", { enabled: false }]]);
    expect(onSaved).not.toHaveBeenCalled();

    await act(async () => {
      pending.resolve(undefined);
    });
    await settle();
    expect(toggle()).not.toHaveAttribute("aria-busy", "true");
    expect(toggle()).toHaveAttribute("aria-checked", "false");
    expect(onSaved).toHaveBeenCalledTimes(1);
  });

  it("switches on again", async () => {
    stored = async () => false;
    await show();

    await press();

    expect(toggle()).toHaveAttribute("aria-checked", "true");
    expect(calls("set_hotspot_sharing")).toEqual([["set_hotspot_sharing", { enabled: true }]]);
  });

  it("puts the handle back after a refused write, and shows no text of the backend", async () => {
    write = () => Promise.reject(new Error("C:/secret/path"));
    const onSaved = vi.fn();
    const onSaveFailed = vi.fn();
    await show({ onSaved, onSaveFailed });

    await press();

    expect(toggle()).toHaveAttribute("aria-checked", "true");
    expect(toggle()).not.toHaveAttribute("aria-busy", "true");
    expect(onSaveFailed.mock.calls).toEqual([[]]);
    expect(onSaved).not.toHaveBeenCalled();
    expect(document.body.textContent).not.toContain("secret");
  });

  it("ignores the answer to a question asked before a write", async () => {
    const late = deferred();
    const { rerender } = await show({ active: false });
    stored = () => late.promise;
    rerender(<HotspotSharingRow active />);

    await press();
    await act(async () => {
      late.resolve(true);
    });
    await settle();

    expect(toggle()).toHaveAttribute("aria-checked", "false");
  });

  it("does not ask while a write runs", async () => {
    const pending = deferred();
    write = () => pending.promise;
    const { rerender } = await show({ active: false });
    await press();
    const before = calls("hotspot_sharing").length;

    rerender(<HotspotSharingRow active />);
    await settle();

    expect(calls("hotspot_sharing")).toHaveLength(before);
    expect(toggle()).toHaveAttribute("aria-checked", "false");
  });

  it("knows the stored value before the settings come on screen", async () => {
    stored = async () => false;
    await show({ active: false });

    expect(toggle()).toHaveAttribute("aria-checked", "false");
  });

  it("reads the value again when the settings come on screen", async () => {
    let value = true;
    stored = async () => value;
    const { rerender } = await show({ active: false });

    value = false;
    rerender(<HotspotSharingRow active />);
    await settle();

    expect(toggle()).toHaveAttribute("aria-checked", "false");
  });
});

describe("HotspotSharingRow — what keeps the hotspot from the VPN", () => {
  it.each([
    ["unsupported", "Недоступно: Windows на этом компьютере не может раздавать VPN"],
    ["no_adapter", "Недоступно: этот компьютер не может раздавать Wi-Fi"],
    ["policy", "Недоступно: хот-спот запрещён администратором"],
  ])("«%s» puts the switch out of reach and says why", async (support, text) => {
    state = async () => words(support, "failed");
    await show();

    expect(toggle()).toBeDisabled();
    expect(toggle()).toHaveAttribute("aria-checked", "false");
    expect(toggle()).toHaveAccessibleDescription(text);
    expect(screen.queryByText(DESCRIPTION)).not.toBeInTheDocument();
    await press();
    expect(calls("set_hotspot_sharing")).toEqual([]);
  });

  it.each([
    ["foreign", "Сейчас не работает: Windows уже раздаёт другое подключение"],
    ["overlap", "Сейчас не работает: ваша сеть занимает адреса хот-спота"],
    ["failed", "Не удалось перевести хот-спот на VPN. Выключите и включите его в Windows"],
    ["stuck", "Хот-спот не восстановлен. Выключите и включите его в Windows"],
    ["off", "Хот-спот выключен. Включите его в Windows"],
  ])("«%s» is told in place of the description and leaves the switch alone", async (trouble, text) => {
    state = async () => words("supported", trouble);
    await show();

    expect(toggle()).toBeEnabled();
    expect(toggle()).toHaveAttribute("aria-checked", "true");
    expect(toggle()).toHaveAccessibleDescription(text);
    expect(screen.queryByText(DESCRIPTION)).not.toBeInTheDocument();
  });

  it("speaks English too", async () => {
    await i18n.changeLanguage("en");
    state = async () => words("supported", "off");
    await show();

    expect(screen.getByRole("switch", { name: "Share the VPN over the hotspot" })).toHaveAccessibleDescription(
      "The hotspot is off. Turn it on in Windows",
    );
  });

  it.each([
    ["nothing", null],
    ["a word it does not know", { support: "brand_new", trouble: "brand_new" }],
    ["another shape", { support: 7, trouble: {} }],
  ])("shows the ordinary description after %s", async (_name, answer) => {
    state = async () => answer;
    await show();

    expect(toggle()).toBeEnabled();
    expect(toggle()).toHaveAccessibleDescription(DESCRIPTION);
    expect(document.body.textContent).not.toContain("brand_new");
  });

  it("follows the event, and the text goes when the trouble does", async () => {
    await show();

    await emit(words("supported", "failed"));
    expect(toggle()).toHaveAccessibleDescription(/^Не удалось перевести хот-спот на VPN/);

    await emit("nonsense");
    expect(toggle()).toHaveAccessibleDescription(/^Не удалось перевести хот-спот на VPN/);

    await emit(words("supported"));
    expect(toggle()).toHaveAccessibleDescription(DESCRIPTION);
  });

  it("does not let an older answer overwrite an event", async () => {
    const late = deferred();
    state = () => late.promise;
    await show();

    await emit(words("supported", "off"));
    await act(async () => {
      late.resolve(words("supported"));
    });
    await settle();

    expect(toggle()).toHaveAccessibleDescription("Хот-спот выключен. Включите его в Windows");
  });

  it("asks although the listener could not be set up", async () => {
    vi.mocked(listen).mockRejectedValue(new Error("boom"));
    state = async () => words("supported", "stuck");
    await show();

    expect(toggle()).toHaveAccessibleDescription(/^Хот-спот не восстановлен/);
  });

  it("listens once under StrictMode and stops when it goes", async () => {
    const { unmount } = render(
      <StrictMode>
        <HotspotSharingRow />
      </StrictMode>,
    );
    await settle();
    expect(listeners.size).toBe(1);

    unmount();
    expect(listeners.size).toBe(0);
  });

  it("asks every 5 s while the settings are on screen and never while they are not", async () => {
    vi.useFakeTimers();
    try {
      const { rerender } = await show();
      state = async () => words("supported", "stuck");
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5000);
      });
      expect(toggle()).toHaveAccessibleDescription(/^Хот-спот не восстановлен/);

      rerender(<HotspotSharingRow active={false} />);
      const before = calls("hotspot_share_state").length;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20_000);
      });
      expect(calls("hotspot_share_state")).toHaveLength(before);
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not ask while the window is hidden in the tray", async () => {
    vi.useFakeTimers();
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    try {
      await show();
      const before = calls("hotspot_share_state").length;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20_000);
      });
      expect(calls("hotspot_share_state")).toHaveLength(before);
    } finally {
      visibility.mockRestore();
      vi.useRealTimers();
    }
  });
});
