#pragma once

#include <array>
#include <chrono>
#include <cstdint>
#include <optional>
#include <span>
#include <string>

namespace ag {

enum class ProcessSocketFamily { UNKNOWN, IPV4, IPV6 };
enum class ProcessSocketProtocol { UNKNOWN, TCP, UDP };
enum class ProcessSocketContext { TUN, SOCKS };

struct ProcessSocketAddress {
    ProcessSocketFamily family = ProcessSocketFamily::UNKNOWN;
    std::array<uint8_t, 16> address{};
    uint16_t port = 0;
    uint32_t scope = 0;
};

struct ProcessSocketOwner {
    ProcessSocketAddress local;
    ProcessSocketAddress remote;
    uint32_t pid = 0;
};

// Select exactly the table family of the captured source socket.
std::optional<ProcessSocketFamily> process_socket_table_family(
        const ProcessSocketAddress &source, ProcessSocketProtocol protocol);

// Why `select_process_socket_owner` returned no owner (FOUND when it returned one).
enum class ProcessSocketOwnerReason {
    FOUND,
    BAD_INPUT,  // unusable source, protocol, context or TUN TCP destination
    NO_ROW,     // the snapshot has no matching row
    AMBIGUOUS,  // matching rows belong to different processes
    SYSTEM_PID, // the matching row belongs to PID 4 or below
};

// Numbers only, by design: a name, port, PID or address must never reach the log line (D-29).
struct OwnerLookupCounts {
    uint64_t lookups = 0;
    uint64_t unknown = 0; // every attempt that ended without a program name
    uint64_t bad_input = 0;
    uint64_t no_snapshot = 0; // the OS table could not be read
    uint64_t no_row = 0;
    uint64_t ambiguous = 0;
    uint64_t system_pid = 0;
    uint64_t exe_name_failed = 0; // a PID was found but its executable name could not be read
};

// The exact `[OWNER] lookups=<n> ...` line, integers only.
std::string format_owner_counters_line(const OwnerLookupCounts &counts);

// At most one line per 60 s, and only when a counter changed since the previous line.
bool owner_counters_log_due(bool changed, std::optional<std::chrono::steady_clock::duration> since_last_line);

// A read-only snapshot is an ownership hint, not an authorization boundary.
// Exact source matches win; a unique-owner fallback tolerates differing TUN
// source addresses. Conflicting owners and missing TUN TCP destinations stay unknown.
// For SOCKS, destination is the requested target, not the peer in the OS table;
// resolve only a unique source socket owner without comparing that target.
// When `reason` is not null it receives why the result is 0 (FOUND for a non-zero result).
uint32_t select_process_socket_owner(const ProcessSocketAddress &source,
        const std::optional<ProcessSocketAddress> &destination, ProcessSocketProtocol protocol,
        std::span<const ProcessSocketOwner> rows, ProcessSocketContext context = ProcessSocketContext::TUN,
        ProcessSocketOwnerReason *reason = nullptr);

} // namespace ag
