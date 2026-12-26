#pragma once

#ifdef _WIN32

#include <chrono>
#include <cstddef>
#include <cstdint>
#include <deque>

#include <winsock2.h>
#include <ws2ipdef.h>
#include <iphlpapi.h>
#include <netioapi.h>

namespace ag {

/**
 * Fill the TUN adapter's per-family interface row (read by GetIpInterfaceEntry) with the settings the tunnel needs,
 * before it is written back by SetIpInterfaceEntry.
 *
 * Weak host send is switched off explicitly. With it on, Windows may send a packet whose source address belongs to
 * another adapter out through the TUN. The core's direct (bypass) sockets are bound to the physical adapter's address,
 * which keeps them off the TUN only under the strong host model: with weak host send on the TUN, a direct IPv6 connect
 * follows the TUN's more specific IPv6 routes and loops back into the core. Windows creates adapters with weak host
 * send off, but a system can have it switched on for every adapter of a family, a newly created TUN included.
 *
 * @param row  The row of one address family (`row.Family` is AF_INET or AF_INET6).
 * @param mtu  The TUN's MTU.
 */
inline void apply_tun_interface_row_settings(MIB_IPINTERFACE_ROW &row, uint32_t mtu) {
    row.UseAutomaticMetric = FALSE;
    row.Metric = 0;
    if (row.Family == AF_INET) {
        // needed on ipv4 for correct work
        row.SitePrefixLength = 0;
    }
    row.NlMtu = mtu;
    row.WeakHostSend = FALSE;
}

/**
 * True when Windows reports weak host send switched back on for the TUN's row. Weak host receive is not part of the
 * answer: the loop is a send-side choice (see apply_tun_interface_row_settings).
 */
inline bool tun_row_needs_weak_host_reset(const MIB_IPINTERFACE_ROW &row) {
    return row.WeakHostSend != FALSE;
}

/**
 * Bounds the TUN's re-asserts of weak host send. Another program may keep switching the setting on; without a bound the
 * watcher would spin against it forever. The clock is injected so tests do not sleep.
 */
class ReassertBudget {
public:
    enum class TakeResult {
        ALLOWED,
        /** Refused, and this is the first refusal in the current window: the caller logs once. */
        REFUSED_FIRST,
        REFUSED,
    };

    static constexpr size_t MAX_PER_WINDOW = 10;
    static constexpr std::chrono::seconds WINDOW{60};

    TakeResult try_take(std::chrono::steady_clock::time_point now) {
        // Sliding window: an entry older than WINDOW no longer counts.
        while (!m_allowed.empty() && now - m_allowed.front() >= WINDOW) {
            m_allowed.pop_front();
        }
        if (m_allowed.size() < MAX_PER_WINDOW) {
            m_allowed.push_back(now);
            // A new allowed slot starts a new chance to report a refusal once.
            m_refusal_logged = false;
            return TakeResult::ALLOWED;
        }
        if (m_refusal_logged) {
            return TakeResult::REFUSED;
        }
        m_refusal_logged = true;
        return TakeResult::REFUSED_FIRST;
    }

private:
    std::deque<std::chrono::steady_clock::time_point> m_allowed;
    bool m_refusal_logged = false;
};

} // namespace ag

#endif // _WIN32
