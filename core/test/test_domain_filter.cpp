#include <filesystem>
#include <fstream>
#include <gtest/gtest.h>
#include <sstream>
#include <thread>

#include "vpn/internal/domain_filter.h"
#include "vpn/utils.h"

using namespace ag;

TEST(DefaultOverrideTest, DomainWinsOverBroadDomainExclusion) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "*.example.com !vpn.example.com"));
    EXPECT_NE(filter.match_domain("vpn.example.com"), DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_domain("direct.example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, KnownDomainWinsOverGeoipExclusion) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "192.0.2.0/24 !vpn.example.com"));
    SockAddrTag tag{SocketAddress("192.0.2.53:443"), "browser.exe"};
    filter.add_resolved_tag(tag, "vpn.example.com");
    EXPECT_NE(filter.match_tag(tag).status, DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, AddressWinsOverBroaderCidr) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "192.0.2.0/24 !192.0.2.53"));
    EXPECT_NE(filter.match_tag({SocketAddress("192.0.2.53:443"), ""}).status, DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_tag({SocketAddress("192.0.2.54:443"), ""}).status, DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, WildcardAndApexAreIndependent) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "*.example.com !*.vpn.example.com"));
    EXPECT_NE(filter.match_domain("child.vpn.example.com"), DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_domain("vpn.example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, UpdatingRulesRemovesPreviousOverride) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "example.com !example.com"));
    EXPECT_NE(filter.match_domain("example.com"), DFMS_EXCLUSION);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "example.com"));
    EXPECT_EQ(filter.match_domain("example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, UnknownNameDefersCountryBypassUntilInspection) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "192.0.2.0/24 !vpn.example.com"));
    SockAddrTag tag{SocketAddress("192.0.2.53:443"), "browser.exe"};
    EXPECT_EQ(filter.match_tag(tag).status, DFMS_SUSPECT_EXCLUSION);
    filter.add_resolved_tag(tag, "unlisted.example.com");
    EXPECT_EQ(filter.match_tag(tag).status, DFMS_EXCLUSION);
}

// Call media: the browser opened a DIRECT site, then sends UDP to the same server on a port that
// carries no name. The site's DNS answer made the address a suspect; the media must follow the
// site's rule, not the tunnel default (a call server that answers only local addresses stayed silent).
TEST(NamelessFlowTest, FollowsTheDirectSiteTheProgramOpenedOnThatServer) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{300});
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");

    auto media = filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"});
    EXPECT_EQ(media.status, DFMS_EXCLUSION);
    EXPECT_EQ(media.domain, "meet.example.ru");
    // A program that has not opened the site keeps the conservative default.
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "other.exe"}).status, DFMS_SUSPECT_EXCLUSION);
}

TEST(NamelessFlowTest, NamesWithDifferentRoutesOnOneServerKeepTheTunnelDefault) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{300});
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");
    filter.add_resolved_tag({SocketAddress("203.0.113.10:8443"), "browser.exe"}, "other.example.com");

    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"}).status, DFMS_SUSPECT_EXCLUSION);
    // The page itself still follows its own name.
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}).status, DFMS_EXCLUSION);
}

// EC-23: the cache slides its timeout on every read, so the conflict marker must carry the time it was
// first written; otherwise a program that keeps the traffic flowing keeps its nameless flows in the tunnel.
TEST(NamelessFlowTest, ConflictedHostExpiresAfterItsFirstTtl) {
    DomainFilter filter(std::chrono::seconds{1}, DomainFilter::MIN_DIRECT_SUSPECT_TTL);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{300});
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");
    filter.add_resolved_tag({SocketAddress("203.0.113.10:8443"), "browser.exe"}, "other.example.com");

    const SockAddrTag nameless{SocketAddress("203.0.113.10:10000"), "browser.exe"};
    EXPECT_EQ(filter.match_tag(nameless).status, DFMS_SUSPECT_EXCLUSION);
    // Reads and writes keep coming for longer than the first TTL (1 s).
    for (int i = 0; i < 7; ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds{200});
        filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");
        (void) filter.match_tag(nameless);
    }
    // The marker is gone and the direct name was resolved again: the nameless flow follows it.
    auto media = filter.match_tag(nameless);
    EXPECT_EQ(media.status, DFMS_EXCLUSION);
    EXPECT_EQ(media.domain, "meet.example.ru");
}

// EC-23: an unknown owner is not one program; its names must not be shared between nameless flows.
TEST(NamelessFlowTest, UnknownOwnerNeverMixesPrograms) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "203.0.113.0/24 !vpn.example.com meet.example.ru"));
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), ""}, "meet.example.ru");
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), ""}).status, DFMS_SUSPECT_EXCLUSION);
}

// The 85d5a1c9 behaviour for names with one route is unchanged: a read inside the TTL keeps the name.
TEST(NamelessFlowTest, KnownNameStillSlides) {
    DomainFilter filter(std::chrono::seconds{1}, DomainFilter::MIN_DIRECT_SUSPECT_TTL);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{300});
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");
    for (int i = 0; i < 4; ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds{400});
        EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"}).status, DFMS_EXCLUSION);
    }
}

TEST(NamelessFlowTest, FollowsAnAddressRuleUnlessTheNameIsForcedThroughTheVpn) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "203.0.113.0/24 !vpn.example.com"));
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"}).status, DFMS_EXCLUSION);

    filter.add_resolved_tag({SocketAddress("203.0.113.20:443"), "browser.exe"}, "vpn.example.com");
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.20:10000"), "browser.exe"}).status, DFMS_SUSPECT_EXCLUSION);
}

// 40.1-07 F1 (D-06, EC-25): a nameless flow that follows the program's remembered name takes its direct route from a
// name in memory, so the tunnel must be told, and can then read the new connection's own name first.
TEST(NamelessFlowTest, FollowOfAnAddressRuleIsMarkedAsFromMemory) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "203.0.113.0/24 meet.example.ru !vpn.example.com"));
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");

    // Another port: the tag cache has no entry for it, the name memory has.
    auto follow = filter.match_tag({SocketAddress("203.0.113.10:8080"), "browser.exe"});
    EXPECT_EQ(follow.status, DFMS_EXCLUSION);
    EXPECT_EQ(follow.domain, "meet.example.ru");
    EXPECT_TRUE(follow.name_from_cache);

    // A program with no memory of this server is a plain suspect and read nothing from the cache.
    auto other = filter.match_tag({SocketAddress("203.0.113.10:8080"), "other.exe"});
    EXPECT_EQ(other.status, DFMS_SUSPECT_EXCLUSION);
    EXPECT_FALSE(other.name_from_cache);
}

TEST(NamelessFlowTest, FollowOfADnsHintIsMarkedAsFromMemory) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru !vpn.example.com"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{300});
    filter.add_resolved_tag({SocketAddress("203.0.113.10:443"), "browser.exe"}, "meet.example.ru");

    auto follow = filter.match_tag({SocketAddress("203.0.113.10:8080"), "browser.exe"});
    EXPECT_EQ(follow.status, DFMS_EXCLUSION);
    EXPECT_EQ(follow.domain, "meet.example.ru");
    EXPECT_TRUE(follow.name_from_cache);

    auto other = filter.match_tag({SocketAddress("203.0.113.10:8080"), "other.exe"});
    EXPECT_EQ(other.status, DFMS_SUSPECT_EXCLUSION);
    EXPECT_FALSE(other.name_from_cache);
}

// EC-25 (D-06, D-19): a direct route that comes from a name in the tag cache can be wrong for the next
// connection to the same address, so the tunnel needs to know that the name came from the cache.
TEST(DomainFilterTest, NameFromCacheFlag) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(
            VPN_MODE_GENERAL, "meet.example.ru 192.0.2.0/24 +192.0.2.50 !vpn.example.com"));

    // The cache-hit branch: the direct route comes from the cached name.
    SockAddrTag by_name{SocketAddress("198.51.100.7:443"), "browser.exe"};
    filter.add_resolved_tag(by_name, "meet.example.ru");
    auto hit = filter.match_tag(by_name);
    EXPECT_EQ(hit.status, DFMS_EXCLUSION);
    EXPECT_TRUE(hit.name_from_cache);

    // A VPN-listed name read from the cache decides the route by name as well.
    SockAddrTag vpn_name{SocketAddress("198.51.100.8:443"), "browser.exe"};
    filter.add_resolved_tag(vpn_name, "vpn.example.com");
    auto vpn_hit = filter.match_tag(vpn_name);
    EXPECT_EQ(vpn_hit.status, DFMS_DEFAULT_OVERRIDE);
    EXPECT_TRUE(vpn_hit.name_from_cache);

    // The address rule alone, no name: nothing came from the cache.
    auto address_only = filter.match_tag({SocketAddress("192.0.2.10:443"), "browser.exe"});
    EXPECT_EQ(address_only.status, DFMS_SUSPECT_EXCLUSION);
    EXPECT_FALSE(address_only.name_from_cache);

    // The address rule with a cached name that no override claims: the name turned the suspect into a direct route.
    SockAddrTag address_and_name{SocketAddress("192.0.2.11:443"), "browser.exe"};
    filter.add_resolved_tag(address_and_name, "unlisted.example.com");
    auto turned = filter.match_tag(address_and_name);
    EXPECT_EQ(turned.status, DFMS_EXCLUSION);
    EXPECT_TRUE(turned.name_from_cache);

    // An explicit address rule decides alone: the cached name does not matter.
    SockAddrTag explicit_address{SocketAddress("192.0.2.50:443"), "browser.exe"};
    filter.add_resolved_tag(explicit_address, "unlisted.example.com");
    auto explicit_hit = filter.match_tag(explicit_address);
    EXPECT_EQ(explicit_hit.status, DFMS_EXCLUSION);
    EXPECT_FALSE(explicit_hit.name_from_cache);

    // A DNS hint is a suspect, not a name.
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{300});
    auto suspect = filter.match_tag({SocketAddress("203.0.113.10:443"), "browser.exe"});
    EXPECT_EQ(suspect.status, DFMS_SUSPECT_EXCLUSION);
    EXPECT_FALSE(suspect.name_from_cache);
}

TEST(DomainFilterTest, HasVpnDomainRules) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    EXPECT_FALSE(filter.has_vpn_domain_rules()) << "only direct entries";
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru !vpn.example.com"));
    EXPECT_TRUE(filter.has_vpn_domain_rules());
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru ^vpn.example.com"));
    EXPECT_TRUE(filter.has_vpn_domain_rules()) << "an explicit user VPN domain";
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru !192.0.2.1"));
    EXPECT_FALSE(filter.has_vpn_domain_rules()) << "an address is not a domain";

    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_SELECTIVE, "*.example.com"));
    EXPECT_TRUE(filter.has_vpn_domain_rules()) << "a selective exclusion goes through the VPN";
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_SELECTIVE, "*.example.com !direct.example.com"));
    EXPECT_TRUE(filter.has_vpn_domain_rules());
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_SELECTIVE, "192.0.2.1 !direct.example.com"));
    EXPECT_FALSE(filter.has_vpn_domain_rules()) << "only a direct override and an address";
}

// EC-21: a short home-DNS TTL must not let the direct hint lapse before the browser connects.
// The cache runs on the real steady clock, so the tests use the constructor seam with 1-2 s TTLs.
static constexpr std::chrono::seconds FLOOR_FOR_TEST{2};

TEST(SuspectFloorTest, ShortTtlSuspectOutlivesItsTtl) {
    DomainFilter filter(DomainFilter::DEFAULT_HOST_NAME_TTL, FLOOR_FOR_TEST);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{1});
    std::this_thread::sleep_for(std::chrono::milliseconds{1500});
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"}).status, DFMS_SUSPECT_EXCLUSION);
}

TEST(SuspectFloorTest, FloorIsFinite) {
    DomainFilter filter(DomainFilter::DEFAULT_HOST_NAME_TTL, FLOOR_FOR_TEST);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{1});
    std::this_thread::sleep_for(std::chrono::milliseconds{2600});
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"}).status, DFMS_DEFAULT);
}

TEST(SuspectFloorTest, LongerTtlKept) {
    DomainFilter filter(DomainFilter::DEFAULT_HOST_NAME_TTL, FLOOR_FOR_TEST);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "meet.example.ru"));
    filter.add_exclusion_suspect(SocketAddress("203.0.113.10"), std::chrono::seconds{500});
    std::this_thread::sleep_for(std::chrono::milliseconds{2600});
    EXPECT_EQ(filter.match_tag({SocketAddress("203.0.113.10:10000"), "browser.exe"}).status, DFMS_SUSPECT_EXCLUSION);
}

TEST(DefaultOverrideTest, DnsPolicyAndSelectiveModeUseTheDefaultOverride) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_SELECTIVE, "*.example.com !direct.example.com"));
    EXPECT_EQ(filter.match_domain("direct.example.com"), DFMS_DEFAULT_OVERRIDE);
    EXPECT_EQ(filter.match_domain("vpn.example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, RepeatedNegationIsMalformedAndCannotRecurse) {
    EXPECT_EQ(DomainFilter::validate_entry("!!example.com"), DFVS_MALFORMED);
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "example.com !!example.com"));
    EXPECT_EQ(filter.match_domain("example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, DnsNamesIgnoreAsciiCase) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "EXAMPLE.COM !VPN.EXAMPLE.COM !WWW.OTHER.EXAMPLE.ORG"));
    EXPECT_EQ(filter.match_domain("Example.Com"), DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_domain("vpn.example.com"), DFMS_DEFAULT_OVERRIDE);
    EXPECT_EQ(filter.match_domain("other.example.org"), DFMS_DEFAULT_OVERRIDE);
}

TEST(DefaultOverrideTest, RustCompilerFixtureRoutesBothExceptionsAndOrdinaryTraffic) {
    auto path = std::filesystem::path(__FILE__).parent_path() / "fixtures" / "routing_default_overrides.txt";
    std::ifstream file(path);
    ASSERT_TRUE(file.is_open());
    std::stringstream content;
    content << file.rdbuf();
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, content.str()));
    SockAddrTag vpn{SocketAddress("192.0.2.53:443"), "browser.exe"};
    SockAddrTag direct{SocketAddress("192.0.2.54:443"), "browser.exe"};
    filter.add_resolved_tag(vpn, "child.vpn.example.com");
    filter.add_resolved_tag(direct, "ordinary.example.com");
    EXPECT_EQ(filter.match_tag(vpn).status, DFMS_DEFAULT_OVERRIDE);
    EXPECT_EQ(filter.match_tag(direct).status, DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_tag({SocketAddress("198.51.100.1:443"), "browser.exe"}).status, DFMS_DEFAULT);
    EXPECT_EQ(filter.match_domain("direct.example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, ExplicitDirectBeatsVpnGroupAndNarrowerUserDomainWins) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL,
            "*.example.com !*.example.com +direct.example.com ^*.private.example.com +public.private.example.com"));
    EXPECT_EQ(filter.match_domain("direct.example.com"), DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_domain("child.private.example.com"), DFMS_DEFAULT_OVERRIDE);
    EXPECT_EQ(filter.match_domain("public.private.example.com"), DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, ExplicitDomainBeatsGroupIpInBothDirections) {
    DomainFilter filter;
    SockAddrTag tag{SocketAddress("192.0.2.53:443"), "browser.exe"};
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "!192.0.2.0/24 +direct.example.com"));
    filter.add_resolved_tag(tag, "direct.example.com");
    EXPECT_EQ(filter.match_tag(tag).status, DFMS_EXCLUSION);
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "+192.0.2.0/24 ^vpn.example.com"));
    filter.add_resolved_tag(tag, "vpn.example.com");
    EXPECT_EQ(filter.match_tag(tag).status, DFMS_DEFAULT_OVERRIDE);
}

TEST(DefaultOverrideTest, ExplicitDirectAddressBeatsVpnGroupsWithoutAName) {
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "+192.0.2.53 !*.example.com"));
    EXPECT_EQ(filter.match_tag({SocketAddress("192.0.2.53:443"), "browser.exe"}).status, DFMS_EXCLUSION);
}

TEST(DefaultOverrideTest, GeositeTldFixtureCoversTheEntireAsciiAndIdnZones) {
    auto path = std::filesystem::path(__FILE__).parent_path() / "fixtures" / "geosite_tld_suffixes.txt";
    std::ifstream file(path);
    ASSERT_TRUE(file.is_open());
    std::stringstream content;
    content << file.rdbuf();
    DomainFilter filter;
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, content.str()));
    EXPECT_EQ(filter.match_domain("example.ru"), DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_domain("xn--e1afmkfd.xn--p1ai"), DFMS_EXCLUSION);
    EXPECT_EQ(filter.match_domain("example.com"), DFMS_DEFAULT);
}

// Settings update should purge previous entries
TEST(MatchTest, UpdateSettings) {
    DomainFilter filter = {};
    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "example.com"));
    ASSERT_EQ(filter.match_domain("example.com"), DFMS_EXCLUSION);

    ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, ""));
    ASSERT_EQ(filter.match_domain("example.com"), DFMS_DEFAULT);
}

struct MatchTestParam {
    VpnMode mode;
    std::string_view exclusions;
    std::string entry;
};

class MatchTest : public testing::TestWithParam<MatchTestParam> {
public:
    DomainFilter filter = {};

    static void SetUpTestSuite() {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);
    }

    void SetUp() override {
        const MatchTestParam &param = GetParam();
        ASSERT_TRUE(filter.update_exclusions(param.mode, param.exclusions));
    }
};

class DomainMatch : public MatchTest {};
TEST_P(DomainMatch, Test) {
    const MatchTestParam &param = GetParam();
    ASSERT_EQ(DFMS_EXCLUSION, filter.match_domain(param.entry));
}

static const MatchTestParam DOMAIN_MATCH_TEST_SAMPLES[] = {
        {VPN_MODE_GENERAL, "example.com", "example.com"},
        {VPN_MODE_GENERAL, "example.com    example.org", "example.com"},
        {VPN_MODE_GENERAL, "example.com example.org", "example.org"},

        {VPN_MODE_GENERAL, "example.com", "www.example.com"},
        {VPN_MODE_GENERAL, "www.example.com", "example.com"},

        {VPN_MODE_GENERAL, "*.example.com", "sub.example.com"},
        {VPN_MODE_GENERAL, "*.example.com", "www.example.com"},

        {VPN_MODE_GENERAL, "example.com *.example.com", "sub.example.com"},
        {VPN_MODE_GENERAL, "*.example.com example.com", "example.com"},
        {VPN_MODE_GENERAL, "*.example.com", "*.example.com"},
};
INSTANTIATE_TEST_SUITE_P(Simple, DomainMatch, testing::ValuesIn(DOMAIN_MATCH_TEST_SAMPLES));

class DomainNoMatch : public MatchTest {};
TEST_P(DomainNoMatch, Test) {
    const MatchTestParam &param = GetParam();
    ASSERT_EQ(DFMS_DEFAULT, filter.match_domain(param.entry));
}

static const MatchTestParam DOMAIN_NOMATCH_TEST_SAMPLES[] = {
        {VPN_MODE_GENERAL, "example.com", "example.org"},
        {VPN_MODE_GENERAL, "example.com example.org", "example.net"},

        {VPN_MODE_GENERAL, "sub.example.com", "example.com"},
        {VPN_MODE_GENERAL, "example.com", "sub.sub.example.com"},
        {VPN_MODE_GENERAL, "example.com", "www.example.org"},
        {VPN_MODE_GENERAL, "example.com", "sub.example.org"},
        {VPN_MODE_GENERAL, "example.com", "example.com."},
        {VPN_MODE_GENERAL, "example.com", "*.example.com"},
};
INSTANTIATE_TEST_SUITE_P(Simple, DomainNoMatch, testing::ValuesIn(DOMAIN_NOMATCH_TEST_SAMPLES));

class AddressMatch : public MatchTest {};
TEST_P(AddressMatch, Test) {
    const MatchTestParam &param = GetParam();

    SocketAddress address(param.entry.c_str());
    ASSERT_TRUE(address.valid());
    ASSERT_EQ(DFMS_EXCLUSION, filter.match_tag({address, ""}).status);
}

static const MatchTestParam ADDRESS_MATCH_TEST_SAMPLES[] = {
        {VPN_MODE_GENERAL, "1.1.1.1 2.2.2.2", "1.1.1.1"},
        {VPN_MODE_GENERAL, "1.1.1.1 2.2.2.2", "2.2.2.2"},
        {VPN_MODE_GENERAL, "dead::beef \t feed::babe", "dead::beef"},
        {VPN_MODE_GENERAL, "dead::beef feed::babe", "feed::babe"},
        {VPN_MODE_SELECTIVE, "1.1.1.1 2.2.2.2", "1.1.1.1"},
        {VPN_MODE_SELECTIVE, "dead::beef feed::babe", "feed::babe"},

        {VPN_MODE_GENERAL, "[dead::beef]", "[dead::beef]:1234"},
        {VPN_MODE_GENERAL, "dead::beef", "[dead::beef]:70"},
        {VPN_MODE_GENERAL, "1.1.1.1", "1.1.1.1:30"},
        {VPN_MODE_GENERAL, "1.1.1.1", "1.1.1.1:60"},

        {VPN_MODE_GENERAL, "192.168.0.0/16", "192.168.0.1"},
        {VPN_MODE_GENERAL, "192.168.0.0/16", "192.168.0.1:30"},
        {VPN_MODE_GENERAL, "2000::/64", "2000::1"},
        {VPN_MODE_GENERAL, "2000::/64", "[2000::1]"},
        {VPN_MODE_GENERAL, "2000::/64", "[2000::1]:123"},

        {VPN_MODE_GENERAL, "*:8080", "1.2.3.4:8080"},
        {VPN_MODE_GENERAL, "*:8080", "[dead::beef]:8080"},
        {VPN_MODE_GENERAL, "*:443 *:80", "5.6.7.8:443"},
};
INSTANTIATE_TEST_SUITE_P(Simple, AddressMatch, testing::ValuesIn(ADDRESS_MATCH_TEST_SAMPLES));

class AddressNoMatch : public MatchTest {};
TEST_P(AddressNoMatch, Test) {
    const MatchTestParam &param = GetParam();

    SocketAddress address(param.entry.c_str());
    ASSERT_TRUE(address.valid());
    ASSERT_EQ(filter.match_tag({address, ""}).status, DFMS_DEFAULT);
}

static const MatchTestParam ADDRESS_NOMATCH_TEST_SAMPLES[] = {
        {VPN_MODE_GENERAL, "1.1.1.1 2.2.2.2", "3.3.3.3"},
        {VPN_MODE_GENERAL, "dead::beef feed::babe", "beef::babe"},
        {VPN_MODE_SELECTIVE, "1.1.1.1 2.2.2.2", "3.3.3.3"},
        {VPN_MODE_SELECTIVE, "dead::beef feed::babe", "babe::beef"},

        {VPN_MODE_GENERAL, "1.1.1.1:1", "1.1.1.1:2"},
        {VPN_MODE_GENERAL, "[dead::beef]:1", "[dead::beef]:2"},

        {VPN_MODE_GENERAL, "192.168.0.0/16", "172.168.0.0"},
        {VPN_MODE_GENERAL, "192.168.0.0/16", "172.168.0.0:1122"},
        {VPN_MODE_GENERAL, "2000::/64", "2001::1"},
        {VPN_MODE_GENERAL, "2000::/64", "[2001::1]"},
        {VPN_MODE_GENERAL, "2000::/64", "[2001::1]:4433"},

        {VPN_MODE_GENERAL, "*:8080", "1.2.3.4:9090"},
        {VPN_MODE_GENERAL, "*:8080", "[dead::beef]:443"},
};
INSTANTIATE_TEST_SUITE_P(Simple, AddressNoMatch, testing::ValuesIn(ADDRESS_NOMATCH_TEST_SAMPLES));

struct TagsTestParam {
    std::string address;
    std::string app;
};

class Tags : public testing::TestWithParam<TagsTestParam> {
public:
    DomainFilter filter = {};
    SocketAddress address = {};

    static void SetUpTestSuite() {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);
    }

    void SetUp() override {
        const TagsTestParam &param = GetParam();

        address = SocketAddress(param.address.c_str());
        ASSERT_TRUE(address.valid());

        ASSERT_TRUE(filter.update_exclusions(VPN_MODE_GENERAL, "example.com"));
    }
};

TEST_P(Tags, Basic) {
    const TagsTestParam &param = GetParam();

    ASSERT_EQ(filter.match_tag({address, param.app}).status, DFMS_DEFAULT);

    filter.add_resolved_tag({address, param.app}, "example.com");
    auto res = filter.match_tag({address, param.app});
    ASSERT_EQ(res.status, DFMS_EXCLUSION);
    ASSERT_EQ(res.domain, "example.com");
    res = filter.match_tag({address, ""});
    ASSERT_EQ(res.status, DFMS_DEFAULT);
    ASSERT_FALSE(res.domain.has_value());
    res = filter.match_tag({address, param.app + "1"});
    ASSERT_EQ(res.status, DFMS_DEFAULT);
    ASSERT_FALSE(res.domain.has_value());
}

static const TagsTestParam TAGS_TEST_SAMPLES[] = {
        {"1.1.1.1:1", "test"},
        {"[abcd::feed]:13", "test"},
};
INSTANTIATE_TEST_SUITE_P(Tags, Tags, testing::ValuesIn(TAGS_TEST_SAMPLES));

TEST(DomainFilterTest, ValidateEntry) {
    ASSERT_EQ(DFVS_OK_DOMAIN, DomainFilter::validate_entry("google.com"));
    ASSERT_EQ(DFVS_OK_DOMAIN, DomainFilter::validate_entry("google123.com"));
    ASSERT_EQ(DFVS_OK_DOMAIN, DomainFilter::validate_entry("gOOgle.com"));
    ASSERT_EQ(DFVS_OK_ADDR, DomainFilter::validate_entry("1.1.1.1:1"));
    ASSERT_EQ(DFVS_OK_ADDR, DomainFilter::validate_entry("1.2.3.4"));
    ASSERT_EQ(DFVS_OK_DOMAIN, DomainFilter::validate_entry("1.2.3.257"));
    ASSERT_EQ(DFVS_OK_DOMAIN, DomainFilter::validate_entry("1.2.3.4.5"));
    ASSERT_EQ(DFVS_OK_CIDR, DomainFilter::validate_entry("1.2.3.0/24"));
    ASSERT_EQ(DFVS_OK_ADDR, DomainFilter::validate_entry("[fd::]:80"));
    ASSERT_EQ(DFVS_OK_ADDR, DomainFilter::validate_entry("[fd::]"));
    ASSERT_EQ(DFVS_OK_ADDR, DomainFilter::validate_entry("fd::"));
    ASSERT_EQ(DFVS_OK_CIDR, DomainFilter::validate_entry("fd::/64"));
    ASSERT_EQ(DFVS_OK_DOMAIN, DomainFilter::validate_entry("*.google"));

    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("1.1.1.1:0"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("1.2.3.0/33"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("google.*"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("*.google.*"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("1.2.3.4:65536"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("goo\"gle.com"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry(" "));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry(""));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry(" example.org"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("."));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry(".."));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("*:0"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("*:65536"));
    ASSERT_EQ(DFVS_MALFORMED, DomainFilter::validate_entry("*:abc"));

    ASSERT_EQ(DFVS_OK_PORT, DomainFilter::validate_entry("*:80"));
    ASSERT_EQ(DFVS_OK_PORT, DomainFilter::validate_entry("*:443"));
    ASSERT_EQ(DFVS_OK_PORT, DomainFilter::validate_entry("*:65535"));
}
