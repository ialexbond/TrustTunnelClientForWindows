#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <string_view>
#include <vector>

#include "common/socket_address.h"

namespace ag {

/**
 * The target of the tunnel's loop probe. RFC 3849 reserves 2001:db8::/32 for documentation, so it is never routed on
 * the internet, reaches no host and carries no payload. The prefix lies inside the Kill Switch IPv6 routes (::/1) and
 * the default IPv6 route (2000::/3), so a direct socket that is not kept off the TUN sends the SYN into the TUN, where
 * the loop guard recognises it. A public resolver address was rejected: a SYN at every session start would show the
 * home address to a third party.
 *
 * The direct upstream sends this SYN with a hop limit of 1, so it ends at the first router. Otherwise the provider
 * would see a SYN that no other program sends, at every start of a session. It still does where its own router is the
 * first one: a computer that is connected without a router at home.
 *
 * The price: this SYN does not find the loop that weak host send makes on Windows. On a computer where connections with
 * the usual limit looped hundreds of times, not one probe with this limit came back. That setting is therefore read
 * before each probe (`ClientListener::loops_direct_ipv6`).
 */
inline constexpr std::string_view DIRECT_IPV6_PROBE_TARGET = "[2001:db8::1]:443";

/**
 * The core's own direct sockets that are connecting (TCP) or alive (UDP), by their local and remote address.
 *
 * Why: when the direct path's socket is not kept off the TUN, its SYN is read back from the TUN as a new
 * connection request whose source and destination equal the socket's own tuple. The owner lookup cannot
 * tell it apart (an unresolved flow gets the core's own name, and the lookup runs only with process rules),
 * so the tunnel matches the tuple instead and fails the core's own connection (EC-71, EC-72).
 *
 * The local address may be unspecified: Windows can report `::` or `0.0.0.0` for a connect still in
 * progress. An entry then matches on the local port and the remote alone. Addresses are compared by their
 * bytes and ports only, never by IPv6 scope id or flow info.
 *
 * Known limit (EC-77): only the direct upstream's TCP and UDP sockets are recorded. The system DNS proxy's
 * upstream sockets and the ICMP ping emulation in `direct_upstream.cpp` are not, so their loops are not
 * recognised here. They show in the `sys6_lost` / `sys6_bad` counters of "[DNSSTAT]", never in `loop_rej`.
 *
 * Not thread safe: every caller runs on the VPN event loop.
 */
class OwnSocketRegistry {
public:
    /** Records a socket under the id of its upstream connection. An older entry of the same id is replaced. */
    void add(int protocol, const SocketAddress &local, const SocketAddress &remote, uint64_t server_id) {
        this->remove(server_id);
        m_entries.push_back({protocol, local, remote, server_id});
    }

    void remove(uint64_t server_id) {
        std::erase_if(m_entries, [server_id](const Entry &entry) {
            return entry.server_id == server_id;
        });
    }

    /** @return The upstream connection id of the recorded socket whose tuple is `src` -> `dst` */
    [[nodiscard]] std::optional<uint64_t> match(int protocol, const SocketAddress &src, const SocketAddress &dst) const {
        for (const Entry &entry : m_entries) {
            if (entry.protocol != protocol || entry.remote.port() != dst.port() || entry.local.port() != src.port()
                    || !same_address(entry.remote, dst)) {
                continue;
            }
            if (!entry.local.is_any() && !same_address(entry.local, src)) {
                continue;
            }
            return entry.server_id;
        }
        return std::nullopt;
    }

    [[nodiscard]] size_t size() const {
        return m_entries.size();
    }

private:
    struct Entry {
        int protocol;
        SocketAddress local;
        SocketAddress remote;
        uint64_t server_id;
    };

    static bool same_address(const SocketAddress &a, const SocketAddress &b) {
        Uint8View x = a.addr_unmapped();
        Uint8View y = b.addr_unmapped();
        return std::equal(x.begin(), x.end(), y.begin(), y.end());
    }

    std::vector<Entry> m_entries;
};

} // namespace ag
