#pragma once

#ifdef _WIN32

#include <algorithm>
#include <cstdint>
#include <list>
#include <mutex>
#include <string_view>
#include <thread>
#include <vector>

#include <winsock2.h>
#include <windows.h>

#include <fwpmu.h>

namespace ag {

/**
 * The share guard: what it blocks, whom it lets ask names and whose signal it believes.
 *
 * Kill Switch works on the connections of this PC. Packets that Windows forwards for the devices of its hotspot are not
 * among them, so they pass it. While the app says "sharing is intended", the guard blocks every forwarded packet that
 * neither comes from the tunnel nor goes to it. The decisions stand in this header, the talk with Windows in the .cpp.
 */

enum class ShareGuardAction {
    NONE,
    /** Put the filters up. */
    ARM,
    /** The filters stand, but for another tunnel index. */
    REARM,
    /** Take the filters away. */
    RELEASE,
};

/**
 * @param armed        The filters stand.
 * @param armed_index  The tunnel index they were made for.
 * @param wanted       The app says "sharing is intended".
 * @param tun_index    The tunnel's index now, 0 before the adapter exists.
 */
inline ShareGuardAction plan_share_guard(bool armed, uint32_t armed_index, bool wanted, uint32_t tun_index) {
    if (!wanted) {
        return armed ? ShareGuardAction::RELEASE : ShareGuardAction::NONE;
    }
    if (!armed) {
        return ShareGuardAction::ARM;
    }
    return armed_index == tun_index ? ShareGuardAction::NONE : ShareGuardAction::REARM;
}

enum class ShareGuardLayer { FORWARD_V4, FORWARD_V6, ACCEPT_V4 };

enum class ShareGuardVerdict {
    BLOCK,
    /** A permit that no block filter of a sublayer below ours can take back, such as the library's. A callout can. */
    HARD_PERMIT,
};

enum class ShareGuardField {
    SOURCE_INTERFACE,
    DESTINATION_INTERFACE,
    PROTOCOL,
    LOCAL_PORT,
    LOCAL_ADDRESS,
    REMOTE_ADDRESS,
};

/**
 * The weight of the sublayer a rule lives in: the higher one is asked first.
 *
 * A block has to be the very first. Below another product it would come too late for a hard permit there, and for a
 * driver that takes the packet away and sends a changed copy, as address translation can do. The permit only has to come
 * before the library's block, whose sublayer has no weight. Products with a weight above 1 stay above it and can still
 * say no; the Windows firewall is one of them by all that is published about it.
 */
inline uint16_t share_guard_sublayer_weight(ShareGuardVerdict verdict) {
    return verdict == ShareGuardVerdict::BLOCK ? 0xFFFF : 1;
}

/** One sublayer for each verdict. The key and the weight both follow from the verdict, so they cannot be mixed up. */
struct ShareGuardSublayers {
    GUID block{};
    GUID permit{};

    [[nodiscard]] const GUID &of(ShareGuardVerdict verdict) const {
        return verdict == ShareGuardVerdict::BLOCK ? block : permit;
    }
};

struct ShareGuardCondition {
    ShareGuardField field;
    bool equal;
    uint32_t value;
    /** For addresses only, else 0. Address and mask are in host byte order. */
    uint32_t mask;
};

struct ShareGuardRule {
    ShareGuardLayer layer;
    ShareGuardVerdict verdict;
    std::vector<ShareGuardCondition> conditions;
};

/**
 * The filters of an armed guard. All conditions of a rule have to hold, except the two protocols: conditions of one key
 * that stand next to each other are alternatives.
 *
 * Both families always go together: devices got no IPv6 address when it was measured, but a filter for IPv4 alone would
 * let them pass on the day Windows hands one out.
 *
 * Index 0 names no interface. The guard stands before the adapter exists, and until the index is known every forwarded
 * packet is blocked.
 */
inline std::vector<ShareGuardRule> share_guard_rules(uint32_t tun_index) {
    using enum ShareGuardField;
    // The network Windows gives its hotspot, 192.168.137.0/24. The app does not share over any other.
    constexpr uint32_t HOTSPOT_NET = 0xC0A88900;
    constexpr uint32_t HOTSPOT_MASK = 0xFFFFFF00;

    const std::vector<ShareGuardCondition> misses_tunnel = {
            {SOURCE_INTERFACE, false, tun_index, 0},
            {DESTINATION_INTERFACE, false, tun_index, 0},
    };
    return {
            {ShareGuardLayer::FORWARD_V4, ShareGuardVerdict::BLOCK, misses_tunnel},
            {ShareGuardLayer::FORWARD_V6, ShareGuardVerdict::BLOCK, misses_tunnel},
            // Devices ask this PC for names. With access to the local network switched off the library blocks the
            // question, and no site opens by name.
            {ShareGuardLayer::ACCEPT_V4, ShareGuardVerdict::HARD_PERMIT,
                    {
                            {PROTOCOL, true, 6 /* TCP */, 0},
                            {PROTOCOL, true, 17 /* UDP */, 0},
                            {LOCAL_PORT, true, 53, 0},
                            {LOCAL_ADDRESS, true, HOTSPOT_NET, HOTSPOT_MASK},
                            {REMOTE_ADDRESS, true, HOTSPOT_NET, HOTSPOT_MASK},
                    }},
    };
}

/** A rule in the words of Windows. `filter` points into the other members, so an object stays where it was made. */
struct ShareGuardFilter {
    ShareGuardFilter(const ShareGuardRule &rule, const GUID &sublayer);

    ShareGuardFilter(const ShareGuardFilter &) = delete;
    ShareGuardFilter &operator=(const ShareGuardFilter &) = delete;

    std::vector<FWPM_FILTER_CONDITION0> conditions;
    /** What the address conditions point to. A list, because it does not move its elements. */
    std::list<FWP_V4_ADDR_AND_MASK> ranges;
    FWPM_FILTER0 filter{};
};

/** The only names the app gives its event: a prefix in the session's own namespace and 32 lowercase hex digits. */
inline bool is_share_guard_event_name(std::wstring_view name) {
    constexpr std::wstring_view PREFIX = L"Local\\TrustTunnel-share-";
    constexpr size_t DIGITS = 32;
    if (name.size() != PREFIX.size() + DIGITS || !name.starts_with(PREFIX)) {
        return false;
    }
    for (wchar_t c : name.substr(PREFIX.size())) {
        if (!((c >= L'0' && c <= L'9') || (c >= L'a' && c <= L'f'))) {
            return false;
        }
    }
    return true;
}

inline constexpr uint32_t SHARE_GUARD_NO_LIMIT = 0xFFFFFFFF;
static_assert(SHARE_GUARD_NO_LIMIT == INFINITE);

/**
 * How long the guard's thread sleeps. Disarmed it waits for the signal itself. While armed it can only look now and
 * then: Windows wakes nobody when an event is cleared. After a failure the signal is still there, so a wait for it
 * would end at once and the thread would spin.
 */
inline uint32_t share_guard_wait_ms(bool armed, bool last_failed) {
    if (last_failed) {
        return 1000;
    }
    return armed ? 250 : SHARE_GUARD_NO_LIMIT;
}

/**
 * A retry comes every second, so each code goes into the log once until the list is emptied.
 *
 * @param written  The codes since the guard last was as the app wanted it.
 * @return  Write this one now.
 */
inline bool note_share_guard_failure(std::vector<uint32_t> &written, uint32_t code) {
    if (std::find(written.begin(), written.end(), code) != written.end()) {
        return false;
    }
    written.push_back(code);
    return true;
}

/**
 * Follows the app's event: filters up while it is set, away when it is cleared. The event's name comes in the
 * environment variable TT_SHARE_GUARD_EVENT; without it nothing of this exists.
 *
 * The filters live in a firewall session of their own that Windows ends with the process, so nothing outlives the core.
 * No failure here is a failure of the connect: it is written into the log, and the app does not share without the line
 * that says the guard is armed.
 *
 * Known limit: when the filtering service of Windows itself dies, the filters go away and nobody says so. The library's
 * block goes with them.
 */
class WinShareGuard {
public:
    WinShareGuard() = default;
    ~WinShareGuard();

    WinShareGuard(const WinShareGuard &) = delete;
    WinShareGuard &operator=(const WinShareGuard &) = delete;
    WinShareGuard(WinShareGuard &&) = delete;
    WinShareGuard &operator=(WinShareGuard &&) = delete;

    /**
     * When the event is set already, the filters are tried before this returns, and after a failure again every second
     * by the thread. Once the event was found, a further call changes nothing.
     */
    void start();
    /** From here on packets that come from or go to this interface pass. */
    void set_tun_index(uint32_t index);
    /** Takes the filters away and ends the thread. Safe to call twice and without `start()`. */
    void stop();

    /** The app's signal was found. Not for a caller that runs beside `start()` or `stop()`. */
    [[nodiscard]] bool following() const {
        return m_signal != nullptr;
    }

private:
    void run();
    /** Brings the filters to what is wanted now. The caller holds the mutex. */
    void apply(bool wanted);
    DWORD arm();
    DWORD rearm();
    DWORD release();
    void report(DWORD code);

    HANDLE m_signal{nullptr};
    HANDLE m_quit{nullptr};
    std::thread m_thread;

    // Everything below is shared by the thread and the caller of start(), set_tun_index() and stop().
    std::mutex m_mutex;
    /** The firewall session. The guard is armed exactly while it is open. */
    HANDLE m_engine{nullptr};
    ShareGuardSublayers m_sublayers;
    std::vector<uint64_t> m_filter_ids;
    uint32_t m_tun_index{0};
    uint32_t m_armed_index{0};
    /** See `note_share_guard_failure()`. Not empty: the last try failed. */
    std::vector<uint32_t> m_failures;
};

} // namespace ag

#endif // _WIN32
