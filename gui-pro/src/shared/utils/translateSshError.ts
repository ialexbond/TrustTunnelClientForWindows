import type { TFunction } from "i18next";
import { UNKNOWN_ERROR_FALLBACK } from "./formatError";

/**
 * `SSH_ROTATE_PARTIAL_FAILED` arrives as a JSON object, not as `CODE|detail`
 * (server_install.rs). The password state after a failed rotation is a fact the user acts
 * on, so «previous password restored» is claimed ONLY for a strict boolean
 * `was_rolled_back === true` (E-11). Anything else (false, missing, a string, a number,
 * broken JSON) says the state on the server is unknown. Returns null for any other payload.
 */
function lookupRotatePartial(raw: string, t: TFunction): string | null {
  const uncertain = () => t("sshErrors.rotatePartialUncertain");
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return null;
    const rec = parsed as Record<string, unknown>;
    if (rec.kind !== "SSH_ROTATE_PARTIAL_FAILED") return null;
    return rec.was_rolled_back === true
      ? t("sshErrors.rotatePartialRolledBack")
      : uncertain();
  } catch {
    // Truncated or mangled JSON that still names the kind: the outcome is unknown.
    return raw.includes("SSH_ROTATE_PARTIAL_FAILED") ? uncertain() : null;
  }
}

// ─── Interpolation validators (WR-13: validate before interpolate) ───
// Every backend part that reaches a sentence must match the alphabet the backend itself
// promises for it. A part that does not match makes the lookup return null, so the boundary
// shows the action sentence and keeps the raw text in the copy-details detail only.

const EXIT_CODE_RE = /^-?\d{1,4}$/;
const PORT_RE = /^\d{1,5}$/;
/** What `validateUsername` takes: letters, digits, `.`, `_`, `-`, `@`. */
const USER_NAME_RE = /^[A-Za-z0-9._@-]{1,64}$/;
/** `echo_safe_client_name` output: the whitelist, `?` for every other char, a trailing `…`. */
const ECHOED_NAME_RE = /^[A-Za-z0-9._@?-]{1,64}…?$/;
/** The `validate_ssh_host` alphabet: hostname and IP (v4, v6, bracketed v6) characters. */
const HOST_RE = /^[A-Za-z0-9.:[\]-]{1,253}$/;
const MAX_LIST_ITEMS = 100;

const matches = (re: RegExp) => (v: string | undefined): v is string =>
  v !== undefined && re.test(v);
const safeExitCode = matches(EXIT_CODE_RE);
const safePort = matches(PORT_RE);
const safeUserName = matches(USER_NAME_RE);
const safeEchoedName = matches(ECHOED_NAME_RE);
const safeHost = matches(HOST_RE);

/** `available_users.join(", ")` on the backend; a bare comma is accepted too. Empty is fine. */
function safeUserList(v: string | undefined): v is string {
  if (v === undefined) return false;
  if (v === "") return true;
  const items = v.split(/\s*,\s*/);
  return items.length <= MAX_LIST_ITEMS && items.every((item) => USER_NAME_RE.test(item));
}

/** `{host}:{port}` split at the LAST colon so a bracketed IPv6 host keeps its own colons. */
function safeTarget(v: string | undefined): v is string {
  if (v === undefined) return false;
  const cut = v.lastIndexOf(":");
  if (cut <= 0) return false;
  return safeHost(v.slice(0, cut)) && safePort(v.slice(cut + 1));
}

/**
 * Translates SSH error codes from Rust backend to localized messages.
 * Rust returns errors in format: "ERROR_CODE|param1|param2"
 * Frontend maps them to i18n keys with interpolation.
 *
 * Returns null for a code it does not know, so the presentation boundary
 * (`presentError`) never has raw backend text to show. The raw `detail` is NOT
 * interpolated into any message (D-09): it travels separately through the
 * «Скопировать подробности» button.
 */
export function lookupSshError(error: string, t: TFunction): string | null {
  const raw = String(error);
  if (raw.trimStart().startsWith("{")) {
    const rotate = lookupRotatePartial(raw.trim(), t);
    if (rotate !== null) return rotate;
  }
  const parts = raw.split("|");
  const code = parts[0];

  switch (code) {
    // ─── Connect-time input validation (ssh/mod.rs:581-583) ───
    // These three fire at the very first line of `ssh_connect`, before any socket is
    // opened, so they can front ANY control-panel action. The detail on the wire is raw
    // English validator prose from sanitize.rs («SSH host contains invalid characters»)
    // and, for auth_method, it echoes the rejected value back. Neither is actionable for a
    // non-technical reader, so the detail is deliberately DROPPED from the snackbar and
    // only the plain-RU rule is shown — the same precedent SSH_ENDPOINT_NOT_INSTALLED and
    // COPY_SOURCE_UNRESOLVABLE already set. Callers log the RAW string before translating
    // (see useServerState G-07), so nothing is lost for diagnosis.
    case "SSH_INVALID_HOST":
      return t("sshErrors.invalidHost");
    case "SSH_INVALID_USER":
      return t("sshErrors.invalidUser");
    case "SSH_INVALID_AUTH_METHOD":
      return t("sshErrors.invalidAuthMethod");

    // ─── Connection ───
    case "SSH_TIMEOUT":
      return safeTarget(parts[1]) ? t("sshErrors.timeout", { target: parts[1] }) : null;
    case "SSH_CONNECT_FAILED": {
      // WR-04 fix (a): case-insensitive host-key detection — russh occasionally
      // lowercases the key variant in error messages.
      const rawDetail = parts[1] || "";
      if (rawDetail.toLowerCase().includes("unknown server key")) {
        return t("sshErrors.hostKeyChanged");
      }
      // WR-04 fix (b) used to scrub misleading "authentication disabled" noise out of the
      // detail it printed. The detail is no longer printed at all (D-09), so a kex message
      // can no longer read like «wrong password»; it stays available through the copy button.
      return t("sshErrors.connectFailed");
    }
    case "SSH_HOST_KEY_CHANGED":
      return t("sshErrors.hostKeyChanged");
    // A new server whose fingerprint was declined or not answered in time. Its key did not
    // change, so the interception warning above would be false here.
    case "SSH_HOST_KEY_NOT_ACCEPTED":
      return t("sshErrors.hostKeyNotAccepted");
    // E-16: the pinned-key file could not be read or written, so the app refuses to trust the
    // server blindly. No parameter: the file path never reaches the sentence.
    case "SSH_KNOWN_HOSTS_UNREADABLE":
      return t("sshErrors.knownHostsUnreadable");
    // E-18: the port the server reported is not a plain number 1..65535. No parameter: the
    // server's raw text never reaches the sentence.
    case "SSH_EXPORT_PORT_INVALID":
      return t("sshErrors.exportPortInvalid");
    case "SSH_CHANNEL_FAILED":
      return t("sshErrors.channelFailed");
    case "SSH_EXEC_FAILED":
      return t("sshErrors.execFailed");
    // The app let go of the server while this command waited for a connection (ssh/pool.rs).
    case "SSH_CONNECTION_CLOSED":
      return t("sshErrors.connectionClosed");

    // ─── Network (Phase 12.5) ───
    case "SSH_DNS_FAILED":
      return safeHost(parts[1]) ? t("sshErrors.dnsFailed", { host: parts[1] }) : null;
    case "SSH_NETWORK_UNREACHABLE":
      return safeHost(parts[1])
        ? t("sshErrors.networkUnreachable", { host: parts[1] })
        : null;
    case "SSH_CONNECTION_REFUSED":
      return safeHost(parts[1]) && safePort(parts[2])
        ? t("sshErrors.connectionRefused", { host: parts[1], port: parts[2] })
        : null;
    case "SSH_TLS_HANDSHAKE_FAILED":
      return safeHost(parts[1])
        ? t("sshErrors.tlsHandshakeFailed", { host: parts[1] })
        : null;
    case "SSH_CERT_INVALID":
      return t("sshErrors.certInvalid");

    // ─── Authentication ───
    case "SSH_AUTH_FAILED":
      return t("sshErrors.authFailed");
    // The connection broke, so nothing is said against the password or the key.
    case "SSH_AUTH_ERROR":
    case "SSH_KEY_AUTH_ERROR":
      return t("sshErrors.loginBrokeOff");
    // The backend part is a key file path (a profile folder can name the account), so it is
    // never interpolated; the sentence tells the user to check the file they chose (WR-13).
    case "SSH_KEY_LOAD_FAILED":
      return t("sshErrors.keyLoadFailed");
    case "SSH_KEY_REJECTED":
      return t("sshErrors.keyRejected");
    // D-08 asks the user to re-select the key instead of dying on the opaque
    // SSH_KEY_LOAD_FAILED. `parts[1]` is a FIXED backend enum (`ssh/login_key.rs`) — never
    // a path and never key material (D-29/D-10) — so branching on it is safe, and it has to
    // branch: each exit needs its own instruction.
    case "SSH_KEY_REENTER_REQUIRED":
      switch (parts[1]) {
        case "file":
          return t("sshErrors.keyReenterRequiredFile");
        case "pasted":
          return t("sshErrors.keyReenterRequiredPasted");
        case "encrypted":
          return t("sshErrors.keyReenterRequiredEncrypted");
        case "public":
          return t("sshErrors.keyReenterRequiredPublic");
        case "stored":
          return t("sshErrors.keyReenterRequiredStored");
        case "missing":
          return t("sshErrors.keyReenterRequiredMissing");
        default:
          // A tag the backend adds later must still read as Russian, not as a code.
          return t("sshErrors.keyReenterRequired");
      }
    // Deliberately NOT folded into authFailed: this arm is only reachable on the explicit
    // "password" plan (the wizard's choice), so the actionable next step is the key —
    // that steering is the whole reason D-07 kept the two codes distinct.
    case "SSH_PASSWORD_REJECTED":
      return t("sshErrors.passwordRejected");
    // The server said which logins it takes: no password is wrong here, so none of the two above.
    case "SSH_PASSWORD_LOGIN_OFF":
      return t("sshErrors.passwordLoginOff");
    case "SSH_ANOTHER_LOGIN_REQUIRED":
      return t("sshErrors.anotherLoginRequired");

    // ─── Service operations ───
    case "SSH_SERVICE_RESTART_FAILED":
      return t("sshErrors.serviceRestartFailed");
    case "SSH_SERVICE_STOP_FAILED":
      return t("sshErrors.serviceStopFailed");
    case "SSH_SERVICE_START_FAILED":
      return t("sshErrors.serviceStartFailed");
    // The way to this server goes through its own VPN, so stopping that would cut it halfway.
    case "SSH_OVER_ITS_OWN_VPN":
      return t("sshErrors.overItsOwnVpn");
    // 06-14 C-07: deploy_check_env now emits this instead of raw English so the
    // non-technical user sees a friendly RU lead, not «Root privileges required…».
    case "SSH_ROOT_REQUIRED":
      return t("sshErrors.rootRequired");

    // ─── User operations ───
    case "SSH_ADD_USER_FAILED":
      return t("sshErrors.addUserFailed");
    case "ADD_USER_NOT_RESTARTED":
      return t("sshErrors.addUserNotRestarted");
    case "SSH_DELETE_USER_FAILED":
      return t("sshErrors.deleteUserFailed");
    // 06-14 C-07: server_install emits SSH_USER_ALREADY_EXISTS|{username}; interpolate
    // the (already-validated, non-secret) username into the friendly RU sentence.
    case "SSH_USER_ALREADY_EXISTS":
      return safeUserName(parts[1])
        ? t("sshErrors.userAlreadyExists", { user: parts[1] })
        : null;
    // 06-14 C-07: add-user now emits this when the server has no credentials.toml yet.
    case "SSH_CREDENTIALS_NOT_FOUND":
      return t("sshErrors.credentialsNotFound");
    // Password rotation found no matching [[client]] block in credentials.toml (exit 9) —
    // the user list in the app has drifted from the server, so «refresh and retry» is the
    // action, not «try a different password».
    case "SSH_ROTATE_USER_NOT_FOUND":
      return t("sshErrors.rotateUserNotFound");

    // ─── Config operations ───
    case "SSH_CONFIG_CREATE_FAILED":
      return t("sshErrors.configCreateFailed");
    // C-05 (06-08): marker shape is `SSH_CONFIG_DIVERGES|{fname}|{reason}` from
    // deploy.rs — the friendly string does not need parts[1] (fname). Surfaces a
    // RU lead instead of the raw English so the user is never stranded.
    case "SSH_CONFIG_DIVERGES":
      return t("sshErrors.configDiverges");
    // 06-14 C-06: deploy_configure now preserves the install script's port-80-busy
    // marker as this code, so the user gets the plain-RU «порт 80 занят» lead plus a
    // one-click switch-to-self-signed action in ErrorStep (the fastest fix).
    case "SSH_CERTBOT_PORT80_BUSY":
      return t("sshErrors.certbotPort80Busy");
    case "SSH_CERTBOT_MISSING":
      return t("sshErrors.certbotMissing");
    // 06-14 C-07: the cert-verification failure now translates instead of leaking
    // «Certificates were not created…» raw English.
    case "SSH_CERT_NOT_CREATED":
      return t("sshErrors.certNotCreated");
    case "SSH_READ_CONFIG_FAILED":
      return t("sshErrors.readConfigFailed");
    // R2-03: connected, but sudo or journalctl refused the journal read.
    case "SSH_JOURNAL_READ_FAILED":
      return t("sshErrors.journalReadFailed");
    // Connected, but the server did not answer a journal or journal-level read in time.
    case "SSH_JOURNAL_TIMEOUT":
      return t("sshErrors.journalTimeout");
    // R2-08: the new vpn.toml is on disk, but systemd refused to queue the restart.
    case "VPN_TOML_RESTART_FAILED":
      return t("sshErrors.vpnTomlRestartFailed");
    // The level read: systemd printed no start command (no such service, or sudo refused).
    case "SSH_LOGLEVEL_READ_FAILED":
      return t("sshErrors.loglevelReadFailed");
    // D-18: the unit's own start command could not be read or holds characters outside the
    // whitelist, so the verbose journal was refused and nothing on the server changed.
    case "SSH_LOGLEVEL_UNIT_UNSUPPORTED":
      return t("sshErrors.loglevelUnitUnsupported");
    // D-18: the level drop-in was not written or removed, or systemd did not reload it.
    case "SSH_LOGLEVEL_APPLY_FAILED":
      return t("sshErrors.loglevelApplyFailed");
    // Review 2026-10-28: the app's drop-in loaded, but another setting on the server overrides the
    // start command, so the level did not change. The drop-in was taken back; nothing restarted.
    case "SSH_LOGLEVEL_NOT_EFFECTIVE":
      return t("sshErrors.loglevelNotEffective");
    case "SSH_WRITE_CONFIG_FAILED":
      return t("sshErrors.writeConfigFailed");
    case "SSH_ENDPOINT_CONFIG_ERROR":
      return t("sshErrors.endpointConfigError");
    // The three remote-write failures below all carry only a shell EXIT CODE as detail —
    // safe and worth showing (same convention as installFailed/exportFailed), unlike the
    // validator-prose details above. They differ in WHICH file failed, which is what tells
    // the user whether their access rules or their user settings did not land.
    case "SSH_RULES_WRITE_FAILED":
      return safeExitCode(parts[1]) ? t("sshErrors.rulesWriteFailed", { code: parts[1] }) : null;
    case "SSH_UPDATE_CONFIG_FAILED":
      return safeExitCode(parts[1]) ? t("sshErrors.updateConfigFailed", { code: parts[1] }) : null;
    case "SSH_USERS_ADVANCED_WRITE_FAILED":
      return safeExitCode(parts[1])
        ? t("sshErrors.usersAdvancedWriteFailed", { code: parts[1] })
        : null;

    // ─── Server-side preconditions of the config export (Phase 25 / WR-01) ───
    // These four exits of `fetch_server_config` used to return bare English prose with no
    // machine code at all, so NEITHER translator could touch them and the Users-tab
    // «Скачать конфиг» snackbar showed English. They are ordinary failures — a partially
    // uninstalled endpoint, or a user list that drifted from credentials.toml — not exotic
    // ones. The Rust side keeps emitting the human sentence to the `deploy-step` channel
    // (DeployingStep renders that verbatim); only the RETURNED error carries the code.
    case "SSH_ENDPOINT_NOT_INSTALLED":
      // Detail on the wire is ENDPOINT_BINARY, deliberately not rendered: an absolute
      // server path is not something a non-technical reader can act on. It stays in the
      // activity log, which keeps the raw string.
      return t("sshErrors.endpointNotInstalled");
    case "SSH_ENDPOINT_CONFIG_MISSING":
      return t("sshErrors.endpointConfigMissing");
    case "SSH_USER_NOT_IN_CREDENTIALS":
      // Both details are the actionable content — which login was asked for, and which
      // ones the server actually has. `parts[1]` is whitelist-validated backend-side; the
      // available list is server-controlled, so rejoin EVERYTHING past the second
      // separator (same reasoning as translatePathError's IN-03 fix) and then validate it
      // as a whole: a name outside the username alphabet (a `|` included) makes the lookup
      // return null instead of showing a truncated or tampered list (WR-13).
      {
        const users = parts.slice(2).join("|");
        return safeUserName(parts[1]) && safeUserList(users)
          ? t("sshErrors.userNotInCredentials", { user: parts[1], users })
          : null;
      }
    case "SSH_CLIENT_NAME_INVALID":
      // The refused name, echoed through the backend's `echo_safe_client_name` (whitelist
      // + 64-char cap), so it cannot carry a separator or an unbounded payload. Its alphabet
      // adds `?` and a trailing `…`, which is exactly what the plain username rule refuses.
      return safeEchoedName(parts[1])
        ? t("sshErrors.clientNameInvalid", { user: parts[1] })
        : null;

    // ─── Export ───
    case "SSH_EXPORT_FAILED":
      if (!safeExitCode(parts[1])) return null;
      // A users part that fails validation falls back to the plain sentence: the code alone
      // is still true and actionable.
      return parts[2] && safeUserList(parts[2])
        ? t("sshErrors.exportFailedUsers", { code: parts[1], users: parts[2] })
        : t("sshErrors.exportFailed", { code: parts[1] });
    case "SSH_DEEPLINK_EXPORT_FAILED":
      return safeExitCode(parts[1]) && safeUserName(parts[2])
        ? t("sshErrors.deeplinkExportFailed", { code: parts[1], user: parts[2] })
        : null;
    // deploy_export_config refuses to bake an unvalidated SSH host into the client config.
    // Detail is the same English validator prose as SSH_INVALID_HOST — dropped for the same
    // reason. The fix is on the user's side (set a domain, or type a real IP), so say that.
    case "SSH_EXPORT_INVALID_HOST":
      return t("sshErrors.exportInvalidHost");

    // ─── Install / Uninstall ───
    // 06-14 C-14: a held dpkg/apt lock during package update is recoverable — the
    // friendly RU lead tells the user to retry in a couple of minutes.
    case "SSH_DPKG_LOCKED":
      return t("sshErrors.dpkgLocked");
    case "SSH_UNINSTALL_FAILED":
      return safeExitCode(parts[1]) ? t("sshErrors.uninstallFailed", { code: parts[1] }) : null;
    // Install couldn't download the TrustTunnel package from github.com (server DNS/network).
    case "SSH_PACKAGE_DOWNLOAD_FAILED":
      return t("sshErrors.packageDownloadFailed");
    // The program the server fetched is not the pinned one, so it was deleted unstarted.
    case "SSH_INSTALL_WRONG_PROGRAM":
      return t("sshErrors.installWrongProgram");
    // Generic install failure (translatable) — replaces the raw «Installation failed (code N)».
    case "SSH_INSTALL_FAILED":
      return safeExitCode(parts[1]) ? t("sshErrors.installFailed", { code: parts[1] }) : null;
    // Single-flight guard: a second install/uninstall was triggered while one was still
    // running (e.g. the ~15s connect of the first). Shown RAW English before this case.
    case "SSH_DEPLOY_IN_PROGRESS":
      return t("sshErrors.deployInProgress");
    case "SSH_DEPLOY_CANCELLED":
      return t("sshErrors.deployCancelled");
    case "SSH_CERT_RENEW_FAILED": {
      // Wire shape `{code}<U+001F>{tail}`: only the exit code is shown, the tail never is.
      const certCode = parts[1]?.split("\u001F")[0];
      return safeExitCode(certCode)
        ? t("sshErrors.certRenewFailed", { code: certCode })
        : null;
    }

    // ─── Other ───
    case "SSH_MKDIR_FAILED":
      return t("sshErrors.mkdirFailed");
    // E-08: the protected staging folder for «Скачать конфиг» could not be made safe; the
    // `<class>` tail is a diagnostic and is never shown.
    case "SSH_STAGING_UNSAFE":
      return t("sshErrors.stagingUnsafe");
    case "SSH_KILL_PROCESS_FAILED":
      return t("sshErrors.killProcessFailed");

    // ─── GeoIP (Phase 13) ───
    case "GEOIP_TIMEOUT":
      return t("geoipErrors.timeout");
    case "GEOIP_NO_NETWORK":
      return t("geoipErrors.noNetwork");
    case "GEOIP_RATE_LIMITED":
      return t("geoipErrors.rateLimited");
    case "GEOIP_INVALID_RESPONSE":
      return t("geoipErrors.invalidResponse");

    // ─── No message existed in the first place (T-41b) ───
    // Not a backend code: it is what `formatError` produces when the thrown value is
    // neither an Error nor a string, and it used to reach snackbars as bare English.
    // Matched by identity against the exported constant, so rewording that fallback
    // cannot silently un-localize this. The translation lives here and not inside
    // `formatError` because `formatError` also feeds the activity log, which must
    // stay English and greppable. `translatePathError` carries the same case.
    case UNKNOWN_ERROR_FALLBACK:
      return t("commonErrors.unknown");

    default:
      // Dev-warn: surface unknown SSH_*/GEOIP_* codes for early detection in dev sessions
      if (
        import.meta.env.DEV &&
        (code.startsWith("SSH_") || code.startsWith("GEOIP_"))
      ) {
        console.warn(
          `[translateSshError] Unknown SSH error code: ${code}, raw: ${raw}`,
        );
      }
      return null;
  }
}

/**
 * Legacy wrapper kept for call sites that use it as an «unrecognised» signal (the result
 * equals the input). New code goes through `presentError`, which never shows raw text.
 */
export function translateSshError(error: string, t: TFunction): string {
  return lookupSshError(error, t) ?? String(error);
}
