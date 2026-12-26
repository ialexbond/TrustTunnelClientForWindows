#include "process_socket_owner.h"

#include <algorithm>

namespace ag {

std::optional<ProcessSocketFamily> process_socket_table_family(
        const ProcessSocketAddress &source, ProcessSocketProtocol protocol) {
    if (source.port == 0 || (source.family != ProcessSocketFamily::IPV4 && source.family != ProcessSocketFamily::IPV6)
            || (protocol != ProcessSocketProtocol::TCP && protocol != ProcessSocketProtocol::UDP)) {
        return std::nullopt;
    }
    return source.family;
}

static bool same_address(const ProcessSocketAddress &a, const ProcessSocketAddress &b) {
    return a.family == b.family && a.address == b.address && a.scope == b.scope;
}

static bool wildcard_address(const ProcessSocketAddress &address) {
    return std::ranges::all_of(address.address, [](uint8_t byte) {
        return byte == 0;
    });
}

uint32_t select_process_socket_owner(const ProcessSocketAddress &source,
        const std::optional<ProcessSocketAddress> &destination, ProcessSocketProtocol protocol,
        std::span<const ProcessSocketOwner> rows, ProcessSocketContext context, ProcessSocketOwnerReason *reason) {
    auto finish = [reason](uint32_t pid, ProcessSocketOwnerReason why) {
        if (reason != nullptr) {
            *reason = why;
        }
        return pid;
    };

    auto family = process_socket_table_family(source, protocol);
    const bool match_tcp_remote = protocol == ProcessSocketProtocol::TCP && context == ProcessSocketContext::TUN;
    if (!family || (context != ProcessSocketContext::TUN && context != ProcessSocketContext::SOCKS)
            || (match_tcp_remote
                    && (!destination || destination->family != *family || destination->port == 0))) {
        return finish(0, ProcessSocketOwnerReason::BAD_INPUT);
    }

    // Why the last pass gave up with an unknown owner; read only when a pass returned 0.
    ProcessSocketOwnerReason failure = ProcessSocketOwnerReason::NO_ROW;

    // Keep all candidate owners, including system/unknown PIDs: ignoring them
    // could turn a shared endpoint into an apparently unique user process.
    auto select = [&](bool exact_source_only) -> std::optional<uint32_t> {
        std::optional<uint32_t> owner;
        for (const auto &row : rows) {
            if (row.local.family != *family || row.local.port != source.port) {
                continue;
            }
            if (match_tcp_remote
                    && (!same_address(row.remote, *destination) || row.remote.port != destination->port)) {
                continue;
            }
            bool source_matches = same_address(row.local, source)
                    || (protocol == ProcessSocketProtocol::UDP && wildcard_address(row.local));
            if (exact_source_only && !source_matches) {
                continue;
            }
            if (row.pid <= 4) {
                failure = ProcessSocketOwnerReason::SYSTEM_PID;
                return 0;
            }
            if (owner && *owner != row.pid) {
                failure = ProcessSocketOwnerReason::AMBIGUOUS;
                return 0;
            }
            owner = row.pid;
        }
        return owner;
    };

    // A pass that returned 0 stopped on a conflict; no value at all means no matching row.
    auto result = select(true);
    if (!result) {
        result = select(false);
    }
    if (!result) {
        return finish(0, ProcessSocketOwnerReason::NO_ROW);
    }
    return *result == 0 ? finish(0, failure) : finish(*result, ProcessSocketOwnerReason::FOUND);
}

std::string format_owner_counters_line(const OwnerLookupCounts &counts) {
    // Plain integer concatenation keeps the line free of anything but numbers.
    using std::to_string;
    return "[OWNER] lookups=" + to_string(counts.lookups) + " unknown=" + to_string(counts.unknown)
            + " bad_input=" + to_string(counts.bad_input) + " no_snapshot=" + to_string(counts.no_snapshot)
            + " no_row=" + to_string(counts.no_row) + " ambiguous=" + to_string(counts.ambiguous)
            + " system_pid=" + to_string(counts.system_pid) + " exe_name_failed=" + to_string(counts.exe_name_failed);
}

bool owner_counters_log_due(bool changed, std::optional<std::chrono::steady_clock::duration> since_last_line) {
    constexpr auto MIN_INTERVAL = std::chrono::seconds{60};
    return changed && (!since_last_line || *since_last_line >= MIN_INTERVAL);
}

} // namespace ag
