import { invoke } from "@tauri-apps/api/core";
import { fromServerResponse as advancedFromServer } from "../../shared/utils/userAdvanced";

/** The SSH access of the server that issues the link. */
export interface LinkSshParams {
  host: string;
  port: number;
  user: string;
  password: string;
  keyPath?: string;
}

interface UserRule {
  cidr?: string | null;
  client_random_prefix?: string | null;
}

/** The entry of a user who may come from anywhere. */
const EVERY_ADDRESS = "0.0.0.0/0";

/**
 * May this user come only from certain addresses? The main server sees the address of the relay
 * instead of the user's, so such a user gets in only directly. The rule of a user is found by the
 * personal mark: one without a mark limits nobody by name.
 */
export async function hasAddressLimit(ssh: LinkSshParams, clientName: string): Promise<boolean> {
  const { host, port, user, password, keyPath } = ssh;
  const rule = await invoke<UserRule | null>("server_get_user_config", {
    host,
    port,
    user,
    password,
    keyPath,
    vpnUsername: clientName,
  });
  return !!rule?.client_random_prefix && !!rule.cidr && rule.cidr !== EVERY_ADDRESS;
}

/**
 * The direct link of a user, as the server issues it. The parameters saved for that user go into
 * it; a server without them answers with the plain link. The link carries the password: it goes to
 * the caller and nowhere else (D-29).
 */
export async function exportUserLink(ssh: LinkSshParams, clientName: string): Promise<string> {
  const { host, port, user, password, keyPath } = ssh;
  const sshArgs = { host, port, user, password, keyPath };
  // Parameters that could not be read are no missing ones: a link without them would not say so.
  const advanced = advancedFromServer(
    await invoke<unknown>("server_get_user_advanced", { ...sshArgs, username: clientName }),
  );
  if (!advanced) {
    return invoke<string>("server_export_config_deeplink", { ...sshArgs, clientName });
  }
  return invoke<string>("server_export_config_deeplink_advanced", {
    ...sshArgs,
    clientName,
    customSni: advanced.customSni || null,
    name: advanced.displayName || null,
    upstreamProtocol: advanced.upstreamProtocol !== "auto" ? advanced.upstreamProtocol : null,
    skipVerification: advanced.skipVerification,
    // FIX-OO-7: whether the certificate is one the system trusts is not stored, only its bytes.
    // Anything above ~2 KB base64 does not fit in a QR code next to the other fields, so it stays
    // out and the core uses the system store. A self-signed certificate is well under that.
    pinCertificateDer:
      advanced.pinCert && advanced.certDerB64 && advanced.certDerB64.length < 2048 ? advanced.certDerB64 : null,
    dnsUpstreams: advanced.dnsUpstreams,
  });
}
