#pragma once

#ifdef _WIN32

#include <cstdint>
#include <utility>
#include <vector>

#include <winsock2.h>
#include <windows.h>

#include <fwpmu.h>

namespace ag {

/**
 * Keeps the names that Windows looks up inside the tunnel.
 *
 * The resolver of Windows asks the DNS servers of all adapters at once and sends each question out of the adapter the
 * server belongs to, whatever the routes say. The library's DNS rule looks only at addresses, and a full tunnel allows
 * every public one. So the provider's server can see each name, and its answer can be the first.
 *
 * Only the resolver of Windows is blocked. A program that binds to an adapter does so on purpose: an ad blocker with a
 * resolver of its own, another VPN, a virtual machine.
 *
 * Known price: names that only the router or a company's server knows are not found while the tunnel is up.
 */

enum class DnsGuardRule {
    /** A resolver on this PC. */
    PERMIT_LOOPBACK,
    PERMIT_TUNNEL,
    /** Everything the two above do not match. */
    BLOCK,
};

/** A rule in the words of Windows. `filter` points into the other members, so an object stays where it was made. */
struct DnsGuardFilter {
    /**
     * @param app_id  The program of the resolver, see `FwpmGetAppIdFromFileName0()`. Has to outlive the object.
     * @param luid    The tunnel's adapter.
     */
    DnsGuardFilter(DnsGuardRule rule, const GUID &layer, const GUID &sublayer, FWP_BYTE_BLOB *app_id, uint64_t luid);

    DnsGuardFilter(const DnsGuardFilter &) = delete;
    DnsGuardFilter &operator=(const DnsGuardFilter &) = delete;

    UINT64 luid;
    std::vector<FWPM_FILTER_CONDITION0> conditions;
    FWPM_FILTER0 filter{};
};

/** Every filter of the guard, in the order they are added. */
std::vector<std::pair<DnsGuardRule, GUID>> dns_guard_rules();

/** The program the resolver of Windows runs in. Null at an error, else the caller frees it with `FwpmFreeMemory0()`. */
FWP_BYTE_BLOB *dns_guard_app_id();

/**
 * The filters live in a firewall session of their own that Windows ends with the process, so nothing outlives the core.
 * A failure does not fail the connect: it is written into the log. It is unlikely, because the library has already put its
 * own rules up when this starts, and the connect ends when it cannot.
 */
class WinDnsGuard {
public:
    WinDnsGuard() = default;
    ~WinDnsGuard();

    WinDnsGuard(const WinDnsGuard &) = delete;
    WinDnsGuard &operator=(const WinDnsGuard &) = delete;
    WinDnsGuard(WinDnsGuard &&) = delete;
    WinDnsGuard &operator=(WinDnsGuard &&) = delete;

    /** @param luid  The tunnel's adapter. A further call replaces the filters. */
    void start(uint64_t luid);
    /** Safe to call twice and without `start()`. */
    void stop();

private:
    DWORD arm(uint64_t luid);

    HANDLE m_engine{nullptr};
};

} // namespace ag

#endif // _WIN32
