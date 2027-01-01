#include <algorithm>
#include <chrono>
#include <mutex>
#include <optional>
#include <regex>
#include <thread>
#include <tuple>

#include <gtest/gtest.h>
#include <magic_enum/magic_enum.hpp>
#include <openssl/rand.h>

#include "common/utils.h"
#include "dns_handler.h"
#include "net/dns_utils.h"
#include "test_mock_vpn_client.h"
#include "vpn/internal/tunnel.h"
#include "vpn/internal/vpn_client.h"
#include "vpn/internal/vpn_connection.h"

#include "mock_dns_server.h"

#include <socks_listener.h>

using namespace ag; // NOLINT(google-build-using-namespace)

constexpr auto DEFAULT_EVENT_LOOP_EXIT_TIMEOUT = ag::Millis{100};
constexpr auto DEFAULT_TIMEOUT = ag::Millis{30000};

static int cert_verify_handler(
        const char * /*host_name*/, const sockaddr * /*host_ip*/, CertVerifyCtx & /*ctx*/, void * /*arg*/) {
    return 1;
}

class TestUpstream : public ServerUpstream {
public:
    static inline int g_next_upstream_id = 0; // NOLINT(cppcoreguidelines-avoid-non-const-global-variables)

    std::vector<uint64_t> connections;
    size_t last_send = 0;
    size_t sent_packets = 0;
    size_t window = SIZE_MAX; // packets it still takes
    TunnelAddress last_destination;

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
        connections.push_back(this->vpn->upstream_conn_id_generator.get());
        last_destination = addr->dst;
        return connections.back();
    }

    void close_connection(uint64_t id, bool, bool) override {
        connections.erase(std::remove(connections.begin(), connections.end(), id), connections.end());
        handler.func(handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &id);
    }

    ssize_t send(uint64_t, const uint8_t *, size_t length) override {
        last_send = length;
        ++sent_packets;
        --window;
        return ssize_t(length);
    }
    void consume(uint64_t id, size_t length) override {
    }
    size_t available_to_send(uint64_t) override {
        return window;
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
        std::optional<std::vector<uint8_t>> last_send;
    };

    std::unordered_map<size_t, Connection> connections;
    std::unordered_map<size_t, Connection> closed_connections;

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
        closed_connections.insert(connections.extract(id));
        handler.func(handler.arg, CLIENT_EVENT_CONNECTION_CLOSED, &id);
    }

    ssize_t send(uint64_t id, const uint8_t *data, size_t length) override {
        if (auto it = connections.find(id); it != connections.end()) {
            it->second.last_send.emplace(data, data + length);
        }
        return ssize_t(length);
    }

    void consume(uint64_t id, size_t n) override {
    }
    TcpFlowCtrlInfo flow_control_info(uint64_t) override {
        return {
                .send_buffer_size = size_t(DEFAULT_SEND_BUFFER_SIZE),
                .send_window_size = size_t(DEFAULT_SEND_WINDOW_SIZE),
        };
    }
    void turn_read(uint64_t id, bool on) override {
        if (connections.contains(id)) {
            connections[id].read_enabled = on;
        }
    }
    int process_client_packets(VpnPackets) override {
        return 0;
    }
};

using Exclusion = std::string_view;
using CheckedDomain = std::string_view;
using TestSample = std::tuple<VpnMode, VpnConnectAction, Exclusion, CheckedDomain>;

// Common test infrastructure for the DNS routing fixtures, independent of the test parameter type.
class DnsRoutingBase : public testing::Test {
public:
    DnsRoutingBase()
            : vpn({
                      .ev_loop = this->ev_loop.get(),
              }) {
        Logger::set_log_level(LOG_LEVEL_TRACE);
    }

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    VpnClient vpn;
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    SocketAddress src = SocketAddress("1.1.1.1:42");
    TunnelAddress dst = SocketAddress("2.2.2.2:53");
    std::shared_ptr<TestUpstream> redirect_upstream;
    std::shared_ptr<TestUpstream> bypass_upstream;
    std::shared_ptr<TestListener> client_listener;
    uint64_t client_id = vpn.listener_conn_id_generator.get();
    static inline std::optional<vpn_client::Event>
            g_last_raised_vpn_event; // NOLINT(cppcoreguidelines-avoid-non-const-global-variables)

    std::unique_ptr<MockDnsServer> mock_system_dns_server = std::make_unique<MockDnsServer>();
    int system_complete = 0;
    int system_unexpected = 0;

    static void vpn_handler(void *, vpn_client::Event what, void *) {
        g_last_raised_vpn_event = what;
    }

    static void redirect_upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (DnsRoutingBase *) arg;
        test->vpn.tunnel->upstream_handler(test->redirect_upstream, what, data);
    }

    static void bypass_upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (DnsRoutingBase *) arg;
        test->vpn.tunnel->upstream_handler(test->bypass_upstream, what, data);
    }

    static void listener_handler(void *arg, ClientEvent what, void *data) {
        auto *test = (DnsRoutingBase *) arg;
        test->vpn.tunnel->listener_handler(test->client_listener, what, data);
    }

    void SetUp() override {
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

        ASSERT_TRUE(vpn.tunnel->init(&vpn));
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_SESSION_OPENED, nullptr);

        auto system_address = mock_system_dns_server->start(
                SocketAddress("127.0.0.1"), this->ev_loop.get(), this->network_manager->socket,
                [this] {
                    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_complete;
                },
                [this](std::optional<MockDnsServer::Request>, MockDnsServer::Request) {
                    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_unexpected;
                    return std::nullopt;
                });
        ASSERT_TRUE(system_address.has_value());
        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        vpn_network_manager_update_system_dns({.main = {{.address = system_address->str()}}});
        run_event_loop_once();
    }

    void TearDown() override {
        vpn.tunnel->deinit();
        g_last_raised_vpn_event.reset();
        mock_system_dns_server.reset();
    }

    void raise_client_connection(uint64_t id) {
        ClientConnectRequest event = {id, IPPROTO_UDP, &src, &dst};
        vpn.tunnel->listener_handler(client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);
        ASSERT_EQ(g_last_raised_vpn_event, vpn_client::EVENT_CONNECT_REQUEST);
    }

    void run_event_loop_once() { // NOLINT(readability-make-member-function-const)
        vpn_event_loop_exit(this->ev_loop.get(), Millis{0});
        vpn_event_loop_run(this->ev_loop.get());
    }

    void raise_dns_request(std::string_view domain) {
        dns_utils::EncodeResult encode_result = dns_utils::encode_request({dns_utils::RT_A, domain});
        ASSERT_TRUE(std::holds_alternative<dns_utils::EncodedRequest>(encode_result)) << encode_result.index();

        const auto &request = std::get<dns_utils::EncodedRequest>(encode_result);
        ClientRead read_event = {client_id, request.data.data(), std::size(request.data), 0};
        vpn.tunnel->listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        ASSERT_EQ(read_event.result, int(std::size(request.data)));
    }

    void open_connection() {
        ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

        std::optional<VpnConnectAction> action = vpn.tunnel->finalize_connect_action({
                .id = client_id,
                .action = VPN_CA_DEFAULT,
                .appname = "some",
                .uid = 1,
        });
        ASSERT_EQ(action, VPN_CA_DEFAULT);
        vpn.tunnel->complete_connect_request(client_id, action);
        run_event_loop_once();

        ASSERT_FALSE(client_listener->connections[client_id].read_enabled);
        vpn.tunnel->listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
        ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
    }
};

// Parameterized by `TestSample` for the exclusion-mode/domain matrix tests.
class DnsRouting : public DnsRoutingBase, public testing::WithParamInterface<TestSample> {};

class NoProxy : public DnsRouting {};

TEST_P(NoProxy, Test) {
    auto [mode, action, exclusion, domain] = GetParam();
    vpn.update_exclusions(mode, exclusion);

    ASSERT_NO_FATAL_FAILURE(open_connection());
    ASSERT_NO_FATAL_FAILURE(raise_dns_request(domain));

    if ((mode == VPN_MODE_GENERAL && exclusion == domain) || (mode == VPN_MODE_SELECTIVE && exclusion != domain)) {
        this->mock_system_dns_server->expect({
                .request =
                        MockDnsServer::Request{
                                .tcp = false,
                                .qtype = 1,
                                .qname = AG_FMT("{}.", domain),
                        },
        });
        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        ASSERT_EQ(1, this->system_complete);
        ASSERT_EQ(0, this->system_unexpected);
        ASSERT_EQ(0, redirect_upstream->connections.size());
    } else {
        run_event_loop_once();
        ASSERT_EQ(1, redirect_upstream->connections.size());
    }

    ASSERT_EQ(0, bypass_upstream->connections.size());
}

INSTANTIATE_TEST_SUITE_P(DnsRouting, NoProxy,
        testing::Combine(testing::Values(VPN_MODE_GENERAL, VPN_MODE_SELECTIVE), testing::Values(VPN_CA_DEFAULT),
                testing::Values("example.com"), testing::Values("example.com", "github.com")));

// Same as `NoProxy`, but with `VpnListenerConfig::dns_alt_exclusions_route` enabled.
class AltExclusionsRoute : public DnsRouting {
public:
    void SetUp() override {
        // The flag must be set before the tunnel (and thus the DNS handler) is initialized in the base `SetUp`.
        vpn.listener_config.dns_alt_exclusions_route = true;
        DnsRouting::SetUp();
    }
};

TEST_P(AltExclusionsRoute, Test) {
    auto [mode, action, exclusion, domain] = GetParam();
    vpn.update_exclusions(mode, exclusion);

    ASSERT_NO_FATAL_FAILURE(open_connection());
    ASSERT_NO_FATAL_FAILURE(raise_dns_request(domain));
    run_event_loop_once();

    bool excluded =
            (mode == VPN_MODE_GENERAL && exclusion == domain) || (mode == VPN_MODE_SELECTIVE && exclusion != domain);

    if (excluded) {
        // Queries for excluded domains must go to their original destination through the bypass upstream,
        // instead of being redirected to the system DNS proxy.
        ASSERT_EQ(1, bypass_upstream->connections.size());
        ASSERT_EQ(0, redirect_upstream->connections.size());
        ASSERT_EQ(dst, bypass_upstream->last_destination);
    } else {
        // Queries for included domains keep the default behaviour: routed through the endpoint (redirect) upstream.
        ASSERT_EQ(1, redirect_upstream->connections.size());
        ASSERT_EQ(0, bypass_upstream->connections.size());
    }

    // In either case the system DNS proxy must not be used.
    ASSERT_EQ(0, system_complete);
    ASSERT_EQ(0, system_unexpected);
}

INSTANTIATE_TEST_SUITE_P(DnsRouting, AltExclusionsRoute,
        testing::Combine(testing::Values(VPN_MODE_GENERAL, VPN_MODE_SELECTIVE), testing::Values(VPN_CA_DEFAULT),
                testing::Values("example.com"), testing::Values("example.com", "github.com")));

// Endpoint upstream is not connected, kill switch is OFF. The `dns_alt_exclusions_route` flag is the last tuple
// element: when OFF, all DNS queries are forwarded to the system DNS proxy; when ON, they are treated as EXCLUDED
// and sent to their original destination through the bypass upstream. In both cases the result is independent of
// the exclusions configuration.
using AltExcRouteFlag = bool;
using NotConnectedSample = std::tuple<VpnMode, VpnConnectAction, Exclusion, CheckedDomain, AltExcRouteFlag>;

class NotConnectedNoKillSwitch : public DnsRoutingBase, public testing::WithParamInterface<NotConnectedSample> {
public:
    void SetUp() override {
        // The flag must be set before the tunnel (and thus the DNS handler) is initialized in the base `SetUp`.
        vpn.listener_config.dns_alt_exclusions_route = std::get<4>(GetParam());
        DnsRoutingBase::SetUp();
        // Disconnect the endpoint upstream. The kill switch stays off (the default).
        vpn.tunnel->on_before_endpoint_disconnect(redirect_upstream.get());
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_SESSION_CLOSED, nullptr);
        vpn.tunnel->on_after_endpoint_disconnect(redirect_upstream.get());
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }
};

TEST_P(NotConnectedNoKillSwitch, RoutedAccordingToAltRoute) {
    auto [mode, action, exclusion, domain, alt_route] = GetParam();
    vpn.update_exclusions(mode, exclusion);

    ASSERT_NO_FATAL_FAILURE(raise_dns_request(domain));

    if (alt_route) {
        run_event_loop_once();
        // All queries are treated as EXCLUDED and sent to their original destination through the bypass upstream.
        ASSERT_EQ(1, bypass_upstream->connections.size());
        ASSERT_EQ(dst, bypass_upstream->last_destination);
        ASSERT_EQ(0, redirect_upstream->connections.size());
        ASSERT_EQ(0, system_complete);
        ASSERT_EQ(0, system_unexpected);
    } else {
        this->mock_system_dns_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = AG_FMT("{}.", domain)},
        });
        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        ASSERT_EQ(1, this->system_complete);
        ASSERT_EQ(0, this->system_unexpected);
        ASSERT_EQ(0, bypass_upstream->connections.size());
        ASSERT_EQ(0, redirect_upstream->connections.size());
    }
}

INSTANTIATE_TEST_SUITE_P(DnsRouting, NotConnectedNoKillSwitch,
        testing::Combine(testing::Values(VPN_MODE_GENERAL, VPN_MODE_SELECTIVE), testing::Values(VPN_CA_DEFAULT),
                testing::Values("example.com"), testing::Values("example.com", "github.com"), testing::Bool()));

// Endpoint upstream is not connected and the kill switch is ON: DNS queries are dropped, except those for
// app-requested domains, which are treated as EXCLUDED. The `dns_alt_exclusions_route` parameter selects whether
// such queries are forwarded to the system DNS proxy (false) or sent to their original destination through the
// bypass upstream (true).
class AppInitiatedDnsRouting : public DnsRoutingBase, public testing::WithParamInterface<AltExcRouteFlag> {
public:
    static constexpr const char *APP_REQUEST_DOMAIN = "app-requested.example.com";

    void SetUp() override {
        // The flag must be set before the tunnel (and thus the DNS handler) is initialized in the base `SetUp`.
        vpn.listener_config.dns_alt_exclusions_route = GetParam();
        DnsRoutingBase::SetUp();
        vpn.kill_switch_on = true;
        vpn.tunnel->on_before_endpoint_disconnect(redirect_upstream.get());
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_SESSION_CLOSED, nullptr);
        vpn.tunnel->on_after_endpoint_disconnect(redirect_upstream.get());
        vpn_network_manager_notify_app_request_domain(APP_REQUEST_DOMAIN, -1);
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }

    void TearDown() override {
        vpn_network_manager_notify_app_request_domain(APP_REQUEST_DOMAIN, 0);

        DnsRoutingBase::TearDown();
    }
};

TEST_P(AppInitiatedDnsRouting, MatchingDomain) {
    bool alt_route = GetParam();
    ASSERT_NO_FATAL_FAILURE(raise_dns_request(APP_REQUEST_DOMAIN));

    if (alt_route) {
        run_event_loop_once();
        // The app-requested domain is treated as EXCLUDED; with the alternative route it must go to its original
        // destination through the bypass upstream instead of the system DNS proxy.
        ASSERT_EQ(1, bypass_upstream->connections.size());
        ASSERT_EQ(dst, bypass_upstream->last_destination);
        ASSERT_EQ(0, redirect_upstream->connections.size());
        ASSERT_EQ(0, system_complete);
        ASSERT_EQ(0, system_unexpected);
    } else {
        this->mock_system_dns_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = AG_FMT("{}.", APP_REQUEST_DOMAIN)},
        });
        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        ASSERT_EQ(1, this->system_complete);
        ASSERT_EQ(0, this->system_unexpected);
        ASSERT_EQ(0, bypass_upstream->connections.size());
        ASSERT_EQ(0, redirect_upstream->connections.size());
    }
}

TEST_P(AppInitiatedDnsRouting, NonMatchingDomain) {
    constexpr auto TIMEOUT = ag::Millis{1000};
    ASSERT_NO_FATAL_FAILURE(raise_dns_request("example.org"));
    vpn_event_loop_exit(this->ev_loop.get(), TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    ASSERT_EQ(0, this->system_complete);
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, bypass_upstream->connections.size());
    ASSERT_EQ(0, redirect_upstream->connections.size());
}

INSTANTIATE_TEST_SUITE_P(DnsRouting, AppInitiatedDnsRouting, testing::Bool());

class CustomDnsRouting : public DnsRouting {
public:
    void SetUp() override {
        vpn.parameters.cert_verify_handler = {&cert_verify_handler, this};
        vpn.parameters.handler = {&vpn_handler, this};
        vpn.parameters.network_manager = network_manager.get();

        redirect_upstream = std::make_unique<TestUpstream>();
        ASSERT_TRUE(redirect_upstream->init(&vpn, {&redirect_upstream_handler, this}));
        vpn.endpoint_upstream = redirect_upstream;
        bypass_upstream = std::make_unique<TestUpstream>();
        ASSERT_TRUE(bypass_upstream->init(&vpn, {&bypass_upstream_handler, this}));
        vpn.bypass_upstream = bypass_upstream;

        auto system_address = mock_system_dns_server->start(
                SocketAddress("127.0.0.1"), this->ev_loop.get(), this->network_manager->socket,
                [this] {
                    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_complete;
                },
                [this](std::optional<MockDnsServer::Request>, MockDnsServer::Request) {
                    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_unexpected;
                    return std::nullopt;
                });
        ASSERT_TRUE(system_address.has_value());
        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        vpn_network_manager_update_system_dns({.main = {{.address = system_address->str()}}});
        run_event_loop_once();
    }

    void open_connection(VpnConnectAction callback_action, VpnConnectAction expected_action) {
        client_listener = std::make_unique<TestListener>();
        ASSERT_EQ(ClientListener::InitResult::SUCCESS, client_listener->init(&vpn, {&listener_handler, this}));
        vpn.client_listener = client_listener;

        ASSERT_TRUE(vpn.tunnel->init(&vpn));
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_SESSION_OPENED, nullptr);

        ASSERT_NO_FATAL_FAILURE(raise_client_connection(client_id));

        std::optional<VpnConnectAction> action = vpn.tunnel->finalize_connect_action({
                .id = client_id,
                .action = callback_action,
                .appname = "some",
                .uid = 1,
        });
        ASSERT_EQ(action, expected_action);
        vpn.tunnel->complete_connect_request(client_id, action);
        run_event_loop_once();

        if (action == VPN_CA_FORCE_BYPASS) {
            ASSERT_FALSE(bypass_upstream->connections.empty());
            vpn.tunnel->upstream_handler(
                    bypass_upstream, SERVER_EVENT_CONNECTION_OPENED, &bypass_upstream->connections.back());
        } else if (action == VPN_CA_FORCE_REDIRECT) {
            ASSERT_FALSE(redirect_upstream->connections.empty());
            vpn.tunnel->upstream_handler(
                    redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &redirect_upstream->connections.back());
        }

        ASSERT_FALSE(client_listener->connections[client_id].read_enabled);
        vpn.tunnel->listener_handler(client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &client_id);
        ASSERT_TRUE(client_listener->connections[client_id].read_enabled);
    }
};

class DnsAddressExcluded : public CustomDnsRouting {};

TEST_P(DnsAddressExcluded, CheckCreatedUpstreams) {
    auto [mode, action, exclusion, domain] = GetParam();

    vpn.update_exclusions(mode, exclusion);

    ASSERT_NO_FATAL_FAILURE(open_connection(action, action));
    ASSERT_NO_FATAL_FAILURE(raise_dns_request(domain));

    if ((mode == VPN_MODE_GENERAL && exclusion.find(domain) != exclusion.npos)
            || (mode == VPN_MODE_SELECTIVE && exclusion.find(domain) == exclusion.npos)) {
        this->mock_system_dns_server->expect({
                .request =
                        MockDnsServer::Request{
                                .tcp = false,
                                .qtype = 1,
                                .qname = AG_FMT("{}.", domain),
                        },
        });
        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        ASSERT_EQ(1, this->system_complete);
        ASSERT_EQ(0, this->system_unexpected);
        ASSERT_EQ(0, redirect_upstream->connections.size());
    } else {
        run_event_loop_once();
        ASSERT_EQ(1, redirect_upstream->connections.size());
    }

    ASSERT_EQ(0, bypass_upstream->connections.size());
}

INSTANTIATE_TEST_SUITE_P(DnsAddressExcluded, DnsAddressExcluded,
        testing::Values(std::make_tuple(VPN_MODE_GENERAL, VPN_CA_DEFAULT, "2.2.2.2/32", "example.com"),
                std::make_tuple(VPN_MODE_GENERAL, VPN_CA_DEFAULT, "2.2.2.2/32 example.com", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_DEFAULT, "2.2.2.2/32", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_DEFAULT, "2.2.2.2/32 example.com", "example.com")));

class DnsRoutingCustomAction : public CustomDnsRouting {};

TEST_P(DnsRoutingCustomAction, CheckCreatedUpstreams) {
    auto [mode, action, exclusion, domain] = GetParam();

    vpn.update_exclusions(mode, exclusion);

    ASSERT_NO_FATAL_FAILURE(open_connection(action, action));
    ASSERT_NO_FATAL_FAILURE(raise_dns_request(domain));

    if (action == VPN_CA_FORCE_BYPASS) {
        ASSERT_EQ(bypass_upstream->connections.size(), 1);
        ASSERT_EQ(redirect_upstream->connections.size(), 0);
    } else if (action == VPN_CA_FORCE_REDIRECT) {
        ASSERT_EQ(redirect_upstream->connections.size(), 1);
        ASSERT_EQ(bypass_upstream->connections.size(), 0);
    }
}

INSTANTIATE_TEST_SUITE_P(CustomAction, DnsRoutingCustomAction,
        testing::Values(std::make_tuple(VPN_MODE_GENERAL, VPN_CA_FORCE_REDIRECT, "2.2.2.2/32", "example.com"),
                std::make_tuple(VPN_MODE_GENERAL, VPN_CA_FORCE_BYPASS, "2.2.2.2/32", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_FORCE_REDIRECT, "2.2.2.2/32", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_FORCE_BYPASS, "2.2.2.2/32", "example.com"),

                std::make_tuple(VPN_MODE_GENERAL, VPN_CA_FORCE_REDIRECT, "", "example.com"),
                std::make_tuple(VPN_MODE_GENERAL, VPN_CA_FORCE_BYPASS, "", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_FORCE_REDIRECT, "", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_FORCE_BYPASS, "", "example.com"),

                std::make_tuple(VPN_MODE_GENERAL, VPN_CA_FORCE_REDIRECT, "example.com", "example.com"),
                std::make_tuple(VPN_MODE_GENERAL, VPN_CA_FORCE_BYPASS, "example.com", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_FORCE_REDIRECT, "example.com", "example.com"),
                std::make_tuple(VPN_MODE_SELECTIVE, VPN_CA_FORCE_BYPASS, "example.com", "example.com")));

struct DnsRoutingAllProxies : public ::testing::Test {
    int user_complete = 0;
    int user_unexpected = 0;

    int system_complete = 0;
    int system_unexpected = 0;

    int system_ipv6_complete = 0;
    int system_ipv6_unexpected = 0;

    std::unique_ptr<MockDnsServer> user_server = std::make_unique<MockDnsServer>();
    std::unique_ptr<MockDnsServer> system_server = std::make_unique<MockDnsServer>();
    std::unique_ptr<MockDnsServer> system_ipv6_server = std::make_unique<MockDnsServer>();

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    VpnClient vpn;
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    std::shared_ptr<TestUpstream> redirect_upstream;
    std::shared_ptr<TestUpstream> bypass_upstream;
    std::shared_ptr<TestListener> client_listener;

    std::optional<vpn_client::Event> last_raised_vpn_event;

    event_loop::AutoTaskId exit_task;

    DnsRoutingAllProxies()
            : vpn({.ev_loop = this->ev_loop.get()}) {
        Logger::set_log_level(LOG_LEVEL_TRACE);
    }

    void schedule_exit(Millis timeout) {
        exit_task = event_loop::schedule(
                this->ev_loop.get(),
                [this] {
                    vpn_event_loop_exit(this->ev_loop.get(), Millis{0});
                },
                timeout);
    }

    static void vpn_handler(void *arg, vpn_client::Event what, void *) {
        auto *test = (DnsRoutingAllProxies *) arg;
        test->last_raised_vpn_event = what;
    }

    static void redirect_upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (DnsRoutingAllProxies *) arg;
        test->vpn.tunnel->upstream_handler(test->redirect_upstream, what, data);
    }

    static void bypass_upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (DnsRoutingAllProxies *) arg;
        test->vpn.tunnel->upstream_handler(test->bypass_upstream, what, data);
    }

    static void listener_handler(void *arg, ClientEvent what, void *data) {
        auto *test = (DnsRoutingAllProxies *) arg;
        test->vpn.tunnel->listener_handler(test->client_listener, what, data);
    }

    static void dns_proxy_listener_handler(void *arg, ClientEvent what, void *data) {
        auto *test = (DnsRoutingAllProxies *) arg;
        test->vpn.tunnel->listener_handler(test->vpn.dns_proxy_listener, what, data);
    }

    void SetUp() override {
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

        VpnSocksListenerConfig dns_listener_config{};
        vpn.dns_proxy_listener = std::make_unique<SocksListener>(&dns_listener_config);
        ASSERT_EQ(ClientListener::InitResult::SUCCESS,
                vpn.dns_proxy_listener->init(&vpn, {&dns_proxy_listener_handler, this}));
        auto user_server_addr = user_server->start(
                SocketAddress("127.0.0.1"), this->ev_loop.get(), this->network_manager->socket,
                [this] {
                    this->schedule_exit(DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->user_complete;
                },
                [this](std::optional<MockDnsServer::Request> expected, MockDnsServer::Request actual) {
                    if (expected) {
                        fputs(AG_FMT("Expected: tcp: {}, qtype: {}, qname: {}, got: tcp: {}, qtype: {}, qname: {}\n",
                                      expected->tcp, expected->qtype, expected->qname, actual.tcp, actual.qtype,
                                      actual.qname)
                                        .c_str(),
                                stderr);
                    } else {
                        fputs(AG_FMT("Expected: none, got: tcp: {}, qtype: {}, qname: {}\n", actual.tcp, actual.qtype,
                                      actual.qname)
                                        .c_str(),
                                stderr);
                    }
                    this->schedule_exit(DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->user_unexpected;
                    return std::nullopt;
                });
        ASSERT_TRUE(user_server_addr.has_value());
        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        std::string user_server_addr_str = user_server_addr->str();
        const char *upstream = user_server_addr_str.c_str();
        VpnListenerConfig listener_config{.dns_upstreams = {.data = &upstream, .size = 1}};
        vpn.listener_config = vpn_listener_config_clone(&listener_config);
        vpn.parameters.cert_verify_handler = {.func = [](const char *, const sockaddr *, CertVerifyCtx &, void *) {
            return 1;
        }};

        ASSERT_TRUE(vpn.tunnel->init(&vpn));
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_SESSION_OPENED, nullptr);

        auto system_server_addr = system_server->start(
                SocketAddress("127.0.0.1"), this->ev_loop.get(), this->network_manager->socket,
                [this] {
                    this->schedule_exit(DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_complete;
                },
                [this](std::optional<MockDnsServer::Request>, MockDnsServer::Request) {
                    this->schedule_exit(DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_unexpected;
                    return std::nullopt;
                });
        ASSERT_TRUE(system_server_addr.has_value());
        auto system_server_ipv6_addr = system_ipv6_server->start(
                SocketAddress("::1"), this->ev_loop.get(), this->network_manager->socket,
                [this] {
                    this->schedule_exit(DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_ipv6_complete;
                },
                [this](std::optional<MockDnsServer::Request>, MockDnsServer::Request) {
                    this->schedule_exit(DEFAULT_EVENT_LOOP_EXIT_TIMEOUT);
                    ++this->system_ipv6_unexpected;
                    return std::nullopt;
                });
        ASSERT_TRUE(system_server_ipv6_addr.has_value());

        // NOLINTBEGIN(bugprone-unchecked-optional-access)
        vpn_network_manager_update_system_dns({
                .main =
                        {
                                {.address = system_server_addr->str()},
                                {.address = system_server_ipv6_addr->str()},
                        },
        });
        // NOLINTEND(bugprone-unchecked-optional-access)

        vpn_event_loop_exit(this->ev_loop.get(), Millis{0});
        vpn_event_loop_run(this->ev_loop.get());
    }

    void raise_and_complete(ClientConnectRequest event) {
        vpn.tunnel->listener_handler(this->vpn.client_listener, CLIENT_EVENT_CONNECT_REQUEST, &event);
        ASSERT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECT_REQUEST);
        vpn.tunnel->complete_connect_request(event.id,
                vpn.tunnel->finalize_connect_action({
                        .id = event.id,
                        .action = VPN_CA_DEFAULT,
                        .appname = "TestAppName",
                }));
        vpn_event_loop_exit(this->ev_loop.get(), Millis{0});
        vpn_event_loop_run(this->ev_loop.get());
    }

    void accept_and_send(ClientConnectRequest event, std::string qname, ldns_rr_type qtype) {
        vpn.tunnel->listener_handler(this->vpn.client_listener, CLIENT_EVENT_CONNECTION_ACCEPTED, &event.id);

        ldns_pkt *qpkt;
        ASSERT_EQ(LDNS_STATUS_OK, ldns_pkt_query_new_frm_str(&qpkt, qname.c_str(), qtype, LDNS_RR_CLASS_IN, LDNS_RD));
        dns_utils::LdnsPktPtr qpkt_ptr{qpkt};
        dns_utils::LdnsBufferPtr qbuffer = dns_utils::encode_pkt(qpkt);
        ASSERT_TRUE(qbuffer);
        Uint8Span request{ldns_buffer_begin(qbuffer.get()), ldns_buffer_position(qbuffer.get())};

        ASSERT_GT(request.size(), 2);
        RAND_bytes(request.data(), 2);
        if (event.protocol == IPPROTO_TCP) {
            ASSERT_LE(request.size(), UINT16_MAX);
            uint16_t size = request.size();
            size = htons(size);
            ClientRead read{.id = event.id, .data = (uint8_t *) &size, .length = sizeof(size)};
            vpn.tunnel->listener_handler(this->vpn.client_listener, CLIENT_EVENT_READ, &read);
            ASSERT_EQ(read.result, int(read.length));
        }
        ClientRead read{.id = event.id, .data = request.data(), .length = request.size()};
        vpn.tunnel->listener_handler(this->vpn.client_listener, CLIENT_EVENT_READ, &read);
        ASSERT_EQ(read.result, int(read.length));
    }

    void TearDown() override {
        system_ipv6_server.reset();
        system_server.reset();
        user_server.reset();
        vpn.tunnel->deinit();
        vpn.dns_proxy_listener->deinit();
    }
};

TEST_F(DnsRoutingAllProxies, IpVersionsSystem) {
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    TunnelAddress dst_v6 = SocketAddress("[2001:4860:4860::8888]:53");
    SocketAddress src("127.0.0.1:50001");
    SocketAddress src_v6("[::1]:50002");

    vpn.update_exclusions(VPN_MODE_GENERAL, "*.example.org *.example.com");

    int i = 0;
    int j = 0;
    for (const char *dname : {"example.org", "example.com"}) {
        int complete_before = system_complete;
        int complete_v6_before = system_ipv6_complete;

        ClientConnectRequest udp_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_UDP,
                .src = &src,
                .dst = &dst,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
        ClientConnectRequest tcp_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_TCP,
                .src = &src,
                .dst = &dst,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(tcp_event));
        ClientConnectRequest udp6_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_UDP,
                .src = &src_v6,
                .dst = &dst_v6,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp6_event));
        ClientConnectRequest tcp6_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_TCP,
                .src = &src_v6,
                .dst = &dst_v6,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(tcp6_event));

        std::string udp_event_name = AG_FMT("{}.{}.", j++, dname);
        std::string udp6_event_name = AG_FMT("{}.{}.", j++, dname);

        ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, udp_event_name, LDNS_RR_TYPE_A));
        ASSERT_NO_FATAL_FAILURE(accept_and_send(udp6_event, udp6_event_name, LDNS_RR_TYPE_A));

        system_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = udp_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", udp_event_name, i++)},
                        },
        });
        system_ipv6_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = udp6_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", udp6_event_name, i++)},
                        },
        });

        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        vpn_event_loop_finalize_exit(this->ev_loop.get());

        ASSERT_EQ(0, system_unexpected);
        ASSERT_EQ(0, system_ipv6_unexpected);
        ASSERT_EQ(complete_before + 1, system_complete);
        ASSERT_EQ(complete_v6_before + 1, system_ipv6_complete);

        std::string tcp_event_name = AG_FMT("{}.{}.", j++, dname);
        std::string tcp6_event_name = AG_FMT("{}.{}.", j++, dname);

        ASSERT_NO_FATAL_FAILURE(accept_and_send(tcp_event, tcp_event_name, LDNS_RR_TYPE_A));
        ASSERT_NO_FATAL_FAILURE(accept_and_send(tcp6_event, tcp6_event_name, LDNS_RR_TYPE_A));

        system_server->expect({
                .request = MockDnsServer::Request{.tcp = true, .qtype = 1, .qname = tcp_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", tcp_event_name, i++)},
                        },
        });
        system_ipv6_server->expect({
                .request = MockDnsServer::Request{.tcp = true, .qtype = 1, .qname = tcp6_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", tcp6_event_name, i++)},
                        },
        });

        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        vpn_event_loop_finalize_exit(this->ev_loop.get());

        ASSERT_EQ(0, system_unexpected);
        ASSERT_EQ(0, system_ipv6_unexpected);
        ASSERT_EQ(complete_before + 2, system_complete);
        ASSERT_EQ(complete_v6_before + 2, system_ipv6_complete);
    }

    ASSERT_GT(i, 0);
    while (--i >= 0) {
        auto ret =
                vpn.domain_filter.match_tag({.addr = SocketAddress(AG_FMT("1.1.1.{}", i)), .appname = "TestAppName"});
        ASSERT_EQ(DFMS_SUSPECT_EXCLUSION, ret.status);
    }
}

TEST_F(DnsRoutingAllProxies, IpVersionsUser) {
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    TunnelAddress dst_v6 = SocketAddress("[2001:4860:4860::8888]:53");
    SocketAddress src("127.0.0.1:50001");
    SocketAddress src_v6("[::1]:50002");

    int i = 0;
    int j = 0;
    for (const char *dname : {"example.org", "example.com"}) {
        int complete_before = user_complete;

        ClientConnectRequest udp_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_UDP,
                .src = &src,
                .dst = &dst,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
        ClientConnectRequest tcp_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_TCP,
                .src = &src,
                .dst = &dst,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(tcp_event));
        ClientConnectRequest udp6_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_UDP,
                .src = &src_v6,
                .dst = &dst_v6,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp6_event));
        ClientConnectRequest tcp6_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_TCP,
                .src = &src_v6,
                .dst = &dst_v6,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(tcp6_event));

        std::string udp_event_name = AG_FMT("{}.{}.", j++, dname);
        std::string udp6_event_name = AG_FMT("{}.{}.", j++, dname);

        ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, udp_event_name, LDNS_RR_TYPE_A));
        ASSERT_NO_FATAL_FAILURE(accept_and_send(udp6_event, udp6_event_name, LDNS_RR_TYPE_A));

        user_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = udp_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", udp_event_name, i++)},
                        },
        });
        user_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = 1, .qname = udp6_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", udp6_event_name, i++)},
                        },
        });

        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        vpn_event_loop_finalize_exit(this->ev_loop.get());

        ASSERT_EQ(0, system_unexpected);
        ASSERT_EQ(0, system_ipv6_unexpected);
        ASSERT_EQ(0, user_unexpected);
        ASSERT_EQ(complete_before + 1, user_complete);

        std::string tcp_event_name = AG_FMT("{}.{}.", j++, dname);
        std::string tcp6_event_name = AG_FMT("{}.{}.", j++, dname);

        ASSERT_NO_FATAL_FAILURE(accept_and_send(tcp_event, tcp_event_name, LDNS_RR_TYPE_A));
        ASSERT_NO_FATAL_FAILURE(accept_and_send(tcp6_event, tcp6_event_name, LDNS_RR_TYPE_A));

        user_server->expect({
                .request = MockDnsServer::Request{.tcp = true, .qtype = 1, .qname = tcp_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", tcp_event_name, i++)},
                        },
        });
        user_server->expect({
                .request = MockDnsServer::Request{.tcp = true, .qtype = 1, .qname = tcp6_event_name},
                .response =
                        MockDnsServer::Response{
                                .rcode = 0,
                                .answer = {AG_FMT("{} 60 IN A 1.1.1.{}", tcp6_event_name, i++)},
                        },
        });

        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        vpn_event_loop_finalize_exit(this->ev_loop.get());

        ASSERT_EQ(0, system_unexpected);
        ASSERT_EQ(0, system_ipv6_unexpected);
        ASSERT_EQ(0, user_unexpected);
        ASSERT_EQ(complete_before + 2, user_complete);
    }
}

TEST_F(DnsRoutingAllProxies, RecordTypes) {
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    SocketAddress src("127.0.0.1:50001");

    for (ldns_rr_type qtype : {LDNS_RR_TYPE_A, LDNS_RR_TYPE_AAAA, LDNS_RR_TYPE_CNAME, LDNS_RR_TYPE_TXT,
                 LDNS_RR_TYPE_HTTPS, LDNS_RR_TYPE_SVCB}) {
        ClientConnectRequest udp_event{
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_UDP,
                .src = &src,
                .dst = &dst,
                .app_name = "TestAppName",
        };
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
        ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "example.org.", qtype));
        user_server->expect({
                .request = MockDnsServer::Request{.tcp = false, .qtype = qtype, .qname = "example.org."},
                .response = MockDnsServer::Response{.rcode = LDNS_RCODE_REFUSED},
        });
        int complete_before = this->user_complete;
        vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
        vpn_event_loop_run(this->ev_loop.get());
        vpn_event_loop_finalize_exit(this->ev_loop.get());
        ASSERT_EQ(complete_before + 1, this->user_complete);
        ASSERT_EQ(0, this->user_unexpected);
        ASSERT_EQ(0, this->system_unexpected);
        ASSERT_EQ(0, this->system_ipv6_unexpected);
    }
}

TEST_F(DnsRoutingAllProxies, ExclusionSuspectsGeneral) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    SocketAddress src("127.0.0.1:50001");
    ClientConnectRequest udp_event{
            .id = this->vpn.listener_conn_id_generator.get(),
            .protocol = IPPROTO_UDP,
            .src = &src,
            .dst = &dst,
            .app_name = "TestAppName",
    };
    ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
    ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "example.org.", LDNS_RR_TYPE_A));
    system_server->expect({
            .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_A, .qname = "example.org."},
            .response =
                    MockDnsServer::Response{
                            .rcode = LDNS_RCODE_NOERROR,
                            .answer = {"example.org. 60 IN A 1.2.3.4"},
                    },
    });
    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    vpn_event_loop_finalize_exit(this->ev_loop.get());
    ASSERT_EQ(1, this->system_complete);
    ASSERT_EQ(0, this->user_unexpected);
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, this->system_ipv6_unexpected);
    auto ret = vpn.domain_filter.match_tag({.addr = SocketAddress("1.2.3.4"), .appname = "TestAppName"});
    ASSERT_EQ(DFMS_SUSPECT_EXCLUSION, ret.status);
}

TEST_F(DnsRoutingAllProxies, ExclusionSuspectsShortTtl) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    SocketAddress src("127.0.0.1:50001");
    ClientConnectRequest udp_event{
            .id = this->vpn.listener_conn_id_generator.get(),
            .protocol = IPPROTO_UDP,
            .src = &src,
            .dst = &dst,
            .app_name = "TestAppName",
    };
    ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
    ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "example.org.", LDNS_RR_TYPE_A));
    system_server->expect({
            .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_A, .qname = "example.org."},
            .response =
                    MockDnsServer::Response{
                            .rcode = LDNS_RCODE_NOERROR,
                            .answer = {"example.org. 1 IN A 1.2.3.4"},
                    },
    });
    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    vpn_event_loop_finalize_exit(this->ev_loop.get());
    ASSERT_EQ(1, this->system_complete);
    ASSERT_EQ(0, this->user_unexpected);
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, this->system_ipv6_unexpected);
    // EC-21: the 1 s answer TTL must not shorten the direct hint below the 300 s floor.
    std::this_thread::sleep_for(std::chrono::milliseconds{1500});
    auto ret = vpn.domain_filter.match_tag({.addr = SocketAddress("1.2.3.4"), .appname = "TestAppName"});
    ASSERT_EQ(DFMS_SUSPECT_EXCLUSION, ret.status);
}

TEST_F(DnsRoutingAllProxies, ExclusionSuspectsSelective) {
    vpn.update_exclusions(VPN_MODE_SELECTIVE, "example.org");
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    SocketAddress src("127.0.0.1:50001");
    ClientConnectRequest udp_event{
            .id = this->vpn.listener_conn_id_generator.get(),
            .protocol = IPPROTO_UDP,
            .src = &src,
            .dst = &dst,
            .app_name = "TestAppName",
    };
    ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
    ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "example.org.", LDNS_RR_TYPE_A));
    user_server->expect({
            .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_A, .qname = "example.org."},
            .response =
                    MockDnsServer::Response{
                            .rcode = LDNS_RCODE_NOERROR,
                            .answer = {"example.org. 60 IN A 1.2.3.4"},
                    },
    });
    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    vpn_event_loop_finalize_exit(this->ev_loop.get());
    ASSERT_EQ(1, this->user_complete);
    ASSERT_EQ(0, this->user_unexpected);
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, this->system_ipv6_unexpected);
    auto ret = vpn.domain_filter.match_tag({.addr = SocketAddress("1.2.3.4"), .appname = "TestAppName"});
    ASSERT_EQ(DFMS_SUSPECT_EXCLUSION, ret.status);
}

TEST_F(DnsRoutingAllProxies, RemoveSvcParamsEchConfig) {
    TunnelAddress dst = SocketAddress("8.8.8.8:53");
    SocketAddress src("127.0.0.1:50001");

    // Without exclusion.
    ClientConnectRequest udp_event{
            .id = this->vpn.listener_conn_id_generator.get(),
            .protocol = IPPROTO_UDP,
            .src = &src,
            .dst = &dst,
            .app_name = "TestAppName",
    };
    ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
    ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "tls-ech.dev.", LDNS_RR_TYPE_HTTPS));
    user_server->expect({
            .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_HTTPS, .qname = "tls-ech.dev."},
            .response =
                    MockDnsServer::Response{
                            .rcode = LDNS_RCODE_NOERROR,
                            .answer = {"tls-ech.dev.\t60\tIN\tHTTPS\t1 . echconfig=AEn+DQBFKwAgACABWIHUGj4u+"
                                       "PIggYXcR5JF0gYk3dCRioBW8uJq9H4mKAAIAAEAAQABAANAEnB1YmxpYy50bHMtZWNoLmRldgAA\n"},
                    },
    });
    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    vpn_event_loop_finalize_exit(this->ev_loop.get());
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, this->system_ipv6_unexpected);
    ASSERT_EQ(0, this->user_unexpected);
    ASSERT_EQ(1, this->user_complete);
    ASSERT_TRUE(this->client_listener->closed_connections.contains(udp_event.id));
    ASSERT_TRUE(this->client_listener->closed_connections[udp_event.id].last_send);
    // NOLINTBEGIN(bugprone-unchecked-optional-access)
    dns_utils::LdnsPktPtr pkt =
            dns_utils::decode_pkt({this->client_listener->closed_connections[udp_event.id].last_send->data(),
                    this->client_listener->closed_connections[udp_event.id].last_send->size()});
    // NOLINTEND(bugprone-unchecked-optional-access)
    ASSERT_TRUE(pkt);
    ASSERT_EQ(1, ldns_rr_list_rr_count(ldns_pkt_answer(pkt.get())));
    DeclPtr<char, &free> str{ldns_rr2str(ldns_rr_list_rr(ldns_pkt_answer(pkt.get()), 0))};
    ASSERT_STREQ("tls-ech.dev.\t60\tIN\tHTTPS\t1 . echconfig=AEn+DQBFKwAgACABWIHUGj4u+"
                 "PIggYXcR5JF0gYk3dCRioBW8uJq9H4mKAAIAAEAAQABAANAEnB1YmxpYy50bHMtZWNoLmRldgAA\n",
            str.get());

    // With exclusion in GENERAL mode.
    vpn.update_exclusions(VPN_MODE_GENERAL, "tls-ech.dev");
    udp_event = {
            .id = this->vpn.listener_conn_id_generator.get(),
            .protocol = IPPROTO_UDP,
            .src = &src,
            .dst = &dst,
            .app_name = "TestAppName",
    };
    ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
    ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "tls-ech.dev.", LDNS_RR_TYPE_HTTPS));
    system_server->expect({
            .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_HTTPS, .qname = "tls-ech.dev."},
            .response =
                    MockDnsServer::Response{
                            .rcode = LDNS_RCODE_NOERROR,
                            .answer = {"tls-ech.dev. 60 IN HTTPS 1 . "
                                       "echconfig=AEn+DQBFKwAgACABWIHUGj4u+"
                                       "PIggYXcR5JF0gYk3dCRioBW8uJq9H4mKAAIAAEAAQABAANAEnB1YmxpYy50bHMtZWNoLmRldgAA"},
                    },
    });
    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    vpn_event_loop_finalize_exit(this->ev_loop.get());
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, this->system_ipv6_unexpected);
    ASSERT_EQ(0, this->user_unexpected);
    ASSERT_EQ(1, this->system_complete);
    ASSERT_TRUE(this->client_listener->closed_connections.contains(udp_event.id));
    ASSERT_TRUE(this->client_listener->closed_connections[udp_event.id].last_send);
    // NOLINTBEGIN(bugprone-unchecked-optional-access)
    pkt = dns_utils::decode_pkt({this->client_listener->closed_connections[udp_event.id].last_send->data(),
            this->client_listener->closed_connections[udp_event.id].last_send->size()});
    // NOLINTEND(bugprone-unchecked-optional-access)
    ASSERT_TRUE(pkt);
    ASSERT_EQ(1, ldns_rr_list_rr_count(ldns_pkt_answer(pkt.get())));
    str.reset(ldns_rr2str(ldns_rr_list_rr(ldns_pkt_answer(pkt.get()), 0)));
    ASSERT_STREQ("tls-ech.dev.\t60\tIN\tHTTPS\t1 .\n", str.get());

    // With exclusion in SELECTIVE mode.
    vpn.update_exclusions(VPN_MODE_SELECTIVE, "1.tls-ech.dev");
    udp_event = {
            .id = this->vpn.listener_conn_id_generator.get(),
            .protocol = IPPROTO_UDP,
            .src = &src,
            .dst = &dst,
            .app_name = "TestAppName",
    };
    ASSERT_NO_FATAL_FAILURE(raise_and_complete(udp_event));
    ASSERT_NO_FATAL_FAILURE(accept_and_send(udp_event, "1.tls-ech.dev.", LDNS_RR_TYPE_HTTPS));
    user_server->expect({
            .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_HTTPS, .qname = "1.tls-ech.dev."},
            .response =
                    MockDnsServer::Response{
                            .rcode = LDNS_RCODE_NOERROR,
                            .answer = {"1.tls-ech.dev. 60 IN HTTPS 1 . "
                                       "echconfig=AEn+DQBFKwAgACABWIHUGj4u+"
                                       "PIggYXcR5JF0gYk3dCRioBW8uJq9H4mKAAIAAEAAQABAANAEnB1YmxpYy50bHMtZWNoLmRldgAA"},
                    },
    });
    vpn_event_loop_exit(this->ev_loop.get(), DEFAULT_TIMEOUT);
    vpn_event_loop_run(this->ev_loop.get());
    vpn_event_loop_finalize_exit(this->ev_loop.get());
    ASSERT_EQ(0, this->system_unexpected);
    ASSERT_EQ(0, this->system_ipv6_unexpected);
    ASSERT_EQ(0, this->user_unexpected);
    ASSERT_EQ(2, this->user_complete);
    ASSERT_TRUE(this->client_listener->closed_connections.contains(udp_event.id));
    ASSERT_TRUE(this->client_listener->closed_connections[udp_event.id].last_send);
    // NOLINTBEGIN(bugprone-unchecked-optional-access)
    pkt = dns_utils::decode_pkt({this->client_listener->closed_connections[udp_event.id].last_send->data(),
            this->client_listener->closed_connections[udp_event.id].last_send->size()});
    // NOLINTEND(bugprone-unchecked-optional-access)
    ASSERT_TRUE(pkt);
    ASSERT_EQ(1, ldns_rr_list_rr_count(ldns_pkt_answer(pkt.get())));
    str.reset(ldns_rr2str(ldns_rr_list_rr(ldns_pkt_answer(pkt.get()), 0)));
    ASSERT_STREQ("1.tls-ech.dev.\t60\tIN\tHTTPS\t1 .\n", str.get());
}

// ---- Counters of the numbers-only "[DNSSTAT]" line ----

namespace {

constexpr auto STAT_RUN_LIMIT = ag::Millis{5000};
// A system DNS query that nobody answers ends with the DNS client's own 30 s timeout at the latest.
constexpr auto STAT_TIMEOUT_RUN_LIMIT = ag::Millis{45000};

// Captures the "[DNSSTAT]" lines the tunnel logs and puts the default stderr sink back on destruction.
class DnsStatCapture {
public:
    DnsStatCapture() {
        ag::Logger::set_callback([this](ag::LogLevel, std::string_view message) {
            if (message.find("[DNSSTAT]") == std::string_view::npos) {
                return;
            }
            while (!message.empty() && (message.back() == '\n' || message.back() == '\r')) {
                message.remove_suffix(1);
            }
            std::scoped_lock l(m_mutex);
            m_lines.emplace_back(message);
        });
    }
    ~DnsStatCapture() {
        ag::Logger::set_callback(ag::Logger::LOG_TO_STDERR);
    }

    DnsStatCapture(const DnsStatCapture &) = delete;
    DnsStatCapture &operator=(const DnsStatCapture &) = delete;
    DnsStatCapture(DnsStatCapture &&) = delete;
    DnsStatCapture &operator=(DnsStatCapture &&) = delete;

    std::vector<std::string> take() {
        std::scoped_lock l(m_mutex);
        return std::exchange(m_lines, {});
    }

private:
    std::mutex m_mutex;
    std::vector<std::string> m_lines;
};

// For every class of resolver, every query ends as exactly one of: answered, bad, unsent or lost.
void expect_dns_stat_invariant(const DnsStats &s) {
    const std::pair<const char *, const DnsClassCounters *> classes[] = {
            {"vpn", &s.vpn}, {"sys4", &s.sys4}, {"sys6", &s.sys6}, {"pub", &s.pub}, {"pub_cf", &s.pub_cf},
            {"res", &s.res}};
    for (const auto &[name, c] : classes) {
        EXPECT_EQ(c->q, c->a + c->bad + c->unsent + c->lost) << name;
    }
}

} // namespace

// The user DNS, the IPv4 system server and the IPv6 system server of `DnsRoutingAllProxies`, with the counters
// read straight from the tunnel.
class DnsStatTest : public DnsRoutingAllProxies {
public:
    SocketAddress src4{"127.0.0.1:50001"};
    SocketAddress src6{"[::1]:50002"};
    TunnelAddress dst4 = SocketAddress("8.8.8.8:53");
    TunnelAddress dst6 = SocketAddress("[2001:4860:4860::8888]:53");

    void SetUp() override {
        DnsRoutingAllProxies::SetUp();
        if (HasFatalFailure()) {
            return;
        }
        // SetUp already started the system proxies (the empty list, then the mock servers) and the change
        // notification may still be queued: let it run, then count from zero.
        run_for(ag::Millis{100});
        vpn.tunnel->dns_stats = {};
    }

    const DnsStats &stats() const {
        return vpn.tunnel->dns_stats;
    }

    void run_for(ag::Millis duration) {
        vpn_event_loop_exit(this->ev_loop.get(), duration);
        vpn_event_loop_run(this->ev_loop.get());
        vpn_event_loop_finalize_exit(this->ev_loop.get());
    }

    template <typename Pred>
    bool run_until(Pred pred, ag::Millis limit) {
        auto deadline = std::chrono::steady_clock::now() + limit;
        while (!pred() && std::chrono::steady_clock::now() < deadline) {
            run_for(ag::Millis{20});
        }
        return pred();
    }

    // `run_for()` can end early: a mock server that has done its part schedules an exit of the loop
    void wait_full(ag::Millis duration) {
        run_until(
                [] {
                    return false;
                },
                duration);
    }

    ClientConnectRequest udp_request(bool ipv6) {
        return {
                .id = this->vpn.listener_conn_id_generator.get(),
                .protocol = IPPROTO_UDP,
                .src = ipv6 ? &src6 : &src4,
                .dst = ipv6 ? &dst6 : &dst4,
                .app_name = "TestAppName",
        };
    }

    // Opens an application UDP connection, flags it as the core's own pre-resolve when asked, sends one A query.
    void send_query(std::string_view name, bool ipv6 = false, bool pre_resolve = false) {
        ClientConnectRequest event = udp_request(ipv6);
        ASSERT_NO_FATAL_FAILURE(raise_and_complete(event));
        if (pre_resolve) {
            khiter_t it = kh_get(connections_by_id, vpn.tunnel->connections.by_client_id, event.id);
            ASSERT_NE(it, kh_end(vpn.tunnel->connections.by_client_id));
            VpnConnection *conn = kh_value(vpn.tunnel->connections.by_client_id, it);
            vpn.tunnel->dns_handler->notify_vpn_resolver_connection(conn->server_id);
        }
        ASSERT_NO_FATAL_FAILURE(accept_and_send(event, AG_FMT("{}.", name), LDNS_RR_TYPE_A));
    }

    // Six queries, the last one `period` after the others. The mock servers ignore what they do not expect.
    void ask_in_vain(std::string_view name, ag::Millis period) {
        for (int i = 0; i < 5; ++i) {
            ASSERT_NO_FATAL_FAILURE(send_query(name));
        }
        wait_full(period);
        ASSERT_NO_FATAL_FAILURE(send_query(name));
        wait_full(ag::Millis{100});
    }

#ifdef _WIN32
    // Ends the pending overlapped reads of all UDP sockets of this process on 127.0.0.1, as a filter driver does when
    // it is unloaded. Only the DNS proxies have such reads: everything else here waits for readiness.
    static int cancel_udp_reads() {
        int cancelled = 0;
        for (uintptr_t handle = 4; handle < 0x20000; handle += 4) {
            sockaddr_in addr{};
            int addr_size = sizeof(addr);
            int type = 0;
            int type_size = sizeof(type);
            if (0 == getsockname(SOCKET(handle), (sockaddr *) &addr, &addr_size) && addr.sin_family == AF_INET
                    && addr.sin_addr.s_addr == htonl(INADDR_LOOPBACK)
                    && 0 == getsockopt(SOCKET(handle), SOL_SOCKET, SO_TYPE, (char *) &type, &type_size)
                    && type == SOCK_DGRAM && CancelIoEx(HANDLE(handle), nullptr)) {
                ++cancelled;
            }
        }
        return cancelled;
    }
#endif // _WIN32

    static MockDnsServer::Spec answer_a(std::string_view name) {
        return {
                .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_A, .qname = AG_FMT("{}.", name)},
                .response =
                        MockDnsServer::Response{
                                .rcode = LDNS_RCODE_NOERROR,
                                .answer = {AG_FMT("{}. 60 IN A 1.2.3.4", name)},
                        },
        };
    }

    static MockDnsServer::Spec answer_rcode(std::string_view name, int rcode) {
        return {
                .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_A, .qname = AG_FMT("{}.", name)},
                .response = MockDnsServer::Response{.rcode = rcode},
        };
    }

    static MockDnsServer::Spec no_answer(std::string_view name) {
        return {
                .request = MockDnsServer::Request{.tcp = false, .qtype = LDNS_RR_TYPE_A, .qname = AG_FMT("{}.", name)},
                .response = std::nullopt,
        };
    }
};

TEST_F(DnsStatTest, DirectNameCountedOnSystemProxy) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    system_server->expect(answer_a("example.org"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.a == 1;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().sys4.q, 1u);
    EXPECT_EQ(stats().sys4.bad, 0u);
    EXPECT_EQ(stats().dir_q, 1u);
    EXPECT_EQ(stats().dir_sys4, 1u);
    EXPECT_EQ(stats().dir_sys6, 0u);
    EXPECT_EQ(stats().dir_vpn, 0u); // D-01: a direct-list name is never answered by the VPN DNS
    EXPECT_EQ(stats().vpn.q, 0u);
    EXPECT_EQ(stats().res.q, 0u);
    expect_dns_stat_invariant(stats());
}

// The query of an IPv6 application connection goes through the IPv6 system proxy and counts under `sys6`.
TEST_F(DnsStatTest, DirectNameFromIpv6AppCountedOnSys6) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org", /*ipv6*/ true));
    system_ipv6_server->expect(answer_a("example.org"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys6.a == 1;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().sys6.q, 1u);
    EXPECT_EQ(stats().sys4.q, 0u);
    EXPECT_EQ(stats().dir_sys6, 1u);
    EXPECT_EQ(stats().dir_sys4, 0u);
    expect_dns_stat_invariant(stats());
}

// No answer at all: the DNS client reports the failure after its own timeout (or the DNS proxy turns the silent
// upstream into SERVFAIL sooner). Either way the query is `bad`, and a direct-list name is `dir_bad`.
TEST_F(DnsStatTest, EmptyAnswerCountsBad) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    system_server->expect(no_answer("example.org"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.bad == 1;
            },
            STAT_TIMEOUT_RUN_LIMIT));

    EXPECT_EQ(stats().sys4.q, 1u);
    EXPECT_EQ(stats().sys4.a, 0u);
    EXPECT_EQ(stats().dir_bad, 1u);
    EXPECT_EQ(stats().dir_sys4, 0u);
    expect_dns_stat_invariant(stats());
}

// The DNS proxy turns "the upstream failed" into a SERVFAIL packet, which is data, not an empty result.
TEST_F(DnsStatTest, ServfailAnswerCountsBad) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    system_server->expect(answer_rcode("example.org", LDNS_RCODE_SERVFAIL));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.bad == 1;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().sys4.a, 0u);
    EXPECT_EQ(stats().dir_bad, 1u);
    EXPECT_EQ(stats().dir_sys4, 0u);
    expect_dns_stat_invariant(stats());
}

// "No such domain" is a real answer from a working resolver.
TEST_F(DnsStatTest, NxdomainIsAnAnswer) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    system_server->expect(answer_rcode("example.org", LDNS_RCODE_NXDOMAIN));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.a == 1;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().sys4.bad, 0u);
    EXPECT_EQ(stats().dir_sys4, 1u);
    expect_dns_stat_invariant(stats());
}

// Only IPv6 system servers: no IPv4 system client, so an IPv4 application's query cannot be sent.
TEST_F(DnsStatTest, UnsentQueryCountsUnsent) {
    SystemDnsServers servers = dns_manager_get_system_servers(network_manager->dns);
    std::erase_if(servers.main, [](const SystemDnsServer &server) {
        return server.address.find('[') == std::string::npos;
    });
    ASSERT_FALSE(servers.main.empty());
    vpn_network_manager_update_system_dns(servers);
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4n == 0 && stats().sys6n == 1;
            },
            STAT_RUN_LIMIT));

    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));

    EXPECT_EQ(stats().sys4.q, 1u);
    EXPECT_EQ(stats().sys4.unsent, 1u);
    EXPECT_EQ(stats().sys4.a, 0u);
    EXPECT_EQ(stats().dir_q, 1u);
    EXPECT_EQ(stats().dir_bad, 1u);
    expect_dns_stat_invariant(stats());
}

TEST_F(DnsStatTest, InvariantAcrossProxyRestart) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org example.net");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    ASSERT_NO_FATAL_FAILURE(send_query("example.net"));
    ASSERT_EQ(stats().sys4.q, 2u);
    ASSERT_EQ(stats().sys4.a + stats().sys4.bad, 0u);
    uint64_t restarts_before = stats().sysrst;

    // The queries are pending when the proxy is replaced; their answers can no longer arrive.
    vpn.tunnel->dns_handler->on_network_change();

    EXPECT_EQ(stats().sys4.lost, 2u);
    EXPECT_EQ(stats().dir_bad, 2u);
    EXPECT_EQ(stats().sysrst, restarts_before + 1);
    expect_dns_stat_invariant(stats());
}

// The DNS manager notifies of every list it is given. The same one must not cost the queries in flight.
TEST_F(DnsStatTest, SameServersDoNotRestart) {
    vpn_network_manager_update_system_dns(dns_manager_get_system_servers(network_manager->dns));
    wait_full(ag::Millis{100});
    EXPECT_EQ(stats().sysrst, 0u);
}

// The trap: the DNS handler has given its list of servers away to the proxy that ran before. A proxy without servers
// is no proxy, and the names would go past the DNS of the profile.
TEST_F(DnsStatTest, UserResolverMadeAnewKeepsProfileDns) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_TRUE(vpn.restart_dns_proxy_listener());
    ASSERT_TRUE(vpn.restart_dns_proxy_listener());

    ASSERT_NO_FATAL_FAILURE(send_query("github.com"));
    user_server->expect(answer_a("github.com"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().vpn.a == 1;
            },
            STAT_RUN_LIMIT));
    EXPECT_EQ(stats().sys4.q, 0u);
    expect_dns_stat_invariant(stats());
}

// Queries go out and nothing comes back: the proxy is made anew, once, and then not before the pause is over. A break
// without Kill Switch, when every name goes there, is no exception.
TEST_F(DnsStatTest, SilentSystemResolverMadeAnewOnce) {
    vpn.tunnel->dns_handler->silent_period = ag::Millis{200};
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    std::string password = vpn.dns_proxy_listener_password;
    vpn.tunnel->endpoint_upstream_connected = false;
    ASSERT_NO_FATAL_FAILURE(ask_in_vain("example.org", ag::Millis{300}));
    EXPECT_EQ(stats().sysrst, 1u);
    EXPECT_EQ(stats().sys4.lost, 6u);

    // Still silent, but the pause holds
    ASSERT_NO_FATAL_FAILURE(ask_in_vain("example.org", ag::Millis{300}));
    EXPECT_EQ(stats().sysrst, 1u);
    EXPECT_EQ(vpn.dns_proxy_listener_password, password) << "the user resolver is not touched";
    vpn.tunnel->endpoint_upstream_connected = true;
}

// One answer among the queries shows that the sockets work
TEST_F(DnsStatTest, AnswerEndsSilence) {
    vpn.tunnel->dns_handler->silent_period = ag::Millis{40};
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org example.net");
    for (int i = 0; i < 4; ++i) {
        ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    }
    ASSERT_NO_FATAL_FAILURE(send_query("example.net"));
    system_server->expect(answer_rcode("example.net", LDNS_RCODE_REFUSED));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.bad == 1 || stats().sys4.a == 1;
            },
            STAT_RUN_LIMIT));
    for (int i = 0; i < 4; ++i) {
        ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    }
    wait_full(ag::Millis{100});
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    wait_full(ag::Millis{100});
    EXPECT_EQ(stats().sysrst, 0u);
}

#ifdef _WIN32
// What the logs of a PC with another filter have shown: the filter ends the pending reads of the loopback sockets, and
// the library of the proxy never begins another one. The proxy runs on, deaf.
TEST_F(DnsStatTest, DeafSystemResolverIsHealed) {
    vpn.tunnel->dns_handler->silent_period = ag::Millis{200};
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_GT(cancel_udp_reads(), 0);
    system_server->expect(answer_a("example.org"));
    ASSERT_NO_FATAL_FAILURE(ask_in_vain("example.org", ag::Millis{300}));
    EXPECT_EQ(stats().sys4.a, 0u) << "it was not deaf";
    EXPECT_EQ(stats().sysrst, 1u);

    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.a == 1;
            },
            STAT_RUN_LIMIT));
    expect_dns_stat_invariant(stats());
}
#endif // _WIN32

// Without Kill Switch new connections wait for a while when the session is lost, and so do the names they need. Names
// of the direct list and those the application itself needs to come back do not.
TEST_F(DnsStatTest, TunnelNamesWaitWithTheConnections) {
    vpn_network_manager_notify_app_request_domain("example.com", -1);
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    vpn.tunnel->endpoint_upstream_connected = false;
    vpn.holding_for_tunnel = true;
    ASSERT_NO_FATAL_FAILURE(send_query("github.com"));
    EXPECT_EQ(stats().sys4.q, 0u);
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    EXPECT_EQ(stats().sys4.q, 1u);
    ASSERT_NO_FATAL_FAILURE(send_query("example.com"));
    EXPECT_EQ(stats().sys4.q, 2u);

    vpn.holding_for_tunnel = false;
    ASSERT_NO_FATAL_FAILURE(send_query("github.com"));
    EXPECT_EQ(stats().sys4.q, 3u);
    EXPECT_EQ(stats().vpn.q, 0u);
    vpn.tunnel->endpoint_upstream_connected = true;
    vpn_network_manager_notify_app_request_domain("example.com", 0);
}

// The same for the names that go through the VPN: the listener and the proxy behind it are both new, and they answer.
TEST_F(DnsStatTest, SilentUserResolverMadeAnew) {
    vpn.tunnel->dns_handler->silent_period = ag::Millis{200};
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    std::string password = vpn.dns_proxy_listener_password;
    ASSERT_NO_FATAL_FAILURE(ask_in_vain("github.com", ag::Millis{300}));
    EXPECT_NE(vpn.dns_proxy_listener_password, password);

    ASSERT_NO_FATAL_FAILURE(send_query("github.com"));
    user_server->expect(answer_a("github.com"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().vpn.a == 1;
            },
            STAT_RUN_LIMIT));
    EXPECT_EQ(stats().sysrst, 0u);
    EXPECT_EQ(stats().sys4.q, 0u);
    expect_dns_stat_invariant(stats());
}

// D-07: names that match no domain rule keep going to the VPN DNS (here the user DNS proxy).
TEST_F(DnsStatTest, UnlistedNameCountedUnderVpn) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("github.com"));
    user_server->expect(answer_a("github.com"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().vpn.a == 1;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().vpn.q, 1u);
    EXPECT_EQ(stats().dir_q, 0u);
    EXPECT_EQ(stats().dir_vpn, 0u);
    EXPECT_EQ(stats().sys4.q, 0u);
    expect_dns_stat_invariant(stats());
}

TEST_F(DnsStatTest, PreResolveCountedApart) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("github.com", /*ipv6*/ false, /*pre_resolve*/ true));
    user_server->expect(answer_a("github.com"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().res.a == 1;
            },
            STAT_RUN_LIMIT));
    // The same on the system route, for a direct-list name: counted as `res`, not as `sys4` and not as `dir_*`.
    ASSERT_NO_FATAL_FAILURE(send_query("example.org", /*ipv6*/ false, /*pre_resolve*/ true));
    system_server->expect(answer_a("example.org"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().res.a == 2;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().res.q, 2u);
    EXPECT_EQ(stats().vpn.q, 0u);
    EXPECT_EQ(stats().sys4.q, 0u);
    EXPECT_EQ(stats().sys6.q, 0u);
    EXPECT_EQ(stats().dir_q, 0u);
    EXPECT_EQ(stats().dir_sys4, 0u);
    expect_dns_stat_invariant(stats());
}

// EC-44: the exclusions change after the query was sent. The answer still counts into the class and the direct
// flag it was sent with, even though the name would now be routed to the VPN.
TEST_F(DnsStatTest, ClassFixedAtSend) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    ASSERT_EQ(stats().sys4.q, 1u);
    vpn.update_exclusions(VPN_MODE_GENERAL, "");
    system_server->expect(answer_a("example.org"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.a == 1;
            },
            STAT_RUN_LIMIT));

    EXPECT_EQ(stats().dir_q, 1u);
    EXPECT_EQ(stats().dir_sys4, 1u);
    EXPECT_EQ(stats().vpn.a, 0u);
    EXPECT_EQ(stats().dir_vpn, 0u);
    expect_dns_stat_invariant(stats());
}

TEST_F(DnsStatTest, SystemServerFacts) {
    vpn_network_manager_update_system_dns({.main = {{.address = "127.0.0.1:5301"}, {.address = "127.0.0.2:5302"}}});
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sysrst >= 1 && stats().sys4n == 2;
            },
            STAT_RUN_LIMIT));
    EXPECT_EQ(stats().sys4n, 2u);
    EXPECT_EQ(stats().sys6n, 0u);
    EXPECT_EQ(stats().sysfb, 0u);

    // An empty list: the unfiltered public servers replace it.
    vpn_network_manager_update_system_dns({});
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sysfb == 1;
            },
            STAT_RUN_LIMIT));
    EXPECT_GT(stats().sys4n, 0u);
}

// The core's own Kill Switch setting is the only Kill Switch fact the line reports (EC-13).
TEST_F(DnsStatTest, KillSwitchFactFromCoreSettings) {
    DnsStatCapture capture;
    for (bool on : {true, false}) {
        vpn.kill_switch_on = on;
        capture.take();
        vpn.tunnel->print_stats(true);
        std::vector<std::string> lines = capture.take();
        ASSERT_EQ(lines.size(), 1u);
        EXPECT_NE(lines.front().find(on ? " ks=1 end=1" : " ks=0 end=1"), std::string::npos) << lines.front();
    }
}

// Same as `DnsStatTest`, but the line is checked for names and addresses.
using DnsStatSpyTest = DnsStatTest;

// D-29: the line carries integers and fixed keys only, also with a user DNS, a name on the direct list and an
// IPv6 system server in the list.
TEST_F(DnsStatSpyTest, LineCarriesNoNameOrAddress) {
    SystemDnsServers servers = dns_manager_get_system_servers(network_manager->dns);
    servers.main.push_back({.address = "[fd00::1]:53"});
    vpn_network_manager_update_system_dns(servers);
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys6n == 2;
            },
            STAT_RUN_LIMIT));

    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(send_query("example.org"));
    ASSERT_NO_FATAL_FAILURE(send_query("github.com"));
    system_server->expect(answer_a("example.org"));
    user_server->expect(answer_a("github.com"));
    ASSERT_TRUE(run_until(
            [&] {
                return stats().sys4.a == 1 && stats().vpn.a == 1;
            },
            STAT_RUN_LIMIT));

    DnsStatCapture capture;
    vpn.tunnel->print_stats(true);
    std::vector<std::string> lines = capture.take();
    ASSERT_EQ(lines.size(), 1u);
    const std::string &line = lines.front();
    size_t tag = line.find("[DNSSTAT]");
    ASSERT_NE(tag, std::string::npos) << line;
    std::string tail = line.substr(tag + std::string_view("[DNSSTAT]").size());

    static const std::regex FORMAT(R"(^( [a-z0-9_]+=[0-9]+)+$)");
    EXPECT_TRUE(std::regex_match(tail, FORMAT)) << tail;
    EXPECT_EQ(tail.find('.'), std::string::npos) << tail;
    EXPECT_EQ(tail.find(':'), std::string::npos) << tail;
    EXPECT_EQ(tail.find('['), std::string::npos) << tail;

    std::vector<std::string> forbidden = {"example", "github", "127", "fd00", "TestAppName"};
    forbidden.emplace_back(std::to_string(SocketAddress(vpn.listener_config.dns_upstreams.data[0]).port()));
    for (const SystemDnsServer &server : dns_manager_get_system_servers(network_manager->dns).main) {
        if (SocketAddress address{server.address}; address.valid() && address.port() != 53) {
            forbidden.emplace_back(std::to_string(address.port()));
        }
    }
    for (const std::string &word : forbidden) {
        EXPECT_EQ(tail.find(word), std::string::npos) << word << " in " << tail;
    }
}

// The listener path (no user DNS): an included name goes to the VPN upstream and its answer comes back through
// the DNS handler's own client connection.
class DnsStatListenerTest : public DnsRoutingBase {
public:
    void SetUp() override {
        DnsRoutingBase::SetUp();
        if (HasFatalFailure()) {
            return;
        }
        vpn.tunnel->dns_stats = {};
    }

    const DnsStats &stats() const {
        return vpn.tunnel->dns_stats;
    }

    std::vector<uint8_t> send_query(std::string_view domain) {
        dns_utils::EncodeResult encode_result = dns_utils::encode_request({dns_utils::RT_A, domain});
        EXPECT_TRUE(std::holds_alternative<dns_utils::EncodedRequest>(encode_result));
        auto request = std::get<dns_utils::EncodedRequest>(std::move(encode_result));
        ClientRead read_event = {client_id, request.data.data(), std::size(request.data), 0};
        vpn.tunnel->listener_handler(client_listener, CLIENT_EVENT_READ, &read_event);
        EXPECT_EQ(read_event.result, int(std::size(request.data)));
        return std::move(request.data);
    }

    // Delivers the query as an empty response (QR set, rcode `rcode`) from the endpoint upstream.
    void answer_from_endpoint(std::vector<uint8_t> response, uint8_t rcode) {
        ASSERT_GE(response.size(), 12u);
        response[2] |= 0x80;
        response[3] = (response[3] & 0xf0) | rcode;
        ASSERT_FALSE(redirect_upstream->connections.empty());
        uint64_t server_id = redirect_upstream->connections.back();
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);
        ServerReadEvent event{.id = server_id, .data = response.data(), .length = response.size()};
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_READ, &event);
    }
};

TEST_F(DnsStatListenerTest, UnlistedNameAnsweredThroughListenerCountsUnderVpn) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.org");
    ASSERT_NO_FATAL_FAILURE(open_connection());
    std::vector<uint8_t> query = send_query("github.com");
    run_event_loop_once();

    EXPECT_EQ(stats().vpn.q, 1u);
    EXPECT_EQ(stats().vpn.a, 0u);
    ASSERT_NO_FATAL_FAILURE(answer_from_endpoint(query, 0));

    EXPECT_EQ(stats().vpn.a, 1u);
    EXPECT_EQ(stats().vpn.bad, 0u);
    EXPECT_EQ(stats().dir_q, 0u);
    EXPECT_EQ(stats().dir_vpn, 0u);
    expect_dns_stat_invariant(stats());
}

TEST_F(DnsStatListenerTest, RefusedAnswerThroughListenerCountsBad) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    std::vector<uint8_t> query = send_query("github.com");
    run_event_loop_once();
    ASSERT_NO_FATAL_FAILURE(answer_from_endpoint(query, 5));

    EXPECT_EQ(stats().vpn.q, 1u);
    EXPECT_EQ(stats().vpn.a, 0u);
    EXPECT_EQ(stats().vpn.bad, 1u);
    expect_dns_stat_invariant(stats());
}

// A connection that goes away with an unanswered query leaves the query as lost, so the invariant holds.
TEST_F(DnsStatListenerTest, UnansweredQueryOfClosedConnectionCountsLost) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    send_query("github.com");
    run_event_loop_once();
    ASSERT_EQ(stats().vpn.q, 1u);

    vpn.tunnel->reset_connection(client_id);
    run_event_loop_once();

    EXPECT_EQ(stats().vpn.lost, 1u);
    expect_dns_stat_invariant(stats());
}

// The session that carried the core's connection has broken, and the program asks again from the same port. The old
// connection would only swallow its query.
TEST_F(DnsStatListenerTest, QueryAfterABrokenSessionOpensAnotherConnection) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    uint64_t broken = NON_ID;
    for (int breaks = 0; breaks < 2; ++breaks) {
        send_query("github.com");
        run_event_loop_once();
        ASSERT_FALSE(redirect_upstream->connections.empty());
        uint64_t server_id = redirect_upstream->connections.back();
        ASSERT_NE(server_id, broken);
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_CLOSED, &server_id);
        broken = server_id;
    }
    run_event_loop_once(); // now nothing is left of the broken ones

    std::vector<uint8_t> query = send_query("github.com");
    run_event_loop_once();
    ASSERT_NE(redirect_upstream->connections.back(), broken);
    ASSERT_NO_FATAL_FAILURE(answer_from_endpoint(query, 0));
    EXPECT_EQ(stats().vpn.a, 1u);

    vpn.tunnel->reset_connection(client_id);
    run_event_loop_once();
    EXPECT_EQ(stats().vpn.lost, 2u);
    expect_dns_stat_invariant(stats());
}

// The window of the upstream is used up, and the program asks again from the same port. Its queries go out as soon as
// the window opens, no more of them than it takes.
TEST_F(DnsStatListenerTest, QueriesWaitForTheWindow) {
    auto open_window = [this] {
        redirect_upstream->window = 1;
        ServerDataSentEvent event{.id = redirect_upstream->connections.back()};
        vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_DATA_SENT, &event);
        run_event_loop_once();
    };
    redirect_upstream->window = 1;
    ASSERT_NO_FATAL_FAILURE(open_connection());
    send_query("github.com");
    run_event_loop_once();
    ASSERT_FALSE(redirect_upstream->connections.empty());
    uint64_t server_id = redirect_upstream->connections.back();
    vpn.tunnel->upstream_handler(redirect_upstream, SERVER_EVENT_CONNECTION_OPENED, &server_id);
    ASSERT_EQ(redirect_upstream->sent_packets, 1u);

    send_query("github.com");
    send_query("github.com");
    run_event_loop_once();
    ASSERT_EQ(redirect_upstream->sent_packets, 1u);

    for (size_t sent = 2; sent <= 3; ++sent) {
        open_window();
        ASSERT_EQ(redirect_upstream->sent_packets, sent);
    }
}

class DnsStatAltTest : public DnsRoutingBase {
public:
    void SetUp() override {
        // The flag must be set before the tunnel (and thus the DNS handler) is initialized in the base `SetUp`.
        vpn.listener_config.dns_alt_exclusions_route = true;
        DnsRoutingBase::SetUp();
        if (HasFatalFailure()) {
            return;
        }
        vpn.tunnel->dns_stats = {};
    }
};

// EC-16: the product never sets the flag. A direct-list query that takes the alternative route is counted as
// `alt_q` and nothing else.
TEST_F(DnsStatAltTest, AltRouteCountsAltQ) {
    vpn.update_exclusions(VPN_MODE_GENERAL, "example.com");
    ASSERT_NO_FATAL_FAILURE(open_connection());
    ASSERT_NO_FATAL_FAILURE(raise_dns_request("example.com"));
    run_event_loop_once();

    EXPECT_EQ(vpn.tunnel->dns_stats.alt_q, 1u);
    EXPECT_EQ(vpn.tunnel->dns_stats.dir_q, 0u);
    EXPECT_EQ(vpn.tunnel->dns_stats.sys4.q, 0u);
    EXPECT_EQ(vpn.tunnel->dns_stats.vpn.q, 0u);
    expect_dns_stat_invariant(vpn.tunnel->dns_stats);
}
