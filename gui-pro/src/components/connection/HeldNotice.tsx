import { useTranslation } from "react-i18next";
import { ErrorBanner } from "../../shared/ui/ErrorBanner";

export interface HeldNoticeProps {
  className?: string;
}

/**
 * «Сервер не отвечает. Чтобы открыть интернет без VPN, нажмите «Отключить»» (40-12, D-13).
 *
 * The backend raises the hold (the `vpn-held` event); the words are ours. The consumers render
 * this only while the held layout shows (`heldView`), so it has no state of its own and shows no
 * spinner. It is tied to that state, so there is no dismiss cross and no `detail`. Nothing from
 * the server, no address and no reason code reaches the screen (D-29).
 */
export function HeldNotice({ className }: HeldNoticeProps) {
  const { t } = useTranslation();
  return <ErrorBanner variant="info" message={t("held.hint")} className={className} />;
}
