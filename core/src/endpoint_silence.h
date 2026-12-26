#pragma once

#include <algorithm>
#include <chrono>
#include <optional>

#include "common/clock.h"
#include "common/defs.h"

namespace ag {

/**
 * Tells for how long the endpoint has owed an answer on a session
 */
class EndpointSilence {
public:
    // The endpoint is asked for a sign of life no more often than browsers do it. If it has just given one and some
    // request is still not answered, it is the destination of the request that is slow.
    static constexpr Millis MIN_PING_INTERVAL{10000};

    /**
     * Something that needs an answer is being sent
     */
    void on_request() {
        if (!m_since.has_value()) {
            m_since = SteadyClock::now();
            if (m_last_ping_at.has_value()) {
                m_since = std::max(*m_since, *m_last_ping_at + MIN_PING_INTERVAL);
            }
        }
    }

    /**
     * The endpoint is being asked for a sign of life
     * @return false if it has already been asked during this silence
     */
    bool on_ping() {
        if (m_is_pinged) {
            return false;
        }
        SteadyClock::time_point now = SteadyClock::now();
        m_since = std::min(m_since.value_or(now), now);
        m_last_ping_at = now;
        m_is_pinged = true;
        return true;
    }

    /**
     * Something has come from the endpoint
     */
    void on_answer() {
        m_since.reset();
        m_is_pinged = false;
        m_has_answered = true;
    }

    /**
     * The computer has woken up: the endpoint could not answer while it slept
     */
    void on_wake() {
        if (m_since.has_value()) {
            m_since = SteadyClock::now();
        }
    }

    /**
     * @return nothing if the endpoint owes no answer
     */
    [[nodiscard]] std::optional<Millis> duration() const {
        if (!m_since.has_value()) {
            return std::nullopt;
        }
        return std::max(Millis{0}, std::chrono::duration_cast<Millis>(SteadyClock::now() - *m_since));
    }

    /**
     * Whether anything has come from the endpoint at all
     */
    [[nodiscard]] bool has_answered() const {
        return m_has_answered;
    }

private:
    std::optional<SteadyClock::time_point> m_since;
    std::optional<SteadyClock::time_point> m_last_ping_at;
    bool m_is_pinged = false; // During the current silence
    bool m_has_answered = false;
};

} // namespace ag
