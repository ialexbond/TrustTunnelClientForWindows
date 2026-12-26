#pragma once

#include <chrono>
#include <cstddef>
#include <cstdint>
#include <iterator>
#include <string>

#include <fmt/format.h>

namespace ag {

/**
 * Counters of the numbers-only "[DNSSTAT]" and "[DIRSTAT]" log lines.
 *
 * The lines carry only integers: no site name, address, port or application name ever reaches them,
 * and no key holds a word the app's log parsers react to (error, warning, dbg, failed, refused,
 * connected, listening, recovery). Keep every formatter argument a `uint64_t` and every key a literal.
 */

/** Outcome counts of one DNS resolver class. */
struct DnsClassCounters {
    uint64_t q = 0;      // queries sent
    uint64_t a = 0;      // answers received
    uint64_t bad = 0;    // answers that were errors or unusable
    uint64_t unsent = 0; // queries that could not be sent
    uint64_t lost = 0;   // queries that got no answer in time
};

struct DnsStats {
    DnsClassCounters vpn;
    DnsClassCounters sys4;
    DnsClassCounters sys6;
    // The two steps of the public DNS chain: `pub` is the Yandex step every public lookup starts with,
    // `pub_cf` the Cloudflare step after a Yandex error or silence. `pub_cf` stays zero until the
    // Cloudflare step ships.
    DnsClassCounters pub;
    DnsClassCounters pub_cf;
    DnsClassCounters res;
    uint64_t dir_q = 0;
    uint64_t dir_sys4 = 0;
    uint64_t dir_sys6 = 0;
    uint64_t dir_pub = 0;
    uint64_t dir_vpn = 0;
    uint64_t dir_bad = 0;
    uint64_t sys4n = 0;
    uint64_t sys6n = 0;
    uint64_t sysfb = 0;
    uint64_t sysrst = 0;
    uint64_t alt_q = 0;
};

struct DirectRouteStats {
    uint64_t dc_ok = 0;            // direct connects that opened
    uint64_t dc_bad = 0;           // direct connects that failed
    uint64_t mg_ok = 0;            // early-ack migrations to the direct path that opened
    uint64_t mg_bad = 0;           // early-ack migrations to the direct path that failed
    uint64_t mg_bad_slow = 0;      // of those, failures after 3 s or more
    uint64_t dc_noreply = 0;       // opened direct connections closed without a single byte received
    uint64_t t100 = 0;             // direct connect time buckets: under 100 ms
    uint64_t t300 = 0;             // under 300 ms
    uint64_t t1000 = 0;            // under 1 s
    uint64_t t3000 = 0;            // under 3 s
    uint64_t tmax = 0;             // 3 s or more
    uint64_t v6_rej = 0;           // IPv6 flows refused at once because the VPN server lacks IPv6 (not the direct path:
                                   // that is `v6_dir_rej`)
    uint64_t tag_direct = 0;       // flows sent direct from the name cache without a scan
    uint64_t noname = 0;           // scanned flows that ended with no name and no suspect
    uint64_t quic_known = 0;
    uint64_t quic_rej_unknown = 0;
    uint64_t quic_rej_old = 0;
    uint64_t quic_rej_direct = 0;
    uint64_t loop_rej = 0;         // TUN flows recognised as the core's own direct socket and refused
    uint64_t v6_off = 0;           // times direct IPv6 was switched off, by a loop or by the setting of `v6_set`
    uint64_t v6_dir = 0;           // 1 while the direct path is treated as carrying IPv6 (read at print time)
    uint64_t mg_rej_v6 = 0;        // migrations to the direct path refused because it lacks IPv6
    uint64_t probe_q = 0;          // IPv6 loop probes opened
    uint64_t probe_loop = 0;       // of those, probes caught looping into the TUN
    // IPv6 flows refused at once because the direct path lacks IPv6 while the VPN server has it: a loop verdict or a
    // PC without native IPv6. Together with `v6_rej` it tells the two causes of an IPv6 refusal apart.
    uint64_t v6_dir_rej = 0;
    // Re-probes after a loop verdict that did not loop: direct IPv6 was put back. A loop can still follow.
    uint64_t v6_back = 0;
    // 1 while the TUN's own setting says that direct IPv6 would loop (as it was read last).
    uint64_t v6_set = 0;
};

namespace direct_stats_detail {

// The key must be a string literal: a runtime string (a name, an address) does not bind to the array.
template <size_t N>
inline void append(std::string &out, const char (&key)[N], uint64_t value) {
    fmt::format_to(std::back_inserter(out), " {}={}", static_cast<const char *>(key), value);
}

#define AG_STAT_CLASS(out_, prefix_, counters_)                                                                        \
    do {                                                                                                               \
        append((out_), prefix_ "_q", (counters_).q);                                                                   \
        append((out_), prefix_ "_a", (counters_).a);                                                                   \
        append((out_), prefix_ "_bad", (counters_).bad);                                                               \
        append((out_), prefix_ "_unsent", (counters_).unsent);                                                         \
        append((out_), prefix_ "_lost", (counters_).lost);                                                             \
    } while (0)

} // namespace direct_stats_detail

/** The "[DNSSTAT]" line: resolver outcomes, `ks` is 1 while Kill Switch is on, `end` is 1 in the final summary. */
inline std::string format_dnsstat_line(const DnsStats &s, uint64_t ks, bool end) {
    using direct_stats_detail::append;
    std::string out = "[DNSSTAT]";
    AG_STAT_CLASS(out, "vpn", s.vpn);
    AG_STAT_CLASS(out, "sys4", s.sys4);
    AG_STAT_CLASS(out, "sys6", s.sys6);
    AG_STAT_CLASS(out, "pub", s.pub);
    AG_STAT_CLASS(out, "pub_cf", s.pub_cf);
    AG_STAT_CLASS(out, "res", s.res);
    append(out, "dir_q", s.dir_q);
    append(out, "dir_sys4", s.dir_sys4);
    append(out, "dir_sys6", s.dir_sys6);
    append(out, "dir_pub", s.dir_pub);
    append(out, "dir_vpn", s.dir_vpn);
    append(out, "dir_bad", s.dir_bad);
    append(out, "alt_q", s.alt_q);
    append(out, "sys4n", s.sys4n);
    append(out, "sys6n", s.sys6n);
    append(out, "sysfb", s.sysfb);
    append(out, "sysrst", s.sysrst);
    append(out, "ks", ks);
    append(out, "end", end ? 1 : 0);
    return out;
}

/** The "[DIRSTAT]" line: outcomes of the direct route. `end` is 1 in the final summary. */
inline std::string format_dirstat_line(const DirectRouteStats &s, bool end) {
    using direct_stats_detail::append;
    std::string out = "[DIRSTAT]";
    append(out, "dc_ok", s.dc_ok);
    append(out, "dc_bad", s.dc_bad);
    append(out, "mg_ok", s.mg_ok);
    append(out, "mg_bad", s.mg_bad);
    append(out, "mg_bad_slow", s.mg_bad_slow);
    append(out, "dc_noreply", s.dc_noreply);
    append(out, "t100", s.t100);
    append(out, "t300", s.t300);
    append(out, "t1000", s.t1000);
    append(out, "t3000", s.t3000);
    append(out, "tmax", s.tmax);
    append(out, "v6_rej", s.v6_rej);
    append(out, "tag_direct", s.tag_direct);
    append(out, "noname", s.noname);
    append(out, "quic_known", s.quic_known);
    append(out, "quic_rej_unknown", s.quic_rej_unknown);
    append(out, "quic_rej_old", s.quic_rej_old);
    append(out, "quic_rej_direct", s.quic_rej_direct);
    append(out, "loop_rej", s.loop_rej);
    append(out, "v6_off", s.v6_off);
    append(out, "v6_dir", s.v6_dir);
    append(out, "mg_rej_v6", s.mg_rej_v6);
    append(out, "probe_q", s.probe_q);
    append(out, "probe_loop", s.probe_loop);
    append(out, "v6_dir_rej", s.v6_dir_rej);
    append(out, "v6_back", s.v6_back);
    append(out, "v6_set", s.v6_set);
    append(out, "end", end ? 1 : 0);
    return out;
}

/** The one-off "[DNSSTAT] sysdns=0|1" line that records whether the session changes the system DNS. */
inline std::string format_dns_session_line(bool change_system_dns) {
    using direct_stats_detail::append;
    std::string out = "[DNSSTAT]";
    append(out, "sysdns", change_system_dns ? 1 : 0);
    return out;
}

/** Adds one direct connect that took `elapsed` to the time buckets. */
inline void add_direct_connect_time(DirectRouteStats &s, std::chrono::milliseconds elapsed) {
    using std::chrono::milliseconds;
    if (elapsed < milliseconds(100)) {
        ++s.t100;
    } else if (elapsed < milliseconds(300)) {
        ++s.t300;
    } else if (elapsed < milliseconds(1000)) {
        ++s.t1000;
    } else if (elapsed < milliseconds(3000)) {
        ++s.t3000;
    } else {
        ++s.tmax;
    }
}

#undef AG_STAT_CLASS

} // namespace ag
