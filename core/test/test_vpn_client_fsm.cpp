#include <thread>

#include <gtest/gtest.h>

#include "connection_statistics.h"
#include "direct_upstream.h"
#include "socks_listener.h"
#include "upstream_multiplexer.h"
#include "vpn/internal/vpn_client.h"
#include "vpn/utils.h"

using namespace ag;

static vpn_client::Event last_raised_vpn_event;
static std::optional<ClientConnectResult> last_client_connect_result;
static std::optional<VpnConnectAction> last_tunnel_connect_action;

// Observations of the DNS proxy listener start, reset in `VpnClientTest::TearDown()`
static int socks_listener_inits;
// `update_dns_handler_parameters()` calls made while the DNS proxy listener already existed
static int dns_handler_param_updates_with_proxy;
static bool fail_dns_proxy_listener_init;
// `Tunnel::on_exclusions_updated()` calls, and how many of them ran while the DNS proxy listener already existed.
// The exclusion lookups queued there go to the profile DNS only when the listener is up first.
static int exclusions_updates;
static int exclusions_updates_with_proxy;
// `Tunnel::restart_system_dns_proxy()` calls, and how many exclusion updates there had been by the last of them
static int system_dns_restarts;
static int exclusions_updates_at_system_restart;

static void vpn_handler(void *, vpn_client::Event what, void *) {
    last_raised_vpn_event = what;
}

static void noop_client_handler(void *, ClientEvent, void *) {
}

static int cert_verify_handler(
        const char * /*host_name*/, const sockaddr * /*host_ip*/, CertVerifyCtx & /*ctx*/, void * /*arg*/) {
    return 1;
}

class VpnClientTest : public testing::Test {
public:
    static constexpr auto HEALTH_CHECK_PERIOD = Millis{500};

    VpnClientTest()
            : vpn(vpn_client::Parameters{}) {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);
    }

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    VpnClient vpn;
    ServerUpstream *redirect_upstream = nullptr;
    ClientListener *client_listener = nullptr;

    void SetUp() override {
        ASSERT_NO_FATAL_FAILURE(init_and_connect());

        open_session();
        run_event_loop_once();
        ASSERT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECTED);

        VpnListenerConfig listener_config = {};
        VpnError error = listen(listener_config);
        ASSERT_EQ(error.code, VPN_EC_NOERROR) << error.text;
    }

    void init_and_connect() {
        vpn.parameters = {
                .ev_loop = this->ev_loop.get(),
                .network_manager = this->network_manager.get(),
                .handler = {&vpn_handler, this},
                .cert_verify_handler = {&cert_verify_handler, this},
        };

        VpnSettings settings = {};
        VpnError error = vpn.init(&settings);
        ASSERT_EQ(error.code, VPN_EC_NOERROR) << error.text;

        error = vpn.connect(vpn_client::EndpointConnectionConfig{});
        ASSERT_EQ(error.code, VPN_EC_NOERROR) << error.text;
    }

    // The endpoint connector reports the opened session. The FSM moves to CONNECTED only
    // after the event loop runs the deferred finalizer.
    void open_session() const {
        this->redirect_upstream->handler.func(
                this->redirect_upstream->handler.arg, SERVER_EVENT_SESSION_OPENED, nullptr);
    }

    VpnError listen(const VpnListenerConfig &listener_config) {
        VpnSocksListenerConfig socks_listener_config = {};
        return vpn.listen(std::make_unique<SocksListener>(&socks_listener_config), &listener_config);
    }

    void TearDown() override {
        vpn.disconnect();
        vpn.finalize_disconnect();
        vpn.deinit();

        vpn.kill_switch_on = false;
        last_client_connect_result.reset();
        last_tunnel_connect_action.reset();
        socks_listener_inits = 0;
        dns_handler_param_updates_with_proxy = 0;
        fail_dns_proxy_listener_init = false;
        exclusions_updates = 0;
        exclusions_updates_with_proxy = 0;
        system_dns_restarts = 0;
        exclusions_updates_at_system_restart = 0;
    }

    void run_event_loop_once() { // NOLINT(readability-make-member-function-const)
        vpn_event_loop_exit(ev_loop.get(), Millis{0});
        vpn_event_loop_run(ev_loop.get());
    }
};

namespace ag {
struct SocketContext {};
struct DirectUpstream::IcmpRequestInfo {};
DirectUpstream::DirectUpstream(int id)
        : ServerUpstream(id) {
}
DirectUpstream::~DirectUpstream() = default;
bool DirectUpstream::init(VpnClient *vpn, ServerHandler handler) {
    ServerUpstream::init(vpn, handler);
    return true;
}
void DirectUpstream::deinit() {
}
bool DirectUpstream::open_session(std::optional<Millis>) {
    return true;
}
void DirectUpstream::close_session() {
}
uint64_t DirectUpstream::open_connection(const TunnelAddressPair *, int, std::string_view) {
    return 0;
}
void DirectUpstream::close_connection(uint64_t id, bool graceful, bool async) {
}
ssize_t DirectUpstream::send(uint64_t, const uint8_t *, size_t length) {
    return static_cast<ssize_t>(length);
}
void DirectUpstream::consume(uint64_t id, size_t length) {
}
size_t DirectUpstream::available_to_send(uint64_t) {
    return 0;
}
void DirectUpstream::update_flow_control(uint64_t id, TcpFlowCtrlInfo info) {
}
void DirectUpstream::do_health_check() {
}
void DirectUpstream::cancel_health_check() {
}
VpnConnectionStats DirectUpstream::get_connection_stats() const {
    return {};
}
void DirectUpstream::tcp_socket_handler(void *, TcpSocketEvent, void *) {
}
void DirectUpstream::udp_socket_handler(void *, UdpSocketEvent, void *) {
}
void DirectUpstream::on_async_task(void *, TaskId) {
}
uint64_t DirectUpstream::open_tcp_connection(const SocketAddress &) {
    return 0;
}
uint64_t DirectUpstream::open_udp_connection(const SocketAddress &) {
    return 0;
}
void DirectUpstream::on_icmp_request(IcmpEchoRequestEvent &) {
}
void DirectUpstream::cancel_icmp_request(const IcmpRequestKey &, uint16_t) {
}

struct UpstreamInfo {};
class Http2Upstream {};
UpstreamMultiplexer::UpstreamMultiplexer(int id, const VpnUpstreamProtocolConfig &, size_t, MakeUpstream)
        : ServerUpstream(id) {
}
UpstreamMultiplexer::~UpstreamMultiplexer() = default;
bool UpstreamMultiplexer::init(VpnClient *vpn, ServerHandler handler) {
    ServerUpstream::init(vpn, handler);
    auto *test = (VpnClientTest *) vpn->parameters.handler.arg;
    test->redirect_upstream = this;
    return true;
}
void UpstreamMultiplexer::deinit() {
}
bool UpstreamMultiplexer::open_session(std::optional<Millis>) {
    return true;
}
void UpstreamMultiplexer::close_session() {
}
uint64_t UpstreamMultiplexer::open_connection(const TunnelAddressPair *, int, std::string_view) {
    return 0;
}
void UpstreamMultiplexer::close_connection(uint64_t id, bool graceful, bool async) {
}
ssize_t UpstreamMultiplexer::send(uint64_t, const uint8_t *, size_t length) {
    return static_cast<ssize_t>(length);
}
void UpstreamMultiplexer::consume(uint64_t id, size_t length) {
}
size_t UpstreamMultiplexer::available_to_send(uint64_t) {
    return 0;
}
void UpstreamMultiplexer::update_flow_control(uint64_t, TcpFlowCtrlInfo) {
}
void UpstreamMultiplexer::do_health_check() {
}
void UpstreamMultiplexer::cancel_health_check() {
}
VpnConnectionStats UpstreamMultiplexer::get_connection_stats() const {
    return {};
}
void UpstreamMultiplexer::child_upstream_handler(void *, ServerEvent, void *) {
}
void UpstreamMultiplexer::on_icmp_request(IcmpEchoRequestEvent &) {
}
void UpstreamMultiplexer::handle_sleep() {
}
void UpstreamMultiplexer::handle_wake() {
}
int UpstreamMultiplexer::kex_group_nid() const {
    return 0;
}

SocksListener::SocksListener(const VpnSocksListenerConfig *) {
}
SocksListener::~SocksListener() = default;
const SocketAddress &SocksListener::get_listen_address() const {
    static const SocketAddress ADDR("127.0.0.1:1111");
    return ADDR;
}
ClientListener::InitResult SocksListener::init(VpnClient *vpn, ClientHandler handler) {
    if (auto result = this->ClientListener::init(vpn, handler); result != InitResult::SUCCESS) {
        return result;
    }
    ++socks_listener_inits;
    if (fail_dns_proxy_listener_init && this == vpn->dns_proxy_listener.get()) {
        return InitResult::FAILURE;
    }
    auto *test = (VpnClientTest *) vpn->parameters.handler.arg;
    test->client_listener = this;
    return InitResult::SUCCESS;
}
void SocksListener::deinit() {
}
void SocksListener::complete_connect_request(uint64_t, ClientConnectResult result) {
    last_client_connect_result = result;
}
void SocksListener::close_connection(uint64_t id, bool graceful, bool async) {
}
ssize_t SocksListener::send(uint64_t, const uint8_t *, size_t length) {
    return static_cast<ssize_t>(length);
}
void SocksListener::consume(uint64_t id, size_t n) {
}
TcpFlowCtrlInfo SocksListener::flow_control_info(uint64_t) {
    return {};
}
void SocksListener::turn_read(uint64_t id, bool on) {
}
void SocksListener::socks_handler(void *arg, Socks5ListenerEvent what, void *data) {
}

Tunnel::Tunnel() = default;
Tunnel::~Tunnel() = default;
bool Tunnel::init(VpnClient *vpn) {
    this->vpn = vpn;
    // `VpnClient::do_dns_upstream_health_check()` queues a lookup on the resolver
    this->dns_resolver = std::make_shared<VpnDnsResolver>();
    this->dns_resolver->ClientListener::init(vpn, {&noop_client_handler, nullptr});
    return true;
}
void Tunnel::deinit() {
    this->dns_resolver.reset();
}
void Tunnel::upstream_handler(const std::shared_ptr<ServerUpstream> &, ServerEvent, void *) {
}
void Tunnel::listener_handler(const std::shared_ptr<ClientListener> &, ClientEvent, void *) {
}
void Tunnel::complete_connect_request(uint64_t, std::optional<VpnConnectAction> action) {
    last_tunnel_connect_action = action;
}
void Tunnel::reset_connections(int) {
}
void Tunnel::reset_connections(ClientListener *) {
}
void Tunnel::reset_connection(uint64_t) {
}
std::optional<VpnConnectAction> Tunnel::finalize_connect_action(ConnectRequestResult request_result) const {
    return request_result.action;
}
void Tunnel::on_before_endpoint_disconnect(ServerUpstream *) {
}
void Tunnel::on_after_endpoint_disconnect(ServerUpstream *) {
}
void Tunnel::on_exclusions_updated() {
    ++exclusions_updates;
    if (this->vpn->dns_proxy_listener != nullptr) {
        ++exclusions_updates_with_proxy;
    }
}
bool Tunnel::should_complete_immediately(uint64_t) const {
    return false;
}
bool Tunnel::update_dns_handler_parameters() {
    if (this->vpn->dns_proxy_listener != nullptr) {
        ++dns_handler_param_updates_with_proxy;
    }
    return true;
}
void Tunnel::restart_system_dns_proxy() {
    ++system_dns_restarts;
    exclusions_updates_at_system_restart = exclusions_updates;
}
void Tunnel::on_bypass_availability_recomputed() {
}
void Tunnel::on_network_change() {
}
void Tunnel::handle_sleep() {
}
void Tunnel::handle_wake() {
}
} // namespace ag

// Check that client raises error event on an error
TEST_F(VpnClientTest, Error) {
    ServerError error = {NON_ID, {VPN_EC_ERROR, "test"}};
    redirect_upstream->handler.func(redirect_upstream->handler.arg, SERVER_EVENT_ERROR, &error);

    run_event_loop_once();

    ASSERT_EQ(last_raised_vpn_event, vpn_client::EVENT_ERROR);
}

// `VpnClient` starts the user DNS proxy listener (SOCKS5 with the profile DNS upstreams) in places that depend on
// the order of three events: the endpoint session opens, `listen()` runs, the deferred finalizer raises CONNECTED.
// Whatever the order, a non-empty `dns_upstreams` must end with exactly one DNS proxy listener, the DNS handler
// parameters updated while it exists, and the DNS upstream health check issued.
class VpnClientDnsOrderTest : public VpnClientTest {
public:
    static constexpr const char *USER_DNS_UPSTREAM = "tls://dns.example.test";

    void SetUp() override {
        ASSERT_NO_FATAL_FAILURE(init_and_connect());
    }

    VpnError listen_with_dns_upstream() {
        const char *upstreams[] = {USER_DNS_UPSTREAM};
        VpnListenerConfig listener_config = {.dns_upstreams = {.data = upstreams, .size = 1}};
        return listen(listener_config);
    }

    // One client listener, plus the DNS proxy listener
    void expect_dns_proxy_started_once() const {
        EXPECT_EQ(socks_listener_inits, 2);
        EXPECT_NE(vpn.dns_proxy_listener, nullptr);
        EXPECT_GE(dns_handler_param_updates_with_proxy, 1);
        EXPECT_TRUE(vpn.dns_health_check_id.has_value());
        EXPECT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECTED);
        EXPECT_EQ(system_dns_restarts, 0) << "the DNS handler has started the system resolver itself";
    }

    void connect_first_time() {
        ASSERT_EQ(listen_with_dns_upstream().code, VPN_EC_NOERROR);
        open_session();
        run_event_loop_once();
        expect_dns_proxy_started_once();
    }

    void close_session() const {
        redirect_upstream->handler.func(redirect_upstream->handler.arg, SERVER_EVENT_SESSION_CLOSED, nullptr);
    }

    void come_back() {
        ASSERT_EQ(vpn.connect(vpn_client::EndpointConnectionConfig{}).code, VPN_EC_NOERROR);
        open_session();
        run_event_loop_once();
    }
};

// `listen()` runs before the endpoint session opens
TEST_F(VpnClientDnsOrderTest, ListenBeforeSessionOpened) {
    ASSERT_EQ(listen_with_dns_upstream().code, VPN_EC_NOERROR);
    open_session();
    run_event_loop_once();

    expect_dns_proxy_started_once();
}

// The session opens and CONNECTED is raised before `listen()` runs
TEST_F(VpnClientDnsOrderTest, ConnectedBeforeListen) {
    open_session();
    run_event_loop_once();
    ASSERT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECTED);
    ASSERT_EQ(listen_with_dns_upstream().code, VPN_EC_NOERROR);

    expect_dns_proxy_started_once();
}

// The session opens, `listen()` runs, and only then the deferred finalizer raises CONNECTED
TEST_F(VpnClientDnsOrderTest, SessionOpenedThenListenThenConnected) {
    open_session();
    ASSERT_EQ(listen_with_dns_upstream().code, VPN_EC_NOERROR);
    ASSERT_EQ(vpn.dns_proxy_listener, nullptr) << "the FSM is not CONNECTED yet, `listen()` must not start the proxy";
    run_event_loop_once();

    expect_dns_proxy_started_once();
    // The background exclusion lookups are queued by `on_exclusions_updated()`; the profile DNS must already be up
    ASSERT_EQ(exclusions_updates, 1);
    EXPECT_EQ(exclusions_updates_with_proxy, 1);
}

// Same order, but the DNS proxy listener cannot start: the failure is reported, never silent
TEST_F(VpnClientDnsOrderTest, SessionOpenedThenListenThenConnectedProxyStartFails) {
    fail_dns_proxy_listener_init = true;
    open_session();
    ASSERT_EQ(listen_with_dns_upstream().code, VPN_EC_NOERROR);
    run_event_loop_once();

    EXPECT_EQ(last_raised_vpn_event, vpn_client::EVENT_DNS_UPSTREAM_UNAVAILABLE);
    EXPECT_EQ(vpn.dns_proxy_listener, nullptr);
    EXPECT_FALSE(vpn.dns_health_check_id.has_value());
}

// A closed session leaves the listener as it is, and a cut loopback connection leaves a proxy silent for good. So a
// return replaces everything, before the lookups of the direct list are queued.
TEST_F(VpnClientDnsOrderTest, ReturnMakesResolversAnew) {
    ASSERT_NO_FATAL_FAILURE(connect_first_time());
    std::string password = vpn.dns_proxy_listener_password;
    int updates = exclusions_updates;
    int updates_with_proxy = exclusions_updates_with_proxy;
    vpn.dns_health_check_id.reset();

    close_session();
    ASSERT_NE(vpn.dns_proxy_listener, nullptr);
    ASSERT_NO_FATAL_FAILURE(come_back());

    EXPECT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECTED);
    EXPECT_EQ(socks_listener_inits, 3);
    EXPECT_NE(vpn.dns_proxy_listener, nullptr);
    EXPECT_NE(vpn.dns_proxy_listener_password, password);
    EXPECT_EQ(system_dns_restarts, 1);
    EXPECT_EQ(exclusions_updates_at_system_restart, updates);
    EXPECT_EQ(exclusions_updates, updates + 1);
    EXPECT_EQ(exclusions_updates_with_proxy, updates_with_proxy + 1);
    EXPECT_TRUE(vpn.dns_health_check_id.has_value());

    // Every return, not only the first one
    close_session();
    ASSERT_NO_FATAL_FAILURE(come_back());
    EXPECT_EQ(socks_listener_inits, 4);
    EXPECT_EQ(system_dns_restarts, 2);
}

// An error takes the listener down itself
TEST_F(VpnClientDnsOrderTest, ReturnAfterErrorStartsListenerOnce) {
    ASSERT_NO_FATAL_FAILURE(connect_first_time());
    ServerError error = {NON_ID, {VPN_EC_ERROR, "test"}};
    redirect_upstream->handler.func(redirect_upstream->handler.arg, SERVER_EVENT_ERROR, &error);
    run_event_loop_once();
    ASSERT_EQ(vpn.dns_proxy_listener, nullptr);

    ASSERT_NO_FATAL_FAILURE(come_back());

    EXPECT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECTED);
    EXPECT_EQ(socks_listener_inits, 3);
    EXPECT_NE(vpn.dns_proxy_listener, nullptr);
    EXPECT_EQ(system_dns_restarts, 1);
}

// A session without the DNS of the profile is refused, so the manager tries again, and the next return is whole
TEST_F(VpnClientDnsOrderTest, ReturnWithoutListenerIsRefused) {
    ASSERT_NO_FATAL_FAILURE(connect_first_time());
    close_session();

    fail_dns_proxy_listener_init = true;
    ASSERT_NO_FATAL_FAILURE(come_back());
    EXPECT_EQ(last_raised_vpn_event, vpn_client::EVENT_ERROR);
    EXPECT_EQ(vpn.dns_proxy_listener, nullptr);

    fail_dns_proxy_listener_init = false;
    ASSERT_NO_FATAL_FAILURE(come_back());
    EXPECT_EQ(last_raised_vpn_event, vpn_client::EVENT_CONNECTED);
    EXPECT_NE(vpn.dns_proxy_listener, nullptr);
    EXPECT_TRUE(vpn.dns_health_check_id.has_value());
}

// A client that has been stopped and started again is a new one
TEST_F(VpnClientDnsOrderTest, StoppedClientForgetsItsSessions) {
    ASSERT_NO_FATAL_FAILURE(connect_first_time());
    ASSERT_TRUE(vpn.connected_before);
    vpn.disconnect();
    vpn.finalize_disconnect();
    EXPECT_FALSE(vpn.connected_before);
}

// Without profile DNS upstreams no DNS proxy listener is started in any order
TEST_F(VpnClientDnsOrderTest, NoDnsUpstreamsNoProxy) {
    open_session();
    VpnListenerConfig listener_config = {};
    ASSERT_EQ(listen(listener_config).code, VPN_EC_NOERROR);
    run_event_loop_once();

    EXPECT_EQ(socks_listener_inits, 1);
    EXPECT_EQ(vpn.dns_proxy_listener, nullptr);
    EXPECT_FALSE(vpn.dns_health_check_id.has_value());
}

// Check that init() overwrites the intentionally nonsensical default field values with
// whatever is passed in VpnSettings, so that using uninitialized clients is caught early.
TEST(VpnClientInitTest, SettingsAreAppliedOnInit) {
    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    VpnClient vpn{vpn_client::Parameters{ev_loop.get()}};
    vpn.parameters.network_manager = network_manager.get();
    vpn.parameters.handler = {&vpn_handler, nullptr};
    vpn.parameters.cert_verify_handler = {&cert_verify_handler, nullptr};

    UniquePtr<VpnDefaultSettings, &vpn_free_default_settings> defaults{vpn_get_default_settings()};
    VpnSettings settings = {};
    settings.exclusions_tcp_early_ack_enabled = defaults->exclusions_tcp_early_ack_enabled;
    settings.exclusions_preresolve_enabled = defaults->exclusions_preresolve_enabled;
    settings.exclusions_preresolve_max_queries = defaults->exclusions_preresolve_max_queries;

    VpnError error = vpn.init(&settings);
    ASSERT_EQ(error.code, VPN_EC_NOERROR) << error.text;

    // After init() every field must reflect the VpnSettings values exactly.
    EXPECT_EQ(vpn.exclusions_tcp_early_ack_enabled, defaults->exclusions_tcp_early_ack_enabled);
    EXPECT_EQ(vpn.exclusions_preresolve_enabled, defaults->exclusions_preresolve_enabled);
    EXPECT_EQ(vpn.exclusions_preresolve_max_queries, defaults->exclusions_preresolve_max_queries);

    vpn.deinit();
}
