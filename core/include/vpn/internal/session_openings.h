#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <optional>

#include <openssl/rand.h>

#include "common/clock.h"
#include "common/defs.h"

namespace ag {

/**
 * Decides when one more session with the endpoint may be opened. Belongs to the client and not to its sessions,
 * so the past is not forgotten when it reconnects.
 *
 * Browsers keep one or two connections with a server. There are filters which hang every new connection of a client
 * that has opened several of them within a minute, and others which let through only the first kilobytes of each one.
 * Trying again at the same pace helps against neither, and is easy to notice.
 */
class SessionOpenings {
public:
    // While some session works, the next one is opened no sooner than this after the previous one. The pause has
    // a random part, so that it is not the same each time.
    static constexpr Millis MIN_PAUSE{1000};
    static constexpr Millis MAX_RANDOM_PAUSE{2000};
    // Besides, no more than this many are opened within the period
    static constexpr size_t MAX_NUM = 3;
    static constexpr Millis PERIOD{60000};
    // With each session that turns out to be useless the pause doubles, but no more times than this
    static constexpr size_t MAX_BACKOFF = 7;

    // While no session works, the limits above do not hold: it may be the network that was down. The pause doubles with
    // each try, but no more times than this.
    static constexpr size_t MAX_SPARE_BACKOFF = 4;
    // It doubles with each useless session as well, and more times than that: they did open, so the network is there,
    // and the next one will most likely end the same way
    static constexpr size_t MAX_USELESS_SPARE_BACKOFF = 6;
    // So many sessions may have been lost at once when the network went down, that does not make the pause longer
    static constexpr size_t MAX_LOST_AT_ONCE = 2;
    // The first pause while the client is connecting: a handshake may take seconds on a slow network
    static constexpr Millis CONNECTING_PAUSE{3000};

    // A session has proven useful when this much has come on it
    static constexpr size_t USEFUL_BYTES = 64 * 1024;
    // If this many sessions, each opened after the previous one had gone silent, have stopped after a little data,
    // it is not the network that is bad: something on the way cuts them
    static constexpr size_t MIN_CUTS_NUM = 3;
    static constexpr size_t MIN_CUT_BYTES = 8 * 1024;
    static constexpr size_t MAX_CUT_BYTES = 40 * 1024;

    /**
     * A session is being opened, whatever the reason
     */
    void on_opening() {
        m_times.push_back(SteadyClock::now());
        if (m_times.size() > MAX_NUM) {
            m_times.pop_front();
        }

        uint8_t random = 0;
        RAND_bytes(&random, sizeof(random));
        m_pause = MIN_PAUSE + MAX_RANDOM_PAUSE * random / UINT8_MAX;
    }

    /**
     * The session which is about to be opened is a try to get out of the silence, no other session works
     */
    void on_spare() {
        m_spares_num += 1;
    }

    /**
     * Some session works, or the client starts connecting over again
     */
    void forget_spares() {
        m_spares_num = 0;
    }

    /**
     * Enough data has come on some session, which was not the case before
     * @param opened_at when it was opened. That an old one still works says nothing about new ones.
     */
    void on_useful(SteadyClock::time_point opened_at) {
        if (opened_at >= m_last_useless_opened_at) {
            m_useless_num = 0;
            m_cuts_num = 0;
        }
    }

    /**
     * A session has been closed or gone silent before it proved useful
     * @param opened_at when it was opened
     */
    void on_useless(SteadyClock::time_point opened_at) {
        m_useless_num += 1;
        m_last_useless_opened_at = std::max(m_last_useless_opened_at, opened_at);
    }

    /**
     * That session has gone silent, and nobody has closed it
     * @param opened_at when it was opened
     * @param received_bytes_num how much had come on it
     * @return whether it is the last one needed to be sure that something on the way cuts the sessions
     */
    [[nodiscard]] bool on_cut(SteadyClock::time_point opened_at, size_t received_bytes_num) {
        if (received_bytes_num < MIN_CUT_BYTES || received_bytes_num > MAX_CUT_BYTES
                || (m_last_cut_at.has_value() && opened_at < *m_last_cut_at)) {
            return false;
        }
        m_last_cut_at = SteadyClock::now();
        m_cuts_num += 1;
        return m_cuts_num == MIN_CUTS_NUM;
    }

    /**
     * Whether one more session may be opened while some other works
     */
    [[nodiscard]] bool is_extra_allowed() const {
        SteadyClock::time_point now = SteadyClock::now();
        if (m_times.size() == MAX_NUM && now - m_times.front() < PERIOD) {
            return false;
        }
        return m_times.empty() || now - m_times.back() >= m_pause * (1 << std::min(m_useless_num, MAX_BACKOFF));
    }

    /**
     * Whether one more session may be opened while no other works
     * @param is_connecting whether none has worked yet
     */
    [[nodiscard]] bool is_spare_allowed(bool is_connecting) const {
        size_t useless_num = m_useless_num - std::min(m_useless_num, MAX_LOST_AT_ONCE);
        size_t backoff = std::max(
                std::min(m_spares_num, MAX_SPARE_BACKOFF), std::min(useless_num, MAX_USELESS_SPARE_BACKOFF));
        Millis pause = (is_connecting ? CONNECTING_PAUSE : MIN_PAUSE) * (1 << backoff);
        return m_times.empty() || SteadyClock::now() - m_times.back() >= pause;
    }

private:
    std::deque<SteadyClock::time_point> m_times; // Of the last openings
    Millis m_pause = MIN_PAUSE;                  // After the last of them
    size_t m_spares_num = 0;                     // Since some session worked
    size_t m_useless_num = 0;                    // Since some session proved useful
    SteadyClock::time_point m_last_useless_opened_at;
    size_t m_cuts_num = 0;                       // Since then too
    std::optional<SteadyClock::time_point> m_last_cut_at;
};

} // namespace ag
