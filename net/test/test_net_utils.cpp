#include <gtest/gtest.h>

#include <cstdint>
#include <deque>
#include <list>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

#include "common/defs.h"
#include "common/socket_address.h"
#include "net/quic_utils.h"
#include "net/utils.h"
#include "vpn/utils.h"

#include <magic_enum/magic_enum.hpp>
#include <ngtcp2/ngtcp2_crypto.h>
#include <ngtcp2/ngtcp2_crypto_boringssl.h>
#include <openssl/rand.h>
#include <openssl/ssl.h>

#include "ja4.h"

#ifdef _WIN32
#include "win_dns_guard.h"
#include "win_share_guard.h"
#include "win_tun_interface_row.h"
#include "wintun_lines.h"
#endif

#ifdef _WIN32

TEST(NetUtils, RetrieveSystemDnsServers) {
    WSADATA wsa_data;
    ASSERT_EQ(0, WSAStartup(MAKEWORD(2, 2), &wsa_data));

    uint32_t iface = ag::vpn_win_detect_active_if();
    ASSERT_NE(iface, 0);

    auto result = ag::retrieve_interface_dns_servers(iface);
    ASSERT_FALSE(result.has_error()) << result.error()->str();
    ASSERT_FALSE(result.value().main.empty());
    ASSERT_TRUE(ag::SocketAddress{result.value().main.front().address}.valid());
}

// A system can have weak host send on for every adapter of a family. On the TUN it lets the core's direct sockets,
// bound to the physical adapter's address, leave through the TUN's more specific routes and loop back into the core.
TEST(TunInterfaceRow, WeakHostSendIsSwitchedOffForBothFamilies) {
    for (ADDRESS_FAMILY family : {ADDRESS_FAMILY(AF_INET), ADDRESS_FAMILY(AF_INET6)}) {
        MIB_IPINTERFACE_ROW row{};
        row.Family = family;
        row.WeakHostSend = TRUE;
        row.WeakHostReceive = TRUE;
        row.UseAutomaticMetric = TRUE;
        row.Metric = 25;
        row.SitePrefixLength = 64;
        ag::apply_tun_interface_row_settings(row, 1280);
        EXPECT_FALSE(row.WeakHostSend) << "family " << family;
        // Weak host receive is left as the system has it: the loop is a send-side choice.
        EXPECT_TRUE(row.WeakHostReceive) << "family " << family;
        EXPECT_FALSE(row.UseAutomaticMetric) << "family " << family;
        EXPECT_EQ(row.Metric, 0u) << "family " << family;
        EXPECT_EQ(row.NlMtu, 1280u) << "family " << family;
        // Only IPv4 needs the site prefix cleared; IPv6 keeps its own.
        EXPECT_EQ(row.SitePrefixLength, family == AF_INET ? 0u : 64u) << "family " << family;
    }
}

TEST(TunInterfaceRow, NeedsResetOnlyWhenWeakHostSendIsOn) {
    for (ADDRESS_FAMILY family : {ADDRESS_FAMILY(AF_INET), ADDRESS_FAMILY(AF_INET6)}) {
        for (BOOLEAN receive : {FALSE, TRUE}) {
            MIB_IPINTERFACE_ROW row{};
            row.Family = family;
            row.WeakHostReceive = receive;
            row.WeakHostSend = TRUE;
            EXPECT_TRUE(ag::tun_row_needs_weak_host_reset(row)) << "family " << family << " receive " << receive;
            row.WeakHostSend = FALSE;
            EXPECT_FALSE(ag::tun_row_needs_weak_host_reset(row)) << "family " << family << " receive " << receive;
        }
    }
}

TEST(TunInterfaceRow, BudgetAllowsTenPerMinute) {
    using namespace std::chrono_literals;
    ag::ReassertBudget budget;
    auto t0 = std::chrono::steady_clock::time_point{} + 1000s;
    for (int i = 0; i < 10; ++i) {
        EXPECT_EQ(budget.try_take(t0 + std::chrono::seconds(i)), ag::ReassertBudget::TakeResult::ALLOWED) << i;
    }
    // The 11th inside the window is refused; only the first refusal asks the caller to log.
    EXPECT_EQ(budget.try_take(t0 + 10s), ag::ReassertBudget::TakeResult::REFUSED_FIRST);
    EXPECT_EQ(budget.try_take(t0 + 11s), ag::ReassertBudget::TakeResult::REFUSED);
    EXPECT_EQ(budget.try_take(t0 + 59s), ag::ReassertBudget::TakeResult::REFUSED);
    // 60 s after the oldest allowed one (t0) a slot is free again.
    EXPECT_EQ(budget.try_take(t0 + 60s), ag::ReassertBudget::TakeResult::ALLOWED);
    // The slot at t0+1s frees at t0+61s; until then the budget is full again, and a new window logs once more.
    EXPECT_EQ(budget.try_take(t0 + 60s), ag::ReassertBudget::TakeResult::REFUSED_FIRST);
    EXPECT_EQ(budget.try_take(t0 + 61s), ag::ReassertBudget::TakeResult::ALLOWED);
}

TEST(TunInterfaceRow, BudgetWindowSlides) {
    using namespace std::chrono_literals;
    ag::ReassertBudget budget;
    auto t0 = std::chrono::steady_clock::time_point{} + 1000s;
    // One re-assert per 10 s is 6 per minute: never refused, however long it goes on.
    for (int i = 0; i < 100; ++i) {
        EXPECT_EQ(budget.try_take(t0 + std::chrono::seconds(10 * i)), ag::ReassertBudget::TakeResult::ALLOWED) << i;
    }
}

TEST(WintunLines, KeepsTheLastOnesWithoutTheNameOfTheAdapter) {
    ag::WintunLines lines;
    for (size_t i = 0; i < ag::WintunLines::MAX; ++i) {
        lines.add("Creating adapter");
    }
    lines.add("Removed orphaned adapter \"TrustTunnel (vpn.example.com)\"");
    lines.add("Failed to setup adapter (problem code: 0x38, ntstatus: 0xC0000490)");

    std::deque<std::string> kept = lines.take();
    ASSERT_EQ(kept.size(), ag::WintunLines::MAX);
    EXPECT_EQ(kept[ag::WintunLines::MAX - 2], "Removed orphaned adapter \"...\"");
    EXPECT_EQ(kept.back(), "Failed to setup adapter (problem code: 0x38, ntstatus: 0xC0000490)");
    EXPECT_TRUE(lines.take().empty());
}

// True when a block rule of the list holds for a packet that is forwarded from one interface to another.
static bool share_guard_blocks(const std::vector<ag::ShareGuardRule> &rules, ag::ShareGuardLayer layer, uint32_t from,
        uint32_t to) {
    for (const ag::ShareGuardRule &rule : rules) {
        if (rule.layer != layer || rule.verdict != ag::ShareGuardVerdict::BLOCK) {
            continue;
        }
        bool all = true;
        for (const ag::ShareGuardCondition &c : rule.conditions) {
            uint32_t have = c.field == ag::ShareGuardField::SOURCE_INTERFACE ? from : to;
            all = all && (have == c.value) == c.equal;
        }
        if (all) {
            return true;
        }
    }
    return false;
}

static constexpr ag::ShareGuardLayer FORWARD_LAYERS[] = {
        ag::ShareGuardLayer::FORWARD_V4, ag::ShareGuardLayer::FORWARD_V6};

TEST(ShareGuard, PlanArmsOnceRearmsOnANewIndexAndReleases) {
    using enum ag::ShareGuardAction;
    EXPECT_EQ(ag::plan_share_guard(false, 0, true, 0), ARM);
    EXPECT_EQ(ag::plan_share_guard(false, 0, true, 7), ARM);
    EXPECT_EQ(ag::plan_share_guard(true, 7, true, 7), NONE);
    EXPECT_EQ(ag::plan_share_guard(true, 0, true, 0), NONE);
    EXPECT_EQ(ag::plan_share_guard(true, 0, true, 7), REARM);
    EXPECT_EQ(ag::plan_share_guard(true, 7, true, 9), REARM);
    EXPECT_EQ(ag::plan_share_guard(true, 7, false, 7), RELEASE);
    EXPECT_EQ(ag::plan_share_guard(true, 0, false, 7), RELEASE);
    EXPECT_EQ(ag::plan_share_guard(false, 0, false, 0), NONE);
    EXPECT_EQ(ag::plan_share_guard(false, 0, false, 7), NONE);
}

// Before the adapter exists the guard has no index to spare: everything that is forwarded stays.
TEST(ShareGuard, IndexZeroSparesNoInterface) {
    auto rules = ag::share_guard_rules(0);
    for (ag::ShareGuardLayer layer : FORWARD_LAYERS) {
        for (uint32_t from : {1u, 7u, 0xFFFFFFFFu}) {
            for (uint32_t to : {1u, 7u, 0xFFFFFFFFu}) {
                EXPECT_TRUE(share_guard_blocks(rules, layer, from, to)) << from << " -> " << to;
            }
        }
    }
}

TEST(ShareGuard, OnlyPacketsThatTouchTheTunnelPass) {
    for (uint32_t tun : {7u, 0xFFFFFFFFu}) {
        auto rules = ag::share_guard_rules(tun);
        for (ag::ShareGuardLayer layer : FORWARD_LAYERS) {
            for (uint32_t from : {1u, 7u, 12u, 0xFFFFFFFFu}) {
                for (uint32_t to : {1u, 7u, 12u, 0xFFFFFFFFu}) {
                    bool touches = from == tun || to == tun;
                    EXPECT_EQ(share_guard_blocks(rules, layer, from, to), !touches)
                            << "tunnel " << tun << ": " << from << " -> " << to;
                }
            }
        }
    }
}

TEST(ShareGuard, BothFamiliesAlwaysTogether) {
    for (uint32_t tun : {0u, 7u, 0xFFFFFFFFu}) {
        auto rules = ag::share_guard_rules(tun);
        for (ag::ShareGuardLayer layer : FORWARD_LAYERS) {
            size_t found = 0;
            for (const ag::ShareGuardRule &rule : rules) {
                if (rule.layer != layer) {
                    continue;
                }
                ++found;
                EXPECT_EQ(rule.verdict, ag::ShareGuardVerdict::BLOCK);
                ASSERT_EQ(rule.conditions.size(), 2u);
                EXPECT_EQ(rule.conditions[0].field, ag::ShareGuardField::SOURCE_INTERFACE);
                EXPECT_EQ(rule.conditions[1].field, ag::ShareGuardField::DESTINATION_INTERFACE);
                for (const ag::ShareGuardCondition &c : rule.conditions) {
                    EXPECT_FALSE(c.equal);
                    EXPECT_EQ(c.value, tun);
                    EXPECT_EQ(c.mask, 0u);
                }
            }
            EXPECT_EQ(found, 1u) << "tunnel " << tun;
        }
    }
}

TEST(ShareGuard, TheOnlyPermitIsForNames) {
    using enum ag::ShareGuardField;
    for (uint32_t tun : {0u, 7u}) {
        std::vector<ag::ShareGuardRule> permits;
        for (const ag::ShareGuardRule &rule : ag::share_guard_rules(tun)) {
            if (rule.verdict != ag::ShareGuardVerdict::BLOCK) {
                permits.push_back(rule);
            }
        }
        ASSERT_EQ(permits.size(), 1u);
        EXPECT_EQ(permits[0].verdict, ag::ShareGuardVerdict::HARD_PERMIT);
        EXPECT_EQ(permits[0].layer, ag::ShareGuardLayer::ACCEPT_V4);
        // Windows joins conditions of one key by "or" only when they stand next to each other: TCP, then UDP.
        const ag::ShareGuardCondition expected[] = {
                {PROTOCOL, true, 6, 0},
                {PROTOCOL, true, 17, 0},
                {LOCAL_PORT, true, 53, 0},
                {LOCAL_ADDRESS, true, 0xC0A88900, 0xFFFFFF00},
                {REMOTE_ADDRESS, true, 0xC0A88900, 0xFFFFFF00},
        };
        ASSERT_EQ(permits[0].conditions.size(), std::size(expected));
        for (size_t i = 0; i < std::size(expected); ++i) {
            const ag::ShareGuardCondition &c = permits[0].conditions[i];
            EXPECT_EQ(c.field, expected[i].field) << i;
            EXPECT_EQ(c.equal, expected[i].equal) << i;
            EXPECT_EQ(c.value, expected[i].value) << i;
            EXPECT_EQ(c.mask, expected[i].mask) << i;
        }
    }
}

TEST(ShareGuard, BlocksAreAskedFirstAndThePermitBeforeTheLibrary) {
    EXPECT_EQ(ag::share_guard_sublayer_weight(ag::ShareGuardVerdict::BLOCK), 0xFFFFu);
    EXPECT_EQ(ag::share_guard_sublayer_weight(ag::ShareGuardVerdict::HARD_PERMIT), 1u);
}

// A retry comes every second: two codes that take turns must not write a line each time.
TEST(ShareGuard, EachFailureIsWrittenOnceUntilTheListIsEmptied) {
    std::vector<uint32_t> written;
    EXPECT_TRUE(ag::note_share_guard_failure(written, 5));
    EXPECT_TRUE(ag::note_share_guard_failure(written, 6));
    EXPECT_FALSE(ag::note_share_guard_failure(written, 5));
    EXPECT_FALSE(ag::note_share_guard_failure(written, 6));
    written.clear();
    EXPECT_TRUE(ag::note_share_guard_failure(written, 5));
}

// `filter` points into the object, so a copy or a move would leave Windows a pointer into nothing.
static_assert(!std::is_copy_constructible_v<ag::ShareGuardFilter> && !std::is_move_constructible_v<ag::ShareGuardFilter>);

// What Windows would get, without a session. A wrong key, type or flag shows only on a user's PC otherwise.
TEST(ShareGuard, WindowsGetsEveryRuleUnchanged) {
    struct Condition {
        GUID key;
        FWP_MATCH_TYPE match;
        FWP_DATA_TYPE type;
        uint32_t value;
    };
    struct Filter {
        GUID layer;
        FWP_ACTION_TYPE action;
        uint32_t flags;
        std::vector<Condition> conditions;
    };
    const std::vector<Condition> misses_tunnel = {
            {FWPM_CONDITION_SOURCE_INTERFACE_INDEX, FWP_MATCH_NOT_EQUAL, FWP_UINT32, 7},
            {FWPM_CONDITION_DESTINATION_INTERFACE_INDEX, FWP_MATCH_NOT_EQUAL, FWP_UINT32, 7},
    };
    const std::vector<Filter> expected = {
            {FWPM_LAYER_IPFORWARD_V4, FWP_ACTION_BLOCK, FWPM_FILTER_FLAG_NONE, misses_tunnel},
            {FWPM_LAYER_IPFORWARD_V6, FWP_ACTION_BLOCK, FWPM_FILTER_FLAG_NONE, misses_tunnel},
            {FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4, FWP_ACTION_PERMIT, FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT,
                    {
                            {FWPM_CONDITION_IP_PROTOCOL, FWP_MATCH_EQUAL, FWP_UINT8, 6},
                            {FWPM_CONDITION_IP_PROTOCOL, FWP_MATCH_EQUAL, FWP_UINT8, 17},
                            {FWPM_CONDITION_IP_LOCAL_PORT, FWP_MATCH_EQUAL, FWP_UINT16, 53},
                            {FWPM_CONDITION_IP_LOCAL_ADDRESS, FWP_MATCH_EQUAL, FWP_V4_ADDR_MASK, 0xC0A88900},
                            {FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_MATCH_EQUAL, FWP_V4_ADDR_MASK, 0xC0A88900},
                    }},
    };
    const ag::ShareGuardSublayers sublayers{
            .block = {0x1b2c3d4e, 1, 2, {3, 4, 5, 6, 7, 8, 9, 10}},
            .permit = {0x5e6f7a8b, 1, 2, {3, 4, 5, 6, 7, 8, 9, 10}},
    };

    const std::vector<ag::ShareGuardRule> rules = ag::share_guard_rules(7);
    ASSERT_EQ(rules.size(), expected.size());
    for (size_t i = 0; i < rules.size(); ++i) {
        const ag::ShareGuardFilter made{rules[i], sublayers.of(rules[i].verdict)};
        const FWPM_FILTER0 &filter = made.filter;
        EXPECT_TRUE(IsEqualGUID(filter.layerKey, expected[i].layer)) << i;
        EXPECT_TRUE(IsEqualGUID(filter.subLayerKey, expected[i].action == FWP_ACTION_BLOCK ? sublayers.block : sublayers.permit))
                << i;
        EXPECT_EQ(filter.action.type, expected[i].action) << i;
        EXPECT_EQ(filter.flags, expected[i].flags) << i;
        EXPECT_EQ(filter.weight.type, FWP_EMPTY) << i;
        EXPECT_NE(filter.displayData.name, nullptr) << i;
        ASSERT_EQ(filter.numFilterConditions, expected[i].conditions.size()) << i;
        for (size_t j = 0; j < expected[i].conditions.size(); ++j) {
            const FWPM_FILTER_CONDITION0 &c = filter.filterCondition[j];
            const Condition &want = expected[i].conditions[j];
            EXPECT_TRUE(IsEqualGUID(c.fieldKey, want.key)) << i << ' ' << j;
            EXPECT_EQ(c.matchType, want.match) << i << ' ' << j;
            ASSERT_EQ(c.conditionValue.type, want.type) << i << ' ' << j;
            switch (want.type) {
            case FWP_UINT8:
                EXPECT_EQ(c.conditionValue.uint8, want.value) << i << ' ' << j;
                break;
            case FWP_UINT16:
                EXPECT_EQ(c.conditionValue.uint16, want.value) << i << ' ' << j;
                break;
            case FWP_UINT32:
                EXPECT_EQ(c.conditionValue.uint32, want.value) << i << ' ' << j;
                break;
            default:
                EXPECT_EQ(c.conditionValue.v4AddrMask->addr, want.value) << i << ' ' << j;
                EXPECT_EQ(c.conditionValue.v4AddrMask->mask, 0xFFFFFF00u) << i << ' ' << j;
                break;
            }
        }
    }
}

static_assert(!std::is_copy_constructible_v<ag::DnsGuardFilter> && !std::is_move_constructible_v<ag::DnsGuardFilter>);

// What Windows would get, without a session: the resolver may ask over the tunnel and on this PC, and nowhere else
TEST(DnsGuard, OnlyTheResolverIsKeptInTheTunnel) {
    using enum ag::DnsGuardRule;
    static constexpr uint64_t LUID_VALUE = 0x35000001000000;
    const GUID sublayer{0x1b2c3d4e, 1, 2, {3, 4, 5, 6, 7, 8, 9, 10}};
    uint8_t name[] = {1, 2, 3};
    FWP_BYTE_BLOB app_id{.size = std::size(name), .data = name};

    const std::vector<std::pair<ag::DnsGuardRule, GUID>> rules = ag::dns_guard_rules();
    const std::vector<std::pair<ag::DnsGuardRule, GUID>> expected = {
            {PERMIT_LOOPBACK, FWPM_LAYER_ALE_AUTH_CONNECT_V4},
            {PERMIT_TUNNEL, FWPM_LAYER_ALE_AUTH_CONNECT_V4},
            {BLOCK, FWPM_LAYER_ALE_AUTH_CONNECT_V4},
            {PERMIT_LOOPBACK, FWPM_LAYER_ALE_AUTH_CONNECT_V6},
            {PERMIT_TUNNEL, FWPM_LAYER_ALE_AUTH_CONNECT_V6},
            {BLOCK, FWPM_LAYER_ALE_AUTH_CONNECT_V6},
    };
    ASSERT_EQ(rules.size(), expected.size());
    for (size_t i = 0; i < rules.size(); ++i) {
        const auto &[rule, layer] = rules[i];
        EXPECT_EQ(rule, expected[i].first) << i;
        EXPECT_TRUE(IsEqualGUID(layer, expected[i].second)) << i;

        const ag::DnsGuardFilter made{rule, layer, sublayer, &app_id, LUID_VALUE};
        const FWPM_FILTER0 &filter = made.filter;
        EXPECT_TRUE(IsEqualGUID(filter.layerKey, layer)) << i;
        EXPECT_TRUE(IsEqualGUID(filter.subLayerKey, sublayer)) << i;
        EXPECT_NE(filter.displayData.name, nullptr) << i;
        EXPECT_EQ(filter.flags, FWPM_FILTER_FLAG_NONE) << i;
        EXPECT_EQ(filter.action.type, rule == BLOCK ? FWP_ACTION_BLOCK : FWP_ACTION_PERMIT) << i;
        ASSERT_EQ(filter.weight.type, FWP_UINT8) << i;
        EXPECT_EQ(filter.weight.uint8, rule == BLOCK ? 1 : 2) << i;

        ASSERT_EQ(filter.numFilterConditions, rule == BLOCK ? 2u : 3u) << i;
        const FWPM_FILTER_CONDITION0 *c = filter.filterCondition;
        EXPECT_TRUE(IsEqualGUID(c[0].fieldKey, FWPM_CONDITION_ALE_APP_ID)) << i;
        EXPECT_EQ(c[0].matchType, FWP_MATCH_EQUAL) << i;
        ASSERT_EQ(c[0].conditionValue.type, FWP_BYTE_BLOB_TYPE) << i;
        EXPECT_EQ(c[0].conditionValue.byteBlob, &app_id) << i;
        EXPECT_TRUE(IsEqualGUID(c[1].fieldKey, FWPM_CONDITION_IP_REMOTE_PORT)) << i;
        EXPECT_EQ(c[1].matchType, FWP_MATCH_EQUAL) << i;
        ASSERT_EQ(c[1].conditionValue.type, FWP_UINT16) << i;
        EXPECT_EQ(c[1].conditionValue.uint16, 53) << i;
        if (rule == PERMIT_LOOPBACK) {
            EXPECT_TRUE(IsEqualGUID(c[2].fieldKey, FWPM_CONDITION_FLAGS)) << i;
            EXPECT_EQ(c[2].matchType, FWP_MATCH_FLAGS_ALL_SET) << i;
            ASSERT_EQ(c[2].conditionValue.type, FWP_UINT32) << i;
            EXPECT_EQ(c[2].conditionValue.uint32, FWP_CONDITION_FLAG_IS_LOOPBACK) << i;
        } else if (rule == PERMIT_TUNNEL) {
            EXPECT_TRUE(IsEqualGUID(c[2].fieldKey, FWPM_CONDITION_IP_LOCAL_INTERFACE)) << i;
            EXPECT_EQ(c[2].matchType, FWP_MATCH_EQUAL) << i;
            ASSERT_EQ(c[2].conditionValue.type, FWP_UINT64) << i;
            EXPECT_EQ(*c[2].conditionValue.uint64, LUID_VALUE) << i;
        }
    }
}

// Asks Windows only how it writes the path of a file, no firewall session is opened
TEST(DnsGuard, NamesTheProgramOfTheResolver) {
    FWP_BYTE_BLOB *app_id = ag::dns_guard_app_id();
    ASSERT_NE(app_id, nullptr) << GetLastError();
    std::wstring name{(const wchar_t *) app_id->data, app_id->size / sizeof(wchar_t)};
    while (!name.empty() && name.back() == L'\0') {
        name.pop_back();
    }
    EXPECT_TRUE(name.starts_with(L"\\device\\"));
    EXPECT_TRUE(name.ends_with(L"\\system32\\svchost.exe"));
    FwpmFreeMemory0((void **) &app_id);
}

TEST(ShareGuard, OnlyOurEventNameIsAccepted) {
    const std::wstring prefix = L"Local\\TrustTunnel-share-";
    const std::wstring digits = L"0123456789abcdef0123456789abcdef";
    EXPECT_TRUE(ag::is_share_guard_event_name(prefix + digits));
    EXPECT_TRUE(ag::is_share_guard_event_name(prefix + std::wstring(32, L'0')));
    EXPECT_TRUE(ag::is_share_guard_event_name(prefix + std::wstring(32, L'f')));

    EXPECT_FALSE(ag::is_share_guard_event_name(L""));
    EXPECT_FALSE(ag::is_share_guard_event_name(digits));
    EXPECT_FALSE(ag::is_share_guard_event_name(L"TrustTunnel-share-" + digits));
    EXPECT_FALSE(ag::is_share_guard_event_name(L"Global\\TrustTunnel-share-" + digits));
    EXPECT_FALSE(ag::is_share_guard_event_name(L"local\\TrustTunnel-share-" + digits));
    EXPECT_FALSE(ag::is_share_guard_event_name(L"Local\\trusttunnel-share-" + digits));
    EXPECT_FALSE(ag::is_share_guard_event_name(prefix + digits.substr(1)));
    EXPECT_FALSE(ag::is_share_guard_event_name(prefix + digits + L"0"));
    for (wchar_t bad : {L'A', L'F', L'g', L' ', L'\\', L'/', L'\0', L'\x0660'}) {
        for (size_t at : {size_t(0), size_t(15), size_t(31)}) {
            std::wstring name = prefix + digits;
            name[prefix.size() + at] = bad;
            EXPECT_FALSE(ag::is_share_guard_event_name(name)) << "code " << uint32_t(bad) << " at " << at;
        }
    }
}

// After a failure the event is still set. A wait on it would end at once and the thread would spin.
TEST(ShareGuard, AFailedOrArmedGuardNeverWaitsWithoutALimit) {
    EXPECT_EQ(ag::share_guard_wait_ms(false, false), 0xFFFFFFFFu);
    EXPECT_EQ(ag::share_guard_wait_ms(true, false), 250u);
    EXPECT_EQ(ag::share_guard_wait_ms(false, true), 1000u);
    EXPECT_EQ(ag::share_guard_wait_ms(true, true), 1000u);
}

static constexpr const wchar_t *SHARE_GUARD_VARIABLE = L"TT_SHARE_GUARD_EVENT";

static bool event_exists(const std::wstring &name) {
    HANDLE event = OpenEventW(SYNCHRONIZE, FALSE, name.c_str());
    if (event == nullptr) {
        EXPECT_EQ(GetLastError(), DWORD(ERROR_FILE_NOT_FOUND));
        return false;
    }
    CloseHandle(event);
    return true;
}

// 32 hex digits that no other run of this test has.
static std::wstring share_guard_test_digits() {
    wchar_t digits[33]{};
    swprintf(digits, std::size(digits), L"%016llx%016llx", (unsigned long long) GetCurrentProcessId(),
            (unsigned long long) GetTickCount64());
    return digits;
}

// The guard's thread, which every user with Kill Switch on gets. The event is never set, neither here nor in the next
// test, so no firewall session is ever opened.
TEST(ShareGuard, AClearedEventIsHeldUntilStop) {
    const std::wstring name = L"Local\\TrustTunnel-share-" + share_guard_test_digits();
    HANDLE event = CreateEventW(nullptr, TRUE, FALSE, name.c_str());
    ASSERT_NE(event, nullptr);
    ASSERT_TRUE(SetEnvironmentVariableW(SHARE_GUARD_VARIABLE, name.c_str()));

    ag::WinShareGuard guard;
    guard.start();
    guard.start(); // a second init() of the same tunnel object: no second thread, no second handle
    EXPECT_TRUE(guard.following());
    CloseHandle(event);
    EXPECT_TRUE(event_exists(name)) << "the guard must hold the event";
    guard.set_tun_index(7);
    guard.stop();
    guard.stop();
    EXPECT_FALSE(guard.following());
    EXPECT_FALSE(event_exists(name)) << "a handle was left behind";

    SetEnvironmentVariableW(SHARE_GUARD_VARIABLE, nullptr);
}

TEST(ShareGuard, AMissingOrForeignNameStartsNothing) {
    for (const wchar_t *value : {(const wchar_t *) nullptr, L""}) {
        SetEnvironmentVariableW(SHARE_GUARD_VARIABLE, value);
        ag::WinShareGuard guard;
        guard.start();
        EXPECT_FALSE(guard.following());
        guard.stop();
    }
    {
        SetEnvironmentVariableW(SHARE_GUARD_VARIABLE, std::wstring(200, L'a').c_str());
        ag::WinShareGuard guard;
        guard.start();
        EXPECT_FALSE(guard.following());
        guard.stop();
    }
    {
        // The event is there, but its name is not one of ours.
        const std::wstring name = L"Local\\TrustTunnel-share-" + share_guard_test_digits().substr(1);
        HANDLE event = CreateEventW(nullptr, TRUE, FALSE, name.c_str());
        ASSERT_NE(event, nullptr);
        SetEnvironmentVariableW(SHARE_GUARD_VARIABLE, name.c_str());
        ag::WinShareGuard guard;
        guard.start();
        EXPECT_FALSE(guard.following());
        CloseHandle(event);
        EXPECT_FALSE(event_exists(name)) << "a foreign event was opened";
        guard.stop();
    }
    SetEnvironmentVariableW(SHARE_GUARD_VARIABLE, nullptr);
}

#endif // _WIN32

static std::vector<uint8_t> prepare_client_hello(const char *sni, ag::tls::TlsClientProfile profile, bool with_alpn);
static std::list<std::vector<uint8_t>> prepare_quic_initials_ngtcp2(const char *sni);

struct TestDatum {
    std::string sni;
    std::vector<std::string> allowed_fingerprints;
};

// Fingerprint: Chrome stable (captured November 2026), no session resumption, source: Wireshark.
static const TestDatum TEST_DATA_TCP[] = {
        {"example.org", {"t13d1517h2_8daaf6152771_cb7bf5808d99"}},
};

// Fingerprint: Chrome 135.0.7049.85 (Official Build) (arm64), source: Wireshark,
// plus the `trust_anchors` extension that the native_libs_common 8.2.0 Chrome profile also sends over QUIC.
static const TestDatum TEST_DATA_QUIC[] = {
        {"example.org", {"q13d0312h3_55b375c5d22e_178839b6cec1"}},
};

TEST(NetUtils, JA4Tcp) {
    ag::vpn_post_quantum_group_set_enabled(true);
    for (const auto &[sni, fingerprints] : TEST_DATA_TCP) {
        auto client_hello = prepare_client_hello(sni.c_str(), ag::tls::TlsClientProfile::CHROME, /*with_alpn*/ true);
        auto fingerprint = ag::ja4::compute({client_hello.data(), client_hello.size()}, /*quic*/ false);
        ASSERT_NE(fingerprints.end(), std::find(fingerprints.begin(), fingerprints.end(), fingerprint)) << fingerprint;
    }
}

// Drives make_ssl() for each configurable TLS fingerprint profile and pins the resulting JA4.
// Verifies both the NLC make_ssl migration and that the linked BoringSSL carries the
// browser-imitation patches. References captured from wreq / openssl s_client (see
// native-libs-common tls/test/make_ssl_test.cpp).
TEST(NetUtils, JA4TlsProfiles) {
    ag::vpn_post_quantum_group_set_enabled(true);
    struct Case {
        ag::tls::TlsClientProfile profile;
        const char *name;
        const char *expected;
        bool with_alpn;
    };
    const Case cases[] = {
            {ag::tls::TlsClientProfile::CHROME, "Chrome", "t13d1517h2_8daaf6152771_cb7bf5808d99", true},
            {ag::tls::TlsClientProfile::CHROME_CANARY, "Canary", "t13d1517h2_8daaf6152771_cb7bf5808d99", true},
            {ag::tls::TlsClientProfile::SAFARI, "Safari", "t13d2013h2_a09f3c656075_7f0f34a4126d", true},
            // Reference captured from Firefox 159.0.1 (November 2026).
            {ag::tls::TlsClientProfile::FIREFOX, "Firefox", "t13d1517h2_8daaf6152771_3cbfd9057e0d", true},
            {ag::tls::TlsClientProfile::OKHTTP, "OkHttp", "t13d1613h2_46e7e9700bed_eca864cca44a", true},
            // The default openssl s_client sends no ALPN, so its JA4 is measured without one.
            {ag::tls::TlsClientProfile::OPENSSL_DEFAULT, "OpenSSL", "t13d301100_1d37bd780c83_8e6e362c5eac", false},
    };
    for (const auto &c : cases) {
        auto client_hello = prepare_client_hello("example.org", c.profile, c.with_alpn);
        auto fingerprint = ag::ja4::compute({client_hello.data(), client_hello.size()}, /*quic*/ false);
        fprintf(stderr, "[JA4 %-8s] %s\n", c.name, fingerprint.c_str());
        EXPECT_EQ(c.expected, fingerprint) << c.name;
    }
}

TEST(NetUtils, ToTlsClientProfile) {
    EXPECT_EQ(ag::tls::TlsClientProfile::CHROME, ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_CHROME));
    EXPECT_EQ(ag::tls::TlsClientProfile::CHROME_CANARY, ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_CHROME_CANARY));
    EXPECT_EQ(ag::tls::TlsClientProfile::SAFARI, ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_SAFARI));
    EXPECT_EQ(ag::tls::TlsClientProfile::FIREFOX, ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_FIREFOX));
    EXPECT_EQ(ag::tls::TlsClientProfile::OKHTTP, ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_OKHTTP));
    EXPECT_EQ(
            ag::tls::TlsClientProfile::OPENSSL_DEFAULT, ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_OPENSSL_DEFAULT));
    EXPECT_EQ(ag::tls::TlsClientProfile::BORINGSSL_DEFAULT,
            ag::to_tls_client_profile(ag::VPN_TLS_PROFILE_BORINGSSL_DEFAULT));
}

TEST(NetUtils, RelayCloneKeepsTheTlsProfile) {
    ag::VpnRelay relay{};
    relay.tls_profile = ag::VPN_TLS_PROFILE_SAFARI;

    ag::AutoVpnRelay clone = ag::vpn_relay_clone(&relay);
    EXPECT_EQ(clone->tls_profile, ag::VPN_TLS_PROFILE_SAFARI);

    // A zero-initialized relay has the default profile.
    ag::VpnRelay empty{};
    ag::AutoVpnRelay zero = ag::vpn_relay_clone(&empty);
    EXPECT_EQ(zero->tls_profile, ag::VPN_TLS_PROFILE_CHROME);
}

TEST(NetUtils, SslGetTlsClientProfileName) {
    static constexpr uint8_t ALPN[] = {2, 'h', '2'};
    for (auto type : {ag::MSPT_TLS, ag::MSPT_NGTCP2}) {
        for (auto profile : {ag::tls::TlsClientProfile::CHROME, ag::tls::TlsClientProfile::FIREFOX,
                     ag::tls::TlsClientProfile::BORINGSSL_DEFAULT}) {
            auto r = ag::make_ssl(
                    nullptr, nullptr, {ALPN, std::size(ALPN)}, "example.org", type, {}, {}, {}, {}, profile);
            ASSERT_TRUE(std::holds_alternative<ag::SslPtr>(r)) << std::get<std::string>(r);
            EXPECT_EQ(
                    magic_enum::enum_name(profile), ag::ssl_get_tls_client_profile_name(std::get<ag::SslPtr>(r).get()));
        }
    }

    // An SSL object that make_ssl() did not create has no profile
    ag::DeclPtr<SSL_CTX, SSL_CTX_free> ctx{SSL_CTX_new(TLS_client_method())};
    ASSERT_NE(nullptr, ctx);
    ag::SslPtr ssl{SSL_new(ctx.get())};
    ASSERT_NE(nullptr, ssl);
    EXPECT_EQ("unknown", ag::ssl_get_tls_client_profile_name(ssl.get()));
    EXPECT_EQ("unknown", ag::ssl_get_tls_client_profile_name(nullptr));
}

// Capture TLS handshake bytes from BoringSSL QUIC callbacks
struct QuicCapture {
    std::vector<uint8_t> initial_data;
};

static int capture_set_read_secret(SSL *, ssl_encryption_level_t, const SSL_CIPHER *, const uint8_t *, size_t) {
    return 1;
}
static int capture_set_write_secret(SSL *, ssl_encryption_level_t, const SSL_CIPHER *, const uint8_t *, size_t) {
    return 1;
}
static int capture_add_handshake_data(SSL *ssl, ssl_encryption_level_t level, const uint8_t *data, size_t len) {
    if (level == ssl_encryption_initial) {
        auto *cap = static_cast<QuicCapture *>(SSL_get_app_data(ssl));
        if (cap) {
            cap->initial_data.insert(cap->initial_data.end(), data, data + len);
        }
    }
    return 1;
}
static int capture_flush_flight(SSL *) {
    return 1;
}
static int capture_send_alert(SSL *, ssl_encryption_level_t, uint8_t) {
    return 1;
}
static const SSL_QUIC_METHOD g_capture_quic_method = {
        .set_read_secret = capture_set_read_secret,
        .set_write_secret = capture_set_write_secret,
        .add_handshake_data = capture_add_handshake_data,
        .flush_flight = capture_flush_flight,
        .send_alert = capture_send_alert,
};

// Measures raw TLS ClientHello bytes produced by make_ssl(MSPT_NGTCP2) + PQ groups
// to diagnose why the ngtcp2 path generates a different ClientHello than Quiche.
TEST(NetUtils, JA4Ngtcp2Quic) {
    ag::vpn_post_quantum_group_set_enabled(true);
    for (const auto &[sni, fingerprints] : TEST_DATA_QUIC) {
        auto initials = prepare_quic_initials_ngtcp2(sni.c_str());
        std::vector<uint8_t> handshake;
        for (const std::vector<uint8_t> &initial : initials) {
            auto header = ag::quic_utils::parse_quic_header({initial.data(), initial.size()});
            ASSERT_TRUE(header);
            // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
            auto decrypted = ag::quic_utils::decrypt_initial({initial.data(), initial.size()}, *header);
            ASSERT_TRUE(decrypted);
            // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
            auto reassembled = ag::quic_utils::reassemble_initial_crypto_frames({decrypted->data(), decrypted->size()});
            ASSERT_TRUE(reassembled);
            // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
            handshake.insert(handshake.end(), reassembled->begin(), reassembled->end());
        }
        auto fingerprint = ag::ja4::compute({handshake.data(), handshake.size()}, /*quic*/ true);
        ASSERT_NE(fingerprints.end(), std::find(fingerprints.begin(), fingerprints.end(), fingerprint)) << fingerprint;
    }
}

TEST(NetUtils, JA4Ngtcp2ClientHelloSize) {
    ag::vpn_post_quantum_group_set_enabled(true);
    static constexpr uint8_t H3_ALPN[] = {2, 'h', '3'};
    auto r = ag::make_ssl(nullptr, nullptr, {H3_ALPN, std::size(H3_ALPN)}, "example.org", ag::MSPT_NGTCP2, {}, {}, {},
            {}, ag::tls::TlsClientProfile::CHROME);
    ASSERT_TRUE(std::holds_alternative<ag::SslPtr>(r)) << "make_ssl(MSPT_NGTCP2) failed";
    auto &ssl = std::get<ag::SslPtr>(r);

    QuicCapture capture;
    SSL_set_app_data(ssl.get(), &capture);
    ASSERT_EQ(1, SSL_set_quic_method(ssl.get(), &g_capture_quic_method));
    // Minimal transport params so BoringSSL includes quic_transport_params extension
    static constexpr uint8_t kDummyParams[] = {0x00};
    ASSERT_EQ(1, SSL_set_quic_transport_params(ssl.get(), kDummyParams, sizeof(kDummyParams)));

    // Trigger ClientHello generation; returns SSL_ERROR_WANT_READ waiting for server
    SSL_do_handshake(ssl.get());

    ASSERT_FALSE(capture.initial_data.empty()) << "No TLS data was captured";

    auto fingerprint = ag::ja4::compute({capture.initial_data.data(), capture.initial_data.size()}, /*quic*/ true);
    // Expected to match the Chrome QUIC fingerprint, same as the JA4Ngtcp2Quic test
    EXPECT_EQ("q13d0312h3_55b375c5d22e_178839b6cec1", fingerprint) << "Ngtcp2 fingerprint mismatch";
}

std::vector<uint8_t> prepare_client_hello(const char *sni, ag::tls::TlsClientProfile profile, bool with_alpn) {
    static constexpr uint8_t HTTP2_ALPN[] = {2, 'h', '2'};
    ag::U8View alpn = with_alpn ? ag::U8View{HTTP2_ALPN, std::size(HTTP2_ALPN)} : ag::U8View{};
    auto r = ag::make_ssl(nullptr, nullptr, alpn, sni, ag::MSPT_TLS, {}, {}, {}, {}, profile);
    assert(std::holds_alternative<ag::SslPtr>(r));
    ag::SslPtr ssl = std::move(std::get<ag::SslPtr>(r));
    SSL_set0_wbio(ssl.get(), BIO_new(BIO_s_mem()));
    SSL_connect(ssl.get());
    std::vector<uint8_t> initial;
    initial.resize(UINT16_MAX);
    auto ret = BIO_read(SSL_get_wbio(ssl.get()), initial.data(), (int) initial.size());
    assert(ret > 0);
    initial.resize(ret);
    return initial;
}

// ngtcp2_crypto_conn_ref glue: allows BoringSSL QUIC callbacks to reach ngtcp2_conn
struct Ngtcp2TestCtx {
    ngtcp2_crypto_conn_ref conn_ref;
    ngtcp2_conn *conn = nullptr;
};

std::list<std::vector<uint8_t>> prepare_quic_initials_ngtcp2(const char *sni) {
    static constexpr uint8_t H3_ALPN[] = {2, 'h', '3'};
    auto r = ag::make_ssl(nullptr, nullptr, {H3_ALPN, std::size(H3_ALPN)}, sni, ag::MSPT_NGTCP2, {}, {}, {}, {},
            ag::tls::TlsClientProfile::CHROME);
    assert(std::holds_alternative<ag::SslPtr>(r));
    ag::SslPtr ssl = std::move(std::get<ag::SslPtr>(r));

    Ngtcp2TestCtx ctx;
    ctx.conn_ref.get_conn = [](ngtcp2_crypto_conn_ref *ref) {
        return static_cast<Ngtcp2TestCtx *>(ref->user_data)->conn;
    };
    ctx.conn_ref.user_data = &ctx;
    // ngtcp2 crypto callbacks require SSL_get_app_data to return ngtcp2_crypto_conn_ref*
    SSL_set_app_data(ssl.get(), &ctx.conn_ref);

    ngtcp2_callbacks callbacks{};
    callbacks.client_initial = ngtcp2_crypto_client_initial_cb;
    callbacks.recv_client_initial = ngtcp2_crypto_recv_client_initial_cb;
    callbacks.recv_crypto_data = ngtcp2_crypto_recv_crypto_data_cb;
    callbacks.encrypt = ngtcp2_crypto_encrypt_cb;
    callbacks.decrypt = ngtcp2_crypto_decrypt_cb;
    callbacks.hp_mask = ngtcp2_crypto_hp_mask_cb;
    callbacks.recv_retry = ngtcp2_crypto_recv_retry_cb;
    callbacks.update_key = ngtcp2_crypto_update_key_cb;
    callbacks.delete_crypto_aead_ctx = ngtcp2_crypto_delete_crypto_aead_ctx_cb;
    callbacks.delete_crypto_cipher_ctx = ngtcp2_crypto_delete_crypto_cipher_ctx_cb;
    callbacks.get_path_challenge_data2 = ngtcp2_crypto_get_path_challenge_data2_cb;
    callbacks.version_negotiation = ngtcp2_crypto_version_negotiation_cb;
    callbacks.rand = [](uint8_t *dest, size_t destlen, const ngtcp2_rand_ctx *) {
        RAND_bytes(dest, (int) destlen);
    };
    callbacks.get_new_connection_id = [](ngtcp2_conn *, ngtcp2_cid *cid, uint8_t *token, size_t cidlen, void *) -> int {
        cid->datalen = cidlen;
        RAND_bytes(cid->data, (int) cidlen);
        RAND_bytes(token, NGTCP2_STATELESS_RESET_TOKENLEN);
        return 0;
    };

    ngtcp2_settings settings;
    ngtcp2_settings_default(&settings);
    settings.initial_pkt_num = 1;
    settings.initial_ts = 1;

    ngtcp2_transport_params params;
    ngtcp2_transport_params_default(&params);
    params.initial_max_stream_data_bidi_local = 256 * 1024;
    params.initial_max_stream_data_bidi_remote = 256 * 1024;
    params.initial_max_stream_data_uni = 256 * 1024;
    params.initial_max_data = 1024 * 1024;
    params.initial_max_streams_bidi = 100;
    params.initial_max_streams_uni = 3;

    ag::SocketAddress local{"0.0.0.0", 0};
    ag::SocketAddress remote{"0.0.0.0", 443};
    ngtcp2_path path{
            .local = {.addr = (sockaddr *) local.c_sockaddr(), .addrlen = local.c_socklen()},
            .remote = {.addr = (sockaddr *) remote.c_sockaddr(), .addrlen = remote.c_socklen()},
    };

    uint8_t dcid_buf[NGTCP2_MAX_CIDLEN];
    uint8_t scid_buf[NGTCP2_MAX_CIDLEN];
    RAND_bytes(dcid_buf, sizeof(dcid_buf));
    RAND_bytes(scid_buf, sizeof(scid_buf));
    ngtcp2_cid dcid;
    ngtcp2_cid scid;
    ngtcp2_cid_init(&dcid, dcid_buf, sizeof(dcid_buf));
    ngtcp2_cid_init(&scid, scid_buf, sizeof(scid_buf));

    ngtcp2_conn *conn_ptr = nullptr;
    [[maybe_unused]] int rv = ngtcp2_conn_client_new(
            &conn_ptr, &dcid, &scid, &path, NGTCP2_PROTO_VER_V1, &callbacks, &settings, &params, nullptr, &ctx);
    assert(rv == 0 && conn_ptr != nullptr);
    ag::DeclPtr<ngtcp2_conn, &ngtcp2_conn_del> conn{conn_ptr};
    ctx.conn = conn_ptr;

    ngtcp2_conn_set_tls_native_handle(conn.get(), ssl.get());

    std::list<std::vector<uint8_t>> initials;
    ngtcp2_pkt_info pi{};
    for (;;) {
        std::vector<uint8_t> &pkt = initials.emplace_back();
        pkt.resize(UINT16_MAX);
        ngtcp2_ssize ret = ngtcp2_conn_write_pkt(conn.get(), nullptr, &pi, pkt.data(), pkt.size(), settings.initial_ts);
        assert(ret >= 0);
        if (ret == 0) {
            initials.pop_back();
            break;
        }
        pkt.resize((size_t) ret);
        // Skip non-Initial long-header packets (type bits [5:4] != 0)
        if ((pkt[0] & 0x30) != 0x00) {
            initials.pop_back();
        }
    }
    return initials;
}
