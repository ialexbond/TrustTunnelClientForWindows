#include <algorithm>
#include <array>
#include <cstring>
#include <map>
#include <mutex>
#include <optional>
#include <regex>
#include <sstream>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <openssl/rand.h>

#include "common/net_utils.h"
#include "common/socket_address.h"
#include "direct_upstream.h"
#include "fake_upstream.h"
#include "mock_dns_server.h"
#include "net/dns_utils.h"
#include "vpn/internal/tunnel.h"
#include "vpn/internal/vpn_client.h"

using namespace ag;

static constexpr uint8_t CLIENT_HELLO[] = {
        // sni=localhost
        0x16, 0x03, 0x01, 0x01, 0x3E, 0x01, 0x00, 0x01, 0x3A, 0x03, 0x03, 0x0C, 0xC1, 0x18, 0xB3, 0x53, 0xC8, 0x9A,
        0xCB, 0xDB, 0xB7, 0x40, 0x60, 0xB0, 0x7C, 0x2E, 0xC0, 0x5E, 0xBB, 0xD4, 0x58, 0x4D, 0xBC, 0x77, 0xE4, 0x4E,
        0x35, 0xD3, 0x25, 0x73, 0x34, 0xF8, 0xF7, 0x00, 0x00, 0xAA, 0xC0, 0x30, 0xC0, 0x2C, 0xC0, 0x28, 0xC0, 0x24,
        0xC0, 0x14, 0xC0, 0x0A, 0x00, 0xA5, 0x00, 0xA3, 0x00, 0xA1, 0x00, 0x9F, 0x00, 0x6B, 0x00, 0x6A, 0x00, 0x69,
        0x00, 0x68, 0x00, 0x39, 0x00, 0x38, 0x00, 0x37, 0x00, 0x36, 0x00, 0x88, 0x00, 0x87, 0x00, 0x86, 0x00, 0x85,
        0xC0, 0x32, 0xC0, 0x2E, 0xC0, 0x2A, 0xC0, 0x26, 0xC0, 0x0F, 0xC0, 0x05, 0x00, 0x9D, 0x00, 0x3D, 0x00, 0x35,
        0x00, 0x84, 0xC0, 0x2F, 0xC0, 0x2B, 0xC0, 0x27, 0xC0, 0x23, 0xC0, 0x13, 0xC0, 0x09, 0x00, 0xA4, 0x00, 0xA2,
        0x00, 0xA0, 0x00, 0x9E, 0x00, 0x67, 0x00, 0x40, 0x00, 0x3F, 0x00, 0x3E, 0x00, 0x33, 0x00, 0x32, 0x00, 0x31,
        0x00, 0x30, 0x00, 0x9A, 0x00, 0x99, 0x00, 0x98, 0x00, 0x97, 0x00, 0x45, 0x00, 0x44, 0x00, 0x43, 0x00, 0x42,
        0xC0, 0x31, 0xC0, 0x2D, 0xC0, 0x29, 0xC0, 0x25, 0xC0, 0x0E, 0xC0, 0x04, 0x00, 0x9C, 0x00, 0x3C, 0x00, 0x2F,
        0x00, 0x96, 0x00, 0x41, 0xC0, 0x11, 0xC0, 0x07, 0xC0, 0x0C, 0xC0, 0x02, 0x00, 0x05, 0x00, 0x04, 0xC0, 0x12,
        0xC0, 0x08, 0x00, 0x16, 0x00, 0x13, 0x00, 0x10, 0x00, 0x0D, 0xC0, 0x0D, 0xC0, 0x03, 0x00, 0x0A, 0x00, 0xFF,
        0x01, 0x00, 0x00, 0x67, 0x00, 0x00, 0x00, 0x0E, 0x00, 0x0C, 0x00, 0x00, 0x09, 0x6C, 0x6F, 0x63, 0x61, 0x6C,
        0x68, 0x6F, 0x73, 0x74, 0x00, 0x0B, 0x00, 0x04, 0x03, 0x00, 0x01, 0x02, 0x00, 0x0A, 0x00, 0x1C, 0x00, 0x1A,
        0x00, 0x17, 0x00, 0x19, 0x00, 0x1C, 0x00, 0x1B, 0x00, 0x18, 0x00, 0x1A, 0x00, 0x16, 0x00, 0x0E, 0x00, 0x0D,
        0x00, 0x0B, 0x00, 0x0C, 0x00, 0x09, 0x00, 0x0A, 0x00, 0x23, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x20, 0x00, 0x1E,
        0x06, 0x01, 0x06, 0x02, 0x06, 0x03, 0x05, 0x01, 0x05, 0x02, 0x05, 0x03, 0x04, 0x01, 0x04, 0x02, 0x04, 0x03,
        0x03, 0x01, 0x03, 0x02, 0x03, 0x03, 0x02, 0x01, 0x02, 0x02, 0x02, 0x03, 0x00, 0x0F, 0x00, 0x01, 0x01};

class TestUpstream : public ServerUpstream {
public:
    static inline int g_next_upstream_id = 0;

    std::vector<uint64_t> connections;
    size_t last_send = 0;
    size_t total_sent = 0;
    TunnelAddress last_destination;
    bool refuses_connections = false;

    TestUpstream()
            : ServerUpstream(g_next_upstream_id++) {
    }
    ~TestUpstream() override = default;

    TestUpstream(const TestUpstream &) = delete;
    TestUpstream &operator=(const TestUpstream &) = delete;

    TestUpstream(TestUpstream &&) noexcept = delete;
    TestUpstream &operator=(TestUpstream &&) noexcept = delete;

    void deinit() override {
    }
    bool open_session(std::optional<Millis>) override {
        return true;
    }
    void close_session() override {
    }

    uint64_t open_connection(const TunnelAddressPair *addr, int, std::string_view) override {
        if (refuses_connections) {
            return NON_ID;
        }
        connections.push_back(this->vpn->upstream_conn_id_generator.get());
        last_destination = addr->dst;
        return connections.back();
    }

    void close_connection(uint64_t id, bool, bool) override {
        // As with the real ones, a connection it does not know, such as one that has failed, gives no event
        if (std::erase(connections, id) != 0) {
            handler.func(handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &id);
        }
    }

    ssize_t send(uint64_t, const uint8_t *, size_t length) override {
        last_send = length;
        total_sent += length;
        return static_cast<ssize_t>(length);
    }
    void consume(uint64_t id, size_t length) override {
    }
    size_t available_to_send(uint64_t) override {
        return 1;
    }
    void update_flow_control(uint64_t id, TcpFlowCtrlInfo info) override {
    }
    void do_health_check() override {
    }
    void cancel_health_check() override {
    }
    [[nodiscard]] VpnConnectionStats get_connection_stats() const override {
        return {};
    }
    void on_icmp_request(IcmpEchoRequestEvent &event) override {
    }
};

class TestListener : public ClientListener {
public:
    enum ConnectionState {
        CS_REQUESTED,
        CS_COMPLETED,
    };

    struct Connection {
        ConnectionState state = CS_REQUESTED;
        bool read_enabled = false;
        std::optional<ClientConnectResult> result;
    };

    std::unordered_map<size_t, Connection> connections;
    bool loops_ipv6 = false;

    TestListener() = default;
    ~TestListener() override = default;

    TestListener(const TestListener &) = delete;
    TestListener &operator=(const TestListener &) = delete;

    TestListener(TestListener &&) noexcept = delete;
    TestListener &operator=(TestListener &&) noexcept = delete;

    InitResult init(VpnClient *vpn, ClientHandler handler) override {
        return ClientListener::init(vpn, handler);
    }

    void deinit() override {
    }

    void complete_connect_request(uint64_t id, ClientConnectResult result) override {
        connections[id].state = CS_COMPLETED;
        connections[id].result = result;
    }

    void close_connection(uint64_t id, bool, bool) override {
        connections.erase(id);
        handler.func(handler.arg, CLIENT_EVENT_CONNECTION_CLOSED, &id);
    }

    ssize_t send(uint64_t, const uint8_t *, size_t length) override {
        return static_cast<ssize_t>(length);
    }

    void consume(uint64_t id, size_t n) override {
    }
    TcpFlowCtrlInfo flow_control_info(uint64_t) override {
        return {DEFAULT_SEND_BUFFER_SIZE, DEFAULT_SEND_WINDOW_SIZE};
    }
    void turn_read(uint64_t id, bool on) override {
        if (connections.contains(id)) {
            connections[id].read_enabled = on;
        }
    }
    int process_client_packets(VpnPackets) override {
        return 0;
    }
    bool loops_direct_ipv6() const override {
        return loops_ipv6;
    }
};

static vpn_client::Event g_last_raised_vpn_event;
// Counts the owner-lookup events: a side event (a closed connection) can follow the one a test cares about.
static int g_connect_request_events = 0;

static int cert_verify_handler(
        const char * /*host_name*/, const sockaddr * /*host_ip*/, CertVerifyCtx & /*ctx*/, void * /*arg*/) {
    return 1;
}

static void vpn_handler(void *, vpn_client::Event what, void *) {
    g_last_raised_vpn_event = what;
    if (what == vpn_client::EVENT_CONNECT_REQUEST) {
        ++g_connect_request_events;
    }
}

class TunnelTest : public testing::Test {
public:
    TunnelTest()
            : vpn(vpn_client::Parameters{this->ev_loop.get()}) {
    }

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    VpnClient vpn;
    Tunnel tun = {};
    SocketAddress src{};
    TunnelAddress dst;
    std::shared_ptr<TestUpstream> redirect_upstream;
    std::shared_ptr<TestUpstream> bypass_upstream;
    std::shared_ptr<TestListener> client_listener;
    int connection_protocol = IPPROTO_TCP;

    static void redirect_upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (TunnelTest *) arg;
        test->tun.upstream_handler(test->redirect_upstream, what, data);
    }

    static void bypass_upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (TunnelTest *) arg;
        test->tun.upstream_handler(test->bypass_upstream, what, data);
    }

    static void listener_handler(void *arg, ClientEvent what, void *data) {
        auto *test = (TunnelTest *) arg;
        test->tun.listener_handler(test->client_listener, what, data);
    }

    void SetUp() override {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);

        src = SocketAddress("1.1.1.1:1000");
        dst = SocketAddress("1.1.1.2:443");

        vpn.parameters.cert_verify_handler = {&cert_verify_handler, this};
        vpn.parameters.handler = {&vpn_handler, this};
        vpn.parameters.network_manager = network_manager.get();

        redirect_upstream = std::make_unique<TestUpstream>();
        ASSERT_TRUE(redirect_upstream->init(&vpn, {&redirect_upstream_handler, this}));
        vpn.endpoint_upstream = redirect_upstream;
        bypass_upstream = std::make_unique<TestUpstream>();
        ASSERT_TRUE(bypass_upstream->init(&vpn, {&bypass_upstream_handler, this}));
        vpn.bypass_upstream = bypass_upstream;

        client_listener = std::make_unique<TestListener>();
        ASSERT_EQ(ClientListener::InitResult::SUCCESS, client_listener->init(&vpn, {&listener_handler, this}));
        vpn.client_listener = client_listener;

        vpn.exclusions_scannable_ports = ag::parse_scannable_ports("443,80,8080,8008,853").value();

        ASSERT_TRUE(tun.init(&vpn));

        tun.upstream_handler(vpn.endpoint_upstream, SERVER_EVENT_SESSION_OPENED, nullptr);
    }

    void TearDown() override {
        tun.deinit();
    }

    void raise_client_connection(uint64_t id) {
        ClientConnectRequest event = {id, connection_protocol, &src, &dst};
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);
        ASSERT_EQ(g_last_raised_vpn_event, vpn_client::EVENT_CONNECT_REQUEST);
    }

    // The same request from another source port: a new flow of the same program (5-tuple differs).
    void raise_client_connection(uint64_t id, uint16_t src_port) {
        src.set_port(src_port);
        raise_client_connection(id);
    }

    // Puts a filter with a short tag-cache lifetime in place of the client's own, so a test can let the 60 s tag
    // cache lapse without sleeping a minute. Only valid before any rules or flows exist.
    void use_short_tag_ttl(std::chrono::seconds tag_ttl) {
        vpn.domain_filter.~DomainFilter();
        new (&vpn.domain_filter) DomainFilter(DomainFilter::DEFAULT_HOST_NAME_TTL,
                DomainFilter::MIN_DIRECT_SUSPECT_TTL, tag_ttl);
    }

    void run_event_loop_once() { // NOLINT(readability-make-member-function-const)
        vpn_event_loop_exit(this->ev_loop.get(), Millis{0});
        vpn_event_loop_run(this->ev_loop.get());
    }
};

// Captures the numbers-only counter lines the tunnel logs ("[DNSSTAT]" and "[DIRSTAT]") and puts the
// default stderr sink back on destruction, so a test never leaves its callback installed.
class StatCapture {
public:
    StatCapture() {
        ag::Logger::set_callback([this](ag::LogLevel, std::string_view message) {
            if (message.find("[DIRSTAT]") == std::string_view::npos
                    && message.find("[DNSSTAT]") == std::string_view::npos) {
                return;
            }
            while (!message.empty() && (message.back() == '\n' || message.back() == '\r')) {
                message.remove_suffix(1);
            }
            std::scoped_lock l(m_mutex);
            m_lines.emplace_back(message);
        });
    }

    ~StatCapture() {
        ag::Logger::set_callback(ag::Logger::LOG_TO_STDERR);
    }

    StatCapture(const StatCapture &) = delete;
    StatCapture &operator=(const StatCapture &) = delete;
    StatCapture(StatCapture &&) = delete;
    StatCapture &operator=(StatCapture &&) = delete;

    // Returns the lines captured since the last call and clears the buffer.
    std::vector<std::string> take() {
        std::scoped_lock l(m_mutex);
        return std::exchange(m_lines, {});
    }

private:
    std::mutex m_mutex;
    std::vector<std::string> m_lines;
};

static std::vector<std::string> lines_with_tag(const std::vector<std::string> &lines, std::string_view tag) {
    std::vector<std::string> result;
    for (const std::string &line : lines) {
        if (line.find(tag) != std::string::npos) {
            result.push_back(line);
        }
    }
    return result;
}

// Parses the " key=value" pairs that follow the tag of one counter line.
static std::map<std::string, uint64_t> parse_counters(const std::string &line, std::string_view tag) {
    std::map<std::string, uint64_t> result;
    size_t at = line.find(tag);
    if (at == std::string::npos) {
        return result;
    }
    std::istringstream pairs(line.substr(at + tag.size()));
    std::string pair;
    while (pairs >> pair) {
        size_t eq = pair.find('=');
        if (eq == std::string::npos) {
            continue;
        }
        result[pair.substr(0, eq)] = std::stoull(pair.substr(eq + 1));
    }
    return result;
}

// The session total as the app would read it: print the final [DIRSTAT] line and parse it.
static std::map<std::string, uint64_t> read_direct_stats(Tunnel &tun, StatCapture &capture) {
    capture.take();
    tun.print_stats(true);
    std::vector<std::string> lines = lines_with_tag(capture.take(), "[DIRSTAT]");
    EXPECT_EQ(lines.size(), 1u);
    return lines.empty() ? std::map<std::string, uint64_t>{} : parse_counters(lines.back(), "[DIRSTAT]");
}

class StatLineTest : public TunnelTest {
public:
    StatCapture capture;
    bool deinited = false;

    void TearDown() override {
        if (!deinited) {
            TunnelTest::TearDown();
        }
    }

    // Runs the one deinit of this test and returns the counter lines it logged.
    std::vector<std::string> deinit_and_take_lines() {
        capture.take();
        tun.deinit();
        deinited = true;
        return capture.take();
    }

    // One flow forced to the direct path whose bypass upstream reports the connection as open.
    void open_direct_connection() {
        uint64_t id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
        auto action = tun.finalize_connect_action({id, VPN_CA_FORCE_BYPASS, "app.exe", 1});
        ASSERT_EQ(action, VPN_CA_FORCE_BYPASS);
        tun.complete_connect_request(id, action);
        run_event_loop_once();
        ASSERT_EQ(bypass_upstream->connections.size(), 1u);
        uint64_t server_id = bypass_upstream->connections.back();
        tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);
    }
};

TEST_F(StatLineTest, DeinitPrintsBothLinesOnceWithEndMarker) {
    std::vector<std::string> lines = deinit_and_take_lines();

    std::vector<std::string> dirstat = lines_with_tag(lines, "[DIRSTAT]");
    std::vector<std::string> dnsstat = lines_with_tag(lines, "[DNSSTAT]");
    ASSERT_EQ(dirstat.size(), 1u);
    ASSERT_EQ(dnsstat.size(), 1u);

    // Only integer pairs follow the tag: no name, address, port or app name (D-29).
    static const std::regex FORMAT(R"(\[(DNSSTAT|DIRSTAT)\]( [a-z0-9_]+=[0-9]+)+$)");
    const std::vector<std::pair<std::string, std::string_view>> tagged = {
            {dirstat.front(), "[DIRSTAT]"}, {dnsstat.front(), "[DNSSTAT]"}};
    for (const auto &[line, tag] : tagged) {
        EXPECT_TRUE(std::regex_search(line, FORMAT)) << line;
        EXPECT_TRUE(line.ends_with(" end=1")) << line;
        for (const auto &[key, value] : parse_counters(line, tag)) {
            // The system DNS server facts are set when the system DNS proxy starts, not by traffic: even an idle
            // session reports how many servers it found and whether the unfiltered fallback replaced an empty list.
            // `v6_dir` is the same kind of session fact: it reads 1 while the direct path carries IPv6, with no traffic.
            if (key == "sys4n" || key == "sys6n" || key == "sysfb" || key == "v6_dir") {
                continue;
            }
            EXPECT_EQ(value, key == "end" ? 1u : 0u) << key << " in " << line;
        }
    }
}

TEST_F(StatLineTest, DirectConnectOpenedCountsDcOk) {
    ASSERT_NO_FATAL_FAILURE(open_direct_connection());

    std::vector<std::string> dirstat = lines_with_tag(deinit_and_take_lines(), "[DIRSTAT]");
    ASSERT_EQ(dirstat.size(), 1u);
    EXPECT_EQ(parse_counters(dirstat.front(), "[DIRSTAT]")["dc_ok"], 1u) << dirstat.front();
}

// The key list and its order are the contract with every later counter and with the capture reader.
TEST_F(StatLineTest, FormatterKeyOrderIsFixed) {
    EXPECT_EQ(format_dnsstat_line(DnsStats{}, 0, true),
            "[DNSSTAT] vpn_q=0 vpn_a=0 vpn_bad=0 vpn_unsent=0 vpn_lost=0"
            " sys4_q=0 sys4_a=0 sys4_bad=0 sys4_unsent=0 sys4_lost=0"
            " sys6_q=0 sys6_a=0 sys6_bad=0 sys6_unsent=0 sys6_lost=0"
            " pub_q=0 pub_a=0 pub_bad=0 pub_unsent=0 pub_lost=0"
            " pub_cf_q=0 pub_cf_a=0 pub_cf_bad=0 pub_cf_unsent=0 pub_cf_lost=0"
            " res_q=0 res_a=0 res_bad=0 res_unsent=0 res_lost=0"
            " dir_q=0 dir_sys4=0 dir_sys6=0 dir_pub=0 dir_vpn=0 dir_bad=0"
            " alt_q=0 sys4n=0 sys6n=0 sysfb=0 sysrst=0 ks=0 end=1");
    EXPECT_EQ(format_dirstat_line(DirectRouteStats{}, true),
            "[DIRSTAT] dc_ok=0 dc_bad=0 mg_ok=0 mg_bad=0 mg_bad_slow=0 dc_noreply=0"
            " t100=0 t300=0 t1000=0 t3000=0 tmax=0 v6_rej=0 tag_direct=0 noname=0"
            " quic_known=0 quic_rej_unknown=0 quic_rej_old=0 quic_rej_direct=0 loop_rej=0 v6_off=0 v6_dir=0"
            " mg_rej_v6=0 probe_q=0 probe_loop=0 v6_dir_rej=0 v6_back=0 v6_set=0 end=1");
    EXPECT_EQ(format_dns_session_line(true), "[DNSSTAT] sysdns=1");
    EXPECT_EQ(format_dns_session_line(false), "[DNSSTAT] sysdns=0");
}

TEST_F(StatLineTest, DirectConnectTimeBuckets) {
    DirectRouteStats stats;
    for (auto ms : {0, 99, 100, 299, 300, 999, 1000, 2999, 3000, 60000}) {
        add_direct_connect_time(stats, std::chrono::milliseconds(ms));
    }
    EXPECT_EQ(stats.t100, 2u);
    EXPECT_EQ(stats.t300, 2u);
    EXPECT_EQ(stats.t1000, 2u);
    EXPECT_EQ(stats.t3000, 2u);
    EXPECT_EQ(stats.tmax, 2u);
}

TEST_F(StatLineTest, IdleSessionPrintsNothingPeriodically) {
    capture.take();
    tun.print_stats(false);
    EXPECT_TRUE(capture.take().empty());

    ++tun.direct_stats.dc_ok;
    tun.print_stats(false);
    EXPECT_EQ(capture.take().size(), 2u);

    tun.print_stats(false);
    EXPECT_TRUE(capture.take().empty()) << "an unchanged interval is skipped";
}

TEST_F(TunnelTest, IPv6Unavailable) {
    src = SocketAddress("[::1:1:1:1]:443");
    vpn.endpoint_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    size_t client_id = vpn.listener_conn_id_generator.get();

    dst = SocketAddress("[::2:2:2:2]:443");
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    std::optional<VpnConnectAction> action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
    ASSERT_NE(action, VPN_CA_FORCE_BYPASS);
    tun.complete_connect_request(client_id, action);
    run_event_loop_once();
    ASSERT_EQ(redirect_upstream->connections.size(), 0);
    ASSERT_EQ(bypass_upstream->connections.size(), 0);
    ASSERT_NE(client_listener->connections.count(client_id), 0);
    ASSERT_EQ(client_listener->connections[client_id].result, CCR_UNREACH);
}

TEST_F(TunnelTest, IPv6AvailableUsesVpnWithoutBypass) {
    src = SocketAddress("[fd01::2]:1000");
    dst = SocketAddress("[2001:db8::1]:443");
    vpn.endpoint_upstream->update_ip_availability(IpVersionSet{}.set());
    size_t client_id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));
    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "app.exe", 1});
    ASSERT_NE(action, VPN_CA_FORCE_BYPASS);
    tun.complete_connect_request(client_id, action);
    run_event_loop_once();

    ASSERT_EQ(redirect_upstream->connections.size(), 1);
    ASSERT_TRUE(bypass_upstream->connections.empty());
}

TEST_F(TunnelTest, ExplicitDirectIPv6DoesNotRequireEndpointIPv6) {
    src = SocketAddress("[fd01::2]:1000");
    dst = SocketAddress("[2001:db8::1]:443");
    vpn.endpoint_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    vpn.bypass_upstream->update_ip_availability(IpVersionSet{}.set());
    size_t client_id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));
    auto action = tun.finalize_connect_action({client_id, VPN_CA_FORCE_BYPASS, "app.exe", 1});
    ASSERT_EQ(action, VPN_CA_FORCE_BYPASS);
    tun.complete_connect_request(client_id, action);
    run_event_loop_once();

    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_EQ(bypass_upstream->connections.size(), 1);
}

// An owner lookup that was attempted and failed (`owner_unknown`) must not leave a program on the
// direct path in selective mode, but the site rules still decide first.
TEST_F(TunnelTest, OwnerUnknownSelectiveAddressGoesToTunnel) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "non-localhost"));
    size_t client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "", 0, /*owner_unknown=*/true});
    ASSERT_EQ(action, VPN_CA_FORCE_REDIRECT);
}

TEST_F(TunnelTest, OwnerUnknownSelectiveNameGoesToTunnel) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "non-localhost"));
    dst = NamePort{"plain.example", 443};
    size_t client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "", 0, /*owner_unknown=*/true});
    ASSERT_EQ(action, VPN_CA_FORCE_REDIRECT);
}

TEST_F(TunnelTest, OwnerKnownSelectiveStaysDirect) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "non-localhost"));
    size_t client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "", 0, /*owner_unknown=*/false});
    ASSERT_EQ(action, VPN_CA_DEFAULT);
}

TEST_F(TunnelTest, OwnerUnknownGeneralModeUnchanged) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "non-localhost"));
    size_t client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "", 0, /*owner_unknown=*/true});
    ASSERT_EQ(action, VPN_CA_DEFAULT);
}

TEST_F(TunnelTest, OwnerUnknownKeepsSiteExclusion) {
    // "!" marks a default-route override: in selective mode the site goes direct even for an unknown owner.
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "excluded.example !direct.example"));

    dst = NamePort{"direct.example", 443};
    size_t override_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(override_id));
    auto override_action = tun.finalize_connect_action({override_id, VPN_CA_DEFAULT, "", 0, /*owner_unknown=*/true});
    ASSERT_EQ(override_action, VPN_CA_FORCE_BYPASS);

    // An exclusion keeps its inverted action, with and without the flag.
    for (bool unknown : {false, true}) {
        dst = NamePort{"excluded.example", 443};
        size_t exclusion_id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(exclusion_id));
        auto exclusion_action = tun.finalize_connect_action({exclusion_id, VPN_CA_DEFAULT, "", 0, unknown});
        ASSERT_EQ(exclusion_action, VPN_CA_FORCE_REDIRECT) << "owner_unknown=" << unknown;
    }
}

TEST_F(TunnelTest, OwnerUnknownKeepsSuspectDeferral) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "excluded.example"));
    vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), std::chrono::seconds{500});
    size_t client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    // Port 443 is scannable, so the decision stays deferred until the on-wire name is known.
    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "", 0, /*owner_unknown=*/true});
    ASSERT_FALSE(action.has_value());
}

TEST_F(TunnelTest, LocalhostConnection) {
    size_t client_id = vpn.listener_conn_id_generator.get();
    dst = SocketAddress("127.0.0.1:443");
    ClientConnectRequest event = {client_id, connection_protocol, &src, &dst};
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);
    ASSERT_GT(bypass_upstream->connections.size(), 0);
}

class MigrationTest : public TunnelTest {
public:
    uint64_t client_id = NON_ID;
    uint64_t redirect_id = NON_ID;
    uint64_t bypass_id = NON_ID;

    void SetUp() override {
        TunnelTest::SetUp();

        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));

        client_id = vpn.listener_conn_id_generator.get();

        // 1) Raise the request for connection
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

        // 2) Establish the connection through VPN endpoint
        size_t size_before = redirect_upstream->connections.size();
        std::optional<VpnConnectAction> action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
        tun.complete_connect_request(client_id, action);
        ASSERT_GT(redirect_upstream->connections.size(), size_before);
        redirect_id = redirect_upstream->connections.back();

        tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);
        ASSERT_EQ(client_listener->connections[client_id].state, TestListener::CS_COMPLETED);

        ASSERT_FALSE(client_listener->connections[client_id].read_enabled);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
        ASSERT_TRUE(client_listener->connections[client_id].read_enabled);

        // 3) Receive client hello with bypassed domain and start the migration
        size_before = bypass_upstream->connections.size();
        ClientRead read_event = {client_id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

        ASSERT_GT(bypass_upstream->connections.size(), size_before);
        bypass_id = bypass_upstream->connections.back();

        ASSERT_FALSE(client_listener->connections[client_id].read_enabled);
        ASSERT_EQ(redirect_upstream->last_send, 0);
        ASSERT_EQ(bypass_upstream->last_send, 0);
    }

    void TearDown() override {
        TunnelTest::TearDown();
    }
};

TEST_F(MigrationTest, Successful) {
    // 4) Complete migration
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &bypass_id);
    ASSERT_EQ(redirect_upstream->connections.end(),
            std::find(redirect_upstream->connections.begin(), redirect_upstream->connections.end(), redirect_id));
    ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
    ASSERT_EQ(redirect_upstream->last_send, 0);
    ASSERT_EQ(bypass_upstream->last_send, 0);

    ClientRead read_event = {client_id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(redirect_upstream->last_send, 0);
    ASSERT_EQ(bypass_upstream->last_send, std::size(CLIENT_HELLO));
}

TEST_F(MigrationTest, ClosedDuringMigration) {
    // 4) Connection is closed during the migration
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_CLOSED, &client_id);

    // 5) Complete migration
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &bypass_id);
    ASSERT_EQ(redirect_upstream->connections.end(),
            std::find(redirect_upstream->connections.begin(), redirect_upstream->connections.end(), redirect_id));
    ASSERT_EQ(bypass_upstream->last_send, 0);
    ASSERT_EQ(bypass_upstream->connections.end(),
            std::find(bypass_upstream->connections.begin(), bypass_upstream->connections.end(), bypass_id));
}

TEST_F(MigrationTest, ConnectionFailed) {
    // 4) Failed to connect to host directly
    ServerError err = {bypass_id, {ag::utils::AG_ECONNREFUSED, "refused"}};
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_ERROR, &err);
    ASSERT_EQ(redirect_upstream->connections.end(),
            std::find(redirect_upstream->connections.begin(), redirect_upstream->connections.end(), redirect_id));
    ASSERT_EQ(bypass_upstream->last_send, 0);
    ASSERT_EQ(bypass_upstream->connections.end(),
            std::find(bypass_upstream->connections.begin(), bypass_upstream->connections.end(), bypass_id));
}

class TestFakeUpstream : public FakeUpstream {
public:
    std::vector<uint64_t> closing_connections;

    explicit TestFakeUpstream(std::shared_ptr<ServerUpstream> orig)
            : FakeUpstream(0) {
        ((ServerUpstream *) this)->init(orig->vpn, orig->handler);
    }

    void close_connection(uint64_t id, bool, bool) override {
        this->closing_connections.push_back(id);
    }
};

class FakeConnectionTest : public TunnelTest {
public:
    static constexpr uint8_t ANSWER_TTL_SEC = 1;
    static constexpr auto TIMEOUT = ag::Millis{100};

    uint64_t client_id = NON_ID;
    uint64_t redirect_id = NON_ID;
    uint64_t bypass_id = NON_ID;
    TestFakeUpstream *fake_upstream = nullptr;
    std::unique_ptr<MockDnsServer> dns_server = std::make_unique<MockDnsServer>();
    int mock_dns_server_completed = 0;
    int mock_dns_server_unexpected = 0;

    // The owner lookup outcome the suspect connection is created with (40-21).
    virtual bool owner_unknown() const {
        return false;
    }

    void SetUp() override {
        TunnelTest::SetUp();

        auto address = dns_server->start(
                SocketAddress("127.0.0.1"), this->ev_loop.get(), this->network_manager->socket,
                [this] {
                    vpn_event_loop_exit(this->ev_loop.get(), TIMEOUT);
                    ++this->mock_dns_server_completed;
                },
                [this](std::optional<MockDnsServer::Request> /*expected*/, MockDnsServer::Request /*actual*/) {
                    vpn_event_loop_exit(this->ev_loop.get(), TIMEOUT);
                    ++this->mock_dns_server_unexpected;
                    return std::nullopt;
                });
        ASSERT_TRUE(address.has_value());

        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        vpn_network_manager_update_system_dns({.main = {{.address = address->str()}}});
        run_event_loop_once();

        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        this->fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();

        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));

        ASSERT_NO_FATAL_FAILURE(do_dns_resolve());

        client_id = vpn.listener_conn_id_generator.get();

        // 1) Raise the request for connection
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

        // 2) Tunnel sees the suspect address and routes the connection to the fake upstream
        size_t num_redirected = redirect_upstream->connections.size();
        size_t num_bypassed = bypass_upstream->connections.size();
        std::optional<VpnConnectAction> action =
                tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1, owner_unknown()});
        ASSERT_FALSE(action.has_value());
        tun.complete_connect_request(client_id, action);
        run_event_loop_once();

        ASSERT_EQ(redirect_upstream->connections.size(), num_redirected);
        ASSERT_EQ(bypass_upstream->connections.size(), num_bypassed);
        ASSERT_EQ(client_listener->connections[client_id].state, TestListener::CS_COMPLETED);
        ASSERT_EQ(client_listener->connections[client_id].result, CCR_PASS);
        ASSERT_FALSE(client_listener->connections[client_id].read_enabled);

        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
        ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        dns_server.reset();
        TunnelTest::TearDown();
    }

    void do_dns_resolve() {
        constexpr auto EXIT_TIMEOUT = ag::Millis{30000};
        uint64_t client_conn_id = vpn.listener_conn_id_generator.get();
        TunnelAddress resolver_address = SocketAddress("8.8.8.8:53");
        ClientConnectRequest event = {client_conn_id, IPPROTO_UDP, &src, &resolver_address};
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);

        std::optional<VpnConnectAction> action =
                tun.finalize_connect_action({client_conn_id, VPN_CA_DEFAULT, "some", 1});
        ASSERT_FALSE(!action.has_value());
        tun.complete_connect_request(client_conn_id, action);
        run_event_loop_once();

        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_conn_id);

        auto result = dns_utils::encode_request({.type = dns_utils::RT_A, .name = "localhost."});
        ASSERT_TRUE(std::holds_alternative<dns_utils::EncodedRequest>(result));
        auto &encoded = std::get<dns_utils::EncodedRequest>(result);
        ASSERT_GT(encoded.data.size(), 2);
        RAND_bytes(encoded.data.data(), 2);

        ClientRead client_read_event = {client_conn_id, encoded.data.data(), encoded.data.size(), 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &client_read_event);
        ASSERT_EQ(client_read_event.result, int(encoded.data.size()));

        this->dns_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = "localhost."},
                .response = MockDnsServer::Response{.rcode = 0,
                        .answer = {AG_FMT("localhost. {} IN A 1.1.1.2", ANSWER_TTL_SEC)}},
        });

        vpn_event_loop_exit(this->ev_loop.get(), EXIT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());

        ASSERT_EQ(1, this->mock_dns_server_completed);
        ASSERT_EQ(0, this->mock_dns_server_unexpected);
    }
};

TEST_F(FakeConnectionTest, ExcludedDomain) {
    // 3) Receive client hello with bypassed domain and start the migration
    size_t size_before = bypass_upstream->connections.size();
    ClientRead read_event = {client_id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(read_event.result, 0) << "Buffer pointer must not be slid";
    ASSERT_GT(bypass_upstream->connections.size(), size_before);

    bypass_id = bypass_upstream->connections.back();
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &bypass_id);

    ASSERT_EQ(fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(
            tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, fake_upstream->closing_connections.data());

    ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
}

TEST_F(FakeConnectionTest, ExcludedDomainWithAntiDpiImitation) {
    // 3) Receive client hello with bypassed domain and start the migration
    size_t size_before = bypass_upstream->connections.size();
    ClientRead read_event_first_fragment = {client_id, CLIENT_HELLO, 1, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event_first_fragment);
    ASSERT_EQ(read_event_first_fragment.result, 1);

    ClientRead read_event_second_fragment = {client_id, CLIENT_HELLO + 1, std::size(CLIENT_HELLO) - 1, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event_second_fragment);
    ASSERT_EQ(read_event_second_fragment.result, 0) << "Buffer pointer must not be slid";
    ASSERT_GT(bypass_upstream->connections.size(), size_before);

    bypass_id = bypass_upstream->connections.back();
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &bypass_id);

    ASSERT_EQ(fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(
            tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, fake_upstream->closing_connections.data());

    // Read=off while buffered_packets is pending.
    ASSERT_FALSE(client_listener->connections[client_id].read_enabled);
}

TEST_F(FakeConnectionTest, MissingDomain) {
    constexpr const char HTTP_REQUEST[] = "GET / HTTP/1.1\r\nAccept: text/html\r\n";

    // 3) Receive first HTTP request chunk without a domain name
    size_t size_before = redirect_upstream->connections.size();
    ClientRead read_event = {client_id, (uint8_t *) HTTP_REQUEST, std::size(HTTP_REQUEST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(read_event.result, 0) << "Buffer pointer must not be slid";
    ASSERT_GT(redirect_upstream->connections.size(), size_before);

    redirect_id = redirect_upstream->connections.back();
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);

    ASSERT_EQ(fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(
            tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, fake_upstream->closing_connections.data());

    ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
}

// 37.2 D-22: a TLS client that dials an IP literal sends a ClientHello without the server_name extension
// (RFC 6066 section 3). With early ack on, the re-selection after the failed domain lookup must not hand
// the connection back to the fake upstream.
TEST_F(FakeConnectionTest, MissingDomainWithEarlyAck) {
    static constexpr uint8_t CLIENT_HELLO_NO_SNI[] = {
            // record header: handshake, TLS 1.0, length 45
            0x16, 0x03, 0x01, 0x00, 0x2D,
            // handshake header: client hello, length 41
            0x01, 0x00, 0x00, 0x29,
            // version TLS 1.2
            0x03, 0x03,
            // random
            0x0C, 0xC1, 0x18, 0xB3, 0x53, 0xC8, 0x9A, 0xCB, 0xDB, 0xB7, 0x40, 0x60, 0xB0, 0x7C, 0x2E, 0xC0, 0x5E, 0xBB,
            0xD4, 0x58, 0x4D, 0xBC, 0x77, 0xE4, 0x4E, 0x35, 0xD3, 0x25, 0x73, 0x34, 0xF8, 0xF7,
            // session id (empty), one cipher suite, null compression, no extensions
            0x00, 0x00, 0x02, 0x00, 0x2F, 0x01, 0x00};

    vpn.exclusions_tcp_early_ack_enabled = true;

    size_t size_before = redirect_upstream->connections.size();
    ClientRead read_event = {client_id, CLIENT_HELLO_NO_SNI, std::size(CLIENT_HELLO_NO_SNI), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(read_event.result, 0) << "Buffer pointer must not be slid";
    ASSERT_GT(redirect_upstream->connections.size(), size_before)
            << "A connection without a domain name must go to the default upstream, not back to the fake one";

    redirect_id = redirect_upstream->connections.back();
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);

    ASSERT_EQ(fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(
            tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, fake_upstream->closing_connections.data());

    ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
}

TEST_F(FakeConnectionTest, NonscannablePort) {
    client_id = vpn.listener_conn_id_generator.get();

    // 1) Raise the request for connection
    dst = SocketAddress("1.1.1.2:777");
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    // 2) Establish the connection through VPN endpoint
    size_t size_before = redirect_upstream->connections.size();
    std::optional<VpnConnectAction> action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
    // Nothing on this port tells the name, so there is no wait: an address that may be one of the list goes
    // through the VPN
    ASSERT_EQ(action, VPN_CA_FORCE_REDIRECT);
    tun.complete_connect_request(client_id, action);
    ASSERT_GT(redirect_upstream->connections.size(), size_before);
    redirect_id = redirect_upstream->connections.back();

    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_CLOSED, &redirect_id);
    ASSERT_EQ(client_listener->connections[client_id].state, TestListener::CS_COMPLETED);
    ASSERT_EQ(client_listener->connections[client_id].result, CCR_REJECT);
}

TEST_F(FakeConnectionTest, CustomScannablePortList) {
    static constexpr auto TTL = ag::Secs{500};

    dst = SocketAddress("1.1.1.2:777");
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "excluded.example"));
    vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), TTL);
    vpn.exclusions_scannable_ports = ag::parse_scannable_ports("700:800").value();

    client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    // Port 777 is inside the custom scannable range, so the suspect exclusion path is taken
    // and finalize_connect_action returns nullopt (deferred decision).
    std::optional<VpnConnectAction> action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
    ASSERT_FALSE(action.has_value());
}

TEST_F(FakeConnectionTest, NonexcludedDomain) {
    constexpr const char HTTP_REQUEST[] = "GET / HTTP/1.1\r\nAccept: text/html\r\nHost: non-excluded\r\n";

    // 3) Receive HTTP request with non-excluded domain
    size_t size_before = redirect_upstream->connections.size();
    ClientRead read_event = {client_id, (uint8_t *) HTTP_REQUEST, std::size(HTTP_REQUEST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(read_event.result, 0) << "Buffer pointer must not be slid";
    ASSERT_GT(redirect_upstream->connections.size(), size_before);

    redirect_id = redirect_upstream->connections.back();
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);

    ASSERT_EQ(fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(
            tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, fake_upstream->closing_connections.data());

    ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
}

class FakeConnectionOwnerUnknownTest : public FakeConnectionTest {
public:
    bool owner_unknown() const override {
        return true;
    }
};

// 40-21 (D-16): an unknown owner in the selective mode goes to the tunnel when its site answer is "default".
// The suspect path defers the decision to the on-wire name, and a name no rule lists must not fall back to
// the direct default the finalize step just refused.
TEST_F(FakeConnectionOwnerUnknownTest, NonlistedNameGoesToTunnelInSelectiveMode) {
    constexpr const char HTTP_REQUEST[] = "GET / HTTP/1.1\r\nAccept: text/html\r\nHost: non-excluded\r\n";
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "listed.example"));

    size_t redirect_before = redirect_upstream->connections.size();
    size_t bypass_before = bypass_upstream->connections.size();
    ClientRead read_event = {client_id, (uint8_t *) HTTP_REQUEST, std::size(HTTP_REQUEST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(bypass_upstream->connections.size(), bypass_before) << "an unknown owner must not go direct";
    ASSERT_GT(redirect_upstream->connections.size(), redirect_before);
}

// The same connection with a known owner keeps the selective default: direct.
TEST_F(FakeConnectionTest, NonlistedNameStaysDirectInSelectiveModeForAKnownOwner) {
    constexpr const char HTTP_REQUEST[] = "GET / HTTP/1.1\r\nAccept: text/html\r\nHost: non-excluded\r\n";
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "listed.example"));

    size_t redirect_before = redirect_upstream->connections.size();
    size_t bypass_before = bypass_upstream->connections.size();
    ClientRead read_event = {client_id, (uint8_t *) HTTP_REQUEST, std::size(HTTP_REQUEST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(redirect_upstream->connections.size(), redirect_before);
    ASSERT_GT(bypass_upstream->connections.size(), bypass_before);
}

TEST_F(FakeConnectionTest, ExcludedBySelectiveMode) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "non-localhost"));

    // 3) Receive client hello with non-excluded domain
    size_t size_before = bypass_upstream->connections.size();
    ClientRead read_event = {client_id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

    ASSERT_GT(bypass_upstream->connections.size(), size_before);
    ASSERT_EQ(client_listener->connections.count(client_id), 1);
}

// EC-21: the direct hint outlives the 1 s answer TTL (the floor is MIN_DIRECT_SUSPECT_TTL), so the flow is still
// held for a name scan; the expiry itself is covered by SuspectFloorTest.FloorIsFinite with a short floor.
TEST_F(FakeConnectionTest, HintOutlivesAnswerTtl) {
    std::this_thread::sleep_for(std::chrono::seconds(2 * ANSWER_TTL_SEC));

    client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

    std::optional<VpnConnectAction> action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
    ASSERT_FALSE(action.has_value());
}

static constexpr uint8_t HTTP3_IS_QUIC_CH[] = "\xca\x00\x00\x00\x01\x08"
                                              "\x12\xea\xff\x04\xb8\x63\x53\x07\x03\xea\x5f\x00\x00\x42\x48\xd1"
                                              "\x8a\x40\x44\x4f\xfb\x4f\x96\xe6\xb7\x3a\x74\x7b\xd5\x50\xf3\x6a"
                                              "\x91\x8a\xab\x05\xec\x33\x5f\x55\x86\x7d\xfe\x7f\x07\xe3\x0b\xa1"
                                              "\xd2\xf2\x64\x9d\x76\x70\x5f\x8a\xaf\x3a\x0c\xf5\xd7\x20\x1b\x93"
                                              "\xaa\xb9\xf1\xea\x2a\x4a\xe0\x5b\x9e\x5b\xf6\xbf\xe7\x8c\xda\xe0"
                                              "\xcf\x87\x1d\x29\x06\xd1\xe7\x9e\xaf\x18\xed\xc9\x2d\xbf\x73\x1c"
                                              "\xa5\xea\x1a\x22\x96\xd4\xb4\x41\xa6\x9f\xc2\xf9\x04\x13\x58\xc9"
                                              "\xbf\xab\x0d\x6b\x94\xa0\x93\x33\x3d\xe8\xbe\xf5\xbf\xba\x01\x35"
                                              "\x22\x11\xce\x47\x34\x31\x0f\x21\x7e\xf5\x9c\xb3\xdd\x0e\x4f\xea"
                                              "\x9e\xe5\x2b\x15\xc0\xc7\xc7\x31\x0e\xac\xe6\xbe\x73\xa3\x72\x41"
                                              "\xa9\x6d\xd4\xa9\xa3\xea\x3d\x20\xe3\x97\x5b\x74\xbf\x13\xe6\x8e"
                                              "\x53\x56\x2c\xf0\xb5\xc5\x49\x43\xbf\x78\x6f\x38\x51\x33\x91\x2a"
                                              "\x85\x5e\xde\x1e\x26\xf7\x10\x4a\xa4\xa9\x48\x53\x55\x28\x47\x95"
                                              "\x5a\x49\x9a\xc0\x63\xa3\x28\xde\x6d\x70\x23\x20\x7f\x25\x46\x6e"
                                              "\x6b\xb7\x9b\x21\xf4\x00\x3e\xc5\xeb\x89\xf3\x7c\x82\x76\xa8\x3c"
                                              "\x0a\x69\x3f\x8b\x5a\x96\xf3\x08\x8a\xe8\x3f\x2b\x8f\x2c\x8f\x83"
                                              "\xa7\x0e\xad\x8d\xe1\xf5\x32\x19\x6f\xaf\x56\xcc\x02\xd9\x83\xae"
                                              "\xda\x05\xc2\x4f\x35\xf4\x8f\x6a\xc6\x47\x30\x4a\xda\xd1\x0b\x23"
                                              "\x42\x7a\x33\xc9\x40\x35\x9b\x59\x8e\x4b\x4b\xbf\x73\xa0\x26\x7a"
                                              "\x41\xfb\xe0\x78\xb8\xa6\xc2\x6c\x34\x37\xe2\x26\xe5\x81\xf4\xdb"
                                              "\x90\x7a\xe9\x94\x77\x8a\x6f\x09\xf8\x57\xea\x7e\x18\x64\x17\x7f"
                                              "\xfa\xb5\xb0\x64\xb3\x37\x04\x24\x2a\x99\xfe\x82\x62\x05\x37\x83"
                                              "\x92\x1d\xd1\x47\x19\x22\x19\xdd\x63\x55\x5d\x04\xaf\x84\x65\x08"
                                              "\xe2\x12\xe1\xb1\x74\xbb\xb5\x21\xc5\x49\x4c\xc7\x5e\xb1\x72\xe8"
                                              "\xb4\x0b\xdb\xe9\xe1\x32\x6f\x96\xfa\x2b\xc1\x88\xe5\x0b\x78\x0b"
                                              "\x82\x6d\x23\x80\x70\xeb\xb6\xe0\x22\x06\x02\xed\xa7\x5e\xd6\xcc"
                                              "\x4b\x0f\xa5\xe5\x82\x58\xd9\x0e\x2b\x0e\x17\x37\x13\x65\x01\xb7"
                                              "\x3a\xf9\xe9\xe2\xe0\x21\x74\xfa\x54\x76\x31\x59\x76\x20\x34\xb9"
                                              "\x93\xf6\x96\xea\xdf\xbb\x77\xf6\x0d\x82\x3c\xe6\x03\x9c\xeb\x15"
                                              "\x32\x1f\x09\xd1\xbb\x3c\xaa\x93\xaa\xe5\x96\xb2\x0b\x8b\x3b\x93"
                                              "\xc6\xfe\x63\x6f\x4c\xd0\x74\x71\x82\x27\x35\x4f\x8e\x2e\x5b\x4e"
                                              "\x2e\x07\xd2\x4e\xd0\xa6\xc9\x7a\xaa\x64\x60\xa2\xde\x6e\xa5\xb6"
                                              "\x28\x98\xe3\x63\xe6\xbc\x12\x38\xb9\x2b\xeb\x5c\xf0\xbe\xf7\x6f"
                                              "\x4d\x0a\xbd\x5c\xac\x45\xdd\x5e\x77\x70\xd8\xce\xbe\x91\xd8\x85"
                                              "\x74\xc5\x5a\xc9\x93\x18\x51\x92\xb7\xe1\x77\x62\x39\xe1\xf7\xf7"
                                              "\x1d\xb7\x1b\xbc\x92\xce\x23\x81\x86\x1a\x4f\x4f\x37\x3e\x06\x3c"
                                              "\x1f\x78\x40\x9f\xa4\xdd\xe3\x5c\xb4\x34\x9e\x84\x31\x25\xc2\x9c"
                                              "\x7f\xdf\x94\xc3\x3c\x10\x35\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
                                              "\x00\x00\x00\x00\x00\x00\x00";

static constexpr uint8_t HTTP3_IS_QUIC_SHORT_PKT[] = "\x28\x87\xba\x31\x1e\x2e\xbc\xd0\x74\x5c\x48\x08\x08\x00\x45\x00"
                                                     "\x01\x26\x00\x00\x40\x00\x40\x11\x16\x72\x0a\x2a\x00\x6b\x97\x65"
                                                     "\x81\x5b\xdd\x51\x01\xbb\x01\x12\xd0\x23\x7e\x1f\xa3\x34\xfe\x47"
                                                     "\xe8\xa4\xcc\xe9\x7e\xf2\x7a\x42\xb1\x8e\x38\xb9\x5a\xc9\xfb\x18"
                                                     "\xd0\x87\xab\x2f\xe0\xca\x8a\xc1\x0a\x26\x78\x1f\xf9\x60\x0d\xda"
                                                     "\x42\x72\xdc\x31\x58\x73\xb1\x24\x19\xc1\x8c\x95\x2b\x49\x9a\xc1"
                                                     "\x0a\x34\xeb\xb9\xd8\x52\x73\xf1\x91\xf1\xa7\xae\xb6\xaf\x49\x22"
                                                     "\x91\xe7\x70\xd3\x27\xb7\xff\xdd\x4d\xe8\x1b\x7c\xb5\xa0\x43\xc9"
                                                     "\x23\x45\xe2\x83\x4d\x8f\x96\x63\xb2\xaa\xc0\x8c\x7f\xcd\xa7\x1a"
                                                     "\x42\x97\xfd\x6e\x86\x48\xf9\xdf\x08\x72\x79\x50\x07\x03\x54\xe7"
                                                     "\xa7\x48\xcc\xfe\x9f\x13\xd2\x0e\xb8\xa8\x67\x96\x8d\xd6\x4f\x77"
                                                     "\x4a\x09\x7a\x1e\xd1\x8b\x68\x0b\x7f\x47\xad\xd2\xbe\x26\x31\xb3"
                                                     "\x93\xc9\x20\x1a\x3f\xda\xf4\xc5\xda\xf1\x83\xfd\xaf\x72\xa1\x66"
                                                     "\xba\x58\x39\x97\x81\xd9\x7c\x4f\xe0\x26\x9c\xcb\x0d\x48\x25\x56"
                                                     "\x63\x12\x4d\x2c\xa6\x3b\xe1\x7a\x4e\x1f\x3e\xd3\xd2\x0c\x78\x4b"
                                                     "\x5b\x75\x14\x63\x15\x72\xce\xe2\x9e\x2f\xe4\xb5\x21\x8c\x34\x24"
                                                     "\xf0\xe1\x22\xce\xfc\x4e\x6f\xbd\xc4\x03\xbe\xfa\x40\x77\x78\xc3"
                                                     "\x8e\xe1\x0e\xdb\x43\xf2\x02\x7d\xef\xd8\x30\xe1\x81\xd3\x20\x1a"
                                                     "\x74\x8e\x18\x2f\xc8\xc4\x33\x2d\xf2\xff\x54\x56\x26\xa9\x98\x7c"
                                                     "\xde\x16\xa9\x2e";

class UdpRebindingTest : public TunnelTest {
public:
    static constexpr auto TTL = ag::Secs{500};

    uint64_t client_id = NON_ID;
    TestFakeUpstream *fake_upstream = nullptr;

    void SetUp() override {
        connection_protocol = IPPROTO_UDP;
        TunnelTest::SetUp();

        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        this->fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();

        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "http3.is"));
        vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), TTL);
    }
};

TEST_F(UdpRebindingTest, CachedUdpParams) {
    static const std::shared_ptr<WithMtx<LruTimeoutCache<TunnelAddressPair, DomainExtractorResult>>> cache{
            new WithMtx<LruTimeoutCache<TunnelAddressPair, DomainExtractorResult>>{.val{300, Secs(300)}}};

    tun.udp_close_wait_hostname_cache = cache;

    // 1) Raise the request for connection
    client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));
    std::optional<VpnConnectAction> action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some2", 1});
    tun.complete_connect_request(client_id, action);
    run_event_loop_once();

    {
        // 3) Receive client hello with non-excluded domain
        size_t size_before = redirect_upstream->connections.size();
        ClientRead read_event = {client_id, HTTP3_IS_QUIC_CH, sizeof(HTTP3_IS_QUIC_CH) - 1, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

        ASSERT_GT(redirect_upstream->connections.size(), size_before);
        ASSERT_EQ(client_listener->connections.count(client_id), 1);
    }

    size_t cache_size = cache->val.size();

    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_CLOSED, &client_id);
    run_event_loop_once();

    ASSERT_EQ(1, fake_upstream->closing_connections.size());
    tun.fake_upstream->handler.func(
            tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, fake_upstream->closing_connections.data());

    client_id = ~0;

    ASSERT_EQ(cache_size + 1, cache->val.size());

    // 1) Raise the request for connection
    client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));
    action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some3", 1});
    tun.complete_connect_request(client_id, action);
    run_event_loop_once();

    {
        // 3) Receive client hello with non-excluded domain
        size_t size_before = redirect_upstream->connections.size();
        ClientRead read_event = {client_id, HTTP3_IS_QUIC_SHORT_PKT, sizeof(HTTP3_IS_QUIC_SHORT_PKT) - 1, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

        ASSERT_GT(redirect_upstream->connections.size(), size_before);
        ASSERT_EQ(client_listener->connections.count(client_id), 1);
    }
}

// A QUIC short-header packet taken out of the Ethernet/IPv4/UDP frame of HTTP3_IS_QUIC_SHORT_PKT (40.1-06).
static constexpr size_t QUIC_SHORT_PKT_OFFSET = 42;
static const uint8_t *const QUIC_SHORT_PKT = HTTP3_IS_QUIC_SHORT_PKT + QUIC_SHORT_PKT_OFFSET;
static constexpr size_t QUIC_SHORT_PKT_LEN = sizeof(HTTP3_IS_QUIC_SHORT_PKT) - 1 - QUIC_SHORT_PKT_OFFSET;

// Resumed HTTP/3 streams (EC-22, D-15): a short-header packet of a flow the tunnel never saw an Initial for follows
// the direct name its program used for that server, and is refused as old QUIC otherwise.
class QuicResumeTest : public TunnelTest {
public:
    static constexpr auto TAG_TTL = std::chrono::seconds{1};
    static constexpr auto APP = "some2";

    StatCapture capture;

    void SetUp() override {
        connection_protocol = IPPROTO_UDP;
        TunnelTest::SetUp();
        use_short_tag_ttl(TAG_TTL);
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "http3.is !vpn.example"));
    }

    // A flow that no site rule decides before its first packet: the tunnel routes it by default and scans it.
    void start_flow(uint64_t &id, uint16_t src_port, std::string_view app = APP) {
        id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(id, src_port));
        size_t redirect_before = redirect_upstream->connections.size();
        size_t bypass_before = bypass_upstream->connections.size();
        auto action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, std::string(app), 1});
        tun.complete_connect_request(id, action);
        run_event_loop_once();
        // The fake upstream of a suspect flow accepts it without an event; a real one reports the connection open.
        std::shared_ptr<TestUpstream> upstream = redirect_upstream->connections.size() > redirect_before ? redirect_upstream
                : bypass_upstream->connections.size() > bypass_before                                     ? bypass_upstream
                                                                                                          : nullptr;
        if (upstream != nullptr) {
            uint64_t upstream_id = upstream->connections.back();
            tun.upstream_handler(upstream, SERVER_EVENT_CONNECTION_OPENED, &upstream_id);
        }
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);
    }

    void send(uint64_t id, const uint8_t *data, size_t length) {
        ClientRead read_event = {id, data, length, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    }

    // The program reached this server under `name` on another port, so only the per-server name memory knows it.
    void remember_name(std::string_view name, uint16_t other_port = 5555, std::string_view app = APP) {
        SocketAddress other = std::get<SocketAddress>(dst);
        other.set_port(other_port);
        vpn.domain_filter.add_resolved_tag({other, std::string(app)}, std::string(name));
    }

    bool flow_alive(uint64_t id) const {
        return client_listener->connections.count(id) == 1;
    }
};

TEST_F(QuicResumeTest, ShortHeaderAfterDirectFlowGoesDirect) {
    uint64_t first = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(first, 1000));
    size_t bypass_before = bypass_upstream->connections.size();
    send(first, HTTP3_IS_QUIC_CH, sizeof(HTTP3_IS_QUIC_CH) - 1);
    ASSERT_GT(bypass_upstream->connections.size(), bypass_before) << "the Initial names a direct-list site";

    // The tag cache forgets the address, the per-server name memory does not.
    std::this_thread::sleep_for(std::chrono::milliseconds(1500));

    uint64_t second = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(second, 1001));
    bypass_before = bypass_upstream->connections.size();
    send(second, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);

    EXPECT_GT(bypass_upstream->connections.size(), bypass_before) << "the resumed stream goes direct";
    EXPECT_TRUE(flow_alive(second));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_known"], 1u);
    EXPECT_EQ(stats["quic_rej_old"], 0u);
}

TEST_F(QuicResumeTest, ShortHeaderToUnknownServerStillBlocked) {
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    size_t bypass_before = bypass_upstream->connections.size();
    send(id, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);

    EXPECT_FALSE(flow_alive(id));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_rej_old"], 1u);
    EXPECT_EQ(stats["quic_known"], 0u);
}

// The first byte alone does not make an OpenVPN packet of a QUIC one.
TEST_F(QuicResumeTest, ShortHeaderWithTheFirstByteOfOpenVpnStillBlocked) {
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    static constexpr std::array<uint8_t, 64> PACKET{
            0x50, 1, 2, 3, 4, 5, 6, 7, 8, 0x0F, 0x00, 0x9A, 0x01, 0x7C, 0xE2, 0x33};
    send(id, PACKET.data(), PACKET.size());

    EXPECT_FALSE(flow_alive(id));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_rej_old"], 1u);
}

TEST_F(QuicResumeTest, ShortHeaderToVpnListedServerStillBlocked) {
    remember_name("vpn.example");
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    size_t bypass_before = bypass_upstream->connections.size();
    send(id, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);

    EXPECT_FALSE(flow_alive(id));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_known"], 0u);
    EXPECT_EQ(stats["quic_rej_old"], 1u);
}

TEST_F(QuicResumeTest, ConflictedServerStillBlocked) {
    remember_name("http3.is", 5555);
    remember_name("vpn.example", 5556);
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    size_t bypass_before = bypass_upstream->connections.size();
    send(id, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);

    EXPECT_FALSE(flow_alive(id));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_known"], 0u);
    EXPECT_EQ(stats["quic_rej_old"], 1u);
}

TEST_F(QuicResumeTest, UnknownInitialCountsRejUnknown) {
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    uint64_t redirect_id = redirect_upstream->connections.back();

    // The extractor reads the TLS hello only in the client-to-server direction, so an Initial seen coming from the
    // server side is a protected packet with no findable name: the scan gives up and the flow is refused.
    ServerReadEvent server_read = {redirect_id, HTTP3_IS_QUIC_CH, sizeof(HTTP3_IS_QUIC_CH) - 1, 0};
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_READ, &server_read);

    EXPECT_FALSE(flow_alive(id));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_rej_unknown"], 1u);
    EXPECT_EQ(stats["quic_rej_old"], 0u);
}

// EC-22: "non-QUIC UDP/443 is not treated as QUIC" -- other programs own that port too, so their first packet goes
// the ordinary way. The name memory is read only for a short-header first byte.
TEST_F(QuicResumeTest, NonQuicPayloadOn443GoesTheOrdinaryWay) {
    remember_name("http3.is");
    static constexpr std::pair<std::string_view, std::array<uint8_t, 13>> FIRST_BYTES[] = {
            {"STUN binding request", {0x00, 0x01, 0x00, 0x08}},
            {"WireGuard handshake initiation", {0x01, 0x00, 0x00, 0x00}},
            {"DTLS 1.2 client hello", {0x16, 0xFE, 0xFD, 0x00}},
            {"OpenVPN hard reset", {0x38, 0x5A, 0x11, 0x07}},
            {"OpenVPN hard reset with tls-crypt-v2", {0x50, 1, 2, 3, 4, 5, 6, 7, 8, 0x00, 0x00, 0x00, 0x01}},
            {"the same of OpenVPN 2.6, sent again", {0x50, 1, 2, 3, 4, 5, 6, 7, 8, 0x0F, 0x00, 0x00, 0x02}},
    };
    uint16_t src_port = 1000;
    uint64_t passed = 0;
    for (const auto &[what, head] : FIRST_BYTES) {
        uint64_t id = NON_ID;
        ASSERT_NO_FATAL_FAILURE(start_flow(id, src_port++));
        size_t bypass_before = bypass_upstream->connections.size();
        std::array<uint8_t, 148> packet{};
        std::copy(head.begin(), head.end(), packet.begin());
        send(id, packet.data(), packet.size());

        EXPECT_TRUE(flow_alive(id)) << what;
        EXPECT_EQ(bypass_upstream->connections.size(), bypass_before) << what;
        EXPECT_EQ(redirect_upstream->total_sent, passed += packet.size()) << what;
    }
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_known"], 0u);
    EXPECT_EQ(stats["quic_rej_old"], 0u);
    EXPECT_EQ(stats["quic_rej_unknown"], 0u);
}

// The program reached the server on this very port under a direct name, so the flow waits for a name of its own. A
// payload without one ends the wait: the flow leaves through the VPN and does not stay with the fake upstream.
TEST_F(QuicResumeTest, NonQuicPayloadOfASuspectFlowLeavesThroughTheVpn) {
    remember_name("http3.is", std::get<SocketAddress>(dst).port());
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    size_t bypass_before = bypass_upstream->connections.size();
    size_t redirect_before = redirect_upstream->connections.size();
    static constexpr std::array<uint8_t, 148> WIREGUARD{0x01};
    send(id, WIREGUARD.data(), WIREGUARD.size());

    EXPECT_TRUE(flow_alive(id));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    EXPECT_GT(redirect_upstream->connections.size(), redirect_before);
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_rej_old"], 0u);
}

TEST_F(QuicResumeTest, NonQuicPortUntouched) {
    remember_name("http3.is");
    dst = SocketAddress("1.1.1.2:5000");
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    size_t bypass_before = bypass_upstream->connections.size();
    send(id, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);

    EXPECT_TRUE(flow_alive(id)) << "plain UDP on another port is not looked at as QUIC";
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    EXPECT_EQ(redirect_upstream->total_sent, QUIC_SHORT_PKT_LEN);
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_known"], 0u);
    EXPECT_EQ(stats["quic_rej_old"], 0u);
    EXPECT_EQ(stats["quic_rej_unknown"], 0u);
}

static constexpr uint8_t CLIENT_HELLO_SUB_LOCALHOST[] = {
        // sni=sub.localhost
        0x16, 0x03, 0x01, 0x01, 0x42, 0x01, 0x00, 0x01, 0x3E, 0x03, 0x03, 0x0C, 0xC1, 0x18, 0xB3, 0x53, 0xC8, 0x9A,
        0xCB, 0xDB, 0xB7, 0x40, 0x60, 0xB0, 0x7C, 0x2E, 0xC0, 0x5E, 0xBB, 0xD4, 0x58, 0x4D, 0xBC, 0x77, 0xE4, 0x4E,
        0x35, 0xD3, 0x25, 0x73, 0x34, 0xF8, 0xF7, 0x00, 0x00, 0xAA, 0xC0, 0x30, 0xC0, 0x2C, 0xC0, 0x28, 0xC0, 0x24,
        0xC0, 0x14, 0xC0, 0x0A, 0x00, 0xA5, 0x00, 0xA3, 0x00, 0xA1, 0x00, 0x9F, 0x00, 0x6B, 0x00, 0x6A, 0x00, 0x69,
        0x00, 0x68, 0x00, 0x39, 0x00, 0x38, 0x00, 0x37, 0x00, 0x36, 0x00, 0x88, 0x00, 0x87, 0x00, 0x86, 0x00, 0x85,
        0xC0, 0x32, 0xC0, 0x2E, 0xC0, 0x2A, 0xC0, 0x26, 0xC0, 0x0F, 0xC0, 0x05, 0x00, 0x9D, 0x00, 0x3D, 0x00, 0x35,
        0x00, 0x84, 0xC0, 0x2F, 0xC0, 0x2B, 0xC0, 0x27, 0xC0, 0x23, 0xC0, 0x13, 0xC0, 0x09, 0x00, 0xA4, 0x00, 0xA2,
        0x00, 0xA0, 0x00, 0x9E, 0x00, 0x67, 0x00, 0x40, 0x00, 0x3F, 0x00, 0x3E, 0x00, 0x33, 0x00, 0x32, 0x00, 0x31,
        0x00, 0x30, 0x00, 0x9A, 0x00, 0x99, 0x00, 0x98, 0x00, 0x97, 0x00, 0x45, 0x00, 0x44, 0x00, 0x43, 0x00, 0x42,
        0xC0, 0x31, 0xC0, 0x2D, 0xC0, 0x29, 0xC0, 0x25, 0xC0, 0x0E, 0xC0, 0x04, 0x00, 0x9C, 0x00, 0x3C, 0x00, 0x2F,
        0x00, 0x96, 0x00, 0x41, 0xC0, 0x11, 0xC0, 0x07, 0xC0, 0x0C, 0xC0, 0x02, 0x00, 0x05, 0x00, 0x04, 0xC0, 0x12,
        0xC0, 0x08, 0x00, 0x16, 0x00, 0x13, 0x00, 0x10, 0x00, 0x0D, 0xC0, 0x0D, 0xC0, 0x03, 0x00, 0x0A, 0x00, 0xFF,
        0x01, 0x00, 0x00, 0x6B, 0x00, 0x00, 0x00, 0x12, 0x00, 0x10, 0x00, 0x00, 0x0D, 0x73, 0x75, 0x62, 0x2E, 0x6C,
        0x6F, 0x63, 0x61, 0x6C, 0x68, 0x6F, 0x73, 0x74, 0x00, 0x0B, 0x00, 0x04, 0x03, 0x00, 0x01, 0x02, 0x00, 0x0A,
        0x00, 0x1C, 0x00, 0x1A, 0x00, 0x17, 0x00, 0x19, 0x00, 0x1C, 0x00, 0x1B, 0x00, 0x18, 0x00, 0x1A, 0x00, 0x16,
        0x00, 0x0E, 0x00, 0x0D, 0x00, 0x0B, 0x00, 0x0C, 0x00, 0x09, 0x00, 0x0A, 0x00, 0x23, 0x00, 0x00, 0x00, 0x0D,
        0x00, 0x20, 0x00, 0x1E, 0x06, 0x01, 0x06, 0x02, 0x06, 0x03, 0x05, 0x01, 0x05, 0x02, 0x05, 0x03, 0x04, 0x01,
        0x04, 0x02, 0x04, 0x03, 0x03, 0x01, 0x03, 0x02, 0x03, 0x03, 0x02, 0x01, 0x02, 0x02, 0x02, 0x03, 0x00, 0x0F,
        0x00, 0x01, 0x01};

class ExternalSecureDnsTest : public TunnelTest {
public:
    uint64_t m_client_id = NON_ID;
    uint64_t m_redirect_id = NON_ID;
    uint64_t m_bypass_id = NON_ID;

    void SetUp() override {
        TunnelTest::SetUp();
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "*.localhost"));
    }

    // Opens a connection and routes it to the VPN endpoint (the mode default in general mode).
    void connect_to_endpoint() {
        m_client_id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(m_client_id));

        std::optional<VpnConnectAction> action = tun.finalize_connect_action({m_client_id, VPN_CA_DEFAULT, "app", 1});
        ASSERT_EQ(action, VPN_CA_DEFAULT);
        size_t redirect_before = redirect_upstream->connections.size();
        tun.complete_connect_request(m_client_id, action);
        ASSERT_GT(redirect_upstream->connections.size(), redirect_before)
                << "A connection in general mode must be routed through the VPN endpoint";
        m_redirect_id = redirect_upstream->connections.back();

        tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &m_redirect_id);
        ASSERT_EQ(client_listener->connections[m_client_id].result, CCR_PASS);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &m_client_id);
        ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
    }
};

// Wildcard exclusion without suspects cache still works via on-wire SNI scan
// Connection goes to endpoint upstream, ClientHello is read, migration to bypass_upstream occurs
TEST_F(ExternalSecureDnsTest, WildcardSniScanMigratesToBypass) {
    m_client_id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(raise_client_connection(m_client_id));
    std::optional<VpnConnectAction> action = tun.finalize_connect_action({m_client_id, VPN_CA_DEFAULT, "app", 1});

    size_t redirect_before = redirect_upstream->connections.size();
    size_t bypass_before = bypass_upstream->connections.size();
    tun.complete_connect_request(m_client_id, action);

    // Without early_ack, connection goes to endpoint upstream first
    ASSERT_GT(redirect_upstream->connections.size(), redirect_before);
    ASSERT_EQ(bypass_upstream->connections.size(), bypass_before);
    m_redirect_id = redirect_upstream->connections.back();

    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &m_redirect_id);
    ASSERT_EQ(client_listener->connections[m_client_id].result, CCR_PASS);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &m_client_id);
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);

    // Client sends TLS ClientHello with SNI=sub.localhost → matches *.localhost → migration to bypass
    ClientRead read_event = {m_client_id, CLIENT_HELLO_SUB_LOCALHOST, std::size(CLIENT_HELLO_SUB_LOCALHOST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_GT(bypass_upstream->connections.size(), bypass_before)
            << "On-wire SNI scan must detect the wildcard exclusion and migrate to bypass_upstream";
    m_bypass_id = bypass_upstream->connections.back();

    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &m_bypass_id);
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
    ASSERT_EQ(redirect_upstream->connections.end(),
            std::find(redirect_upstream->connections.begin(), redirect_upstream->connections.end(), m_redirect_id))
            << "Old endpoint connection must be closed after successful migration";
}

// All port-443 connections go through fake_upstream first so SNI is read before any real endpoint
// connection. This handles wildcard exclusions when the endpoint cannot reach the excluded site
class ExternalSecureDnsEarlyAckTest : public TunnelTest {
public:
    uint64_t m_client_id = NON_ID;
    uint64_t m_bypass_id = NON_ID;
    TestFakeUpstream *m_fake_upstream;

    void SetUp() override {
        TunnelTest::SetUp();
        vpn.exclusions_tcp_early_ack_enabled = true;
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "*.localhost"));
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        TunnelTest::TearDown();
    }

    // Drives connection through fake_upstream until client read is enabled.
    // The key assertion — endpoint NOT contacted — is what fails if early_ack is broken.
    void connect_via_fake_upstream(size_t &redirect_before, size_t &bypass_before) {
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(m_client_id));
        std::optional<VpnConnectAction> action = tun.finalize_connect_action({m_client_id, VPN_CA_DEFAULT, "app", 1});

        redirect_before = redirect_upstream->connections.size();
        bypass_before = bypass_upstream->connections.size();
        tun.complete_connect_request(m_client_id, action);
        run_event_loop_once();

        ASSERT_EQ(redirect_upstream->connections.size(), redirect_before)
                << "With early_ack, endpoint must not be contacted before SNI is known";
        ASSERT_EQ(client_listener->connections[m_client_id].result, CCR_PASS);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &m_client_id);
        ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
    }
};

// Verifies that early_ack routes excluded wildcard domains to bypass without touching the endpoint,
// even when the endpoint would close the connection before receiving the ClientHello
TEST_F(ExternalSecureDnsEarlyAckTest, WildcardSiteClosedBeforeClientHello) {
    m_client_id = vpn.listener_conn_id_generator.get();

    size_t redirect_before;
    size_t bypass_before;
    ASSERT_NO_FATAL_FAILURE(connect_via_fake_upstream(redirect_before, bypass_before));

    ClientRead read_event = {m_client_id, CLIENT_HELLO_SUB_LOCALHOST, std::size(CLIENT_HELLO_SUB_LOCALHOST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

    ASSERT_GT(bypass_upstream->connections.size(), bypass_before)
            << "Bypass must be used even if endpoint would have closed before receiving ClientHello";
    m_bypass_id = bypass_upstream->connections.back();

    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &m_bypass_id);
    ASSERT_EQ(m_fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED,
            m_fake_upstream->closing_connections.data());

    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
}

// Verifies that early_ack routes excluded wildcard domains to bypass without touching the endpoint,
// even when the endpoint is completely unreachable in the tunnel
TEST_F(ExternalSecureDnsEarlyAckTest, WildcardSiteUnreachableInTunnel) {
    m_client_id = vpn.listener_conn_id_generator.get();

    size_t redirect_before;
    size_t bypass_before;
    ASSERT_NO_FATAL_FAILURE(connect_via_fake_upstream(redirect_before, bypass_before));

    ClientRead read_event = {m_client_id, CLIENT_HELLO_SUB_LOCALHOST, std::size(CLIENT_HELLO_SUB_LOCALHOST), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

    ASSERT_GT(bypass_upstream->connections.size(), bypass_before)
            << "Excluded domain must use bypass_upstream even if endpoint is unreachable";
    ASSERT_NE(client_listener->connections[m_client_id].result, CCR_REJECT)
            << "Client must not be rejected when endpoint is unreachable for excluded domain";
    m_bypass_id = bypass_upstream->connections.back();

    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &m_bypass_id);
    ASSERT_EQ(m_fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED,
            m_fake_upstream->closing_connections.data());
}

// With early acknowledgement the fake upstream (which advertises every IP version) accepts a flow
// and the later migration to a real upstream has no availability check. Without a refusal inside
// complete_connect_request a browser sees an accepted connection that is then closed with no data
// and does not fall back from IPv6 to IPv4 (CONN-12). The decision depends only on which real
// upstream can carry the IP version, never on Kill Switch.
class EarlyAckIpv6ReachabilityTest : public TunnelTest {
public:
    TestFakeUpstream *m_fake_upstream = nullptr;

    void SetUp() override {
        TunnelTest::SetUp();
        vpn.exclusions_tcp_early_ack_enabled = true;
        vpn.kill_switch_on = true;
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
        src = SocketAddress("[fd01::2]:1000");
        dst = SocketAddress("[2001:db8::1]:443");
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        TunnelTest::TearDown();
    }

    void set_mode(VpnMode mode) {
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(mode, "*.localhost"));
    }

    void set_availability(IpVersionSet endpoint, IpVersionSet direct) {
        vpn.endpoint_upstream->update_ip_availability(endpoint);
        vpn.bypass_upstream->update_ip_availability(direct);
    }

    void request(uint64_t id) {
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
        std::optional<VpnConnectAction> action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, "app.exe", 1});
        ASSERT_NE(action, VPN_CA_FORCE_BYPASS);
        tun.complete_connect_request(id, action);
        run_event_loop_once();
    }

    void expect_refused_without_upstream_connection(uint64_t id) {
        ASSERT_NE(client_listener->connections.count(id), 0);
        ASSERT_EQ(client_listener->connections[id].result, CCR_UNREACH);
        ASSERT_TRUE(redirect_upstream->connections.empty());
        ASSERT_TRUE(bypass_upstream->connections.empty());
        ASSERT_FALSE(client_listener->connections[id].read_enabled);
    }
};

// The owner's capture: the endpoint carries no IPv6 and neither does the direct path.
TEST_F(EarlyAckIpv6ReachabilityTest, NothingCarriesIpv6IsRefusedAtOnce) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{1 << IPV4});
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
}

// A PC with native IPv6: the direct path has it, the endpoint does not. In General mode the default
// route is the endpoint, so the flow is refused at once (accepted cost: a direct-listed site that has
// only IPv6 addresses is refused over IPv6, as the existing suspect rule already does).
TEST_F(EarlyAckIpv6ReachabilityTest, GeneralModeEndpointWithoutIpv6IsRefused) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{}.set());
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
}

// In Selective mode the default route is the direct path, which carries IPv6: nothing to refuse.
TEST_F(EarlyAckIpv6ReachabilityTest, SelectiveModeDirectIpv6IsNotRefused) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_SELECTIVE));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{}.set());
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_EQ(client_listener->connections[id].result, CCR_PASS);
    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_TRUE(bypass_upstream->connections.empty());
}

TEST_F(EarlyAckIpv6ReachabilityTest, EndpointWithIpv6IsNotRefused) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{}.set(), IpVersionSet{1 << IPV4});
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_EQ(client_listener->connections[id].result, CCR_PASS);
    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_TRUE(bypass_upstream->connections.empty());
}

TEST_F(EarlyAckIpv6ReachabilityTest, Ipv4FlowIsUnchanged) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{1 << IPV4});
    src = SocketAddress("1.1.1.1:1000");
    dst = SocketAddress("1.1.1.2:443");
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_EQ(client_listener->connections[id].result, CCR_PASS);
    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_TRUE(bypass_upstream->connections.empty());
}

// R-06: the refusal depends on which upstream can carry the IP version, not on Kill Switch. With Kill
// Switch off the fork's IPv6 protection does not route global IPv6 into the tunnel, so this pins the
// rule rather than a common path.
TEST_F(EarlyAckIpv6ReachabilityTest, KillSwitchOffGivesSameRefusal) {
    vpn.kill_switch_on = false;
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{1 << IPV4});
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
}

// A refused flow is closed, never bypassed: a later read for the same id opens nothing anywhere.
TEST_F(EarlyAckIpv6ReachabilityTest, RefusedFlowCannotMigrateLater) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{1 << IPV4});
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(request(id));
    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));

    ClientRead read_event = {id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    run_event_loop_once();

    ASSERT_EQ(client_listener->connections[id].result, CCR_UNREACH);
    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_TRUE(bypass_upstream->connections.empty());
}

// A DNS answer of a direct-list name pointed at this IPv6 address, and the VPN server has no IPv6. The refusal is
// immediate, so a dual-stack site falls back to IPv4 instead of hanging on an accepted flow that ends with no data.
TEST_F(EarlyAckIpv6ReachabilityTest, DirectListSuspectIpv6WithoutEndpointIpv6IsRefused) {
    StatCapture capture;
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{}.set());
    vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), std::chrono::seconds(500));
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_rej"], 1u);
}

// An address rule that a "through the VPN" domain rule defers is a suspect too: the same immediate refusal, so the
// browser falls back to IPv4 at once.
TEST_F(EarlyAckIpv6ReachabilityTest, DeferredAddressRuleIpv6WithoutEndpointIpv6IsRefused) {
    StatCapture capture;
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "2001:db8::/32 !vpn.example.com"));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{}.set());
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_rej"], 1u);
}

// A plain address rule is an explicit direct route: it needs no endpoint IPv6 and is never counted as a refusal.
TEST_F(EarlyAckIpv6ReachabilityTest, DirectAddressRuleIpv6GoesDirect) {
    StatCapture capture;
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "2001:db8::/32"));
    set_availability(IpVersionSet{1 << IPV4}, IpVersionSet{}.set());
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));

    auto action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, "app.exe", 1});
    ASSERT_EQ(action, VPN_CA_FORCE_BYPASS);
    tun.complete_connect_request(id, action);
    run_event_loop_once();

    ASSERT_NE(client_listener->connections[id].result, CCR_UNREACH);
    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    ASSERT_TRUE(redirect_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_rej"], 0u);
}

// The direct-route counters of the "[DIRSTAT]" line (40.1 D-10, D-15). Each test drives the tunnel the way the
// existing fixtures do and reads the session total as the app would: the final [DIRSTAT] line.
static VpnConnection *find_client_connection(Tunnel &tun, uint64_t client_id) {
    khiter_t iter = kh_get(connections_by_id, tun.connections.by_client_id, client_id);
    return iter == kh_end(tun.connections.by_client_id) ? nullptr : kh_value(tun.connections.by_client_id, iter);
}

class DirStatTest : public TunnelTest {
public:
    StatCapture capture;
    TestFakeUpstream *m_fake_upstream = nullptr;

    void TearDown() override {
        if (m_fake_upstream != nullptr) {
            tun.fake_upstream->close_session();
            tun.fake_upstream->deinit();
        }
        TunnelTest::TearDown();
    }

    // The session total: print the final [DIRSTAT] line and parse it.
    std::map<std::string, uint64_t> stats() {
        capture.take();
        tun.print_stats(true);
        std::vector<std::string> lines = lines_with_tag(capture.take(), "[DIRSTAT]");
        EXPECT_EQ(lines.size(), 1u);
        return lines.empty() ? std::map<std::string, uint64_t>{} : parse_counters(lines.back(), "[DIRSTAT]");
    }

    static uint64_t time_bucket_total(std::map<std::string, uint64_t> s) {
        return s["t100"] + s["t300"] + s["t1000"] + s["t3000"] + s["tmax"];
    }

    // A flow forced to the direct path; returns the server-side id of its bypass connection.
    uint64_t request_direct_connection(uint64_t &client_id) {
        client_id = vpn.listener_conn_id_generator.get();
        raise_client_connection(client_id);
        auto action = tun.finalize_connect_action({client_id, VPN_CA_FORCE_BYPASS, "app.exe", 1});
        tun.complete_connect_request(client_id, action);
        run_event_loop_once();
        return bypass_upstream->connections.empty() ? NON_ID : bypass_upstream->connections.back();
    }

    // The steps of MigrationTest: a flow to an unknown address goes through the endpoint, its ClientHello names a
    // direct-list site, and the tunnel starts migrating it to the direct path. `to` is the flow's destination.
    void start_migration(std::string_view to, uint64_t &client_id, uint64_t &bypass_id) {
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));
        dst = SocketAddress(to);
        client_id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

        size_t size_before = redirect_upstream->connections.size();
        auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
        tun.complete_connect_request(client_id, action);
        ASSERT_GT(redirect_upstream->connections.size(), size_before);
        uint64_t redirect_id = redirect_upstream->connections.back();
        tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);

        size_before = bypass_upstream->connections.size();
        ClientRead read_event = {client_id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        ASSERT_GT(bypass_upstream->connections.size(), size_before);
        bypass_id = bypass_upstream->connections.back();
    }

    // The fixture of EarlyAckIpv6ReachabilityTest: the fake upstream accepts every flow, a real upstream decides later.
    void enable_early_ack() {
        vpn.exclusions_tcp_early_ack_enabled = true;
        vpn.kill_switch_on = true;
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
    }
};

TEST_F(DirStatTest, PlainDirectConnectErrorCountsDcBad) {
    uint64_t client_id = NON_ID;
    uint64_t server_id = request_direct_connection(client_id);
    ASSERT_NE(server_id, NON_ID);

    ServerError err = {server_id, {ag::utils::AG_ECONNREFUSED, "refused"}};
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_ERROR, &err);

    auto s = stats();
    EXPECT_EQ(s["dc_bad"], 1u);
    EXPECT_EQ(s["dc_ok"], 0u);
    EXPECT_EQ(time_bucket_total(s), 1u) << "one time bucket per direct connect outcome";
}

TEST_F(DirStatTest, DirectConnectOpenedAddsOneTimeBucket) {
    uint64_t client_id = NON_ID;
    uint64_t server_id = request_direct_connection(client_id);
    ASSERT_NE(server_id, NON_ID);
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);

    auto s = stats();
    EXPECT_EQ(s["dc_ok"], 1u);
    EXPECT_EQ(time_bucket_total(s), 1u);
}

TEST_F(DirStatTest, MigrationToDirectCountsOkAndBad) {
    uint64_t client_id = NON_ID;
    uint64_t bypass_id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_migration("1.1.1.2:443", client_id, bypass_id));
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &bypass_id);

    uint64_t second_client_id = NON_ID;
    uint64_t second_bypass_id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_migration("1.1.1.3:443", second_client_id, second_bypass_id));
    ServerError err = {second_bypass_id, {ag::utils::AG_ECONNREFUSED, "refused"}};
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_ERROR, &err);

    auto s = stats();
    EXPECT_EQ(s["mg_ok"], 1u);
    EXPECT_EQ(s["mg_bad"], 1u);
    EXPECT_EQ(s["mg_bad_slow"], 0u);
    EXPECT_EQ(s["dc_ok"], 0u) << "a migration is not a plain direct connect";
    EXPECT_EQ(s["dc_bad"], 0u);
    EXPECT_EQ(time_bucket_total(s), 2u);
}

// EC-24: a direct connect that fails only after seconds is the signature of a stalled direct path.
TEST_F(DirStatTest, SlowMigrationFailureCountsMgBadSlow) {
    uint64_t client_id = NON_ID;
    uint64_t bypass_id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_migration("1.1.1.2:443", client_id, bypass_id));
    VpnConnection *source = find_client_connection(tun, client_id);
    ASSERT_NE(source, nullptr);
    source->requested_at = std::chrono::high_resolution_clock::now() - std::chrono::seconds(4);

    ServerError err = {bypass_id, {ag::utils::AG_ETIMEDOUT, "timed out"}};
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_ERROR, &err);

    auto s = stats();
    EXPECT_EQ(s["mg_bad"], 1u);
    EXPECT_EQ(s["mg_bad_slow"], 1u);
    EXPECT_EQ(s["tmax"], 1u);
}

TEST_F(DirStatTest, DirectConnectWithNoReplyCountsDcNoreply) {
    uint64_t client_id = NON_ID;
    uint64_t server_id = request_direct_connection(client_id);
    ASSERT_NE(server_id, NON_ID);
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
    EXPECT_EQ(stats()["dc_noreply"], 0u) << "an open connection is not counted until it closes";

    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_CLOSED, &client_id);

    auto s = stats();
    EXPECT_EQ(s["dc_ok"], 1u);
    EXPECT_EQ(s["dc_noreply"], 1u);
}

TEST_F(DirStatTest, DirectConnectThatGotDataIsNotNoreply) {
    uint64_t client_id = NON_ID;
    uint64_t server_id = request_direct_connection(client_id);
    ASSERT_NE(server_id, NON_ID);
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
    VpnConnection *conn = find_client_connection(tun, client_id);
    ASSERT_NE(conn, nullptr);
    conn->incoming_bytes = 10;

    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_CLOSED, &client_id);

    EXPECT_EQ(stats()["dc_noreply"], 0u);
}

TEST_F(DirStatTest, EarlyAckIpv6RefusalCountsV6Rej) {
    ASSERT_NO_FATAL_FAILURE(enable_early_ack());
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "*.localhost"));
    vpn.endpoint_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    vpn.bypass_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    src = SocketAddress("[fd01::2]:1000");
    dst = SocketAddress("[2001:db8::1]:443");
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
    auto action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, "app.exe", 1});
    tun.complete_connect_request(id, action);
    run_event_loop_once();

    ASSERT_EQ(client_listener->connections[id].result, CCR_UNREACH);
    EXPECT_EQ(stats()["v6_rej"], 1u);
}

// EC-35 pin: an explicitly direct IPv6 flow needs no endpoint IPv6 and is not a refusal.
TEST_F(DirStatTest, ExplicitDirectIpv6LeavesV6RejZero) {
    src = SocketAddress("[fd01::2]:1000");
    dst = SocketAddress("[2001:db8::1]:443");
    vpn.endpoint_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    vpn.bypass_upstream->update_ip_availability(IpVersionSet{}.set());
    uint64_t client_id = NON_ID;
    ASSERT_NE(request_direct_connection(client_id), NON_ID);

    EXPECT_EQ(stats()["v6_rej"], 0u);
}

TEST_F(DirStatTest, TagCacheDirectHitCounts) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));
    // A first flow whose name is unknown is no tag-cache hit.
    uint64_t first = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(first));
    tun.finalize_connect_action({first, VPN_CA_DEFAULT, "app.exe", 1});
    EXPECT_EQ(stats()["tag_direct"], 0u);

    // The name of a direct-list site was resolved for this address and program: the next flow goes direct at once.
    vpn.domain_filter.add_resolved_tag({std::get<SocketAddress>(dst), "app.exe"}, "localhost");
    uint64_t second = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(second));
    auto action = tun.finalize_connect_action({second, VPN_CA_DEFAULT, "app.exe", 1});
    ASSERT_EQ(action, VPN_CA_FORCE_BYPASS);
    tun.complete_connect_request(second, action);
    run_event_loop_once();

    EXPECT_EQ(stats()["tag_direct"], 1u);
    EXPECT_EQ(bypass_upstream->connections.size(), 1u) << "no scan: the connection opens directly";
}

TEST_F(DirStatTest, NamelessFlowCounts) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
    auto action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, "app.exe", 1});
    ASSERT_NE(action, VPN_CA_FORCE_BYPASS);
    tun.complete_connect_request(id, action);
    run_event_loop_once();
    ASSERT_EQ(redirect_upstream->connections.size(), 1u);
    uint64_t redirect_id = redirect_upstream->connections.back();
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);

    // Bytes that are neither TLS nor HTTP: the extractor gives up and the flow has no name and no suspect flag.
    static constexpr uint8_t PAYLOAD[] = {0x00, 0x01, 0x02, 0x03, 0xDE, 0xAD, 0xBE, 0xEF};
    ClientRead read_event = {id, PAYLOAD, std::size(PAYLOAD), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

    EXPECT_EQ(stats()["noname"], 1u);
}

// Verifies that a ClientHello split across several packets is buffered on the fake connection and the
// exclusion is detected once the SNI arrives, instead of falling back to the default upstream.
TEST_F(ExternalSecureDnsEarlyAckTest, WildcardSiteSplitClientHello) {
    m_client_id = vpn.listener_conn_id_generator.get();

    size_t redirect_before;
    size_t bypass_before;
    ASSERT_NO_FATAL_FAILURE(connect_via_fake_upstream(redirect_before, bypass_before));

    // The fragment is too short for the TLS record header, so the parser asks for more data.
    static constexpr size_t FIRST_FRAGMENT_SIZE = 3;
    ClientRead first_fragment = {m_client_id, CLIENT_HELLO_SUB_LOCALHOST, FIRST_FRAGMENT_SIZE, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &first_fragment);
    ASSERT_EQ(first_fragment.result, static_cast<int>(FIRST_FRAGMENT_SIZE));
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled)
            << "A pending domain lookup must not switch the upstream";
    ASSERT_EQ(redirect_upstream->connections.size(), redirect_before);
    ASSERT_EQ(bypass_upstream->connections.size(), bypass_before);

    // The rest completes the ClientHello; SNI=sub.localhost matches *.localhost.
    size_t second_fragment_size = std::size(CLIENT_HELLO_SUB_LOCALHOST) - FIRST_FRAGMENT_SIZE;
    ClientRead second_fragment = {
            m_client_id, CLIENT_HELLO_SUB_LOCALHOST + FIRST_FRAGMENT_SIZE, second_fragment_size, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &second_fragment);
    ASSERT_EQ(second_fragment.result, 0) << "Buffer pointer must not be slid";
    ASSERT_GT(bypass_upstream->connections.size(), bypass_before);
    m_bypass_id = bypass_upstream->connections.back();

    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &m_bypass_id);
    ASSERT_EQ(m_fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED,
            m_fake_upstream->closing_connections.data());
    run_event_loop_once();
    ASSERT_EQ(bypass_upstream->total_sent, FIRST_FRAGMENT_SIZE) << "The buffered fragment must be forwarded";
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);

    // The listener retries the unconsumed tail; it must reach the bypass upstream untouched.
    ClientRead retransmit_event = {
            m_client_id, CLIENT_HELLO_SUB_LOCALHOST + FIRST_FRAGMENT_SIZE, second_fragment_size, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &retransmit_event);
    ASSERT_EQ(retransmit_event.result, static_cast<int>(second_fragment_size));
    ASSERT_EQ(bypass_upstream->total_sent, std::size(CLIENT_HELLO_SUB_LOCALHOST));
}

// Builds a minimal TLS ClientHello record. `sni` is placed into the server_name extension;
// `std::nullopt` builds a ClientHello without the extension at all.
static std::vector<uint8_t> make_tls_client_hello(std::optional<std::string_view> sni) {
    const auto append_uint = [](std::vector<uint8_t> &out, size_t value, size_t size) {
        for (size_t i = size; i > 0; --i) {
            out.push_back(static_cast<uint8_t>(value >> ((i - 1) * 8)));
        }
    };

    std::vector<uint8_t> extensions;
    if (sni.has_value()) {
        append_uint(extensions, 0, 2);               // extension type: server_name
        append_uint(extensions, 5 + sni->size(), 2); // extension data length
        append_uint(extensions, 3 + sni->size(), 2); // server_name_list length
        extensions.push_back(0);                     // name type: host_name
        append_uint(extensions, sni->size(), 2);     // host name length
        extensions.insert(extensions.end(), sni->begin(), sni->end());
    }

    std::vector<uint8_t> body;
    body.push_back(0x03); // legacy_version: TLS 1.2
    body.push_back(0x03);
    body.insert(body.end(), 32, static_cast<uint8_t>(0xA1)); // client random, its value is irrelevant for the parser
    body.push_back(0);                                       // session id length
    append_uint(body, 2, 2);                                 // cipher suites length
    body.push_back(0x13);                                    // TLS_AES_128_GCM_SHA256
    body.push_back(0x01);
    body.push_back(1); // compression methods length
    body.push_back(0); // null compression
    append_uint(body, extensions.size(), 2);
    body.insert(body.end(), extensions.begin(), extensions.end());

    std::vector<uint8_t> handshake = {0x01}; // client_hello
    append_uint(handshake, body.size(), 3);
    handshake.insert(handshake.end(), body.begin(), body.end());

    std::vector<uint8_t> record = {0x16, 0x03, 0x01}; // handshake, TLS 1.0 record version
    append_uint(record, handshake.size(), 2);
    record.insert(record.end(), handshake.begin(), handshake.end());
    return record;
}

static std::vector<uint8_t> string_to_bytes(std::string_view str) {
    return {str.begin(), str.end()};
}

// A TDLA_PASS on a connection that is not the fake one must be forwarded to the current upstream
// without switching: the lookup has not learned anything that would justify another route.
TEST_F(ExternalSecureDnsTest, PassIsForwardedWithoutSwitch) {
    ASSERT_NO_FATAL_FAILURE(connect_to_endpoint());

    std::vector<uint8_t> payload = make_tls_client_hello(std::nullopt);
    ClientRead read_event = {m_client_id, payload.data(), payload.size(), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(read_event.result, static_cast<int>(payload.size()));
    ASSERT_EQ(redirect_upstream->total_sent, payload.size());
    ASSERT_TRUE(bypass_upstream->connections.empty()) << "A pending lookup must not switch the upstream";
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
}

// A multi-packet lookup on a non-fake connection buffers the fragments until the lookup budget is
// exhausted, then forwards the buffered prefix and the current packet to the current upstream.
TEST_F(ExternalSecureDnsTest, WantMoreIsForwardedWithoutSwitch) {
    ASSERT_NO_FATAL_FAILURE(connect_to_endpoint());

    static constexpr size_t BUFFERED_FRAGMENTS = 3; // matches MAX_LOOKUP_ATTEMPTS in tunnel.cpp
    std::vector<uint8_t> payload = make_tls_client_hello(std::nullopt);
    ASSERT_GT(payload.size(), BUFFERED_FRAGMENTS + 1);

    // Each fragment is too short for the TLS record header, so the parser keeps asking for more.
    for (size_t i = 0; i < BUFFERED_FRAGMENTS; ++i) {
        ClientRead read_event = {m_client_id, payload.data() + i, 1, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        ASSERT_EQ(read_event.result, 1);
        ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
        ASSERT_EQ(redirect_upstream->total_sent, 0) << "Nothing may be sent while the lookup is pending";
        ASSERT_TRUE(bypass_upstream->connections.empty());
    }

    // The fragment that exceeds the budget is sent together with the buffered prefix.
    ClientRead over_budget_event = {m_client_id, payload.data() + BUFFERED_FRAGMENTS, 1, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &over_budget_event);
    ASSERT_EQ(over_budget_event.result, 1);
    ASSERT_EQ(redirect_upstream->total_sent, BUFFERED_FRAGMENTS + 1);
    ASSERT_TRUE(bypass_upstream->connections.empty());

    // The rest completes the ClientHello and is forwarded to the same upstream.
    size_t rest_size = payload.size() - (BUFFERED_FRAGMENTS + 1);
    ClientRead rest_event = {m_client_id, payload.data() + BUFFERED_FRAGMENTS + 1, rest_size, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &rest_event);
    ASSERT_EQ(rest_event.result, static_cast<int>(rest_size));
    ASSERT_EQ(redirect_upstream->total_sent, payload.size());
    ASSERT_TRUE(bypass_upstream->connections.empty());
}

// TLS ServerHello and Certificate records. The certificate is a self-signed test certificate with
// CN=excluded.example; the private key was discarded after generating it.
static constexpr uint8_t SERVER_HELLO_RECORD[] = {0x16, 0x03, 0x03, 0x00, 0x2C, 0x02, 0x00, 0x00, 0x28, 0x03, 0x03,
        0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA,
        0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0x00, 0xC0, 0x2F, 0x00,
        0x00, 0x00};

static constexpr uint8_t SERVER_CERT_RECORD[] = {0x16, 0x03, 0x03, 0x01, 0x9A, 0x0B, 0x00, 0x01, 0x96, 0x00, 0x01, 0x93,
        0x00, 0x01, 0x90, 0x30, 0x82, 0x01, 0x8C, 0x30, 0x82, 0x01, 0x31, 0xA0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x6B, 0x7B, 0x7D, 0x67, 0x29, 0x5E, 0x62, 0x2D, 0x3E, 0x38, 0xA7, 0x33, 0xB5, 0x70, 0xCF, 0x9D, 0xA1, 0x5B,
        0xE9, 0x0C, 0x30, 0x0A, 0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02, 0x30, 0x1B, 0x31, 0x19,
        0x30, 0x17, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0C, 0x10, 0x65, 0x78, 0x63, 0x6C, 0x75, 0x64, 0x65, 0x64, 0x2E,
        0x65, 0x78, 0x61, 0x6D, 0x70, 0x6C, 0x65, 0x30, 0x1E, 0x17, 0x0D, 0x32, 0x36, 0x31, 0x31, 0x31, 0x37, 0x31,
        0x36, 0x33, 0x31, 0x34, 0x36, 0x5A, 0x17, 0x0D, 0x33, 0x36, 0x31, 0x31, 0x31, 0x34, 0x31, 0x36, 0x33, 0x31,
        0x34, 0x36, 0x5A, 0x30, 0x1B, 0x31, 0x19, 0x30, 0x17, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0C, 0x10, 0x65, 0x78,
        0x63, 0x6C, 0x75, 0x64, 0x65, 0x64, 0x2E, 0x65, 0x78, 0x61, 0x6D, 0x70, 0x6C, 0x65, 0x30, 0x59, 0x30, 0x13,
        0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01, 0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01,
        0x07, 0x03, 0x42, 0x00, 0x04, 0x54, 0xDA, 0xF6, 0x57, 0x0D, 0x98, 0x56, 0x8D, 0xD4, 0x9B, 0x2E, 0xBB, 0xAD,
        0x95, 0x8A, 0x4D, 0x41, 0xE3, 0x4C, 0xA6, 0x82, 0xA0, 0x4C, 0xD6, 0xE8, 0x50, 0x79, 0xE9, 0xBF, 0x3E, 0x0D,
        0x17, 0xF9, 0xD0, 0xD4, 0xB2, 0x7F, 0x24, 0x20, 0xB4, 0xF8, 0x5A, 0xD9, 0x6A, 0xCC, 0x2D, 0xD5, 0x4E, 0x3F,
        0xEE, 0x9E, 0xFD, 0x54, 0xAC, 0x39, 0x3F, 0x74, 0xC4, 0x51, 0x06, 0xAE, 0x0C, 0x58, 0x15, 0xA3, 0x53, 0x30,
        0x51, 0x30, 0x1D, 0x06, 0x03, 0x55, 0x1D, 0x0E, 0x04, 0x16, 0x04, 0x14, 0x6C, 0xB5, 0x5C, 0x16, 0xC5, 0x45,
        0x3B, 0xC6, 0x5D, 0xA5, 0xBA, 0x13, 0xE7, 0x16, 0xAA, 0x6F, 0xED, 0x75, 0x3D, 0xD7, 0x30, 0x1F, 0x06, 0x03,
        0x55, 0x1D, 0x23, 0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0x6C, 0xB5, 0x5C, 0x16, 0xC5, 0x45, 0x3B, 0xC6, 0x5D,
        0xA5, 0xBA, 0x13, 0xE7, 0x16, 0xAA, 0x6F, 0xED, 0x75, 0x3D, 0xD7, 0x30, 0x0F, 0x06, 0x03, 0x55, 0x1D, 0x13,
        0x01, 0x01, 0xFF, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xFF, 0x30, 0x0A, 0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE,
        0x3D, 0x04, 0x03, 0x02, 0x03, 0x49, 0x00, 0x30, 0x46, 0x02, 0x21, 0x00, 0x98, 0x64, 0xC4, 0x10, 0x50, 0x35,
        0x19, 0xCA, 0xED, 0xC7, 0xE7, 0x2E, 0x23, 0xB4, 0x86, 0xD4, 0xC3, 0xFB, 0x22, 0x58, 0x41, 0x6F, 0xE2, 0x0A,
        0x06, 0x9A, 0x8C, 0x4F, 0x55, 0x54, 0x19, 0xC3, 0x02, 0x21, 0x00, 0xC9, 0x91, 0x42, 0x13, 0x00, 0xF3, 0x23,
        0x13, 0xB6, 0x85, 0x28, 0x14, 0x7E, 0xEB, 0x1D, 0x21, 0xB5, 0x3F, 0xFD, 0xBC, 0x18, 0xF0, 0xE0, 0x95, 0x06,
        0xE5, 0xF4, 0x1E, 0x0C, 0xFD, 0x89, 0x3F};

// The lookup can discover the destination domain from the server certificate when the ClientHello
// has no SNI. Discovering an exclusion this way cannot migrate the connection: the client's bytes
// have already been forwarded to the current upstream. The connection must be closed, and the
// discovered tag must route the next connection to the same destination accordingly.
TEST_F(ExternalSecureDnsTest, IncomingExclusionClosesConnection) {
    static constexpr std::string_view EXCLUDED_DOMAIN = "excluded.example";
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, EXCLUDED_DOMAIN));
    ASSERT_NO_FATAL_FAILURE(connect_to_endpoint());

    std::vector<uint8_t> client_hello = make_tls_client_hello(std::nullopt);
    ClientRead client_read = {m_client_id, client_hello.data(), client_hello.size(), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &client_read);
    ASSERT_EQ(client_read.result, static_cast<int>(client_hello.size()));

    std::vector<uint8_t> server_handshake(std::begin(SERVER_HELLO_RECORD), std::end(SERVER_HELLO_RECORD));
    server_handshake.insert(server_handshake.end(), std::begin(SERVER_CERT_RECORD), std::end(SERVER_CERT_RECORD));
    ServerReadEvent server_read = {m_redirect_id, server_handshake.data(), server_handshake.size(), 0};
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_READ, &server_read);

    ASSERT_EQ(client_listener->connections.count(m_client_id), 0) << "The connection must be closed, not migrated";
    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_TRUE(bypass_upstream->connections.empty()) << "The server-side discovery must not switch the upstream";

    DomainFilterMatchResult match = vpn.domain_filter.match_tag({std::get<SocketAddress>(dst), "app"});
    ASSERT_EQ(match.status, DFMS_EXCLUSION) << "The discovered domain must be remembered for future connections";
    ASSERT_EQ(match.domain, EXCLUDED_DOMAIN);

    m_client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(m_client_id));
    std::optional<VpnConnectAction> action = tun.finalize_connect_action({m_client_id, VPN_CA_DEFAULT, "app", 1});
    ASSERT_EQ(action, VPN_CA_FORCE_BYPASS) << "The next connection must be routed according to the exclusion";
}

enum class DomainDetectionFailure {
    NON_TLS_NON_HTTP,
    MISSING_SNI,
    INVALID_SNI,
    EMPTY_SNI,
    MISSING_HOST,
    INVALID_HOST,
    EMPTY_HOST,
};

// An SNI with a control character and a Host header with one must be rejected as a domain name.
static constexpr std::string_view INVALID_SNI_HOST = "\x01invalid.example";
static constexpr std::string_view MISSING_HOST_HTTP_REQUEST = "GET / HTTP/1.1\r\nAccept: text/html\r\n\r\n";
static constexpr std::string_view INVALID_HOST_HTTP_REQUEST = "GET / HTTP/1.1\r\nHost: exam\x01ple.com\r\n\r\n";
static constexpr std::string_view EMPTY_HOST_HTTP_REQUEST = "GET / HTTP/1.1\r\nHost:\r\n\r\n";

// Builds a first packet from which the domain extractor cannot determine a domain name.
static std::vector<uint8_t> make_domain_detection_failure_payload(DomainDetectionFailure failure) {
    switch (failure) {
    case DomainDetectionFailure::NON_TLS_NON_HTTP:
        return {0x00, 0x01, 0x02, 0x03, 0xDE, 0xAD, 0xBE, 0xEF};
    case DomainDetectionFailure::MISSING_SNI:
        return make_tls_client_hello(std::nullopt);
    case DomainDetectionFailure::INVALID_SNI:
        return make_tls_client_hello(INVALID_SNI_HOST);
    case DomainDetectionFailure::EMPTY_SNI:
        return make_tls_client_hello("");
    case DomainDetectionFailure::MISSING_HOST:
        return string_to_bytes(MISSING_HOST_HTTP_REQUEST);
    case DomainDetectionFailure::INVALID_HOST:
        return string_to_bytes(INVALID_HOST_HTTP_REQUEST);
    case DomainDetectionFailure::EMPTY_HOST:
        return string_to_bytes(EMPTY_HOST_HTTP_REQUEST);
    }
    return {};
}

struct DomainDetectionFailureSample {
    DomainDetectionFailure failure;
    const char *name;
};

static constexpr DomainDetectionFailureSample DOMAIN_DETECTION_FAILURE_SAMPLES[] = {
        {DomainDetectionFailure::NON_TLS_NON_HTTP, "non_tls_non_http"},
        {DomainDetectionFailure::MISSING_SNI, "missing_sni"},
        {DomainDetectionFailure::INVALID_SNI, "invalid_sni"},
        {DomainDetectionFailure::EMPTY_SNI, "empty_sni"},
        {DomainDetectionFailure::MISSING_HOST, "missing_host"},
        {DomainDetectionFailure::INVALID_HOST, "invalid_host"},
        {DomainDetectionFailure::EMPTY_HOST, "empty_host"},
};

struct DomainDetectionFailureTestParams {
    bool early_ack;
    VpnMode mode;
    DomainDetectionFailure failure;
    const char *failure_name;
};

static std::vector<DomainDetectionFailureTestParams> make_domain_detection_failure_test_params() {
    std::vector<DomainDetectionFailureTestParams> params;
    for (bool early_ack : {false, true}) {
        for (VpnMode mode : {VPN_MODE_GENERAL, VPN_MODE_SELECTIVE}) {
            for (const DomainDetectionFailureSample &sample : DOMAIN_DETECTION_FAILURE_SAMPLES) {
                params.push_back({early_ack, mode, sample.failure, sample.name});
            }
        }
    }
    return params;
}

static std::string domain_detection_failure_test_name(
        const testing::TestParamInfo<DomainDetectionFailureTestParams> &info) {
    return AG_FMT("{}_{}_{}", info.param.early_ack ? "early_ack" : "no_early_ack",
            info.param.mode == VPN_MODE_GENERAL ? "general" : "selective", info.param.failure_name);
}

// When the domain cannot be determined, the destination cannot be matched against the exclusions,
// so the connection must be routed the default way for the VPN mode: through the VPN endpoint in
// general mode and directly to the destination in selective mode.
class DomainDetectionFailureTest : public TunnelTest,
                                   public testing::WithParamInterface<DomainDetectionFailureTestParams> {
public:
    uint64_t m_client_id = NON_ID;
    TestFakeUpstream *m_fake_upstream = nullptr;

    void SetUp() override {
        TunnelTest::SetUp();
        const DomainDetectionFailureTestParams &params = GetParam();
        vpn.exclusions_tcp_early_ack_enabled = params.early_ack;
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(params.mode, "excluded.example"));
        if (!params.early_ack) {
            // With early ACK off, only an address suspected of being an exclusion goes through the fake upstream.
            vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), std::chrono::seconds(60));
        }
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        TunnelTest::TearDown();
    }

    // Opens a connection and drives it through the fake upstream until the client can send data.
    void open_connection_via_fake_upstream() {
        m_client_id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(m_client_id));

        std::optional<VpnConnectAction> action = tun.finalize_connect_action({m_client_id, VPN_CA_DEFAULT, "app", 1});
        size_t redirect_before = redirect_upstream->connections.size();
        size_t bypass_before = bypass_upstream->connections.size();
        tun.complete_connect_request(m_client_id, action);
        run_event_loop_once();

        ASSERT_EQ(redirect_upstream->connections.size(), redirect_before)
                << "The endpoint must not be contacted before the domain is known";
        ASSERT_EQ(bypass_upstream->connections.size(), bypass_before)
                << "The bypass upstream must not be contacted before the domain is known";
        ASSERT_EQ(client_listener->connections[m_client_id].result, CCR_PASS);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &m_client_id);
        ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);
    }
};

TEST_P(DomainDetectionFailureTest, RoutesToModeDefaultUpstream) {
    const DomainDetectionFailureTestParams &params = GetParam();
    ASSERT_NO_FATAL_FAILURE(open_connection_via_fake_upstream());

    std::vector<uint8_t> payload = make_domain_detection_failure_payload(params.failure);
    ClientRead read_event = {m_client_id, payload.data(), payload.size(), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(read_event.result, 0) << "The packet must be buffered until the upstream is switched";

    // Fork rule: when the extractor gives up on an exclusion suspect (unparsable data, a bad SNI, a bad
    // or missing Host), the connection goes through the VPN in both modes (`pass_through_domain_lookup`,
    // as for non-scannable ports). A well-formed ClientHello without a usable SNI and every early-ACK
    // case, where the address is not a suspect, fall back to the mode default (direct in selective).
    const bool extractor_gives_up = params.failure != DomainDetectionFailure::MISSING_SNI
            && params.failure != DomainDetectionFailure::EMPTY_SNI;
    const bool expect_bypass = params.mode == VPN_MODE_SELECTIVE && (params.early_ack || !extractor_gives_up);
    std::shared_ptr<TestUpstream> &target = expect_bypass ? bypass_upstream : redirect_upstream;
    std::shared_ptr<TestUpstream> &other = expect_bypass ? redirect_upstream : bypass_upstream;
    ASSERT_EQ(target->connections.size(), 1)
            << "With no domain detected, the connection must be routed "
            << (expect_bypass ? "directly to the destination" : "through the VPN endpoint");
    ASSERT_TRUE(other->connections.empty()) << "The other upstream must not be used";
    uint64_t target_id = target->connections.back();

    tun.upstream_handler(target, SERVER_EVENT_CONNECTION_OPENED, &target_id);
    ASSERT_EQ(m_fake_upstream->closing_connections.size(), 1) << "The fake connection must be closed after the switch";
    tun.fake_upstream->handler.func(tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED,
            m_fake_upstream->closing_connections.data());
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);

    // The retransmitted packet must be sent to the selected upstream as is, without another lookup.
    ClientRead retransmit_event = {m_client_id, payload.data(), payload.size(), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &retransmit_event);
    ASSERT_EQ(retransmit_event.result, static_cast<int>(payload.size()));
    ASSERT_EQ(target->last_send, payload.size());
}

// A domain lookup may need more than one packet. While the lookup is pending, the fake connection
// must keep buffering the fragments instead of migrating to the default upstream. Only the fragment
// that exceeds the lookup budget may start the migration.
// Shares the fixture above: only the early-ACK and mode dimensions matter here, the "failure" is
// always a ClientHello split into several packets.
class MultiPacketLookupTest : public DomainDetectionFailureTest {};

TEST_P(MultiPacketLookupTest, DoesNotMigratePrematurely) {
    ASSERT_NO_FATAL_FAILURE(open_connection_via_fake_upstream());

    // Each fragment is too short for the TLS record header, so the parser keeps asking for more data.
    static constexpr size_t FRAGMENT_SIZE = 1;
    // Matches `MAX_LOOKUP_ATTEMPTS` in `Tunnel::listener_handler()`.
    static constexpr size_t MAX_BUFFERED_FRAGMENTS = 3;

    size_t redirect_before = redirect_upstream->connections.size();
    size_t bypass_before = bypass_upstream->connections.size();
    for (size_t i = 0; i < MAX_BUFFERED_FRAGMENTS; ++i) {
        ClientRead read_event = {m_client_id, CLIENT_HELLO + i * FRAGMENT_SIZE, FRAGMENT_SIZE, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        ASSERT_EQ(read_event.result, static_cast<int>(FRAGMENT_SIZE))
                << "The fragment must be buffered while the domain lookup is pending";
        ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled)
                << "A pending domain lookup must not switch the upstream";
        ASSERT_EQ(redirect_upstream->connections.size(), redirect_before);
        ASSERT_EQ(bypass_upstream->connections.size(), bypass_before);
    }

    // The next fragment exceeds the lookup budget: the connection switches to the mode default
    // upstream and the fragment itself is left for retransmission.
    size_t consumed = MAX_BUFFERED_FRAGMENTS * FRAGMENT_SIZE;
    ClientRead over_budget_event = {m_client_id, CLIENT_HELLO + consumed, FRAGMENT_SIZE, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &over_budget_event);
    ASSERT_EQ(over_budget_event.result, 0) << "The fragment that exceeded the budget must not be consumed";

    const bool expect_bypass = GetParam().mode == VPN_MODE_SELECTIVE;
    std::shared_ptr<TestUpstream> &target = expect_bypass ? bypass_upstream : redirect_upstream;
    std::shared_ptr<TestUpstream> &other = expect_bypass ? redirect_upstream : bypass_upstream;
    ASSERT_EQ(target->connections.size(), 1) << "The buffered lookup must fall back to the mode default upstream";
    ASSERT_TRUE(other->connections.empty()) << "The other upstream must not be used";

    uint64_t target_id = target->connections.back();
    tun.upstream_handler(target, SERVER_EVENT_CONNECTION_OPENED, &target_id);
    ASSERT_EQ(m_fake_upstream->closing_connections.size(), 1) << "The fake connection must be closed after the switch";
    tun.fake_upstream->handler.func(tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED,
            m_fake_upstream->closing_connections.data());
    run_event_loop_once();
    ASSERT_EQ(target->total_sent, consumed) << "The buffered fragments must be sent to the new upstream";
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);

    // The listener retries the unconsumed tail; it must be sent to the selected upstream as is.
    size_t rest_size = std::size(CLIENT_HELLO) - consumed;
    ClientRead retransmit_event = {m_client_id, CLIENT_HELLO + consumed, rest_size, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &retransmit_event);
    ASSERT_EQ(retransmit_event.result, static_cast<int>(rest_size));
    ASSERT_EQ(target->total_sent, std::size(CLIENT_HELLO));
}

// A ClientHello without SNI split into fragments: the pending fragments are buffered, then the rest
// completes the ClientHello and yields TDLA_PASS. The fake connection must switch to the mode default
// upstream immediately, without waiting for the lookup budget to run out.
TEST_P(MultiPacketLookupTest, PassAfterBufferedFragments) {
    ASSERT_NO_FATAL_FAILURE(open_connection_via_fake_upstream());

    // The first fragment is too short for the TLS record header, so the parser asks for more data.
    static constexpr size_t FIRST_FRAGMENT_SIZE = 3;
    std::vector<uint8_t> client_hello = make_tls_client_hello(std::nullopt);
    ASSERT_GT(client_hello.size(), FIRST_FRAGMENT_SIZE);

    ClientRead first_fragment = {m_client_id, client_hello.data(), FIRST_FRAGMENT_SIZE, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &first_fragment);
    ASSERT_EQ(first_fragment.result, static_cast<int>(FIRST_FRAGMENT_SIZE));
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled)
            << "A pending domain lookup must not switch the upstream";
    ASSERT_TRUE(redirect_upstream->connections.empty());
    ASSERT_TRUE(bypass_upstream->connections.empty());

    size_t rest_size = client_hello.size() - FIRST_FRAGMENT_SIZE;
    ClientRead rest = {m_client_id, client_hello.data() + FIRST_FRAGMENT_SIZE, rest_size, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &rest);
    ASSERT_EQ(rest.result, 0) << "TDLA_PASS must switch the upstream, so the packet is left for retransmission";

    const bool expect_bypass = GetParam().mode == VPN_MODE_SELECTIVE;
    std::shared_ptr<TestUpstream> &target = expect_bypass ? bypass_upstream : redirect_upstream;
    std::shared_ptr<TestUpstream> &other = expect_bypass ? redirect_upstream : bypass_upstream;
    ASSERT_EQ(target->connections.size(), 1) << "The lookup must fall back to the mode default upstream";
    ASSERT_TRUE(other->connections.empty());

    uint64_t target_id = target->connections.back();
    tun.upstream_handler(target, SERVER_EVENT_CONNECTION_OPENED, &target_id);
    ASSERT_EQ(m_fake_upstream->closing_connections.size(), 1);
    tun.fake_upstream->handler.func(tun.fake_upstream->handler.arg, SERVER_EVENT_CONNECTION_CLOSED,
            m_fake_upstream->closing_connections.data());
    run_event_loop_once();
    ASSERT_EQ(target->total_sent, FIRST_FRAGMENT_SIZE) << "The buffered prefix must be replayed";
    ASSERT_TRUE(client_listener->connections[m_client_id].read_enabled);

    ClientRead retransmit_event = {m_client_id, client_hello.data() + FIRST_FRAGMENT_SIZE, rest_size, 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &retransmit_event);
    ASSERT_EQ(retransmit_event.result, static_cast<int>(rest_size));
    ASSERT_EQ(target->total_sent, client_hello.size());
}

INSTANTIATE_TEST_SUITE_P(Tunnel, DomainDetectionFailureTest,
        testing::ValuesIn(make_domain_detection_failure_test_params()), domain_detection_failure_test_name);

static std::vector<DomainDetectionFailureTestParams> make_multi_packet_lookup_test_params() {
    std::vector<DomainDetectionFailureTestParams> params;
    for (bool early_ack : {false, true}) {
        for (VpnMode mode : {VPN_MODE_GENERAL, VPN_MODE_SELECTIVE}) {
            params.push_back({early_ack, mode, DomainDetectionFailure::NON_TLS_NON_HTTP, "multi_packet"});
        }
    }
    return params;
}

INSTANTIATE_TEST_SUITE_P(Tunnel, MultiPacketLookupTest, testing::ValuesIn(make_multi_packet_lookup_test_params()),
        domain_detection_failure_test_name);

// Tests for exclusions_preresolve_enabled and exclusions_preresolve_max_queries settings.
//
// on_exclusions_updated() synchronously calls dns_resolver->resolve() for each resolvable exclusion,
// which enqueues IDs into dns_resolver->queues[VDRQ_BACKGROUND]. We check the queue size immediately
// after on_exclusions_updated() returns, before the event loop dispatches anything.
class PreresolveTest : public TunnelTest {
public:
    void SetUp() override {
        TunnelTest::SetUp();
    }

    // Add N exact (resolvable) exclusion entries named "example0.com", "example1.com", ...
    void add_exact_exclusions(int n) {
        std::string entries;
        for (int i = 0; i < n; ++i) {
            if (!entries.empty()) {
                entries += '\n';
            }
            entries += AG_FMT("example{}.com", i);
        }
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, entries));
    }

    size_t pending_count() const {
        return tun.dns_resolver->pending_background_count();
    }
};

// When preresolve is disabled, on_exclusions_updated() must not enqueue any background resolves.
TEST_F(PreresolveTest, PreresolveDisabledSkipsResolves) {
    vpn.exclusions_preresolve_enabled = false;

    add_exact_exclusions(5);
    tun.on_exclusions_updated();

    ASSERT_EQ(pending_count(), 0) << "No background resolves must be queued when preresolve is disabled";
}

// When preresolve is enabled with a high enough limit, all exclusions are enqueued.
TEST_F(PreresolveTest, PreresolveEnabledQueuesAllExclusions) {
    vpn.exclusions_preresolve_enabled = true;
    vpn.exclusions_preresolve_max_queries = 50;

    add_exact_exclusions(5);
    tun.on_exclusions_updated();

    ASSERT_EQ(pending_count(), 5) << "All 5 exclusions must be queued when preresolve is enabled";
}

// When max_queries is set to N, only the first N exclusions are enqueued.
TEST_F(PreresolveTest, PreresolveMaxQueriesLimitsResolves) {
    vpn.exclusions_preresolve_enabled = true;
    vpn.exclusions_preresolve_max_queries = 3;

    add_exact_exclusions(10);
    tun.on_exclusions_updated();

    ASSERT_EQ(pending_count(), 3) << "Only max_queries=3 resolves must be queued out of 10 exclusions";
}

// EC-25 (D-06, D-19): the 60 s tag cache remembers the name of a direct site for the address. A new connection to that
// address and program must not inherit the direct route unread when the rules also send some site through the VPN: a
// VPN-listed name on a shared CDN address would go direct.
class TagCacheTest : public TunnelTest {
public:
    static constexpr auto APP = "app.exe";

    StatCapture capture;

    void SetUp() override {
        TunnelTest::SetUp();
        dst = SocketAddress("198.51.100.7:443");
    }

    // A new TCP flow of APP to `dst`; `action` is what the tunnel decided before reading any data.
    void open_flow(uint64_t &id, std::optional<VpnConnectAction> &action) {
        id = vpn.listener_conn_id_generator.get();
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
        action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, APP, 1});
        tun.complete_connect_request(id, action);
        run_event_loop_once();
        std::shared_ptr<TestUpstream> upstream =
                action == VPN_CA_FORCE_BYPASS ? bypass_upstream : redirect_upstream;
        ASSERT_FALSE(upstream->connections.empty());
        uint64_t upstream_id = upstream->connections.back();
        tun.upstream_handler(upstream, SERVER_EVENT_CONNECTION_OPENED, &upstream_id);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);
    }

    void send(uint64_t id, const uint8_t *data, size_t length) {
        ClientRead read_event = {id, data, length, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    }

    // The first flow reaches the direct site `localhost`, which the tag cache then remembers for the address.
    void reach_direct_site() {
        uint64_t first = NON_ID;
        std::optional<VpnConnectAction> action;
        ASSERT_NO_FATAL_FAILURE(open_flow(first, action));
        ASSERT_NE(action, VPN_CA_FORCE_BYPASS) << "an unknown address is scanned";
        size_t bypass_before = bypass_upstream->connections.size();
        send(first, CLIENT_HELLO, std::size(CLIENT_HELLO));
        ASSERT_GT(bypass_upstream->connections.size(), bypass_before) << "the hello names a direct-list site";
    }
};

TEST_F(TagCacheTest, NewVpnListedSniOnCachedDirectServerGoesToVpn) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost !vpn.example"));
    ASSERT_NO_FATAL_FAILURE(reach_direct_site());
    size_t bypass_before = bypass_upstream->connections.size();

    uint64_t second = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_flow(second, action));
    EXPECT_NE(action, VPN_CA_FORCE_BYPASS) << "the cached direct name does not decide before the new name is read";
    std::vector<uint8_t> hello = make_tls_client_hello("vpn.example");
    send(second, hello.data(), hello.size());

    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before) << "a VPN-listed name never goes direct";
    EXPECT_FALSE(redirect_upstream->connections.empty());
    EXPECT_EQ(client_listener->connections.count(second), 1u);
}

TEST_F(TagCacheTest, SameDirectSniStillDirect) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost !vpn.example"));
    ASSERT_NO_FATAL_FAILURE(reach_direct_site());
    size_t bypass_before = bypass_upstream->connections.size();

    uint64_t second = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_flow(second, action));
    EXPECT_NE(action, VPN_CA_FORCE_BYPASS) << "scanned, not forced";
    send(second, CLIENT_HELLO, std::size(CLIENT_HELLO));

    EXPECT_GT(bypass_upstream->connections.size(), bypass_before) << "the scan finds the direct name and migrates";
}

// D-19 known limit (owner-approved): without VPN domain rules the 60 s fast path stays, so an unlisted second name
// on a shared address may go direct for up to 60 s. No VPN-listed name exists in such a profile.
TEST_F(TagCacheTest, NoVpnRulesKeepsFastPath) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));
    ASSERT_NO_FATAL_FAILURE(reach_direct_site());

    uint64_t second = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_flow(second, action));
    EXPECT_EQ(action, VPN_CA_FORCE_BYPASS);
    EXPECT_EQ(read_direct_stats(tun, capture)["tag_direct"], 1u);
}

TEST_F(TagCacheTest, NonScannablePortUnchanged) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost !vpn.example"));
    dst = SocketAddress("198.51.100.7:5001");
    vpn.domain_filter.add_resolved_tag({std::get<SocketAddress>(dst), APP}, "localhost");

    uint64_t id = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_flow(id, action));
    EXPECT_EQ(action, VPN_CA_FORCE_BYPASS) << "no name can be read on this port, so the cached one decides";
    EXPECT_EQ(read_direct_stats(tun, capture)["tag_direct"], 1u);
}

// 40.1-07 F1 (D-06, 85d5a1c9): the 600 s name memory of a program follows a flow to the direct name the program used on
// that server. On a scannable port in a profile with VPN domain rules that follow must not skip the scan either, or a
// VPN-listed name on a shared address goes direct once the 60 s tag cache has lapsed. Another scannable port of the
// same server stands for the lapsed tag cache: the cache is keyed with the port, the memory is not. The address becomes
// a suspect only after the first flow (a DNS hint, or an address rule added later), so the first flow is an ordinary one.
//
// GUARD MUTATION: leaving `name_from_cache` false in the follow branches of DomainFilter::match_tag.
class NameMemoryFollowTest : public TagCacheTest {
public:
    static constexpr auto SERVER = "198.51.100.7";

    // The second flow of the program to the same server on another scannable port.
    void open_second_flow(uint64_t &id, std::optional<VpnConnectAction> &action) {
        dst = SocketAddress("198.51.100.7:8080");
        ASSERT_NO_FATAL_FAILURE(open_flow(id, action));
    }
};

TEST_F(NameMemoryFollowTest, AddressRuleFollowIsScannedAndVpnNameGoesToVpn) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost !vpn.example"));
    ASSERT_NO_FATAL_FAILURE(reach_direct_site());
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "198.51.100.0/24 localhost !vpn.example"));
    size_t bypass_before = bypass_upstream->connections.size();

    uint64_t second = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_second_flow(second, action));
    EXPECT_NE(action, VPN_CA_FORCE_BYPASS) << "the remembered name does not decide before the new name is read";
    std::vector<uint8_t> hello = make_tls_client_hello("vpn.example");
    send(second, hello.data(), hello.size());

    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before) << "a VPN-listed name never goes direct";
    EXPECT_EQ(client_listener->connections.count(second), 1u);
}

TEST_F(NameMemoryFollowTest, DnsHintFollowIsScannedAndVpnNameGoesToVpn) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost !vpn.example"));
    ASSERT_NO_FATAL_FAILURE(reach_direct_site());
    vpn.domain_filter.add_exclusion_suspect(SocketAddress(SERVER), std::chrono::seconds{300});
    size_t bypass_before = bypass_upstream->connections.size();

    uint64_t second = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_second_flow(second, action));
    EXPECT_NE(action, VPN_CA_FORCE_BYPASS) << "the remembered name does not decide before the new name is read";
    std::vector<uint8_t> hello = make_tls_client_hello("vpn.example");
    send(second, hello.data(), hello.size());

    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before) << "a VPN-listed name never goes direct";
    EXPECT_EQ(client_listener->connections.count(second), 1u);
}

TEST_F(NameMemoryFollowTest, SameDirectNameStillGoesDirectAfterTheScan) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost !vpn.example"));
    ASSERT_NO_FATAL_FAILURE(reach_direct_site());
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "198.51.100.0/24 localhost !vpn.example"));
    size_t bypass_before = bypass_upstream->connections.size();

    uint64_t second = NON_ID;
    std::optional<VpnConnectAction> action;
    ASSERT_NO_FATAL_FAILURE(open_second_flow(second, action));
    EXPECT_NE(action, VPN_CA_FORCE_BYPASS) << "scanned, not forced";
    send(second, CLIENT_HELLO, std::size(CLIENT_HELLO));

    EXPECT_GT(bypass_upstream->connections.size(), bypass_before) << "the scan finds the direct name and migrates";
}

// EC-26, EC-31, EC-33: what the QUIC branches of the lookup must keep doing (40.1-06). Each test names the change that
// turns it red.
class QuicStatusTest : public QuicResumeTest {
public:
    TestFakeUpstream *m_fake_upstream = nullptr;

    void SetUp() override {
        QuicResumeTest::SetUp();
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        QuicResumeTest::TearDown();
    }

    // Feeds a protected Initial to the flow's upstream side: the extractor reads TLS only client-to-server, so the
    // scan gives up and the flow has no findable name.
    void feed_unnamed_initial(uint64_t id) {
        VpnConnection *conn = find_client_connection(tun, id);
        ASSERT_NE(conn, nullptr);
        std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock();
        ASSERT_NE(upstream, nullptr);
        uint64_t server_id = conn->server_id;
        ServerReadEvent server_read = {server_id, HTTP3_IS_QUIC_CH, sizeof(HTTP3_IS_QUIC_CH) - 1, 0};
        tun.upstream_handler(upstream, SERVER_EVENT_READ, &server_read);
    }
};

// GUARD MUTATION: returning DES_FOUND or TDLA_DONE for DES_NOTFOUND in domain_lookup_process_udp.
TEST_F(QuicStatusTest, UnknownInitialBlockedForEveryRoute) {
    uint16_t port = 2000;
    for (VpnMode mode : {VPN_MODE_GENERAL, VPN_MODE_SELECTIVE}) {
        for (bool direct_suspect : {false, true}) {
            SCOPED_TRACE(testing::Message() << "mode=" << mode << " direct_suspect=" << direct_suspect);
            ASSERT_TRUE(vpn.domain_filter.update_exclusions(mode, "http3.is"));
            if (direct_suspect) {
                vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), std::chrono::seconds{300});
            }
            uint64_t id = NON_ID;
            ASSERT_NO_FATAL_FAILURE(start_flow(id, port++));
            ASSERT_NO_FATAL_FAILURE(feed_unnamed_initial(id));
            EXPECT_FALSE(flow_alive(id)) << "an Initial with no name is refused whichever way the rules point";
        }
    }
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_rej_unknown"], 4u);
    EXPECT_EQ(stats["quic_rej_direct"], 0u) << "D-08 is not shipped";
    EXPECT_EQ(stats["quic_rej_old"], 0u);
}

// EC-31. GUARD MUTATION: passing a 0-RTT packet on (or blocking it) in domain_lookup_process_udp.
TEST_F(QuicStatusTest, ZeroRttBeforeInitialIsDropped) {
    uint64_t id = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(id, 1000));
    // A version 1 long header of type 0-RTT: flags, version, DCID, empty SCID, length, protected bytes.
    static constexpr uint8_t ZERO_RTT[] = {0xD0, 0x00, 0x00, 0x00, 0x01, 0x08, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
            0x08, 0x00, 0x10, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
            0xAF};
    size_t bypass_before = bypass_upstream->connections.size();
    size_t redirect_before = redirect_upstream->connections.size();
    ClientRead zero_rtt = {id, ZERO_RTT, sizeof(ZERO_RTT), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &zero_rtt);

    EXPECT_EQ(zero_rtt.result, static_cast<int>(sizeof(ZERO_RTT))) << "dropped without closing the flow";
    EXPECT_TRUE(flow_alive(id));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    EXPECT_EQ(redirect_upstream->connections.size(), redirect_before);
    EXPECT_EQ(redirect_upstream->total_sent, 0u) << "the 0-RTT bytes are not forwarded";

    send(id, HTTP3_IS_QUIC_CH, sizeof(HTTP3_IS_QUIC_CH) - 1);
    EXPECT_GT(bypass_upstream->connections.size(), bypass_before) << "the Initial that follows names a direct site";
    EXPECT_EQ(read_direct_stats(tun, capture)["quic_rej_old"], 0u);
}

// EC-33: process rules decide before site rules, and the VPN list before the direct list, in the new branches too.
class PriorityTest : public QuicStatusTest {};

// GUARD MUTATION: reading the name memory before the process rule in finalize_connect_action, or routing a resumed
// stream by memory although the action is forced.
TEST_F(PriorityTest, ProcessRuleBeatsSiteRuleOnResumedQuic) {
    remember_name("http3.is");
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(id, 1000));
    auto action = tun.finalize_connect_action({id, VPN_CA_FORCE_REDIRECT, APP, 1});
    ASSERT_EQ(action, VPN_CA_FORCE_REDIRECT);
    tun.complete_connect_request(id, action);
    run_event_loop_once();
    ASSERT_FALSE(redirect_upstream->connections.empty());
    uint64_t redirect_id = redirect_upstream->connections.back();
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);

    size_t bypass_before = bypass_upstream->connections.size();
    send(id, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);

    EXPECT_TRUE(flow_alive(id));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    EXPECT_EQ(redirect_upstream->total_sent, QUIC_SHORT_PKT_LEN) << "the resumed stream goes through the VPN";
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["quic_known"], 0u);
    EXPECT_EQ(stats["quic_rej_old"], 0u);
}

// A name on both lists resolves to the VPN list, in the tag cache and in the name memory alike.
// GUARD MUTATION: checking the direct list before the default-route override in DomainFilter::match_domain.
TEST_F(PriorityTest, VpnListBeatsDirectList) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "both.example !both.example"));
    vpn.domain_filter.add_resolved_tag({std::get<SocketAddress>(dst), APP}, "both.example");
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(id, 1000));
    EXPECT_EQ(tun.finalize_connect_action({id, VPN_CA_DEFAULT, APP, 1}), VPN_CA_FORCE_REDIRECT);

    // Another program knows the name only through the per-server memory: a resumed stream is not routed direct.
    remember_name("both.example", 5555, "other.exe");
    uint64_t resumed = NON_ID;
    ASSERT_NO_FATAL_FAILURE(start_flow(resumed, 1001, "other.exe"));
    size_t bypass_before = bypass_upstream->connections.size();
    send(resumed, QUIC_SHORT_PKT, QUIC_SHORT_PKT_LEN);
    EXPECT_FALSE(flow_alive(resumed));
    EXPECT_EQ(bypass_upstream->connections.size(), bypass_before);
    EXPECT_EQ(read_direct_stats(tun, capture)["quic_known"], 0u);
}

// D-16 / EC-29: a flow with no name on a port the tunnel cannot scan, to an address only an address rule covers,
// while VPN domain rules exist, goes through the VPN; the exception is a program that reached this server under a
// direct-list name (85d5a1c9).
class NamelessFlowTest : public TunnelTest {
public:
    static constexpr auto APP = "app.exe";

    void SetUp() override {
        connection_protocol = IPPROTO_UDP;
        TunnelTest::SetUp();
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "198.51.100.0/24 meet.example.ru !vpn.example"));
        dst = SocketAddress("198.51.100.7:5001");
    }

    std::optional<VpnConnectAction> decide() {
        uint64_t id = vpn.listener_conn_id_generator.get();
        raise_client_connection(id);
        return tun.finalize_connect_action({id, VPN_CA_DEFAULT, APP, 1});
    }
};

// GUARD MUTATION: returning DFMS_EXCLUSION (direct) for an address-only match when VPN domain rules exist.
TEST_F(NamelessFlowTest, NonScannablePortToGeoipAddressGoesToVpn) {
    EXPECT_EQ(decide(), VPN_CA_FORCE_REDIRECT);
}

// GUARD MUTATION: dropping the name-memory follow in DomainFilter::match_tag.
TEST_F(NamelessFlowTest, FollowsDirectNameOfSameProgram) {
    vpn.domain_filter.add_resolved_tag({SocketAddress("198.51.100.7:443"), APP}, "meet.example.ru");
    EXPECT_EQ(decide(), VPN_CA_FORCE_BYPASS);
}

// EC-24 / EC-71 / EC-72: the core's own connecting direct sockets are recorded so a TUN flow that carries the
// same tuple (the socket looping into its own TUN) is recognised without the owner lookup.
class OwnSocketRegistryTest : public TunnelTest {
public:
    static SocketAddress with_scope_id(const SocketAddress &address, uint32_t scope_id) {
        sockaddr_in6 sa6 = {};
        std::memcpy(&sa6, address.c_sockaddr(), sizeof(sa6));
        sa6.sin6_scope_id = scope_id;
        return SocketAddress((const sockaddr *) &sa6);
    }

    struct DirectEvents {
        bool opened = false;
        bool failed = false;
    };

    static void direct_events_handler(void *arg, ServerEvent what, void *) {
        auto *events = (DirectEvents *) arg;
        if (what == SERVER_EVENT_CONNECTION_OPENED) {
            events->opened = true;
        } else if (what == SERVER_EVENT_ERROR) {
            events->failed = true;
        }
    }
};

// Windows may report an unspecified local address for a connect still in progress: the port and the remote carry the match.
TEST_F(OwnSocketRegistryTest, MatchesPortAndRemoteWhenLocalAddressUnknown) {
    OwnSocketRegistry registry;
    registry.add(IPPROTO_TCP, SocketAddress("[::]:50000"), SocketAddress("[2001:db8::2]:443"), 7);

    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443")),
            std::optional<uint64_t>(7));
}

TEST_F(OwnSocketRegistryTest, MatchesFullTupleWhenLocalAddressKnown) {
    OwnSocketRegistry registry;
    registry.add(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443"), 7);

    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443")),
            std::optional<uint64_t>(7));
    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::8]:50000"), SocketAddress("[2001:db8::2]:443")),
            std::nullopt);
}

TEST_F(OwnSocketRegistryTest, RemoteOrPortOrProtocolMismatchDoesNotMatch) {
    OwnSocketRegistry registry;
    registry.add(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443"), 7);

    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:444")),
            std::nullopt) << "another remote port";
    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::3]:443")),
            std::nullopt) << "another remote address";
    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50001"), SocketAddress("[2001:db8::2]:443")),
            std::nullopt) << "another local port";
    EXPECT_EQ(registry.match(IPPROTO_UDP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443")),
            std::nullopt) << "another protocol";
}

TEST_F(OwnSocketRegistryTest, IgnoresIpv6ScopeId) {
    OwnSocketRegistry registry;
    registry.add(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443"), 7);

    SocketAddress scoped_src = with_scope_id(SocketAddress("[2001:db8:ff::7]:50000"), 5);
    EXPECT_EQ(registry.match(IPPROTO_TCP, scoped_src, SocketAddress("[2001:db8::2]:443")), std::optional<uint64_t>(7));
}

TEST_F(OwnSocketRegistryTest, RemoveForgetsTheSocket) {
    OwnSocketRegistry registry;
    registry.add(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443"), 7);
    ASSERT_EQ(registry.size(), 1u);

    registry.remove(7);

    EXPECT_EQ(registry.size(), 0u);
    EXPECT_EQ(registry.match(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), SocketAddress("[2001:db8::2]:443")),
            std::nullopt);
}

// A real DirectUpstream against a local listening socket: the tuple is recorded while the connect runs and
// forgotten once it completes.
TEST_F(OwnSocketRegistryTest, DirectUpstreamRecordsAndForgetsALoopbackConnect) {
    evutil_socket_t listener = socket(AF_INET, SOCK_STREAM, 0);
    ASSERT_GE((intptr_t) listener, 0);
    sockaddr_in bind_addr = {};
    bind_addr.sin_family = AF_INET;
    bind_addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    ASSERT_EQ(0, bind(listener, (const sockaddr *) &bind_addr, sizeof(bind_addr)));
    ASSERT_EQ(0, listen(listener, 1));
    ev_socklen_t bound_len = sizeof(bind_addr);
    ASSERT_EQ(0, getsockname(listener, (sockaddr *) &bind_addr, &bound_len));
    SocketAddress listener_address((const sockaddr *) &bind_addr);

    DirectEvents events;
    auto upstream = std::make_shared<DirectUpstream>(VpnClient::next_upstream_id());
    ServerUpstream &base = *upstream;
    ASSERT_TRUE(base.init(&vpn, {&direct_events_handler, &events}));

    TunnelAddressPair pair(&src, TunnelAddress(listener_address));
    uint64_t id = base.open_connection(&pair, IPPROTO_TCP, {});
    ASSERT_NE(id, NON_ID);
    ASSERT_EQ(vpn.own_sockets.size(), 1u);

    // The accepted peer address is the core socket's own local address and port.
    fd_set read_set;
    FD_ZERO(&read_set);
    FD_SET(listener, &read_set);
    timeval wait = {2, 0};
    ASSERT_EQ(1, select((int) listener + 1, &read_set, nullptr, nullptr, &wait));
    sockaddr_storage peer_storage = {};
    ev_socklen_t peer_len = sizeof(peer_storage);
    evutil_socket_t accepted = accept(listener, (sockaddr *) &peer_storage, &peer_len);
    ASSERT_GE((intptr_t) accepted, 0);
    SocketAddress local((const sockaddr *) &peer_storage);
    EXPECT_EQ(vpn.own_sockets.match(IPPROTO_TCP, local, listener_address), std::optional<uint64_t>(id));

    auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(2);
    while (!events.opened && !events.failed && std::chrono::steady_clock::now() < deadline) {
        vpn_event_loop_exit(ev_loop.get(), Millis{50});
        vpn_event_loop_run(ev_loop.get());
    }
    EXPECT_TRUE(events.opened);
    EXPECT_EQ(vpn.own_sockets.size(), 0u);

    base.close_session();
    evutil_closesocket(accepted);
    evutil_closesocket(listener);
}

// The loop probe must not pass the first router: its SYN is sent with a hop limit of 1, and any other one as usual
TEST_F(OwnSocketRegistryTest, LoopProbeIsKeptBeforeTheFirstRouter) {
    struct ProtectedSockets {
        std::vector<int> hop_limits;

        static void handler(void *arg, vpn_client::Event what, void *data) {
            if (what != vpn_client::EVENT_PROTECT_SOCKET) {
                return;
            }
            auto *event = (SocketProtectEvent *) data;
            int hop_limit = -1;
            ev_socklen_t length = sizeof(hop_limit);
            EXPECT_EQ(0, getsockopt(event->fd, IPPROTO_IPV6, IPV6_UNICAST_HOPS, (char *) &hop_limit, &length));
            ((ProtectedSockets *) arg)->hop_limits.push_back(hop_limit);
            event->result = -1; // refused, so the test sends nothing
        }
    } sockets;
    vpn.parameters.handler = {&ProtectedSockets::handler, &sockets};

    DirectEvents events;
    auto upstream = std::make_shared<DirectUpstream>(VpnClient::next_upstream_id());
    ServerUpstream &base = *upstream;
    ASSERT_TRUE(base.init(&vpn, {&direct_events_handler, &events}));

    for (std::string_view peer : {DIRECT_IPV6_PROBE_TARGET, std::string_view("[2001:db8::2]:443")}) {
        TunnelAddressPair pair(&src, TunnelAddress(SocketAddress(peer)));
        EXPECT_EQ(base.open_connection(&pair, IPPROTO_TCP, {}), NON_ID);
    }

    ASSERT_EQ(sockets.hop_limits.size(), 2u);
    EXPECT_EQ(sockets.hop_limits[0], 1);
    EXPECT_NE(sockets.hop_limits[1], 1);
}

// EC-71: a connect request that carries the tuple of the core's own connecting direct socket never reaches the
// owner lookup, and the core fails its own connection itself because the answer to the looped SYN is dropped.
class SelfLoopTest : public TunnelTest {
public:
    static constexpr const char *LOOP_SRC = "[2001:db8:ff::7]:50000";
    static constexpr const char *REMOTE = "[2001:db8::2]:443";

    StatCapture capture;
    TestFakeUpstream *m_fake_upstream = nullptr;

    void SetUp() override {
        TunnelTest::SetUp();
        vpn.exclusions_tcp_early_ack_enabled = true;
        vpn.kill_switch_on = true;
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));
        src = SocketAddress("[fd01::2]:1000");
        dst = SocketAddress(REMOTE);
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        TunnelTest::TearDown();
    }

    // A flow forced to the direct path that waits for the connect of the returned bypass connection.
    uint64_t start_direct_flow(uint64_t id, uint64_t &bypass_server_id) {
        raise_client_connection(id);
        auto action = tun.finalize_connect_action({id, VPN_CA_FORCE_BYPASS, "app.exe", 1});
        EXPECT_EQ(action, VPN_CA_FORCE_BYPASS);
        tun.complete_connect_request(id, action);
        run_event_loop_once();
        EXPECT_FALSE(bypass_upstream->connections.empty());
        bypass_server_id = bypass_upstream->connections.empty() ? NON_ID : bypass_upstream->connections.back();
        return id;
    }

    // The browser's early-acked flow, migrated to the direct path by its ClientHello. Returns the bypass connection.
    uint64_t start_migrating_flow(uint64_t id) {
        raise_client_connection(id);
        auto action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, "app.exe", 1});
        tun.complete_connect_request(id, action);
        run_event_loop_once();
        EXPECT_EQ(client_listener->connections[id].result, CCR_PASS);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);
        ClientRead read_event = {id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        EXPECT_EQ(bypass_upstream->connections.size(), 1u);
        return bypass_upstream->connections.empty() ? NON_ID : bypass_upstream->connections.back();
    }

    // Raises the TUN connect request of a looped tuple the way the listener does, without the helper that
    // asserts the owner lookup event.
    uint64_t raise_loop(const char *loop_src, const char *remote, int protocol, std::string_view app = "trusttunnel_client.exe") {
        SocketAddress loop_src_address(loop_src);
        TunnelAddress loop_dst = SocketAddress(remote);
        uint64_t id = vpn.listener_conn_id_generator.get();
        ClientConnectRequest event = {id, protocol, &loop_src_address, &loop_dst, app, 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);
        run_event_loop_once();
        return id;
    }
};

TEST_F(SelfLoopTest, LoopedMigrationFailsAtOnceAndClosesTheBrowserFlow) {
    uint64_t browser_id = vpn.listener_conn_id_generator.get();
    uint64_t bypass_id = start_migrating_flow(browser_id);
    ASSERT_NE(bypass_id, NON_ID);
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress(LOOP_SRC), SocketAddress(REMOTE), bypass_id);
    size_t redirect_before = redirect_upstream->connections.size();

    int lookups_before = g_connect_request_events;
    uint64_t loop_id = raise_loop(LOOP_SRC, REMOTE, IPPROTO_TCP);

    EXPECT_EQ(client_listener->connections[loop_id].result, CCR_UNREACH);
    EXPECT_EQ(g_connect_request_events, lookups_before) << "the owner lookup must not run";
    EXPECT_EQ(redirect_upstream->connections.size(), redirect_before);
    EXPECT_TRUE(bypass_upstream->connections.empty()) << "the own direct connection is closed";
    EXPECT_EQ(client_listener->connections.count(browser_id), 0u) << "the browser flow is closed at once";
    EXPECT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["loop_rej"], 1u);
    EXPECT_EQ(stats["v6_off"], 1u);
    EXPECT_EQ(stats["v6_dir"], 0u);
    EXPECT_EQ(stats["mg_bad"], 1u);
}

TEST_F(SelfLoopTest, LoopedPlainDirectConnectFailsAtOnce) {
    uint64_t id = vpn.listener_conn_id_generator.get();
    uint64_t bypass_id = NON_ID;
    start_direct_flow(id, bypass_id);
    ASSERT_NE(bypass_id, NON_ID);
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress(LOOP_SRC), SocketAddress(REMOTE), bypass_id);

    uint64_t loop_id = raise_loop(LOOP_SRC, REMOTE, IPPROTO_TCP);

    EXPECT_EQ(client_listener->connections[loop_id].result, CCR_UNREACH);
    EXPECT_EQ(client_listener->connections[id].result, CCR_UNREACH) << "the waiting flow ends at once";
    EXPECT_TRUE(bypass_upstream->connections.empty());
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["dc_bad"], 1u);
    EXPECT_EQ(stats["loop_rej"], 1u);
    EXPECT_EQ(stats["v6_off"], 1u);
}

TEST_F(SelfLoopTest, SecondLoopDoesNotCountAnotherSwitchOff) {
    // Both flows are waiting before the first loop: once direct IPv6 is off, a new IPv6 flow is refused at SYN.
    uint64_t first_id = vpn.listener_conn_id_generator.get();
    uint64_t first_bypass = NON_ID;
    start_direct_flow(first_id, first_bypass);
    src = SocketAddress("[fd01::2]:1001");
    uint64_t second_id = vpn.listener_conn_id_generator.get();
    uint64_t second_bypass = NON_ID;
    start_direct_flow(second_id, second_bypass);
    ASSERT_NE(first_bypass, NON_ID);
    ASSERT_NE(second_bypass, NON_ID);
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress(LOOP_SRC), SocketAddress(REMOTE), first_bypass);
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50001"), SocketAddress(REMOTE), second_bypass);

    raise_loop(LOOP_SRC, REMOTE, IPPROTO_TCP);
    raise_loop("[2001:db8:ff::7]:50001", REMOTE, IPPROTO_TCP);

    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["loop_rej"], 2u);
    EXPECT_EQ(stats["v6_off"], 1u);
}

// EC-72: the fallback app name of an unresolved flow is trusttunnel_client, so the name decides nothing.
TEST_F(SelfLoopTest, UnrecordedCoreNamedFlowIsRoutedAsToday) {
    int lookups_before = g_connect_request_events;

    raise_loop("[2001:db8:ff::9]:50009", REMOTE, IPPROTO_TCP, "trusttunnel_client");

    EXPECT_EQ(g_connect_request_events, lookups_before + 1);
    EXPECT_EQ(read_direct_stats(tun, capture)["loop_rej"], 0u);
}

// An IPv4 browser has no other family to fall back to: the loop fails fast and nothing is switched off.
TEST_F(SelfLoopTest, Ipv4LoopFailsFastButKeepsIpv4) {
    src = SocketAddress("1.1.1.1:1000");
    dst = SocketAddress("203.0.113.2:443");
    uint64_t id = vpn.listener_conn_id_generator.get();
    uint64_t bypass_id = NON_ID;
    start_direct_flow(id, bypass_id);
    ASSERT_NE(bypass_id, NON_ID);
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress("198.51.100.7:50000"), SocketAddress("203.0.113.2:443"), bypass_id);

    uint64_t loop_id = raise_loop("198.51.100.7:50000", "203.0.113.2:443", IPPROTO_TCP);

    EXPECT_EQ(client_listener->connections[loop_id].result, CCR_UNREACH);
    EXPECT_EQ(client_listener->connections[id].result, CCR_UNREACH);
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["loop_rej"], 1u);
    EXPECT_EQ(stats["v6_off"], 0u);
}

TEST_F(SelfLoopTest, UdpLoopIsRefused) {
    connection_protocol = IPPROTO_UDP;
    uint64_t id = vpn.listener_conn_id_generator.get();
    uint64_t bypass_id = NON_ID;
    start_direct_flow(id, bypass_id);
    ASSERT_NE(bypass_id, NON_ID);
    vpn.own_sockets.add(IPPROTO_UDP, SocketAddress(LOOP_SRC), SocketAddress(REMOTE), bypass_id);

    uint64_t loop_id = raise_loop(LOOP_SRC, REMOTE, IPPROTO_UDP);

    EXPECT_EQ(client_listener->connections[loop_id].result, CCR_UNREACH);
    EXPECT_EQ(client_listener->connections[id].result, CCR_UNREACH);
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["loop_rej"], 1u);
}

// EC-73 / EC-75: a flow that is early-acked and then migrated to a direct path that cannot carry it must end in
// milliseconds with a reset, never hang until a connect timeout, and never be moved to the VPN instead (D-06).
class MigrationFailureTest : public TunnelTest {
public:
    StatCapture capture;
    TestFakeUpstream *m_fake_upstream = nullptr;

    void SetUp() override {
        TunnelTest::SetUp();
        vpn.exclusions_tcp_early_ack_enabled = true;
        vpn.kill_switch_on = true;
        tun.fake_upstream = std::make_shared<TestFakeUpstream>(std::move(tun.fake_upstream));
        ASSERT_TRUE(tun.fake_upstream->open_session());
        m_fake_upstream = (TestFakeUpstream *) tun.fake_upstream.get();
        src = SocketAddress("[fd01::2]:1000");
        dst = SocketAddress("[2001:db8::2]:443");
    }

    void TearDown() override {
        tun.fake_upstream->close_session();
        tun.fake_upstream->deinit();
        TunnelTest::TearDown();
    }

    void set_direct_list(const char *list) {
        ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, list));
    }

    // The flow is accepted through the fake upstream before any name is known.
    void accept_early_acked_flow(uint64_t id) {
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
        auto action = tun.finalize_connect_action({id, VPN_CA_DEFAULT, "app.exe", 1});
        tun.complete_connect_request(id, action);
        run_event_loop_once();
        ASSERT_EQ(client_listener->connections[id].result, CCR_PASS);
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);
    }

    void send_client_hello(uint64_t id) {
        ClientRead read_event = {id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        run_event_loop_once();
    }
};

// The real direction of the error: the direct upstream raises it for its own connection. The source connection
// sits on the endpoint upstream, which must close it, and the client side must be reset at once.
TEST_F(MigrationFailureTest, DirectErrorFromBypassClosesClientAtOnce) {
    vpn.exclusions_tcp_early_ack_enabled = false; // the source connection sits on the endpoint, as in MigrationTest
    ASSERT_NO_FATAL_FAILURE(set_direct_list("localhost"));
    src = SocketAddress("1.1.1.1:1000");
    dst = SocketAddress("1.1.1.2:443");
    uint64_t client_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));
    auto action = tun.finalize_connect_action({client_id, VPN_CA_DEFAULT, "some", 1});
    tun.complete_connect_request(client_id, action);
    ASSERT_EQ(redirect_upstream->connections.size(), 1u);
    uint64_t redirect_id = redirect_upstream->connections.back();
    tun.upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_id);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
    ClientRead read_event = {client_id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    uint64_t bypass_id = bypass_upstream->connections.back();

    bypass_upstream->connections.clear(); // it has forgotten the connection by the time it is told to close it
    ServerError error = {bypass_id, {ag::utils::AG_ECONNREFUSED, "refused"}};
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_ERROR, &error);

    EXPECT_EQ(client_listener->connections.count(client_id), 0u) << "the client side is closed at once";
    EXPECT_TRUE(redirect_upstream->connections.empty()) << "the source connection is closed on its own upstream";
    EXPECT_EQ(kh_size(tun.connections.by_server_id), 0u) << "neither of them is left in the table";
    EXPECT_EQ(read_direct_stats(tun, capture)["mg_bad"], 1u);
}

TEST_F(MigrationFailureTest, EarlyAckedIpv6DirectNameWithoutDirectIpv6ClosesAtOnce) {
    ASSERT_NO_FATAL_FAILURE(set_direct_list("localhost"));
    bypass_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(accept_early_acked_flow(id));

    send_client_hello(id);

    EXPECT_TRUE(bypass_upstream->connections.empty()) << "no direct connect is started";
    EXPECT_TRUE(redirect_upstream->connections.empty()) << "the flow is never moved to the VPN";
    EXPECT_EQ(client_listener->connections.count(id), 0u) << "the client side is reset at once";
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["mg_rej_v6"], 1u);
    EXPECT_EQ(stats["dc_bad"], 0u);
    EXPECT_EQ(stats["mg_bad"], 0u);
}

// The name of the first flow is cached for the program, so the second flow to the same address is refused at SYN
// and the browser falls back to IPv4.
TEST_F(MigrationFailureTest, NextFlowOfTheSameProgramIsRefusedAtSyn) {
    ASSERT_NO_FATAL_FAILURE(set_direct_list("localhost"));
    bypass_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    uint64_t first_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(accept_early_acked_flow(first_id));
    send_client_hello(first_id);
    size_t fake_closes = m_fake_upstream->closing_connections.size();

    uint64_t second_id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(raise_client_connection(second_id, 1001));
    auto action = tun.finalize_connect_action({second_id, VPN_CA_DEFAULT, "app.exe", 1});
    tun.complete_connect_request(second_id, action);
    run_event_loop_once();

    EXPECT_EQ(client_listener->connections[second_id].result, CCR_UNREACH);
    EXPECT_TRUE(redirect_upstream->connections.empty());
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(m_fake_upstream->closing_connections.size(), fake_closes) << "no fake connection was opened";
}

TEST_F(MigrationFailureTest, Ipv4DirectMigrationUnchanged) {
    ASSERT_NO_FATAL_FAILURE(set_direct_list("localhost"));
    bypass_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    src = SocketAddress("1.1.1.1:1000");
    dst = SocketAddress("1.1.1.2:443");
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(accept_early_acked_flow(id));

    send_client_hello(id);

    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    EXPECT_EQ(client_listener->connections.count(id), 1u);
    EXPECT_EQ(read_direct_stats(tun, capture)["mg_rej_v6"], 0u);
}

TEST_F(MigrationFailureTest, VpnRoutedIpv6MigrationUnchanged) {
    ASSERT_NO_FATAL_FAILURE(set_direct_list("other.example"));
    bypass_upstream->update_ip_availability(IpVersionSet{1 << IPV4});
    uint64_t id = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(accept_early_acked_flow(id));

    send_client_hello(id);

    EXPECT_EQ(redirect_upstream->connections.size(), 1u) << "the flow moves to the VPN over IPv6";
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(client_listener->connections.count(id), 1u);
    EXPECT_EQ(read_direct_stats(tun, capture)["mg_rej_v6"], 0u);
}

// EC-74: one cheap probe to the documentation address shows a loop before the first browser flow does.
class DirectProbeTest : public TunnelTest {
public:
    static constexpr const char *PROBE_TARGET = "[2001:db8::1]:443";
    static constexpr const char *PROBE_LOCAL = "[2001:db8:ff::7]:50001";

    StatCapture capture;
    bool deinited = false;

    void TearDown() override {
        if (!deinited) {
            TunnelTest::TearDown();
        }
    }

    // The probe, as the bypass upstream sees it: the newest connection it holds.
    uint64_t probe_id() const {
        return bypass_upstream->connections.empty() ? NON_ID : bypass_upstream->connections.back();
    }

    void set_direct_availability(bool ipv4, bool ipv6) {
        IpVersionSet availability;
        availability.set(IPV4, ipv4);
        availability.set(IPV6, ipv6);
        bypass_upstream->update_ip_availability(availability);
    }

    // The TUN reads the probe's own SYN back: the same tuple the registry holds for the probe.
    uint64_t raise_loop_of_the_probe(uint64_t probe) {
        vpn.own_sockets.add(IPPROTO_TCP, SocketAddress(PROBE_LOCAL), SocketAddress(PROBE_TARGET), probe);
        SocketAddress loop_src(PROBE_LOCAL);
        TunnelAddress loop_dst = SocketAddress(PROBE_TARGET);
        uint64_t id = vpn.listener_conn_id_generator.get();
        ClientConnectRequest event = {id, IPPROTO_TCP, &loop_src, &loop_dst, "trusttunnel_client.exe", 0};
        tun.listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);
        run_event_loop_once();
        return id;
    }

    // Runs the loop in short slices, at most 0.2 s in all, until the bypass upstream holds no connection.
    void run_until_bypass_is_empty() {
        for (int i = 0; i < 10 && !bypass_upstream->connections.empty(); ++i) {
            vpn_event_loop_exit(ev_loop.get(), Millis{20});
            vpn_event_loop_run(ev_loop.get());
        }
    }
};

TEST_F(DirectProbeTest, RecomputeOpensOneProbeToTheDocumentationAddress) {
    tun.on_bypass_availability_recomputed();

    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    const auto *target = std::get_if<SocketAddress>(&bypass_upstream->last_destination);
    ASSERT_NE(target, nullptr);
    EXPECT_EQ(*target, SocketAddress(PROBE_TARGET));
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 1u);
}

TEST_F(DirectProbeTest, NoProbeWhileDirectIpv6IsOff) {
    set_direct_availability(true, false);

    tun.on_bypass_availability_recomputed();

    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 0u);
}

TEST_F(DirectProbeTest, NoProbeWithoutListener) {
    std::shared_ptr<ClientListener> listener = std::move(vpn.client_listener);
    vpn.client_listener = nullptr;

    tun.on_bypass_availability_recomputed();

    vpn.client_listener = std::move(listener);
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 0u);
}

TEST_F(DirectProbeTest, LoopedProbeSwitchesDirectIpv6Off) {
    tun.on_bypass_availability_recomputed();
    uint64_t probe = probe_id();
    ASSERT_NE(probe, NON_ID);

    uint64_t loop_id = raise_loop_of_the_probe(probe);

    EXPECT_EQ(client_listener->connections[loop_id].result, CCR_UNREACH);
    EXPECT_TRUE(bypass_upstream->connections.empty()) << "the probe is closed";
    EXPECT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    EXPECT_TRUE(tun.direct_ipv6_looped);

    // A callback that arrives after the verdict must neither assert nor reopen anything.
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &probe);
    EXPECT_TRUE(bypass_upstream->connections.empty());

    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["probe_q"], 1u);
    EXPECT_EQ(stats["probe_loop"], 1u);
    EXPECT_EQ(stats["loop_rej"], 1u);
    EXPECT_EQ(stats["v6_off"], 1u);
    EXPECT_EQ(stats["v6_dir"], 0u);
}

TEST_F(DirectProbeTest, ProbeWithoutLoopIsClosedAfterTheWindow) {
    tun.direct_probe_window = std::chrono::milliseconds(50);
    tun.on_bypass_availability_recomputed();
    ASSERT_EQ(bypass_upstream->connections.size(), 1u);

    run_until_bypass_is_empty();

    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["probe_q"], 1u);
    EXPECT_EQ(stats["probe_loop"], 0u);
}

TEST_F(DirectProbeTest, OpenedProbeIsClosedAndChangesNothing) {
    tun.on_bypass_availability_recomputed();
    uint64_t probe = probe_id();
    ASSERT_NE(probe, NON_ID);

    tun.upstream_handler(bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &probe);

    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(client_listener->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_loop"], 0u);
}

TEST_F(DirectProbeTest, ProbeErrorChangesNothing) {
    tun.on_bypass_availability_recomputed();
    uint64_t probe = probe_id();
    ASSERT_NE(probe, NON_ID);

    ServerError error = {probe, {AG_ENETUNREACH, "no route"}};
    tun.upstream_handler(bypass_upstream, SERVER_EVENT_ERROR, &error);

    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(client_listener->connections.empty());
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["dc_bad"], 0u) << "a probe is not a direct connect of a flow";

    // The error cleared the probe, so the next recompute opens a new one.
    tun.on_bypass_availability_recomputed();
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 2u);
}

TEST_F(DirectProbeTest, RecomputeReplacesAProbeInFlight) {
    tun.on_bypass_availability_recomputed();
    uint64_t first = probe_id();
    ASSERT_NE(first, NON_ID);

    tun.on_bypass_availability_recomputed();

    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    EXPECT_NE(probe_id(), first);
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 2u);
}

TEST_F(DirectProbeTest, NetworkChangeUndoesALoopVerdictAndProbesAgain) {
    tun.on_bypass_availability_recomputed();
    raise_loop_of_the_probe(probe_id());
    ASSERT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));

    tun.on_network_change();

    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    EXPECT_FALSE(tun.direct_ipv6_looped);
    ASSERT_EQ(bypass_upstream->connections.size(), 1u) << "a new probe is in flight";

    // The new network loops too: the verdict is reached again and counted again.
    raise_loop_of_the_probe(probe_id());
    EXPECT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["probe_q"], 2u);
    EXPECT_EQ(stats["probe_loop"], 2u);
    EXPECT_EQ(stats["v6_off"], 2u);
}

TEST_F(DirectProbeTest, NetworkChangeWithoutLoopVerdictKeepsAvailability) {
    set_direct_availability(true, false);

    tun.on_network_change();

    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    EXPECT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 0u);
}

// A loop of a stale socket that arrives after a recompute already switched direct IPv6 off (no native IPv6) is not a
// loop verdict: a network change must not give IPv6 back on the strength of it.
TEST_F(DirectProbeTest, LoopOfAStaleSocketWhileIpv6IsAlreadyOffIsNoVerdict) {
    set_direct_availability(true, false);
    raise_loop_of_the_probe(987654);

    EXPECT_FALSE(tun.direct_ipv6_looped);
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_off"], 0u);

    tun.on_network_change();

    EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    EXPECT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));
    EXPECT_TRUE(bypass_upstream->connections.empty());
}

TEST_F(DirectProbeTest, DeinitClosesAProbeInFlight) {
    tun.on_bypass_availability_recomputed();
    uint64_t probe = probe_id();
    ASSERT_NE(probe, NON_ID);
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress(PROBE_LOCAL), SocketAddress(PROBE_TARGET), probe);

    tun.deinit();
    deinited = true;

    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(tun.direct_probe_id, NON_ID);
    EXPECT_EQ(vpn.own_sockets.size(), 0u);
}

// EC-82: after a loop verdict the core puts direct IPv6 back and probes again on a backoff. The delays and the probe
// window are shortened here instead of sleeping; waits poll the loop in short slices and never sleep blindly.
class DirectIpv6BackTest : public DirectProbeTest {
public:
    using Clock = std::chrono::steady_clock;

    void SetUp() override {
        DirectProbeTest::SetUp();
        tun.direct_probe_window = std::chrono::milliseconds(300);
        tun.direct_reprobe_delays = {
                std::chrono::milliseconds(40), std::chrono::milliseconds(120), std::chrono::milliseconds(300)};
    }

    void run_for(std::chrono::milliseconds duration) {
        vpn_event_loop_exit(ev_loop.get(), Millis{duration});
        vpn_event_loop_run(ev_loop.get());
    }

    // Polls the loop in 10 ms slices until the predicate holds or `limit` passes. Returns the predicate's value.
    template <typename Pred>
    bool run_until(Pred pred, std::chrono::milliseconds limit = std::chrono::milliseconds(3000)) {
        auto deadline = Clock::now() + limit;
        while (!pred() && Clock::now() < deadline) {
            run_for(std::chrono::milliseconds(10));
        }
        return pred();
    }

    bool probe_is_open() const {
        return !bypass_upstream->connections.empty();
    }

    bool direct_ipv6_on() const {
        return vpn.bypass_upstream->ip_version_availability.test(IPV6);
    }

    void expect_ipv4_on() const {
        EXPECT_TRUE(vpn.bypass_upstream->ip_version_availability.test(IPV4));
    }

    // The first probe, from a recompute, looped: a verdict and a pending re-probe.
    void reach_first_verdict() {
        tun.on_bypass_availability_recomputed();
        ASSERT_NE(probe_id(), NON_ID);
        raise_loop_of_the_probe(probe_id());
        ASSERT_FALSE(direct_ipv6_on());
    }

    // The first delay far from the others, so that a pause of a busy PC does not turn one into the other.
    void set_delays_far_apart() {
        tun.direct_reprobe_delays = {
                std::chrono::milliseconds(40), std::chrono::seconds(2), std::chrono::seconds(2)};
    }

    // A re-probe that did not loop: direct IPv6 is back.
    void reach_clean_reprobe() {
        tun.direct_probe_window = std::chrono::milliseconds(200);
        ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
        wait_for_reprobe();
        ASSERT_TRUE(run_until([this] {
            return !probe_is_open();
        }));
        ASSERT_TRUE(direct_ipv6_on());
    }

    // Waits for the scheduled re-probe to open its probe and returns the time since `started`.
    std::chrono::milliseconds wait_for_reprobe(Clock::time_point started = Clock::now()) {
        EXPECT_TRUE(run_until([this] {
            return probe_is_open();
        })) << "the re-probe did not open";
        return std::chrono::duration_cast<std::chrono::milliseconds>(Clock::now() - started);
    }
};

TEST_F(DirectIpv6BackTest, LoopSchedulesReprobe) {
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    EXPECT_FALSE(probe_is_open());
    EXPECT_TRUE(tun.direct_reprobe_task.has_value());

    wait_for_reprobe();

    EXPECT_TRUE(direct_ipv6_on()) << "the IPv6 bit is back while the probe is in flight";
    EXPECT_FALSE(tun.direct_ipv6_looped);
    expect_ipv4_on();
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["probe_q"], 2u);
    EXPECT_EQ(stats["v6_off"], 1u);
    EXPECT_EQ(stats["v6_back"], 0u) << "counted only when the probe ends without a loop";
}

TEST_F(DirectIpv6BackTest, CleanReprobeKeepsIpv6On) {
    ASSERT_NO_FATAL_FAILURE(reach_clean_reprobe());

    EXPECT_FALSE(tun.direct_ipv6_looped);
    EXPECT_FALSE(tun.direct_reprobe_task.has_value()) << "no further re-probe once direct IPv6 is back";
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["v6_back"], 1u);
    EXPECT_EQ(stats["v6_off"], 1u);

    // Past every delay nothing more is opened.
    run_for(std::chrono::milliseconds(400));
    EXPECT_FALSE(probe_is_open());
    EXPECT_EQ(read_direct_stats(tun, capture)["probe_q"], 2u);
    expect_ipv4_on();
}

TEST_F(DirectIpv6BackTest, LoopingReprobeBacksOff) {
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    EXPECT_EQ(tun.direct_reprobe_step, 1u);
    wait_for_reprobe();

    // The re-probe loops: IPv6 off again and the next delay is the second one.
    auto looped = Clock::now();
    raise_loop_of_the_probe(probe_id());
    EXPECT_FALSE(direct_ipv6_on());
    EXPECT_TRUE(tun.direct_ipv6_looped);
    EXPECT_EQ(tun.direct_reprobe_step, 2u);
    EXPECT_FALSE(probe_is_open());
    auto second = wait_for_reprobe(looped);
    EXPECT_GE(second.count(), 100) << "the second delay is 120 ms";

    looped = Clock::now();
    raise_loop_of_the_probe(probe_id());
    EXPECT_EQ(tun.direct_reprobe_step, 3u);
    auto third = wait_for_reprobe(looped);
    EXPECT_GE(third.count(), 280) << "the third delay is 300 ms";

    // After the third the delay stays at the last value.
    looped = Clock::now();
    raise_loop_of_the_probe(probe_id());
    EXPECT_EQ(tun.direct_reprobe_step, 4u);
    auto again = wait_for_reprobe(looped);
    EXPECT_GE(again.count(), 280) << "the delay stays at 300 ms";

    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["v6_off"], 4u);
    EXPECT_EQ(stats["probe_loop"], 4u);
    EXPECT_EQ(stats["v6_back"], 0u);
    expect_ipv4_on();
}

// The probe misses some loops. Each time it does, a connection of a program finds the loop instead, so a clean re-probe
// alone is no reason to try as often again.
TEST_F(DirectIpv6BackTest, LoopSoonAfterACleanReprobeGoesOnBackingOff) {
    set_delays_far_apart();
    ASSERT_NO_FATAL_FAILURE(reach_clean_reprobe());

    raise_loop_of_the_probe(1000);

    EXPECT_FALSE(direct_ipv6_on());
    EXPECT_EQ(tun.direct_reprobe_step, 2u);
    run_for(std::chrono::milliseconds(300));
    EXPECT_FALSE(probe_is_open()) << "the second delay is 2 s, the first one was 40 ms";
}

TEST_F(DirectIpv6BackTest, LoopAfterDirectIpv6HeldStartsAnew) {
    set_delays_far_apart();
    tun.direct_ipv6_held = std::chrono::milliseconds(20);
    ASSERT_NO_FATAL_FAILURE(reach_clean_reprobe());
    run_for(std::chrono::milliseconds(30));

    raise_loop_of_the_probe(1000);

    EXPECT_FALSE(direct_ipv6_on());
    EXPECT_EQ(tun.direct_reprobe_step, 1u);
    EXPECT_LT(wait_for_reprobe().count(), 1000) << "the first delay is 40 ms, the second one 2 s";
}

// A re-probe that could not be sent has put direct IPv6 back all the same.
TEST_F(DirectIpv6BackTest, ReprobeWithoutASocketStillPutsIpv6Back) {
    set_delays_far_apart();
    tun.direct_ipv6_held = std::chrono::milliseconds(20);
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    bypass_upstream->refuses_connections = true;
    ASSERT_TRUE(run_until([this] {
        return direct_ipv6_on();
    }));
    run_for(std::chrono::milliseconds(30));

    raise_loop_of_the_probe(1000);

    EXPECT_FALSE(direct_ipv6_on());
    EXPECT_EQ(tun.direct_reprobe_step, 1u);
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_back"], 0u);
}

// The setting of the TUN says that direct IPv6 would loop: neither a probe nor a connection has to find out.
TEST_F(DirectIpv6BackTest, SettingOfTheTunKeepsIpv6OffWithoutAProbe) {
    set_delays_far_apart();
    client_listener->loops_ipv6 = true;

    tun.on_bypass_availability_recomputed();

    EXPECT_FALSE(direct_ipv6_on());
    expect_ipv4_on();
    // Longer than the first delay: only the setting is read again, always after the shortest one.
    run_for(std::chrono::milliseconds(200));
    EXPECT_FALSE(direct_ipv6_on());
    EXPECT_FALSE(probe_is_open());
    EXPECT_EQ(tun.direct_reprobe_step, 1u);
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["probe_q"], 0u);
    EXPECT_EQ(stats["v6_off"], 1u);
    EXPECT_EQ(stats["v6_set"], 1u);

    client_listener->loops_ipv6 = false;
    EXPECT_LT(wait_for_reprobe().count(), 1000);
    EXPECT_TRUE(direct_ipv6_on());
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_set"], 0u);
}

// The setting comes back in the middle of a session: the connection that finds it out stays the only one.
TEST_F(DirectIpv6BackTest, SettingThatComesBackCostsOneConnection) {
    tun.on_bypass_availability_recomputed();
    client_listener->loops_ipv6 = true;

    raise_loop_of_the_probe(probe_id());

    run_for(std::chrono::milliseconds(200));
    EXPECT_FALSE(direct_ipv6_on());
    EXPECT_FALSE(probe_is_open());
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["loop_rej"], 1u);
    EXPECT_EQ(stats["v6_off"], 1u);
    EXPECT_EQ(stats["v6_back"], 0u);
}

// A session can be over before the first periodic line, and its listener is gone when the last one is printed.
TEST_F(DirectIpv6BackTest, LastLineOfAShortSessionKnowsTheSetting) {
    client_listener->loops_ipv6 = true;
    tun.on_bypass_availability_recomputed();
    vpn.client_listener = nullptr;

    tun.deinit();
    deinited = true;

    auto lines = lines_with_tag(capture.take(), "[DIRSTAT]");
    ASSERT_FALSE(lines.empty());
    EXPECT_NE(lines.back().find(" v6_set=1 end=1"), std::string::npos) << lines.back();
}

TEST_F(DirectIpv6BackTest, NetworkChangeResetsBackoff) {
    set_delays_far_apart();
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    wait_for_reprobe();
    raise_loop_of_the_probe(probe_id());
    ASSERT_EQ(tun.direct_reprobe_step, 2u);
    ASSERT_TRUE(tun.direct_reprobe_task.has_value());

    tun.on_network_change();

    EXPECT_FALSE(tun.direct_reprobe_task.has_value()) << "the pending re-probe is cancelled";
    EXPECT_EQ(tun.direct_reprobe_step, 0u);
    EXPECT_TRUE(direct_ipv6_on()) << "today's restore-and-probe";
    EXPECT_FALSE(tun.direct_ipv6_looped);
    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    expect_ipv4_on();

    // The next loop starts again from the first delay.
    raise_loop_of_the_probe(probe_id());
    EXPECT_EQ(tun.direct_reprobe_step, 1u);
    auto elapsed = wait_for_reprobe();
    EXPECT_LT(elapsed.count(), 1000) << "the first delay is 40 ms, the second one 2 s";
}

TEST_F(DirectIpv6BackTest, RecomputeResetsBackoffToo) {
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    ASSERT_TRUE(tun.direct_reprobe_task.has_value());

    tun.on_bypass_availability_recomputed();

    EXPECT_FALSE(tun.direct_reprobe_task.has_value());
    EXPECT_EQ(tun.direct_reprobe_step, 0u);
    EXPECT_FALSE(tun.direct_probe_is_reprobe);
}

TEST_F(DirectIpv6BackTest, DeinitCancelsReprobe) {
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    ASSERT_TRUE(tun.direct_reprobe_task.has_value());

    tun.deinit();
    deinited = true;

    EXPECT_FALSE(tun.direct_reprobe_task.has_value());
    // Past the first delay: a task that survived would open a probe on a dead tunnel.
    run_for(std::chrono::milliseconds(150));
    EXPECT_FALSE(probe_is_open());
    EXPECT_EQ(tun.direct_stats.probe_q, 1u);
}

TEST_F(DirectIpv6BackTest, Ipv4Untouched) {
    tun.direct_probe_window = std::chrono::milliseconds(40);
    ASSERT_NO_FATAL_FAILURE(reach_first_verdict());
    expect_ipv4_on();
    wait_for_reprobe();
    expect_ipv4_on();
    raise_loop_of_the_probe(probe_id());
    expect_ipv4_on();
    wait_for_reprobe();
    ASSERT_TRUE(run_until([this] {
        return !probe_is_open();
    }));
    expect_ipv4_on();
    tun.on_network_change();
    expect_ipv4_on();
}

// While direct IPv6 is off (a loop, or a PC without native IPv6), a flow the direct path would carry is refused at
// SYN so the browser falls back to IPv4. A flow the VPN carries is untouched, and nothing is ever moved from the
// direct path to the VPN (D-06). Several cases pin rules that already hold: EC-76 says no new rule.
class DirectIpv6OffTest : public EarlyAckIpv6ReachabilityTest {
public:
    StatCapture capture;

    void SetUp() override {
        EarlyAckIpv6ReachabilityTest::SetUp();
        set_availability(IpVersionSet{}.set(), IpVersionSet{1 << IPV4});
        dst = SocketAddress("[2001:db8::2]:443");
    }

    // A flow whose action the test decides, run to the end of its connect request.
    void flow_with_action(uint64_t id, VpnConnectAction requested) {
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(id));
        std::optional<VpnConnectAction> action = tun.finalize_connect_action({id, requested, "app.exe", 1});
        tun.complete_connect_request(id, action);
        run_event_loop_once();
    }

    void add_suspect() {
        vpn.domain_filter.add_exclusion_suspect(std::get<SocketAddress>(dst), std::chrono::seconds(500));
    }
};

TEST_F(DirectIpv6OffTest, GeneralSuspectIpv6IsRefusedAtOnce) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    add_suspect();
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["v6_dir_rej"], 1u);
    EXPECT_EQ(stats["v6_rej"], 0u);
}

TEST_F(DirectIpv6OffTest, GeneralNameCachedDirectIpv6IsRefusedAtOnce) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "localhost"));
    vpn.domain_filter.add_resolved_tag({std::get<SocketAddress>(dst), "app.exe"}, "localhost");
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(flow_with_action(id, VPN_CA_DEFAULT));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_dir_rej"], 1u);
}

// EC-79: the program is set to go direct and direct IPv6 is off: refused, never moved to the VPN.
TEST_F(DirectIpv6OffTest, GeneralProcessDirectIpv6IsRefusedNeverRedirected) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(flow_with_action(id, VPN_CA_FORCE_BYPASS));

    ASSERT_EQ(client_listener->connections[id].result, CCR_UNREACH);
    EXPECT_TRUE(redirect_upstream->connections.empty());
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_dir_rej"], 1u);
}

TEST_F(DirectIpv6OffTest, GeneralProcessProxyIpv6GoesThroughTheVpn) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(flow_with_action(id, VPN_CA_FORCE_REDIRECT));

    EXPECT_NE(client_listener->connections[id].result, CCR_UNREACH);
    EXPECT_EQ(redirect_upstream->connections.size(), 1u);
    EXPECT_TRUE(bypass_upstream->connections.empty());
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["v6_dir_rej"], 0u);
    EXPECT_EQ(stats["v6_rej"], 0u);
}

// D-18: the early-ack rule stays endpoint-only in General mode. A flow with no known name is accepted, and the
// name it turns out to have decides: a VPN name goes to the endpoint over IPv6 although the direct path lacks it.
TEST_F(DirectIpv6OffTest, GeneralUnknownIpv6IsEarlyAckedAndAVpnNameMovesToTheEndpoint) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_GENERAL, "other.example"));
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));
    ASSERT_EQ(client_listener->connections[id].result, CCR_PASS);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);
    ClientRead read_event = {id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);

    EXPECT_EQ(redirect_upstream->connections.size(), 1u);
    EXPECT_TRUE(bypass_upstream->connections.empty());
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["mg_rej_v6"], 0u);
    EXPECT_EQ(stats["v6_dir_rej"], 0u);
}

TEST_F(DirectIpv6OffTest, Ipv4FlowsAreUnchanged) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    src = SocketAddress("1.1.1.1:1000");
    dst = SocketAddress("203.0.113.2:443");
    uint64_t forced = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(flow_with_action(forced, VPN_CA_FORCE_BYPASS));
    ASSERT_NE(client_listener->connections[forced].result, CCR_UNREACH);
    EXPECT_EQ(bypass_upstream->connections.size(), 1u);

    dst = SocketAddress("203.0.113.3:443");
    add_suspect();
    uint64_t suspect = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(request(suspect));

    EXPECT_EQ(client_listener->connections[suspect].result, CCR_PASS);
    EXPECT_EQ(bypass_upstream->connections.size(), 1u) << "the suspect flow waits on the fake upstream";
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_dir_rej"], 0u);
}

// The plan expected a refusal at SYN here, but the early-ack rule is endpoint-aware in Selective mode (both real
// upstreams must lack the version) and a name not yet read could still be VPN-listed. So the flow is accepted and
// its first packet decides: a name that stays direct fails the migration before any connect (EC-75) and the client
// side is reset at once. Nothing opens, and nothing is moved to the VPN (D-06).
TEST_F(DirectIpv6OffTest, SelectiveDefaultIpv6IsAcceptedAndResetAtTheFirstPacket) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "vpn.example"));
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));
    ASSERT_EQ(client_listener->connections[id].result, CCR_PASS);
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);
    ClientRead read_event = {id, CLIENT_HELLO, std::size(CLIENT_HELLO), 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
    run_event_loop_once();

    EXPECT_TRUE(redirect_upstream->connections.empty());
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(client_listener->connections.count(id), 0u) << "the client side is closed at once";
    EXPECT_EQ(read_direct_stats(tun, capture)["mg_rej_v6"], 1u);
}

// EC-76 pin: the same refusal a PC without native IPv6 gets today.
TEST_F(DirectIpv6OffTest, SelectiveSuspectIpv6IsRefusedLikeAPcWithoutNativeIpv6) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_SELECTIVE));
    add_suspect();
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(id));
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_dir_rej"], 1u);
}

TEST_F(DirectIpv6OffTest, SelectiveVpnListedAddressIpv6GoesThroughTheVpn) {
    ASSERT_TRUE(vpn.domain_filter.update_exclusions(VPN_MODE_SELECTIVE, "2001:db8::/32"));
    uint64_t id = vpn.listener_conn_id_generator.get();

    ASSERT_NO_FATAL_FAILURE(request(id));

    EXPECT_NE(client_listener->connections[id].result, CCR_UNREACH);
    EXPECT_EQ(redirect_upstream->connections.size(), 1u);
    EXPECT_TRUE(bypass_upstream->connections.empty());
    EXPECT_EQ(read_direct_stats(tun, capture)["v6_dir_rej"], 0u);
}

// The whole chain: the loop switches direct IPv6 off, and the next flow the direct path would carry is refused.
TEST_F(DirectIpv6OffTest, LoopThroughTheGuardRefusesTheNextSuspect) {
    ASSERT_NO_FATAL_FAILURE(set_mode(VPN_MODE_GENERAL));
    set_availability(IpVersionSet{}.set(), IpVersionSet{}.set());
    uint64_t first = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(flow_with_action(first, VPN_CA_FORCE_BYPASS));
    ASSERT_EQ(bypass_upstream->connections.size(), 1u);
    uint64_t own = bypass_upstream->connections.back();
    vpn.own_sockets.add(IPPROTO_TCP, SocketAddress("[2001:db8:ff::7]:50000"), std::get<SocketAddress>(dst), own);
    SocketAddress loop_src("[2001:db8:ff::7]:50000");
    uint64_t loop_id = vpn.listener_conn_id_generator.get();
    ClientConnectRequest loop_event = {loop_id, IPPROTO_TCP, &loop_src, &dst, "trusttunnel_client.exe", 0};
    tun.listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &loop_event);
    run_event_loop_once();
    ASSERT_FALSE(vpn.bypass_upstream->ip_version_availability.test(IPV6));

    src = SocketAddress("[fd01::2]:1001");
    add_suspect();
    uint64_t second = vpn.listener_conn_id_generator.get();
    ASSERT_NO_FATAL_FAILURE(request(second));

    ASSERT_NO_FATAL_FAILURE(expect_refused_without_upstream_connection(second));
    auto stats = read_direct_stats(tun, capture);
    EXPECT_EQ(stats["v6_off"], 1u);
    EXPECT_EQ(stats["v6_dir_rej"], 1u);
}
