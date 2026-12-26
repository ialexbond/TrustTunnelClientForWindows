#pragma once

#include <cstddef>
#include <deque>
#include <mutex>
#include <string>
#include <utility>

namespace ag {

/**
 * What WinTUN said last. Its lines go to the debug log, because it also complains on every ordinary start: there is no
 * adapter to open yet. When it could not create the adapter, they are the only ones that know why.
 */
class WintunLines {
public:
    static constexpr size_t MAX = 8;

    void add(std::string line) {
        std::scoped_lock lock(m_mutex);
        if (m_lines.size() == MAX) {
            m_lines.pop_front();
        }
        m_lines.push_back(without_names(std::move(line)));
    }

    /** Hands the lines over, the oldest first, and starts anew. */
    std::deque<std::string> take() {
        std::scoped_lock lock(m_mutex);
        return std::exchange(m_lines, {});
    }

private:
    // WinTUN puts the name of an adapter between quotes, and ours holds the host name of the server.
    static std::string without_names(std::string line) {
        size_t open = line.find('"');
        size_t close = line.rfind('"');
        if (open != close) {
            line.replace(open + 1, close - open - 1, "...");
        }
        return line;
    }

    std::mutex m_mutex;
    std::deque<std::string> m_lines;
};

} // namespace ag
