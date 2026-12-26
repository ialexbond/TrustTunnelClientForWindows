#pragma once

#include <bitset>
#include <chrono>
#include <memory>
#include <set>
#include <string>
#include <string_view>
#include <unordered_set>
#include <variant>
#include <vector>

#include "common/cache.h"
#include "common/logger.h"
#include "common/socket_address.h"
#include "vpn/internal/utils.h"
#include "vpn/vpn.h"

namespace ag {

enum DomainFilterValidationStatus {
    DFVS_OK_ADDR,
    DFVS_OK_CIDR,
    DFVS_OK_DOMAIN,
    DFVS_OK_PORT,
    DFVS_MALFORMED,
};

enum DomainFilterMatchStatus {
    /// Connection is not matched
    DFMS_DEFAULT,
    /// Connection targets the excluded host
    DFMS_EXCLUSION,
    /// Connection is not matched, but it potentially targets the excluded host
    DFMS_SUSPECT_EXCLUSION,
    /// A policy directive restores the mode's default route ahead of ordinary exclusions.
    DFMS_DEFAULT_OVERRIDE,
};

struct DomainFilterMatchResult {
    DomainFilterMatchStatus status;
    std::optional<std::string> domain;
    /// The status depends on a name read from the per-address tag cache, not on the address alone. The tunnel
    /// may then read the name of a new connection instead of trusting the cached one.
    bool name_from_cache = false;
};

class DomainFilter {
public:
    static constexpr size_t DEFAULT_CACHE_SIZE = 512;
    static constexpr std::chrono::seconds DEFAULT_TAG_TTL{60};
    // Long enough for a call that opens new media flows minutes after the page loaded.
    static constexpr std::chrono::seconds DEFAULT_HOST_NAME_TTL{600};
    // A direct hint made from a short home-DNS TTL must still be there when the browser connects.
    static constexpr std::chrono::seconds MIN_DIRECT_SUSPECT_TTL{300};

    DomainFilter();
    /// The TTLs are a test seam; production code uses the default constructor.
    DomainFilter(std::chrono::seconds host_name_ttl, std::chrono::seconds min_suspect_ttl,
            std::chrono::seconds tag_ttl = DEFAULT_TAG_TTL);
    ~DomainFilter();

    DomainFilter(const DomainFilter &) = delete;
    DomainFilter &operator=(const DomainFilter &) = delete;
    DomainFilter(DomainFilter &&) = delete;
    DomainFilter &operator=(DomainFilter &&) = delete;

    static DomainFilterValidationStatus validate_entry(std::string_view entry);

    /**
     * Update current filtering settings
     * @param vpn VPN client
     * @param mode the VPN mode
     * @return true if updated successfully, false otherwise
     */
    bool update_exclusions(VpnMode mode, std::string_view exclusions);

    /**
     * Match domain name against exclusion list. Logic of matching is explained in
     * `VpnSettings.exclusions` description.
     * @note Always returns some value (not `DFMS_NONE`) as we are sure what to do with the
     * connection with known domain name.
     * @param domain domain name
     */
    [[nodiscard]] DomainFilterMatchStatus match_domain(std::string_view domain) const;

    /**
     * Match address tag against exclusion list. Logic of matching is explained in
     * `VpnSettings.exclusions` description.
     * @param tag address tag
     */
    [[nodiscard]] DomainFilterMatchResult match_tag(const SockAddrTag &tag) const;

    /**
     * Add resolved tag in cache
     * @param tag address tag
     * @param domain domain name
     */
    void add_resolved_tag(SockAddrTag tag, std::string domain);

    /**
     * Add an IP address which is suspected to belong to an exclusion
     * @param addr the IP address
     * @param ttl record TTL
     */
    void add_exclusion_suspect(const SocketAddress &addr, std::chrono::seconds ttl);

    /**
     * The name the program used for this server when that name's route is direct in the current mode.
     * A resumed QUIC stream (short-header packets, no Initial) follows it. Nothing is returned for an unknown
     * owner, a server without a remembered name, one reached under names with different routes, and a name
     * whose route goes through the VPN.
     * @param addr server address (the port is ignored)
     * @param app program name
     */
    [[nodiscard]] std::optional<std::string> known_direct_host(const SocketAddress &addr, const std::string &app) const;

    /**
     * Whether the rules route some domain through the VPN while the rest of the sites may go direct: a
     * default-route override or an explicit VPN domain in the general mode, an exclusion domain in the selective
     * mode.
     */
    [[nodiscard]] bool has_vpn_domain_rules() const;

    /**
     * Get list of the DNS-resolvable exclusions
     */
    [[nodiscard]] std::vector<std::string_view> get_resolvable_exclusions() const;

    /**
     * Get the current VPN mode
     */
    [[nodiscard]] VpnMode get_mode() const;

private:
    enum MatchFlags : uint32_t;
    using MatchFlagsSet = std::bitset<width_of<MatchFlags>()>;
    struct DomainEntryInfo {
        std::string text;
        MatchFlagsSet flags;
    };
    struct PortOnlyEntry {
        uint16_t port;
    };
    struct DomainEntryMalformed {};
    using ParseResult = std::variant<SocketAddress, CidrRange, DomainEntryInfo, PortOnlyEntry, DomainEntryMalformed>;

    VpnMode m_mode = VPN_MODE_GENERAL;
    std::unordered_map<std::string, MatchFlagsSet> m_domains; // key - domain name / value - set of `MatchFlags`
    std::unordered_set<SocketAddress> m_addresses;
    std::unordered_set<uint16_t> m_ports_only;
    ag::CidrRangeSet m_cidr_ranges;
    std::unique_ptr<DomainFilter> m_default_overrides;
    std::unique_ptr<DomainFilter> m_explicit_exclusions;
    std::unique_ptr<DomainFilter> m_explicit_defaults;
    [[nodiscard]] std::optional<size_t> matched_domain_length(std::string_view domain) const;
    [[nodiscard]] std::optional<DomainFilterMatchStatus> match_explicit_domain(std::string_view domain) const;
    ag::LruTimeoutCache<ag::SockAddrTag, std::string> m_resolved_tags;
    ag::LruTimeoutCache<SocketAddress, uint8_t> m_exclusion_suspects{DEFAULT_CACHE_SIZE, DEFAULT_TAG_TTL};
    // The name a program used for a server, keyed by the address without its port and the program.
    // Lets the program's nameless flows to the same server (call media on a non-scannable port)
    // follow the site's rule instead of the conservative tunnel default.
    struct ResolvedHost {
        // Empty once the program reached that server under names with different routes (the conflict marker).
        std::string name;
        // When the conflict marker was first written. The cache re-arms its timeout on every read, so the
        // marker's own age has to live here, or traffic that keeps flowing would keep the marker forever.
        std::chrono::steady_clock::time_point conflict_since{};
    };
    // Mutable: reading an expired conflict marker erases it so that reads stop refreshing it.
    mutable ag::LruTimeoutCache<ag::SockAddrTag, ResolvedHost> m_resolved_hosts;
    ag::Logger m_log{"DOMAIN_FILTER"};
    std::chrono::seconds m_host_name_ttl;
    std::chrono::seconds m_min_suspect_ttl;

    [[nodiscard]] std::optional<std::string> host_name(const SocketAddress &addr_no_port, const std::string &app) const;
    [[nodiscard]] bool conflict_expired(const ResolvedHost &host) const;

    static ParseResult parse_entry(std::string_view entry);
};

} // namespace ag
