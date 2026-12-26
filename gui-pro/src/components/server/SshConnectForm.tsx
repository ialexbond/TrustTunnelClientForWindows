import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { invoke } from "@tauri-apps/api/core";
import { Shield } from "lucide-react";
import { Input } from "../../shared/ui/Input";
import { Button } from "../../shared/ui/Button";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";
import { useActivityLog } from "../../shared/hooks/useActivityLog";
import { usePresentError } from "../../shared/utils/presentError";
import { useSnackBar } from "../../shared/ui/SnackBarContext";
import { formatError } from "../../shared/utils/formatError";
import { hostKeyProblem, type HostKeyProblem } from "../../shared/utils/sshRetry";
import { ForgetHostKeyButton } from "./ForgetHostKeyButton";
import { SshAuthFields } from "./SshAuthFields";
import { NO_KEY, type SshAuthMode } from "./sshKey";

export interface SshCredentials {
  host: string;
  port: string;
  user: string;
  password: string;
  /** A key file, or the marker of a pasted key: its text stays in the protected store. */
  keyPath?: string;
}

interface Props {
  onConnect: (creds: SshCredentials) => void;
  initialHost?: string;
  initialUser?: string;
  initialPort?: string;
}

// Room left under a revealed box, so it does not end flush with the scroller's edge.
const REVEAL_MARGIN_PX = 16;
// The content's smallest top gap, given by its top-padding class (32 px). Centring the form only ever adds to it.
const TOP_GAP_PX = 32;
// Clear space kept between the revealed forget button and the spot «Подключиться» had.
const CLICK_SPOT_CLEARANCE_PX = 8;
// How long the forget button ignores clicks after each new changed-key warning: longer than a double
// click and the reveal's glide, short enough not to stand in the way of a deliberate press.
const FORGET_ARM_DELAY_MS = 1000;

// What the form says under the connect button when the attempt stopped at the server key.
const WARNING_TEXTS: Record<HostKeyProblem, string> = {
  hostKeyChanged: "control.host_key_changed",
  hostKeyNotAccepted: "sshErrors.hostKeyNotAccepted",
  hostKeysUnreadable: "control.host_keys_unreadable",
};

type Span = Pick<DOMRect, "top" | "bottom">;

/** The least scroll distance that shows all of `box` (like block "nearest"; a box taller than the view shows its top). */
function nearestRevealDelta(view: Span, box: Span): number {
  let delta = 0;
  if (box.bottom + REVEAL_MARGIN_PX > view.bottom) delta = box.bottom + REVEAL_MARGIN_PX - view.bottom;
  if (box.top - delta < view.top) delta = box.top - view.top;
  return delta;
}

/**
 * The scroll distance that shows the changed-key warning and the forget button (`group`, ending
 * with `forget`) without putting the forget button where «Подключиться» was (`spot`) when it was
 * pressed. Moved the least distance in a short window, the forget button landed exactly there, so
 * the second click of a double click, or an impatient repeat, forgot the pinned key without a
 * deliberate choice (D-12). When it would, the forget button goes just above the spot with the whole
 * warning in view if the form has the room under it (`room`, the farthest the scroller can go
 * down), else just below the spot if it still shows whole there, else above the spot anyway.
 * That last case runs for three different misses. When only the room is missing, the caller gives
 * the content that height and the target is reached as planned. When the warning is taller than
 * the view above the spot, its top stays above the view; when the view is too short to show the
 * button whole on either side of the spot, part of the button stays out of view. Extra height
 * fixes neither: the button still keeps off the spot, the user scrolls for the rest, and the
 * forget button's arm delay covers a click that lands while things move.
 */
function revealDelta(view: Span, group: Span, forget: Span, spot: Span, room: number): number {
  const delta = nearestRevealDelta(view, group);
  // The clearance counts here too: tested against the bare spot, a least-distance reveal that left
  // the button 0-7 px under it was kept, so a second click a little low still landed on the button.
  const coversSpot = (d: number) =>
    forget.top - d < spot.bottom + CLICK_SPOT_CLEARANCE_PX && forget.bottom - d > spot.top - CLICK_SPOT_CLEARANCE_PX;
  if (!coversSpot(delta)) return delta;
  const above = forget.bottom - spot.top + CLICK_SPOT_CLEARANCE_PX;
  const below = forget.top - spot.bottom - CLICK_SPOT_CLEARANCE_PX;
  const forgetInView = (d: number) => forget.top - d >= view.top && forget.bottom - d <= view.bottom;
  if (above <= room && group.top - above >= view.top && forgetInView(above)) return above;
  if (forgetInView(below)) return below;
  return above;
}

/**
 * Scrolls `scroller` to `top`. Only this scroller moves: scrollIntoView would also scroll the app's
 * overflow-hidden panels around the form.
 */
function scrollScrollerTo(scroller: HTMLElement, top: number) {
  const reduceMotion =
    typeof window !== "undefined" && window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
  if (typeof scroller.scrollTo === "function") {
    scroller.scrollTo({ top, behavior: reduceMotion ? "auto" : "smooth" });
  } else {
    scroller.scrollTop = top;
  }
}

export function SshConnectForm({ onConnect, initialHost, initialUser, initialPort }: Props) {
  const { t } = useTranslation();
  const [host, setHost] = useState(initialHost ?? "");
  const [port, setPort] = useState(initialPort ?? "22");
  const [user, setUser] = useState(initialUser ?? "root");
  const [password, setPassword] = useState("");
  const [sshKey, setSshKey] = useState(NO_KEY);
  const [authMode, setAuthMode] = useState<SshAuthMode>("password");
  const [connecting, setConnecting] = useState(false);
  // D-12: set after the last connect failed on a changed server key. The explanation is shown
  // inline, unclamped, next to the button it names, and NOT also as an error snackbar: the
  // snackbar clamped it to three lines, said it twice and covered the forget button in a short
  // window. It stays until the next connect attempt has a result or the key is forgotten.
  // `host` and `port` are the server that failed: the warning is shown only while the address and
  // port fields still name it, so it never describes a server the user has since typed (and the
  // forget button beside it never forgets another server's key). The form's centre is fixed while
  // it is shown (centreForm), so hiding the warning while the address is edited moves nothing above it.
  // `attempt` remounts the warning on a repeated failure so a screen reader announces it again, and
  // re-arms the forget button's click guard; it never repeats within a mount, even after the warning
  // went, so a later warning is never taken for one whose guard already ran out.
  // `detail` is the redacted copyable error the snackbar used to carry.
  // `problem`: the same place says that a new key was declined or not answered in time (whoever went
  // to look the fingerprint up comes back to it; a snackbar was gone after five seconds). Nothing is
  // pinned then, so this one has no forget button. It also says that the file with the pinned keys
  // cannot be read; the forget button is the only way out of that.
  const [hostKeyWarning, setHostKeyWarning] = useState<{
    attempt: number;
    host: string;
    port: number;
    problem: HostKeyProblem;
    detail?: string;
  } | null>(null);
  const warningCountRef = useRef(0);
  const pushSuccess = useSnackBar();
  const presentErr = usePresentError();
  const { log: activityLog } = useActivityLog();

  // WR-15: one port value for the check, the saved record and the host-key reset; an empty
  // field means 22, anything outside 1-65535 blocks the connect.
  const portNum = port.trim() === "" ? 22 : Number(port);
  const portValid = Number.isInteger(portNum) && portNum >= 1 && portNum <= 65535;

  const isValid =
    portValid &&
    host.trim() &&
    (authMode === "password"
      ? password.trim()
      : sshKey.path || sshKey.text);

  // The changed-key warning belongs to the server that failed, not to whatever the fields hold now.
  const shownWarning =
    hostKeyWarning && portValid && hostKeyWarning.host === host.trim() && hostKeyWarning.port === portNum
      ? hostKeyWarning
      : null;

  // Re-check at the 800x540 minimum: the warning opened below the visible part of the ~444 px
  // column, so a click on «Подключиться» seemed to do nothing. Each new changed-key result scrolls
  // the warning and the forget button into view inside the form's own scroller, keeping the forget
  // button off the spot of the connect button just pressed (see revealDelta). Keyed on the attempt,
  // not on visibility, so typing the failed address back never scrolls under the caret.
  const scrollerRef = useRef<HTMLDivElement>(null);
  const connectRef = useRef<HTMLButtonElement>(null);
  const warningGroupRef = useRef<HTMLDivElement>(null);
  const warningRef = useRef<HTMLDivElement>(null);
  const forgetRef = useRef<HTMLButtonElement>(null);
  const warningAttempt = hostKeyWarning?.attempt ?? 0;

  // In a short window the form is often scrolled to its end (the reveal below puts it there).
  // When a block goes (the warning after «Забыть ключ сервера», another server typed or another
  // failure), the content gets shorter, the scroller clamps
  // its offset and everything on screen, the fields and «Подключиться» included, jumps down.
  // The content box therefore keeps the height that holds the current offset: the min-height left
  // from the previous render still holds while this one is measured (so it is never below the
  // content's own height: reading the offset of a box that just got shorter would clamp it first),
  // and scrolling up gives the spare room back. It is set only while the form is scrolled: at the
  // top, where a form that fits always is, there is no offset to hold and the box is its own height.
  // The content is measured with its top gap included (the centre, see centreForm).
  // `revealFloorRef` is the height a reveal past the form's natural end needs (revealDelta); it is
  // held while the scroller glides there and given back once the user scrolls up.
  const contentRef = useRef<HTMLDivElement>(null);
  const revealFloorRef = useRef(0);
  const lastScrollTopRef = useRef(0);
  const holdScrollOffset = useCallback(() => {
    const scroller = scrollerRef.current;
    const content = contentRef.current;
    const last = content?.lastElementChild;
    if (!scroller || !content || !last) return;
    const top = scroller.scrollTop;
    if (top < lastScrollTopRef.current) revealFloorRef.current = 0;
    lastScrollTopRef.current = top;
    const natural =
      last.getBoundingClientRect().bottom -
      content.getBoundingClientRect().top +
      (parseFloat(getComputedStyle(content).paddingBottom) || 0);
    const floor = revealFloorRef.current;
    content.style.minHeight =
      top > 0 || floor > 0 ? `${Math.ceil(Math.max(natural, top > 0 ? top + scroller.clientHeight : 0, floor))}px` : "";
  }, []);
  // G-38-11: the form stands in the vertical centre of its panel, as in 3.2.0. The top gap is
  // measured, not given by CSS: flex centring re-centres on every content change, and the changed-key
  // warning then moved the fields 91 px and the «SSH-ключ» switch 71 px under the pointer. Measured
  // only when the form is first laid out and when its panel changes height, a block that opens or
  // goes later grows or shrinks the form downward and moves nothing above it. Where half the free
  // height is no more than that floor (a short panel), the class applies and the form scrolls.
  // Style only; this never touches the scroll offset, the min-height hold or the reveal floor.
  const centreForm = useCallback(() => {
    const scroller = scrollerRef.current;
    const content = contentRef.current;
    const first = content?.firstElementChild;
    const last = content?.lastElementChild;
    if (!scroller || !content || !first || !last) return;
    const span = last.getBoundingClientRect().bottom - first.getBoundingClientRect().top;
    const gap = Math.floor((scroller.clientHeight - span) / 2);
    content.style.paddingTop = gap > TOP_GAP_PX ? `${gap}px` : "";
  }, []);
  useLayoutEffect(centreForm, [centreForm]);
  useLayoutEffect(holdScrollOffset);

  // The hold is for the offset on screen at the scroller's current height. When the window, and
  // with it the scroller, changes height, the hold is let go, so the browser clamps the offset to
  // the content's own height, and then made again for the offset that is left. Kept, a hold made
  // for the taller view left a stale min-height and a fake scroll range under the form.
  useEffect(() => {
    const scroller = scrollerRef.current;
    if (!scroller || typeof ResizeObserver === "undefined") return;
    let height = scroller.clientHeight;
    const observer = new ResizeObserver(() => {
      if (scroller.clientHeight === height) return;
      height = scroller.clientHeight;
      revealFloorRef.current = 0;
      if (contentRef.current) contentRef.current.style.minHeight = "";
      centreForm();
      holdScrollOffset();
    });
    observer.observe(scroller);
    return () => observer.disconnect();
  }, [centreForm, holdScrollOffset]);

  useEffect(() => {
    if (warningAttempt === 0) return;
    const scroller = scrollerRef.current;
    const group = warningGroupRef.current;
    const connect = connectRef.current;
    // The warning is not rendered when the fields were changed to another server while the attempt ran.
    if (!scroller || !group || !connect || !warningRef.current) return;
    // The forget button, under the changed-key warning. The other warning has nothing to press.
    const forgetBox = forgetRef.current?.getBoundingClientRect();
    const spot = connect.getBoundingClientRect();
    // A form with no layout (hidden) has nothing to reveal. Its empty boxes all sit at 0, which the
    // spot test, clearance included, reads as the forget button on the spot.
    if (forgetBox?.height === 0 || spot.height === 0) return;
    const room = scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop;
    const view = scroller.getBoundingClientRect();
    const box = group.getBoundingClientRect();
    const delta = forgetBox ? revealDelta(view, box, forgetBox, spot, room) : nearestRevealDelta(view, box);
    if (delta === 0) return;
    if (delta > room) {
      revealFloorRef.current = scroller.scrollTop + delta + scroller.clientHeight;
      holdScrollOffset();
    }
    scrollScrollerTo(scroller, scroller.scrollTop + delta);
  }, [warningAttempt, holdScrollOffset]);

  // A failed forget explains itself on a line under the forget button (ForgetHostKeyButton). The
  // reveal above can leave the button just above the scroller's bottom edge, where that line opened
  // out of view, so each failure brings the button and its line into view by the least distance.
  // The content under them (the note and the bottom padding) is taller than the reveal margin, so
  // the scroller always has the room and nothing has to be held.
  const [forgetFailures, setForgetFailures] = useState(0);
  useEffect(() => {
    if (forgetFailures === 0) return;
    const scroller = scrollerRef.current;
    // The forget button's own box: the button and the line under it.
    const box = forgetRef.current?.parentElement;
    if (!scroller || !box) return;
    const delta = nearestRevealDelta(scroller.getBoundingClientRect(), box.getBoundingClientRect());
    if (delta !== 0) scrollScrollerTo(scroller, scroller.scrollTop + delta);
  }, [forgetFailures]);

  // D-12, second guard: for FORGET_ARM_DELAY_MS after each new warning the forget button keeps its
  // place and its focus but ignores clicks (aria-disabled). Whatever the window and wherever the
  // reveal leaves it, a click aimed at «Подключиться» that lands while the warning and the reveal
  // move things cannot forget the pinned key.
  const [armedAttempt, setArmedAttempt] = useState(0);
  useEffect(() => {
    if (warningAttempt === 0) return;
    const timer = window.setTimeout(() => setArmedAttempt(warningAttempt), FORGET_ARM_DELAY_MS);
    return () => window.clearTimeout(timer);
  }, [warningAttempt]);
  const forgetArmed = shownWarning === null || armedAttempt >= shownWarning.attempt;

  const handleConnect = async () => {
    if (!portValid) return;
    if (!isValid && authMode === "password") return;
    setConnecting(true);
    activityLog("USER", "server.connect.start", "SshConnectForm");
    // The changed-key warning is not cleared here: removing it while the attempt runs and showing
    // it again when the same failure comes back made it flicker and moved the forget button under
    // it twice per click.
    const trimmedHost = host.trim();

    try {
      const params: Record<string, unknown> = {
        host: trimmedHost,
        port: portNum,
        user: user.trim() || "root",
        password: authMode === "password" ? password : "",
      };
      if (authMode === "key") {
        // P UAT 2026-05-04: keyring fallback УДАЛЁН вместе с SSH-key UI: isValid requires a key.
        if (sshKey.text) params.keyData = sshKey.text;
        else params.keyPath = sshKey.path;
      }

      await invoke("check_server_installation", params);
      setHostKeyWarning(null);

      const creds: SshCredentials = {
        host: trimmedHost,
        port: String(portNum),
        user: user.trim() || "root",
        password: authMode === "password" ? password : "",
      };
      // A pasted key is stored here. What comes back stands for it from now on, so the panel signs
      // in with it and its text goes no further.
      const savedKey = await invoke<string | null>("save_ssh_credentials", {
        host: creds.host,
        port: creds.port,
        user: creds.user,
        password: creds.password || "",
        keyPath: (authMode === "key" && sshKey.path) || null,
        keyData: (authMode === "key" && sshKey.text) || null,
      });

      onConnect({ ...creds, keyPath: savedKey || undefined });
    } catch (e) {
      const errStr = formatError(e);
      // D-12: a changed server key (SSH_HOST_KEY_CHANGED / "Unknown server key") takes the
      // same path as every other failure. It must not turn into a first-use prompt silently,
      // because it can be an interception; the translated text explains it and names the
      // "Forget server key" button, the deliberate way to forget the pinned key.
      // Every typed value is scrubbed by exact match before the log line and the copied detail (D-29).
      const presented = presentErr(new Error(errStr), "errors.action.ssh_connect", {
        secrets: [password, sshKey.text, host.trim(), user.trim()],
      });
      const problem = hostKeyProblem(e);
      if (problem) {
        warningCountRef.current += 1;
        setHostKeyWarning({
          attempt: warningCountRef.current,
          host: trimmedHost,
          port: portNum,
          problem,
          detail: presented.detail,
        });
      } else {
        setHostKeyWarning(null);
        if (presented.detail) pushSuccess(presented.text, "error", { detail: presented.detail });
        else pushSuccess(presented.text, "error");
      }
    } finally {
      setConnecting(false);
    }
  };

  return (
    // min-h-0: without it this flex item grows to the form's height inside the panel's
    // overflow-hidden column, so in a short window (the app's 540 px minimum, or with the
    // changed-key warning shown) the bottom of the form, the forget button included, was cut off
    // and could not be scrolled to. Bounded, the inner block below scrolls instead.
    // The form stands in the centre of its panel, with the gap measured by centreForm, not by CSS:
    // CSS-centred, every block that appeared or went (the changed-key warning) moved the whole form,
    // the field under the caret and the control just clicked included. The gap is set when the form is first laid out and when the panel changes height;
    // The padding class is the floor in a panel too short for the form, which then scrolls from its top.
    <div className="flex-1 min-h-0 flex flex-col bg-[var(--color-bg-primary)]">
      <div ref={scrollerRef} onScroll={holdScrollOffset} className="flex-1 w-full overflow-y-auto">
        <div ref={contentRef} className="max-w-[360px] mx-auto px-4 pt-8 pb-5 space-y-4">

          {/* Заголовок */}
          <div className="text-center pb-1">
            <h2 className="text-title-sm" style={{ color: "var(--color-text-primary)" }}>
              {t("control.ssh_title")}
            </h2>
            <p className="text-sm mt-1" style={{ color: "var(--color-text-secondary)" }}>
              {t("control.ssh_description")}
            </p>
          </div>

          {/* IP + Порт */}
          {/* The attempt's result belongs to the server it was made for, and the changed-key
              warning is shown only while these fields name that server: edited while the attempt
              ran, a changed-key failure was stored for the old server and nothing was shown. So
              while it runs they are locked (aria-disabled, no edits) but stay readable and
              focusable, unlike `disabled`, which dims the values and drops the focus. */}
          <div className="flex gap-2 items-start">
            <div className="flex-1">
              <Input
                label={t("labels.server_address")}
                value={host}
                onChange={(e) => {
                  if (!connecting) setHost(e.target.value);
                }}
                placeholder="123.45.67.89"
                autoFocus
                data-server-address=""
                readOnly={connecting}
                aria-disabled={connecting || undefined}
                className="aria-disabled:cursor-not-allowed"
              />
            </div>
            <div className="w-[80px]">
              <Input
                label={t("labels.port")}
                value={port}
                onChange={(e) => {
                  if (!connecting) setPort(e.target.value.replace(/\D/g, ""));
                }}
                placeholder="22"
                error={portValid ? undefined : t("server.config.error_port_range")}
                readOnly={connecting}
                aria-disabled={connecting || undefined}
                className="aria-disabled:cursor-not-allowed"
              />
            </div>
          </div>

          {/* Имя пользователя */}
          <Input
            label={t("labels.username")}
            value={user}
            onChange={(e) => setUser(e.target.value)}
            placeholder="root"
          />

          <SshAuthFields
            mode={authMode}
            onModeChange={setAuthMode}
            password={password}
            onPasswordChange={setPassword}
            sshKey={sshKey}
            onSshKeyChange={setSshKey}
          />

          {/* Кнопка подключения */}
          <Button
            ref={connectRef}
            variant="primary"
            fullWidth
            loading={connecting}
            disabled={!isValid || connecting}
            onClick={handleConnect}
          >
            {connecting ? t("control.connecting") : t("control.connect")}
          </Button>

          {/* D-12: the full changed-key explanation, unclamped, right above the button it names.
              It sits under the connect button and the form's centre is fixed while it is shown
              (centreForm), so appearing or going it moves nothing above it by itself. In a short window the form does scroll on purpose
              when it appears, to bring it and the forget button into view (revealDelta); that
              scroll keeps the forget button off the spot of the connect button just pressed, and
              the forget button ignores clicks for FORGET_ARM_DELAY_MS after each new warning, so
              a repeated click on «Подключиться» never forgets the key. When it goes, the scroll
              offset is held (holdScrollOffset). It is
              the only report of this failure (no snackbar), so it keeps the warning's alert role.
              Its own wording: the shared SSH sentence sends the user to «the server connection
              screen», which is this one, so here it names the forget and connect buttons beside it. */}
          {/* G-38-15 (owner, 2026-11-10): the forget button is part of the changed-key warning and
              exists only while it is shown; the plain form has no forget button. The warning and the
              button it names are revealed together, so one box is scrolled. The box is not rendered
              without the warning: an empty box would still leave a form-gap of space under the
              connect button.
              gap, not space-y: Button animates all properties, so a margin given to it when the
              warning appears grew over ~100 ms and the reveal, measured at once, fell 16 px short. */}
          {shownWarning && (
            <div ref={warningGroupRef} className="flex flex-col gap-4">
              <ErrorBanner
                ref={warningRef}
                key={shownWarning.attempt}
                variant="warning"
                message={t(WARNING_TEXTS[shownWarning.problem])}
                detail={shownWarning.detail}
              />

              {/* D-12: deliberate forget of a pinned server key; never runs on its own. Beside the
                  warning it acts on the server the warning is about; the warning goes only when that
                  server's key is the one forgotten. A failed forget is explained on a line under the
                  button, not in a snackbar, which covered the button in a short window. */}
              {shownWarning.problem !== "hostKeyNotAccepted" && (
                <ForgetHostKeyButton
                  ref={forgetRef}
                  onFailed={() => setForgetFailures((n) => n + 1)}
                  host={shownWarning.host}
                  port={shownWarning.port}
                  disabled={connecting}
                  armed={forgetArmed}
                  onForgotten={(forgotten) =>
                    setHostKeyWarning((prev) =>
                      prev && prev.host === forgotten.host && prev.port === forgotten.port ? null : prev,
                    )
                  }
                />
              )}
            </div>
          )}

          {/* Примечание */}
          <div className="flex items-center justify-center gap-1.5 pt-1">
            <Shield className="w-3 h-3 text-[var(--color-text-muted)]" />
            <span className="text-xs text-[var(--color-text-muted)]">
              {t("control.remember")}
            </span>
          </div>
        </div>
      </div>
    </div>
  );
}
