#pragma once

#include <algorithm>
#include <cstddef>

#include "common/clock.h"
#include "common/defs.h"

namespace ag {

/**
 * Tells when to make a DNS proxy anew: when queries go to it and nothing at all comes back. A proxy whose loopback
 * socket has been cut stays silent for good.
 *
 * A server that does not answer looks the same from here. There a remake is of no use, and it costs the queries in
 * flight, so the pauses between remakes grow.
 */
class DnsProxyWatch {
public:
    // A browser asks more than this at once for one page, so the silence has to last for a while as well
    static constexpr size_t SILENT_QUERIES = 5;
    static constexpr Millis SILENT_PERIOD{5000};
    // Between two remakes because of silence
    static constexpr Millis MIN_PAUSE{30000};
    static constexpr Millis MAX_PAUSE{600000};
    // Before the next attempt to start a proxy that did not start, the first and the longest one
    static constexpr Millis MIN_RETRY_PAUSE{2000};
    static constexpr Millis MAX_RETRY_PAUSE = MAX_PAUSE;

    /**
     * A query is being sent. Nothing else looks at the clock: without queries nobody misses the answers.
     * @return true if the proxy has to be made anew now
     */
    bool on_query(SteadyClock::time_point now, Millis silent_period = SILENT_PERIOD) {
        if (++m_unanswered == SILENT_QUERIES) {
            m_silent_since = now;
        }
        if (m_unanswered <= SILENT_QUERIES || now - m_silent_since < silent_period || now < m_next_remake) {
            return false;
        }
        // Only a long time without a remake shortens the pause again, an answer does not. A server that answers some
        // names and says nothing about the others would otherwise cost a remake every `MIN_PAUSE` for good.
        if (now - m_next_remake >= MAX_PAUSE) {
            m_pause = Millis{0};
        }
        m_pause = std::clamp(m_pause * 2, MIN_PAUSE, MAX_PAUSE);
        m_next_remake = now + m_pause;
        return true;
    }

    /**
     * Something has come back, be it a refusal: the sockets work
     */
    void on_answer() {
        m_unanswered = 0;
    }

    /**
     * The proxy has been made anew
     */
    void on_started() {
        m_unanswered = 0;
        m_retry_pause = Millis{0};
    }

    /**
     * The proxy could not be made anew
     * @return after what time to try again
     */
    Millis on_start_failed() {
        m_retry_pause = std::clamp(m_retry_pause * 2, MIN_RETRY_PAUSE, MAX_RETRY_PAUSE);
        return m_retry_pause;
    }

private:
    size_t m_unanswered = 0;                  // queries since the last answer
    SteadyClock::time_point m_silent_since{}; // since when `m_unanswered` has been large enough to mean something
    SteadyClock::time_point m_next_remake{};  // no remake because of silence before this
    Millis m_pause{0};
    Millis m_retry_pause{0};
};

} // namespace ag
