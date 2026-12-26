// Phase 13 / Plan 13-02 (Wave 1) — the per-kind copy map for the connection notification plate.
//
// Promoted to production from the `TOK` + `toasts` maps in `Notification.stories.tsx` (the story
// surface D-25 pins). This module is the single source of truth for WHICH icon / colour / title /
// body a NotifyKind renders. It is a PURE data map — no window, no I/O — so it can be snapshot-
// tested in isolation before the plate component exists (Wave 2).
//
// Divergences from the story (deliberate):
//   - DROP `connecting` and `disconnecting` — the 2 transient wire-states are NOT notification
//     kinds (D-01); only the 7 outcome kinds fire.
//   - ADD `disconnected` — the story has no «Отключено» toast, but D-01 fires it, so it is added
//     here (title «Отключено», Power icon, muted colour).
//
// D-29 / T-13-SEC-01: bodies interpolate the config DISPLAY NAME only (via `buildBody`), never the
// endpoint password or `.toml` content. The config name is a plain string, rendered as React text
// (no innerHTML — V5).
//
// 13-07 (UAT round-3 defect 2): the copy is now BILINGUAL (ru + en). The plate is a separate Vite
// entry (own webview) so it does NOT round-trip through the main-window i18n store; instead the app's
// effective language ("ru" | "en") is mirrored into Rust (`set_plate_language`) and threaded into the
// `notify-plate` payload, and the plate selects the copy for that language here. Russian stays the
// PRIMARY language (the app's default); English mirrors it — matching the repo's ru-primary/en-mirror
// i18n convention. (Before 13-07 the copy was hardcoded Russian, so the plate stayed Russian on the
// English app language.)
import {
  CheckCircle2,
  RefreshCw,
  AlertTriangle,
  ArrowRightLeft,
  Power,
  Ban,
  Info,
  ShieldAlert,
  ShieldCheck,
  Wifi,
  WifiOff,
  type LucideIcon,
} from "lucide-react";

/** The 7 production notification kinds (the wire values the plate renders). The 2 transient
 *  wire-states (connecting / disconnecting) are deliberately absent (D-01).
 *
 *  13-10 (§A): PLUS `switching` — a NEW transient START kind fired directly by the Rust setter
 *  `set_switch_or_reconnect_pending(true)` the moment a DELIBERATE server switch begins — AUTO
 *  (the engine) or MANUAL («Переключиться» on another card; review #6, the FE threads an
 *  `isSwitch` hint so the Rust seam tells a switch from a same-server reconnect even though both
 *  manual flows carry origin=Manual) — so the owner SEES «Переключение…» while the servers change
 *  (the terminal «Переключено автоматически» / «Подключено» then REPLACES it via the latest-wins
 *  staging). It is FE-only: it is NOT produced by the pure Rust `decide_notification` decider
 *  (which stays at its 7 outcome kinds) — the setter fires this wire key straight to
 *  `fire_plate_tail`. A manual save-and-reconnect (same server) has its OWN FE-only start kind
 *  `applyingSettings` (Phase 22 UAT — see its entry below), so the voluntary save no longer borrows
 *  `reconnecting`'s link-drop copy. */
export type NotifyKind =
  | "connected"
  | "connectionError"
  | "reconnecting"
  | "recovering"
  | "autoSwitched"
  | "autoConnected"
  | "disconnected"
  | "switching"
  // A VOLUNTARY same-server save-and-reconnect start plate («Настройки применены — переподключение»).
  // Split off `reconnecting` (Phase 22 UAT): reusing `reconnecting` made a deliberate settings-save
  // falsely announce «Связь прервалась — идёт восстановление» (a link-drop message). FE-only, like
  // `switching` — the pure Rust `decide_notification` never emits it; `start_plate_wire_key` maps the
  // FE `isSwitch:false` hint to it. The INVOLUNTARY drop keeps `reconnecting`.
  | "applyingSettings"
  // Part B (cancel notification): a USER CANCEL of an in-flight connect — «Подключение отменено». A
  // DIFFERENT event from `disconnected` («Отключено») per the owner (a cancel aborts a connect that
  // never completed). Fired by the pure Rust `decide_notification` (NotifyKind::Cancelled, wire key
  // "cancelled") when the FE-raised `pending_cancel` intent is set on a terminal Disconnected. NEUTRAL
  // (not-success, not-error) — Ban icon + muted colour, like `disconnected`.
  | "cancelled"
  // Owner UAT 2026-10-28: the live session moved from HTTP/3 to HTTP/2 inside one status (the core
  // recovered by itself over HTTP/2). Information only: nothing broke and nothing is asked. Fired
  // straight by the Rust `fire_http2_switch_plate`, never by the pure decider.
  | "http2Switched"
  // Phase 40 (D-12, S3): Kill Switch holds the internet closed while the server is out of reach.
  // Fired once by the Rust `set_held` rising edge, never by the pure decider. Carries the one
  // «Отключить» action (`actions`).
  | "connectionHeld"
  // Phase 40 (D-12, S3): the hold ended because the server answered again. Fired once by the Rust
  // `set_held` falling edge on recovery; it replaces the ordinary «Подключено» plate of that edge.
  | "connectionRestored"
  // Phase 41 (D-36): the hotspot of Windows was to share the VPN and does not. Fired by the worker of
  // the sharing, once per period, and never with a button: what helps is done in Windows. Its devices
  // reach the internet past the VPN, Kill Switch holds them back, something else in Windows is in the
  // way, Windows cannot share the VPN on this computer, or the hotspot stayed off.
  | "hotspotDirect"
  | "hotspotBlocked"
  | "hotspotHindered"
  | "hotspotUnable"
  | "hotspotOff";

/** What a plate button does; `notification.tsx` maps each to its command. */
export type PlateActionId = "disconnect";

/** The two languages the plate copy supports — mirrors the app's ru-primary / en-mirror i18n.
 *  Threaded from Rust (`set_plate_language`, whitelisted to these two values). */
export type PlateLang = "ru" | "en";

/** One entry of the copy map: the language-independent icon COMPONENT + CSS colour TOKEN, plus the
 *  per-language `title` and `body` builder. `body` takes the display name only — never a password
 *  (D-29). */
export interface NotificationCopy {
  /** State icon (Lucide component). The plate paints it in `iconColor`. Language-independent. */
  icon: LucideIcon;
  /** CSS colour token for the icon — a `--color-status-*` / `--color-text-muted` var(), no hex.
   *  Language-independent. */
  iconColor: string;
  /** Bold title — the short state word, per language. */
  title: Record<PlateLang, string>;
  /** Build the quiet one-line body from the live config display name (never the password), per
   *  language. */
  body: Record<PlateLang, (configName: string) => string>;
  /** The buttons under the body, in their order from left to right. A kind without them renders no
   *  action row. */
  actions?: { id: PlateActionId; label: Record<PlateLang, string> }[];
}

/** Icon colour tokens — one source of truth for the connected / warning / error / muted buckets.
 *  These mirror `Notification.stories.tsx`'s `TOK`; they are `var(--…)` tokens, never hardcoded hex. */
const TOK = {
  connected: "var(--color-status-connected)",
  warning: "var(--color-status-warning)",
  error: "var(--color-status-error)",
  muted: "var(--color-text-muted)",
  info: "var(--color-status-info)",
} as const;

/** The per-kind copy map — exactly the 7 outcome kinds, keyed by their wire value.
 *  `satisfies` (not `:`) so the literal keeps its precise key set for the static key assertions in
 *  the test while still being checked against `Record<NotifyKind, NotificationCopy>`. */
export const notificationCopy = {
  connected: {
    icon: CheckCircle2,
    iconColor: TOK.connected,
    title: { ru: "Подключено", en: "Connected" },
    body: {
      ru: (name: string) => `VPN активен: «${name}»`,
      en: (name: string) => `VPN active: "${name}"`,
    },
  },
  connectionError: {
    icon: AlertTriangle,
    iconColor: TOK.error,
    title: { ru: "Ошибка подключения", en: "Connection error" },
    body: {
      // Owner override (Phase 19 UAT): «связаться» read wrong («собаки»); the plain «подключиться к»
      // is what the endpoint actually did, even though it lightly echoes the title «подключения».
      ru: (name: string) => `Не удалось подключиться к «${name}»`,
      en: (name: string) => `Couldn't connect to "${name}"`,
    },
  },
  reconnecting: {
    icon: RefreshCw,
    iconColor: TOK.warning,
    title: { ru: "Переподключение", en: "Reconnecting" },
    body: {
      // Impersonal — the plate never speaks in the first person («восстанавливаю» → «идёт восстановление»).
      ru: () => "Связь прервалась — идёт восстановление",
      en: () => "Connection lost — restoring",
    },
  },
  recovering: {
    icon: RefreshCw,
    iconColor: TOK.warning,
    title: { ru: "Ожидание сети", en: "Waiting for network" },
    body: {
      // Impersonal + no title/body dup (title carries «сети»; body adds the outcome).
      ru: () => "Переподключение произойдёт автоматически",
      en: () => "Will reconnect automatically",
    },
  },
  autoSwitched: {
    icon: ArrowRightLeft,
    iconColor: TOK.connected,
    title: { ru: "Переключено автоматически", en: "Switched automatically" },
    body: {
      // No dup with the title «Переключено автоматически» — body drops «переключено», gives the target.
      ru: (name: string) => `Связь ухудшилась, теперь «${name}»`,
      en: (name: string) => `Signal degraded, now "${name}"`,
    },
  },
  autoConnected: {
    icon: Power,
    iconColor: TOK.connected,
    title: { ru: "Автоподключение при запуске", en: "Auto-connect on launch" },
    body: {
      // No dup with the title «Автоподключение…» (both root «подключ») — body states what's active.
      ru: (name: string) => `Активен сервер «${name}»`,
      en: (name: string) => `Server "${name}" active`,
    },
  },
  // NEW (the story lacks a `disconnected` toast): D-01 fires «Отключено» on the tunnel going down.
  disconnected: {
    icon: Power,
    iconColor: TOK.muted,
    title: { ru: "Отключено", en: "Disconnected" },
    body: {
      // No dup with the title «Отключено»/«отключён» — body states the consequence instead.
      ru: () => "Трафик идёт напрямую",
      en: () => "Traffic goes directly",
    },
  },
  // Part B (cancel notification): a USER CANCEL of an in-flight connect — «Подключение отменено». A
  // DIFFERENT event from «Отключено» (owner requirement): the connect never completed, so it is not a
  // disconnect of a live tunnel. NEUTRAL like `disconnected` (Ban icon + muted colour — not-success,
  // not-error). Name-independent body (no config-name interpolation) — the target connect was aborted,
  // and «Соединение не установлено» reads honestly whether or not a config name is known.
  cancelled: {
    icon: Ban,
    iconColor: TOK.muted,
    title: { ru: "Подключение отменено", en: "Connection cancelled" },
    body: {
      // No title/body word-dup («подключение» would echo the title) — body states the outcome.
      ru: () => "Соединение не установлено",
      en: () => "No connection was established",
    },
  },
  // 13-10 (§A): the switch START plate — fired the moment a deliberate server switch begins (Rust
  // `set_switch_or_reconnect_pending(true)` with the switch hint / an AutoSwitch pending origin), so
  // the owner SEES the switch happening. A TRANSIENT/start kind — no config-name interpolation in the
  // body (the target server is not yet chosen at start time; the terminal «Переключено автоматически»
  // carries the name when it replaces this). ArrowRightLeft + warning colour mirror `autoSwitched`, so
  // the start→result pair reads as one continuous switch. (A manual save-and-reconnect uses its own
  // `applyingSettings` kind below, so it is not a second entry here.)
  //
  // review #6 (owner decision): the copy is NEUTRAL — no degraded-signal claim (this kind now
  // fires for the MANUAL switch too, where nothing degraded), and IMPERSONAL — the plate never speaks in
  // the first person («Переключаюсь…»/«Переключаю сервер…» → «Переключение…»/«Переход на другой сервер»).
  // On the AUTO switch the neutral copy stays honest — the terminal «Переключено автоматически» plate
  // still carries the «Связь ухудшилась …» explanation.
  switching: {
    icon: ArrowRightLeft,
    iconColor: TOK.warning,
    title: { ru: "Переключение…", en: "Switching…" },
    body: {
      ru: () => "Переход на другой сервер",
      en: () => "Moving to another server",
    },
  },
  // Phase 22 UAT: the VOLUNTARY same-server save-and-reconnect start plate. handleReconnect is always a
  // save-and-reconnect (routing rules OR a config edit), so the body honestly states «настройки применены»
  // — NOT the involuntary `reconnecting` body «Связь прервалась …», which falsely implied a link drop when
  // the user had just saved. Same RefreshCw + warning visual family as `reconnecting`; impersonal, no
  // config-name interpolation (a start plate; the terminal «Подключено» replaces it via latest-wins staging).
  applyingSettings: {
    icon: RefreshCw,
    iconColor: TOK.warning,
    title: { ru: "Переподключение", en: "Reconnecting" },
    body: {
      ru: () => "Настройки применены — переподключение",
      en: () => "Settings applied — reconnecting",
    },
  },
  // Owner UAT 2026-10-28: a calm fact, not a warning: the info colour and no action.
  http2Switched: {
    icon: Info,
    iconColor: TOK.info,
    title: { ru: "Переключено на HTTP/2", en: "Switched to HTTP/2" },
    body: {
      // No display name (no active config resolved): a sentence without empty quotes.
      ru: (name: string) =>
        name ? `«${name}» работает по HTTP/2: HTTP/3 был нестабилен` : "Подключение работает по HTTP/2: HTTP/3 был нестабилен",
      en: (name: string) =>
        name ? `"${name}" now runs over HTTP/2: HTTP/3 was unstable` : "The connection now runs over HTTP/2: HTTP/3 was unstable",
    },
  },
  // Fired by `set_held` (rising edge) in `commands/vpn.rs` through `notify::fire_connection_held_plate`.
  // The wording is the approved record (40-KILL-SWITCH-DECISIONS, `## Approved wording`); fixed text,
  // no server data (D-29).
  connectionHeld: {
    icon: ShieldAlert,
    iconColor: TOK.warning,
    title: { ru: "Нет связи с сервером", en: "No connection to the server" },
    body: {
      ru: () => "Kill Switch закрыл интернет",
      en: () => "Kill Switch closed the internet",
    },
    actions: [{ id: "disconnect", label: { ru: "Отключить", en: "Disconnect" } }],
  },
  // Fired by `set_held` (falling edge on recovery) through `notify::fire_connection_restored_plate`.
  connectionRestored: {
    icon: ShieldCheck,
    iconColor: TOK.connected,
    title: { ru: "Связь восстановлена", en: "Connection restored" },
    body: {
      ru: () => "Интернет снова идёт через VPN",
      en: () => "The internet goes through the VPN again",
    },
  },
  // Each hotspot kind is written out as its own literal: the Rust tests look for the key in this
  // file. Fixed text, no profile or network name.
  hotspotDirect: {
    icon: Wifi,
    iconColor: TOK.warning,
    title: { ru: "Хот-спот без VPN", en: "Hotspot without the VPN" },
    body: {
      ru: () => "Устройства выходят в интернет напрямую. Выключите и включите хот-спот в Windows",
      en: () => "Devices reach the internet directly. Turn the hotspot off and on in Windows",
    },
  },
  hotspotBlocked: {
    icon: WifiOff,
    iconColor: TOK.warning,
    title: { ru: "Хот-спот без интернета", en: "Hotspot without internet" },
    body: {
      ru: () => "Kill Switch не выпускает устройства мимо VPN. Выключите и включите хот-спот в Windows",
      en: () => "Kill Switch keeps devices from going past the VPN. Turn the hotspot off and on in Windows",
    },
  },
  // Turning the hotspot off and on would not help here; the settings name what is in the way.
  hotspotHindered: {
    icon: Wifi,
    iconColor: TOK.warning,
    title: { ru: "Хот-спот не раздаёт VPN", en: "The hotspot does not share the VPN" },
    body: {
      ru: () => "Причина — в настройках, «Авто-режим»",
      en: () => "The reason is in Settings, “Auto mode”",
    },
  },
  hotspotUnable: {
    icon: Wifi,
    iconColor: TOK.warning,
    title: { ru: "Хот-спот без VPN", en: "Hotspot without the VPN" },
    body: {
      ru: () => "Этот компьютер не может раздавать VPN. Устройства выходят в интернет напрямую",
      en: () => "This computer cannot share the VPN. Devices reach the internet directly",
    },
  },
  hotspotOff: {
    icon: WifiOff,
    iconColor: TOK.warning,
    title: { ru: "Хот-спот выключен", en: "Hotspot is off" },
    body: {
      ru: () => "Включите его снова в Windows",
      en: () => "Turn it on again in Windows",
    },
  },
} satisfies Record<NotifyKind, NotificationCopy>;

/** The × close affordance copy (review #11) — the plate IconButton's `aria-label` + `tooltip`, per
 *  language. It lives HERE with the rest of the plate copy so the ru/en pair cannot drift from the
 *  kind map. `ConnectionToast` itself still DEFAULTS to the Russian pair (its Storybook/card usages
 *  are Russian-only and stay unchanged); the production plate (`notification.tsx`) resolves this map
 *  with the payload-threaded language, so the × is announced in the same language as the copy. */
export const plateCloseCopy: Record<PlateLang, { label: string; tooltip: string }> = {
  ru: { label: "Закрыть уведомление", tooltip: "Закрыть" },
  en: { label: "Close notification", tooltip: "Close" },
};

/** The short facts a plate can carry under its body (Phase 36). Rust sends them as the wire keys of
 *  `notes` on the plate payload: «Kill Switch оставлен включённым» on the landing plate of a walk
 *  (D-11), the one «all failed» plate (D-15 / E-15), the two DNS facts of a connect without a
 *  window (D-17), and «Переподключено по HTTP/2» on the plate after the HTTP/2 step (G-36-2). */
export type PlateNote =
  | "killswitchKept"
  | "failoverExhausted"
  | "dnsRouterFilterBypassed"
  | "dnsMissing"
  | "http2Fallback";

/** Note copy per language. A key is never shown to the user: only these strings are. */
export const plateNoteCopy: Record<PlateNote, Record<PlateLang, string>> = {
  killswitchKept: { ru: "Kill Switch оставлен включённым", en: "Kill Switch kept on" },
  failoverExhausted: { ru: "Ни один сервер не ответил", en: "No server answered" },
  dnsRouterFilterBypassed: {
    ru: "DNS сайтов не из списка «Напрямую» идёт через VPN — фильтр роутера для них не действует",
    en: "DNS for sites outside the «Direct» list goes through the VPN — the router's filter does not apply to them",
  },
  dnsMissing: {
    ru: "В профиле нет DNS — сайты могут не открываться",
    en: "No DNS in the profile — sites may not open",
  },
  http2Fallback: {
    ru: "Переподключено по HTTP/2: HTTP/3 не отвечал",
    en: "Reconnected over HTTP/2: HTTP/3 did not answer",
  },
};

/** Note line colour tokens: a missing DNS can break sites, so it is the only warning. */
export const plateNoteColor: Record<PlateNote, string> = {
  killswitchKept: TOK.muted,
  failoverExhausted: TOK.muted,
  dnsRouterFilterBypassed: TOK.muted,
  dnsMissing: TOK.warning,
  http2Fallback: TOK.muted,
};

/** A plate shows at most this many notes, so it stays a plate and not a report. */
const MAX_PLATE_NOTES = 2;

/** Keep only the notes this build knows, once each, warnings first, at most two (T-36-29). The
 *  payload crosses from Rust as plain strings, so anything else (a newer backend key, a wrong type)
 *  is dropped instead of being shown as a raw code. The cut takes informational notes before a
 *  warning, in step with the backend's own order; notes of one tone keep their incoming order. */
export function knownPlateNotes(notes: unknown): PlateNote[] {
  if (!Array.isArray(notes)) return [];
  const kept: PlateNote[] = [];
  for (const note of notes) {
    if (typeof note !== "string" || !Object.prototype.hasOwnProperty.call(plateNoteCopy, note)) continue;
    if (kept.includes(note as PlateNote)) continue;
    kept.push(note as PlateNote);
  }
  const isWarning = (note: PlateNote) => plateNoteColor[note] === TOK.warning;
  const warnings = kept.filter(isWarning);
  const facts = kept.filter((note) => !isWarning(note));
  return [...warnings, ...facts].slice(0, MAX_PLATE_NOTES);
}

/** Resolve the language-appropriate icon + colour + title for a kind. A thin selector so the plate
 *  call site does not reach into the nested `title[lang]` shape. */
export function getNotificationCopy(
  kind: NotifyKind,
  lang: PlateLang,
): { icon: LucideIcon; iconColor: string; title: string } {
  const c = notificationCopy[kind];
  return { icon: c.icon, iconColor: c.iconColor, title: c.title[lang] };
}

/** Build the plate body for a kind + live config display name in the given language (never the
 *  password — D-29). A thin helper over `notificationCopy[kind].body[lang]` so the call site does
 *  not reach into the nested map. */
export function buildBody(kind: NotifyKind, configName: string, lang: PlateLang): string {
  return notificationCopy[kind].body[lang](configName);
}

/** The buttons of a kind in the given language, left to right; empty when the kind asks nothing. */
export function getPlateActions(
  kind: NotifyKind,
  lang: PlateLang,
): { id: PlateActionId; label: string }[] {
  const copy: NotificationCopy = notificationCopy[kind];
  return (copy.actions ?? []).map(({ id, label }) => ({ id, label: label[lang] }));
}
