/* eslint-disable react-refresh/only-export-components -- the provider and its hooks are co-located by design */
import { createContext, useContext } from "react";

/**
 * Is the «Панель управления» app tab the one on screen? App keeps every tab mounted and only hides
 * the others (opacity and visibility), so a section inside it cannot tell from mounting that the
 * user came back. Sections that must read fresh server state each time they are shown (E-02: the
 * journal level) combine this with their own sub-tab. Without a provider (tests, stories) the
 * panel counts as shown.
 */
const ControlPanelShownContext = createContext<boolean>(true);

export const ControlPanelShownProvider = ControlPanelShownContext.Provider;

export function useControlPanelShown(): boolean {
  return useContext(ControlPanelShownContext);
}
