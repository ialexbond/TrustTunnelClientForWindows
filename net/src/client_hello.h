#pragma once

#include <cstdint>
#include <string_view>
#include <vector>

#include "common/clock.h"
#include "common/defs.h"

namespace ag {

/**
 * Put a ClientHello into two TLS records that meet in the middle of the server name.
 *
 * A filter on the way may drop a connection for the name in its ClientHello. The ones measured in Russia in December 2026
 * put TCP segments together before they look for the name, but not TLS records.
 *
 * @param flight what the client is about to send: one TLS record with the whole ClientHello
 * @param server_name the name to cut
 * @return the same ClientHello in two records, or nothing if there is no such name in the flight
 */
std::vector<uint8_t> split_client_hello(Uint8View flight, std::string_view server_name);

/**
 * Which ClientHello the next connection to the endpoint sends: the usual one, or the split one (see `split_client_hello`).
 *
 * Browsers do not split it, and not every server understands a split one, so the usual one goes first. The other form is
 * tried after the one in use has had no answer. If the endpoint refuses the split one, only the usual one is left.
 */
class ClientHelloForm {
public:
    // Then the usual one is tried again: the endpoint may have been silent for another reason, or the network has changed
    static constexpr Secs SPLIT_PERIOD{10 * 60};
    static constexpr Secs REFUSED_PERIOD{60 * 60};

    bool is_split(SteadyClock::time_point now) const {
        return now < m_split_until;
    }

    void choose(bool is_split, SteadyClock::time_point now) {
        m_split_until = (is_split && now >= m_refused_until) ? now + SPLIT_PERIOD : SteadyClock::time_point{};
    }

    void refuse_split(SteadyClock::time_point now) {
        m_split_until = {};
        m_refused_until = now + REFUSED_PERIOD;
    }

private:
    SteadyClock::time_point m_split_until{};
    SteadyClock::time_point m_refused_until{};
};

} // namespace ag
