#include <functional>
#include <numeric>
#include <unordered_set>

#include <gtest/gtest.h>

#include "common/clock.h"
#include "http2_upstream.h"
#include "upstream_multiplexer.h"

using namespace ag;

static int cert_verify_handler(
        const char * /*host_name*/, const sockaddr * /*host_ip*/, CertVerifyCtx & /*ctx*/, void * /*arg*/) {
    return 1;
}

struct TestUpstreamInfo {
    ServerHandler handler;
    std::unordered_set<uint64_t> connections;
    std::unordered_set<uint64_t> closing_connections; // Asked to be closed later
    std::optional<Millis> silence;
    bool has_answered = true;
    size_t received_bytes_num = 0;
    size_t pings_num = 0;
};

class TestUpstream : public MultiplexableUpstream {
public:
    TestUpstream(int id, VpnClient *vpn, ServerHandler handler)
            : MultiplexableUpstream({}, id, vpn, handler) {
    }

    ~TestUpstream() override = default;

    TestUpstream(const TestUpstream &) = delete;
    TestUpstream &operator=(const TestUpstream &) = delete;

    TestUpstream(TestUpstream &&) noexcept = delete;
    TestUpstream &operator=(TestUpstream &&) noexcept = delete;

    bool open_session(std::optional<Millis>) override;
    void close_session() override;
    bool open_connection(
            uint64_t conn_id, const TunnelAddressPair *addr, int proto, std::string_view app_name) override;
    void close_connection(uint64_t conn_id, bool graceful, bool async) override;
    ssize_t send(uint64_t id, const uint8_t *data, size_t length) override;
    void consume(uint64_t id, size_t length) override;
    size_t available_to_send(uint64_t id) override;
    void update_flow_control(uint64_t id, TcpFlowCtrlInfo info) override;
    [[nodiscard]] size_t connections_num() const override;
    void do_health_check(bool need_result) override;
    void cancel_health_check() override;
    [[nodiscard]] std::optional<Millis> silence_duration() const override;
    [[nodiscard]] bool has_answered() const override;
    [[nodiscard]] size_t received_bytes_num() const override;
    void ping() override;
    [[nodiscard]] VpnConnectionStats get_connection_stats() const override;
    void on_icmp_request(IcmpEchoRequestEvent &event) override;

private:
    // By the time the session was closed
    bool m_had_answered = false;
    size_t m_had_received = 0;
};

class UpstreamMuxTest : public testing::Test {
public:
    UpstreamMuxTest()
            : vpn(vpn_client::Parameters{this->ev_loop.get()}) {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);
    }

protected:
    static std::unordered_map<int, TestUpstreamInfo> g_upstreams;
    static std::optional<int> g_health_checking_upstream_id;
    static bool g_open_session_result;

    friend class TestUpstream;

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    VpnClient vpn;
    int events = 0;
    std::vector<uint64_t> closed_connections;
    std::vector<uint64_t> failed_connections;
    std::function<void()> on_connection_closed;

    static void upstream_handler(void *arg, ServerEvent what, void *data) {
        auto *test = (UpstreamMuxTest *) arg;
        test->events |= 1 << what;
        if (what == SERVER_EVENT_CONNECTION_CLOSED) {
            test->closed_connections.push_back(*(uint64_t *) data);
            if (auto handler = std::exchange(test->on_connection_closed, nullptr); handler != nullptr) {
                handler();
            }
        } else if (what == SERVER_EVENT_ERROR && ((ServerError *) data)->id != NON_ID) {
            test->failed_connections.push_back(((ServerError *) data)->id);
        }
    }

    void SetUp() override {
        g_open_session_result = true;

        this->vpn.parameters.cert_verify_handler = {&cert_verify_handler, this};
        this->vpn.endpoint_upstream = std::make_unique<UpstreamMultiplexer>(0, VpnUpstreamProtocolConfig{}, 0,
                [](const VpnUpstreamProtocolConfig &, int id, VpnClient *vpn,
                        ServerHandler handler) -> std::unique_ptr<MultiplexableUpstream> {
                    return std::make_unique<TestUpstream>(id, vpn, handler);
                });
        ASSERT_TRUE(this->vpn.endpoint_upstream->init(&this->vpn, {upstream_handler, this}));

        ASSERT_TRUE(this->vpn.endpoint_upstream->open_session());
        ASSERT_EQ(g_upstreams.size(), 1);

        ASSERT_NO_FATAL_FAILURE(notify_session_opened(g_upstreams.begin()->first));

        ASSERT_TRUE(is_raised(SERVER_EVENT_SESSION_OPENED)) << std::hex << this->events;
    }

    void TearDown() override {
        SteadyClock::reset_time_shift();

        bool were_some = !g_upstreams.empty();
        while (!g_upstreams.empty()) {
            EXPECT_NO_FATAL_FAILURE(close_upstream(g_upstreams.begin()->first));
        }

        run_event_loop_once();

        if (were_some) {
            EXPECT_TRUE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << this->events;
        }
        g_upstreams.clear();
    }

    // If the endpoint answers on it, it is a useful one
    void notify_session_opened(int id) {
        ASSERT_EQ(g_upstreams.count(id), 1);
        if (g_upstreams[id].has_answered) {
            g_upstreams[id].received_bytes_num = SessionOpenings::USEFUL_BYTES;
        }

        ServerHandler *handler = &g_upstreams[id].handler;
        handler->func(handler->arg, SERVER_EVENT_SESSION_OPENED, nullptr);
    }

    void notify_session_closed(int id) {
        ASSERT_EQ(g_upstreams.count(id), 1);

        ServerHandler *handler = &g_upstreams[id].handler;
        handler->func(handler->arg, SERVER_EVENT_SESSION_CLOSED, nullptr);
    }

    void notify_session_error(int id, VpnErrorCode e) {
        ASSERT_EQ(g_upstreams.count(id), 1);

        ServerHandler *handler = &g_upstreams[id].handler;
        ServerError event = {NON_ID, {e, "test"}};
        handler->func(handler->arg, SERVER_EVENT_ERROR, &event);
    }

    void notify_health_check_error(int id) {
        ASSERT_EQ(g_upstreams.count(id), 1);

        ServerHandler *handler = &g_upstreams[id].handler;
        VpnError error = {VPN_EC_ERROR, "test"};
        handler->func(handler->arg, SERVER_EVENT_HEALTH_CHECK_ERROR, &error);
    }

    void notify_connection_opened(uint64_t conn_id) {
        std::optional<int> upstream_id = find_upstream(conn_id);
        ASSERT_TRUE(upstream_id.has_value()) << conn_id;

        ServerHandler *handler = &g_upstreams[*upstream_id].handler;
        handler->func(handler->arg, SERVER_EVENT_CONNECTION_OPENED, &conn_id);
    }

    // Find the upstream which was asked to open the connection
    static std::optional<int> find_upstream(uint64_t conn_id) {
        for (const auto &[id, info] : g_upstreams) {
            if (info.connections.count(conn_id) != 0) {
                return id;
            }
        }
        return std::nullopt;
    }

    // Let the multiplexer look at its sessions. It does that by the real clock, however much the time is shifted.
    void run_watch() {
        run_event_loop(UpstreamMultiplexer::WATCH_PERIOD * 3 / 2);
    }

    // Open the maximum number of upstreams, each with some connections
    void open_all_upstreams() {
        for (size_t i = 0; i
                < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
                ++i) {
            ASSERT_NO_FATAL_FAILURE(open_connection());
        }
        ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
    }

    uint64_t initiate_connection(int proto = IPPROTO_TCP) { // NOLINT(readability-make-member-function-const)
        TunnelAddressPair addr = {SocketAddress("1.1.1.1:1"), SocketAddress("2.2.2.2:2")};
        uint64_t conn_id = this->vpn.endpoint_upstream->open_connection(&addr, proto, "");
        return conn_id;
    }

    static void set_silence(std::optional<Millis> silence) {
        for (auto &[_, info] : g_upstreams) {
            info.silence = silence;
        }
    }

    // Start connecting over again, the only upstream stays in the opening state
    void start_connecting() {
        this->vpn.endpoint_upstream->close_session();
        ASSERT_TRUE(g_upstreams.empty());
        this->events = 0;
        ASSERT_TRUE(this->vpn.endpoint_upstream->open_session());
        ASSERT_EQ(g_upstreams.size(), 1);
    }

    // The next session may be opened, unless there have been too many of them lately
    static void pass_opening_pause() {
        SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE + SessionOpenings::MAX_RANDOM_PAUSE);
    }

    // The next session may be opened as if there have been none before
    static void pass_openings_period() {
        SteadyClock::add_time_shift(SessionOpenings::PERIOD);
    }

    static int last_upstream_id() {
        return std::max_element(g_upstreams.begin(), g_upstreams.end(), [](const auto &a, const auto &b) {
            return a.first < b.first;
        })->first;
    }

    // Such connections are rare enough for each of them to open a new session if it is needed
    void open_connection() {
        pass_opening_pause();

        std::unordered_set<int> cur_upstreams = std::accumulate(g_upstreams.begin(), g_upstreams.end(),
                std::unordered_set<int>{}, [](std::unordered_set<int> acc, const auto &i) -> std::unordered_set<int> {
                    acc.emplace(i.first);
                    return acc;
                });

        uint64_t conn_id = initiate_connection();
        ASSERT_NE(conn_id, NON_ID);

        if (cur_upstreams.size() < g_upstreams.size()) {
            auto upstream_it =
                    std::find_if(g_upstreams.begin(), g_upstreams.end(), [&cur_upstreams](const auto &i) -> bool {
                        return cur_upstreams.count(i.first) == 0;
                    });
            ASSERT_NO_FATAL_FAILURE(notify_session_opened(upstream_it->first));
        }

        auto conn_it = std::find_if(g_upstreams.begin(), g_upstreams.end(), [conn_id](const auto &i) -> bool {
            return i.second.connections.count(conn_id) != 0;
        });
        ASSERT_NE(conn_it, g_upstreams.end());

        ServerHandler *handler = &g_upstreams[conn_it->first].handler;
        handler->func(handler->arg, SERVER_EVENT_CONNECTION_OPENED, &conn_id);
    }

    void close_connection(int upstream_id, uint64_t conn_id) {
        ASSERT_EQ(g_upstreams.count(upstream_id), 1) << upstream_id;
        ASSERT_EQ(g_upstreams[upstream_id].connections.erase(conn_id), 1) << conn_id;

        ServerHandler *handler = &g_upstreams[upstream_id].handler;
        handler->func(handler->arg, SERVER_EVENT_CONNECTION_CLOSED, &conn_id);
    }

    void close_upstream(int upstream_id) {
        ASSERT_EQ(g_upstreams.count(upstream_id), 1) << upstream_id;

        while (!g_upstreams[upstream_id].connections.empty()) {
            ASSERT_NO_FATAL_FAILURE(close_connection(upstream_id, *g_upstreams[upstream_id].connections.begin()));
        }

        ASSERT_NO_FATAL_FAILURE(notify_session_closed(upstream_id));

        run_event_loop_once();

        g_upstreams.erase(upstream_id);
    }

    void close_upstream_silent(int upstream_id) {
        ASSERT_EQ(g_upstreams.count(upstream_id), 1) << upstream_id;

        while (!g_upstreams[upstream_id].connections.empty()) {
            ASSERT_NO_FATAL_FAILURE(close_connection(upstream_id, *g_upstreams[upstream_id].connections.begin()));
        }

        g_upstreams.erase(upstream_id);
    }

    bool is_raised(ServerEvent e) { // NOLINT(readability-make-member-function-const)
        return !!(this->events & (1 << e));
    }

    void run_event_loop_once() { // NOLINT(readability-make-member-function-const)
        run_event_loop(Millis{0});
    }

    void run_event_loop(Millis duration) { // NOLINT(readability-make-member-function-const)
        vpn_event_loop_exit(this->ev_loop.get(), duration);
        vpn_event_loop_run(this->ev_loop.get());
    }
};

std::unordered_map<int, TestUpstreamInfo> UpstreamMuxTest::g_upstreams;
std::optional<int> UpstreamMuxTest::g_health_checking_upstream_id;
bool UpstreamMuxTest::g_open_session_result;

bool TestUpstream::open_session(std::optional<Millis>) {
    UpstreamMuxTest::g_upstreams[m_id] = {handler};
    return UpstreamMuxTest::g_open_session_result;
}
void TestUpstream::close_session() {
    m_had_answered = has_answered();
    m_had_received = received_bytes_num();
    auto *test = (UpstreamMuxTest *) this->handler.arg;
    test->close_upstream_silent(m_id);
}
bool TestUpstream::open_connection(uint64_t conn_id, const TunnelAddressPair *, int, std::string_view) {
    return UpstreamMuxTest::g_upstreams[m_id].connections.emplace(conn_id).second;
}
void TestUpstream::close_connection(uint64_t conn_id, bool, bool async) {
    if (async) {
        UpstreamMuxTest::g_upstreams[m_id].closing_connections.emplace(conn_id);
    } else if (UpstreamMuxTest::g_upstreams[m_id].connections.erase(conn_id) != 0) {
        this->handler.func(this->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &conn_id);
    }
}
ssize_t TestUpstream::send(uint64_t, const uint8_t *, size_t) {
    return 0;
}
void TestUpstream::consume(uint64_t id, size_t length) {
}
size_t TestUpstream::available_to_send(uint64_t) {
    return 0;
}
void TestUpstream::update_flow_control(uint64_t id, TcpFlowCtrlInfo info) {
}
size_t TestUpstream::connections_num() const {
    return UpstreamMuxTest::g_upstreams[m_id].connections.size();
}
void TestUpstream::do_health_check(bool need_result) {
    UpstreamMuxTest::g_health_checking_upstream_id = m_id;
}
void TestUpstream::cancel_health_check() {
}
std::optional<Millis> TestUpstream::silence_duration() const {
    return UpstreamMuxTest::g_upstreams[m_id].silence;
}
bool TestUpstream::has_answered() const {
    auto i = UpstreamMuxTest::g_upstreams.find(m_id);
    return (i != UpstreamMuxTest::g_upstreams.end()) ? i->second.has_answered : m_had_answered;
}
size_t TestUpstream::received_bytes_num() const {
    auto i = UpstreamMuxTest::g_upstreams.find(m_id);
    return (i != UpstreamMuxTest::g_upstreams.end()) ? i->second.received_bytes_num : m_had_received;
}
void TestUpstream::ping() {
    UpstreamMuxTest::g_upstreams[m_id].pings_num += 1;
}
VpnConnectionStats TestUpstream::get_connection_stats() const {
    return {};
}
void TestUpstream::on_icmp_request(IcmpEchoRequestEvent &) {
}

// Check that the upstreams number does not grow if the number of connections is less than threshold
TEST_F(UpstreamMuxTest, SingleUpstreamBelowThreshold) {
    for (size_t i = 0; i < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD; ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
        ASSERT_EQ(g_upstreams.size(), 1);
    }
}

// Check that the upstreams number grow if the number of connections exceeds threshold
TEST_F(UpstreamMuxTest, UpstreamsGrowBeyondThreshold) {
    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
        ASSERT_EQ(g_upstreams.size(), 1 + (i / UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD)) << i;
    }
}

// Check that the upstreams number grow don't grow beyond configured number
TEST_F(UpstreamMuxTest, UpstreamsNumCap) {
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD
                    * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
        if (i < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD
                        * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM) {
            ASSERT_LE(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM) << i;
        } else {
            ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM) << i;
        }
    }
}

// Check that new connections are spread over all the sessions, no matter how many idle ones each of them has
TEST_F(UpstreamMuxTest, NewConnectionsAreSpreadOverUpstreams) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    std::unordered_map<int, size_t> connections_num;
    for (auto &[id, info] : g_upstreams) {
        while (id != g_upstreams.begin()->first && !info.connections.empty()) {
            ASSERT_NO_FATAL_FAILURE(close_connection(id, *info.connections.begin()));
        }
        connections_num[id] = info.connections.size();
    }

    for (size_t i = 0; i < UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM; ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }
    for (const auto &[id, info] : g_upstreams) {
        ASSERT_EQ(info.connections.size(), connections_num[id] + 1) << id;
    }
}

// Check that the session closed event is not raised after a non-fatal error on some (but not all) upstreams
TEST_F(UpstreamMuxTest, NonFatalErrorOnSomeUpstreams) {
    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }

    // all but one upstreams raise errors
    while (g_upstreams.size() > 1) {
        int id = g_upstreams.begin()->first;
        ASSERT_NO_FATAL_FAILURE(notify_session_error(id, VPN_EC_ERROR));
        run_event_loop_once();
    }

    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << events;
}

// Check that the session closed event is raised after a non-fatal error on all the upstreams
TEST_F(UpstreamMuxTest, NonFatalErrorOnAllUpstreams) {
    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }

    // all upstreams raise errors
    while (!g_upstreams.empty()) {
        int id = g_upstreams.begin()->first;
        ASSERT_NO_FATAL_FAILURE(notify_session_error(id, VPN_EC_ERROR));
        run_event_loop_once();
    }

    ASSERT_TRUE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << events;
}

// Check that the session closed event is raised after all the upstreams were closed
TEST_F(UpstreamMuxTest, AllUpstreamsClose) {
    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }

    // all upstreams close
    while (!g_upstreams.empty()) {
        ASSERT_NO_FATAL_FAILURE(close_upstream(g_upstreams.begin()->first));
    }

    run_event_loop_once();

    ASSERT_TRUE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << events;
}

// Check that the session error event is raised after a fatal error on some upstream
TEST_F(UpstreamMuxTest, FatalErrorOnSomeUpstream) {
    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }

    int id = g_upstreams.begin()->first;
    ASSERT_NO_FATAL_FAILURE(notify_session_error(id, VPN_EC_AUTH_REQUIRED));
    run_event_loop_once();
    ASSERT_TRUE(g_upstreams.empty());
    ASSERT_TRUE(is_raised(SERVER_EVENT_ERROR)) << std::hex << events;
}

// Check that new upstreams appear instead of closed ones
TEST_F(UpstreamMuxTest, NewUpstreamsInsteadClosed) {
    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);

    // close all but one upstreams
    while (g_upstreams.size() > 1) {
        ASSERT_NO_FATAL_FAILURE(close_upstream(g_upstreams.begin()->first));
    }

    run_event_loop_once();
    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << events;

    for (size_t i = 0; i
            < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        ASSERT_NO_FATAL_FAILURE(open_connection());
    }
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
}

// Check that connections are postponed until some upstream session is opened
TEST_F(UpstreamMuxTest, PostponeConnections) {
    // make some more upstreams, and close the only one that has established session
    int first_upstream_id = g_upstreams.begin()->first;
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD + 1; ++i) {
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
    }
    ASSERT_EQ(g_upstreams.size(), 3);
    ASSERT_NO_FATAL_FAILURE(close_upstream(first_upstream_id));
    ASSERT_EQ(g_upstreams.size(), 2);

    std::vector<uint64_t> postponed;
    for (size_t i = 0; i < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD; ++i) {
        postponed.push_back(initiate_connection());
        ASSERT_NE(postponed.back(), NON_ID);
    }

    // check that `open_connection` was not called on any upstream
    for (auto &[id, info] : g_upstreams) {
        ASSERT_TRUE(info.connections.empty()) << id;
    }

    // check that the first opened session takes them all, whatever the others do
    int opened_upstream_id = g_upstreams.begin()->first;
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(opened_upstream_id));
    for (uint64_t conn_id : postponed) {
        ASSERT_EQ(find_upstream(conn_id), opened_upstream_id) << conn_id;
    }
    ASSERT_TRUE(this->failed_connections.empty());
}

// Check that connections are postponed while the only session is opening, even if one more cannot be opened
TEST_F(UpstreamMuxTest, FallbackToUnconnectedUpstream) {
    int first_upstream_id = g_upstreams.begin()->first;
    // make new unconnected upstream
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD; ++i) {
        pass_opening_pause();
        ASSERT_NO_FATAL_FAILURE(initiate_connection());
    }
    ASSERT_EQ(g_upstreams.size(), 2);

    // leave only unconnected upstream
    ASSERT_NO_FATAL_FAILURE(close_upstream(first_upstream_id));
    run_event_loop_once();
    ASSERT_EQ(g_upstreams.size(), 1);

    first_upstream_id = g_upstreams.begin()->first;
    int next_expected_upstream_id = first_upstream_id + 1;
    // fail the next `open_session` call
    g_open_session_result = false;

    pass_opening_pause();
    uint64_t conn_id = initiate_connection();
    // check new connection is not rejected immediately as the remaining upstream is still not connected
    ASSERT_NE(conn_id, NON_ID);
    ASSERT_EQ(g_upstreams.count(next_expected_upstream_id), 1);
    g_upstreams.erase(next_expected_upstream_id);

    // check that `open_connection` was not called as the upstream is still not connected
    ASSERT_EQ(g_upstreams[first_upstream_id].connections.size(), 0) << first_upstream_id;

    ASSERT_NO_FATAL_FAILURE(notify_session_opened(first_upstream_id));
    ASSERT_EQ(find_upstream(conn_id), first_upstream_id);
}

// Check that a session that is still opening does not hold new connections while other sessions work
TEST_F(UpstreamMuxTest, OpeningUpstreamDoesNotHoldNewConnections) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());

    // the endpoint ends one session, its replacement never opens
    ASSERT_NO_FATAL_FAILURE(notify_session_error(g_upstreams.begin()->first, VPN_EC_ERROR));
    run_event_loop_once();
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM - 1);

    pass_opening_pause();
    for (size_t i = 0; i < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD
                    * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        uint64_t conn_id = initiate_connection();
        ASSERT_NE(conn_id, NON_ID);
        ASSERT_TRUE(find_upstream(conn_id).has_value()) << i;
    }
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
}

// Check that postponed connections fail only when there is no session left to wait for
TEST_F(UpstreamMuxTest, PostponedConnectionsOutliveFailedUpstream) {
    int first_upstream_id = g_upstreams.begin()->first;
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD + 1; ++i) {
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
    }
    ASSERT_NO_FATAL_FAILURE(close_upstream(first_upstream_id));
    ASSERT_EQ(g_upstreams.size(), 2);
    this->failed_connections.clear();

    uint64_t conn_id = initiate_connection();
    ASSERT_NE(conn_id, NON_ID);

    ASSERT_NO_FATAL_FAILURE(notify_session_error(g_upstreams.begin()->first, VPN_EC_ERROR));
    ASSERT_EQ(g_upstreams.size(), 1);
    ASSERT_TRUE(this->failed_connections.empty());
    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED));

    ASSERT_NO_FATAL_FAILURE(notify_session_error(g_upstreams.begin()->first, VPN_EC_ERROR));
    ASSERT_TRUE(g_upstreams.empty());
    ASSERT_EQ(this->failed_connections, std::vector<uint64_t>{conn_id});
    ASSERT_TRUE(is_raised(SERVER_EVENT_SESSION_CLOSED));
}

// Check that the endpoint is not asked for a connection which the client has closed in the meantime
TEST_F(UpstreamMuxTest, ClosedPostponedConnectionIsNotOpened) {
    int first_upstream_id = g_upstreams.begin()->first;
    for (size_t i = 0; i < UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD + 1; ++i) {
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
    }
    ASSERT_NO_FATAL_FAILURE(close_upstream(first_upstream_id));
    ASSERT_EQ(g_upstreams.size(), 1);
    this->closed_connections.clear();

    uint64_t closed_at_once = initiate_connection();
    uint64_t closed_later = initiate_connection();
    uint64_t alive = initiate_connection();

    this->vpn.endpoint_upstream->close_connection(closed_at_once, true, false);
    ASSERT_EQ(this->closed_connections, std::vector<uint64_t>{closed_at_once});
    // the caller does not expect the event before the call returns
    this->vpn.endpoint_upstream->close_connection(closed_later, true, true);
    ASSERT_EQ(this->closed_connections.size(), 1);

    int upstream_id = g_upstreams.begin()->first;
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(upstream_id));
    ASSERT_EQ(g_upstreams[upstream_id].connections, std::unordered_set<uint64_t>{alive});
    ASSERT_EQ(this->closed_connections, (std::vector<uint64_t>{closed_at_once, closed_later}));
}

// Check that a session on which the endpoint does not answer gets no new connections until it answers
TEST_F(UpstreamMuxTest, SilentUpstreamGetsNoNewConnections) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    int silent_upstream_id = g_upstreams.begin()->first;
    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;

    pass_opening_pause();
    // the connection waits for a new session, as it would be stuck in the silent one
    uint64_t conn_id = initiate_connection();
    ASSERT_NE(conn_id, NON_ID);
    ASSERT_EQ(find_upstream(conn_id), std::nullopt);
    ASSERT_EQ(g_upstreams.size(), 2);

    int new_upstream_id = silent_upstream_id + 1;
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(new_upstream_id));
    ASSERT_EQ(find_upstream(conn_id), new_upstream_id);
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD; ++i) {
        ASSERT_EQ(find_upstream(initiate_connection()), new_upstream_id) << i;
    }

    // it is the least loaded one, so it is the first choice as soon as it answers
    g_upstreams[silent_upstream_id].silence.reset();
    ASSERT_EQ(find_upstream(initiate_connection()), silent_upstream_id);
}

// Check that the connections waiting for a session go to a silent one if it comes to life first
TEST_F(UpstreamMuxTest, RevivedUpstreamTakesPostponedConnections) {
    int upstream_id = g_upstreams.begin()->first;
    g_upstreams[upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    uint64_t conn_id = initiate_connection();
    ASSERT_EQ(find_upstream(conn_id), std::nullopt);

    g_upstreams[upstream_id].silence.reset();
    run_watch();
    ASSERT_EQ(find_upstream(conn_id), upstream_id);
}

// Check that the endpoint is asked for a sign of life if it is silent, and that the requests it has left without
// an answer are repeated on another session
TEST_F(UpstreamMuxTest, UnansweredRequestsAreRepeated) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    uint64_t conn_id = initiate_connection();
    int silent_upstream_id = find_upstream(conn_id).value();
    std::unordered_set<uint64_t> old_connections = g_upstreams[silent_upstream_id].connections;
    old_connections.erase(conn_id);

    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::PING_THRESHOLD;
    run_watch();
    ASSERT_GT(g_upstreams[silent_upstream_id].pings_num, 0);
    ASSERT_EQ(find_upstream(conn_id), silent_upstream_id);

    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_watch();
    std::optional<int> new_upstream_id = find_upstream(conn_id);
    ASSERT_TRUE(new_upstream_id.has_value());
    ASSERT_NE(new_upstream_id, silent_upstream_id);
    // the established connections stay where they are
    ASSERT_EQ(g_upstreams[silent_upstream_id].connections, old_connections);

    // an event of the previous upstream does not concern the connection any more
    ServerError error = {conn_id, {VPN_EC_ERROR, "test"}};
    ServerHandler *handler = &g_upstreams[silent_upstream_id].handler;
    handler->func(handler->arg, SERVER_EVENT_CONNECTION_CLOSED, &conn_id);
    handler->func(handler->arg, SERVER_EVENT_ERROR, &error);
    ASSERT_TRUE(this->closed_connections.empty());
    ASSERT_TRUE(this->failed_connections.empty());

    ASSERT_NO_FATAL_FAILURE(notify_connection_opened(conn_id));
    ASSERT_NO_FATAL_FAILURE(close_connection(new_upstream_id.value(), conn_id));
    ASSERT_EQ(this->closed_connections, std::vector<uint64_t>{conn_id});
}

// Check that a request is not repeated once the client has closed it, even if the upstream is still to do it
TEST_F(UpstreamMuxTest, ClosedRequestIsNotRepeated) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    uint64_t conn_id = initiate_connection();
    int silent_upstream_id = find_upstream(conn_id).value();

    this->vpn.endpoint_upstream->close_connection(conn_id, false, true);
    ASSERT_EQ(g_upstreams[silent_upstream_id].closing_connections.count(conn_id), 1);

    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_watch();
    ASSERT_EQ(find_upstream(conn_id), silent_upstream_id);

    ASSERT_NO_FATAL_FAILURE(close_connection(silent_upstream_id, conn_id));
    ASSERT_EQ(this->closed_connections, std::vector<uint64_t>{conn_id});
}

// Check that a request is not repeated on a session that may be dead as well: a new one is opened for it
TEST_F(UpstreamMuxTest, RequestsAreNotRepeatedOnSuspiciousUpstreams) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    run_watch(); // sees that they all answer
    uint64_t conn_id = initiate_connection();
    int silent_upstream_id = find_upstream(conn_id).value();

    pass_opening_pause();
    set_silence(UpstreamMultiplexer::PING_THRESHOLD);
    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_watch();
    ASSERT_EQ(find_upstream(conn_id), silent_upstream_id);
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM + 1);

    int new_upstream_id = last_upstream_id();
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(new_upstream_id));
    ASSERT_EQ(find_upstream(conn_id), new_upstream_id);
}

// Check that once the endpoint has not given a sign of life on some session, it is asked for one on each of them,
// but not earlier
TEST_F(UpstreamMuxTest, AllUpstreamsAreCheckedTogether) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    int suspicious_upstream_id = g_upstreams.begin()->first;

    for (size_t episode = 1; episode < 3; ++episode) {
        size_t pings_num = g_upstreams[suspicious_upstream_id].pings_num;
        g_upstreams[suspicious_upstream_id].silence = UpstreamMultiplexer::PING_THRESHOLD;
        run_event_loop(UpstreamMultiplexer::WATCH_PERIOD * 5 / 2);
        ASSERT_GT(g_upstreams[suspicious_upstream_id].pings_num, pings_num);
        for (const auto &[id, info] : g_upstreams) {
            if (id != suspicious_upstream_id) {
                ASSERT_EQ(info.pings_num, episode - 1) << id;
            }
        }

        g_upstreams[suspicious_upstream_id].silence = UpstreamMultiplexer::PING_ALL_THRESHOLD;
        run_event_loop(UpstreamMultiplexer::WATCH_PERIOD * 5 / 2);
        for (const auto &[id, info] : g_upstreams) {
            if (id != suspicious_upstream_id) {
                ASSERT_EQ(info.pings_num, episode) << id;
            }
        }

        // it has answered and got another request
        g_upstreams[suspicious_upstream_id].silence = Millis{0};
        run_watch();
    }
}

// Check that the UDP flows of a silent session are closed, so that the next packet starts them on another one
TEST_F(UpstreamMuxTest, UdpFlowsOfSilentUpstreamAreClosed) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    uint64_t conn_id = initiate_connection(IPPROTO_UDP);
    ASSERT_NO_FATAL_FAILURE(notify_connection_opened(conn_id));
    int silent_upstream_id = find_upstream(conn_id).value();
    std::unordered_set<uint64_t> old_connections = g_upstreams[silent_upstream_id].connections;
    old_connections.erase(conn_id);

    // there is no better place for it yet
    set_silence(UpstreamMultiplexer::PING_THRESHOLD);
    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_watch();
    ASSERT_EQ(find_upstream(conn_id), silent_upstream_id);
    ASSERT_TRUE(this->closed_connections.empty());

    set_silence(std::nullopt);
    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_watch();
    ASSERT_EQ(this->closed_connections, std::vector<uint64_t>{conn_id});
    ASSERT_EQ(g_upstreams[silent_upstream_id].connections, old_connections);
}

// Check that a session which stays silent is closed, but only if the endpoint answers on another one
TEST_F(UpstreamMuxTest, DeadUpstreamIsClosedWhileOthersAnswer) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    run_watch(); // sees that they all answer
    int dead_upstream_id = g_upstreams.begin()->first;
    size_t dead_connections_num = g_upstreams.begin()->second.connections.size();
    Millis max_silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD + this->vpn.upstream_config.health_check_timeout;

    pass_opening_pause();
    set_silence(max_silence);
    // what is sent and left without an answer starts the watch again
    this->vpn.endpoint_upstream->send(*g_upstreams[dead_upstream_id].connections.begin(), nullptr, 0);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM + 1); // there is a spare one

    set_silence(std::nullopt);
    g_upstreams[dead_upstream_id].silence = max_silence - Millis{1};
    run_watch();
    ASSERT_EQ(g_upstreams.count(dead_upstream_id), 1);
    ASSERT_TRUE(this->closed_connections.empty());

    g_upstreams[dead_upstream_id].silence = max_silence;
    run_watch();
    ASSERT_EQ(g_upstreams.count(dead_upstream_id), 0);
    ASSERT_EQ(this->closed_connections.size(), dead_connections_num);
    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << events;
}

// Check that nothing is opened any more if the client closes the session while its connections are being looked after
TEST_F(UpstreamMuxTest, CloseSessionInHandler) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    ASSERT_NE(initiate_connection(), NON_ID);
    uint64_t conn_id = initiate_connection();
    ASSERT_EQ(find_upstream(conn_id), std::nullopt);

    this->on_connection_closed = [this]() {
        this->vpn.endpoint_upstream->close_session();
    };
    this->vpn.endpoint_upstream->close_connection(conn_id, false, true);
    run_event_loop(UpstreamMultiplexer::WATCH_PERIOD * 5 / 2);
    ASSERT_EQ(this->on_connection_closed, nullptr);
    ASSERT_TRUE(g_upstreams.empty());
    ASSERT_EQ(this->failed_connections.size(), 1);
}

// Check that not too many requests are cancelled on a silent session: the endpoint would close it for that.
// But if it is closed anyway, all of them are repeated.
TEST_F(UpstreamMuxTest, NumberOfRepeatedRequestsIsLimited) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    int silent_upstream_id = g_upstreams.begin()->first;
    size_t established_num = g_upstreams[silent_upstream_id].connections.size();
    std::vector<uint64_t> requests;
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::MAX_MOVED_CONNECTIONS_NUM * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;
            ++i) {
        requests.push_back(initiate_connection());
        ASSERT_NE(requests.back(), NON_ID);
    }

    size_t connections_num = g_upstreams[silent_upstream_id].connections.size();
    ASSERT_GT(connections_num, UpstreamMultiplexer::MAX_MOVED_CONNECTIONS_NUM);

    g_upstreams[silent_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_event_loop(UpstreamMultiplexer::WATCH_PERIOD * 5 / 2);
    ASSERT_EQ(g_upstreams[silent_upstream_id].connections.size(),
            connections_num - UpstreamMultiplexer::MAX_MOVED_CONNECTIONS_NUM);

    g_upstreams[silent_upstream_id].silence =
            UpstreamMultiplexer::SILENT_SESSION_THRESHOLD + this->vpn.upstream_config.health_check_timeout;
    run_watch();
    ASSERT_EQ(g_upstreams.count(silent_upstream_id), 0);
    for (uint64_t conn_id : requests) {
        ASSERT_TRUE(find_upstream(conn_id).has_value()) << conn_id;
    }
    ASSERT_EQ(this->closed_connections.size(), established_num);
    ASSERT_TRUE(this->failed_connections.empty());
}

// Check that sessions are opened one by one with a pause in between, however many requests come at once
TEST_F(UpstreamMuxTest, UpstreamsAreNotOpenedInBurst) {
    static constexpr size_t BURST =
            2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM;

    for (bool is_silent : {false, true}) {
        for (size_t i = 2; i <= UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM; ++i) {
            pass_opening_pause();
            size_t upstreams_num = g_upstreams.size();
            for (size_t j = 0; j < BURST; ++j) {
                ASSERT_NE(initiate_connection(), NON_ID);
                ASSERT_LE(g_upstreams.size(), upstreams_num + 1) << i << " " << j;
            }
            ASSERT_EQ(g_upstreams.size(), upstreams_num + 1) << i;
        }
        run_watch(); // sees that the endpoint has been answering until now
        set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    }
}

// Check that the sessions which are still missing after a burst of requests are opened without waiting for new ones
TEST_F(UpstreamMuxTest, UpstreamsGrowAfterBurst) {
    // the last connection needs one more
    static constexpr size_t UPSTREAMS_NUM = UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM - 1;
    for (size_t i = 0; i < (UPSTREAMS_NUM - 1) * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD + 1; ++i) {
        ASSERT_NE(initiate_connection(), NON_ID);
    }

    for (size_t i = g_upstreams.size() + 1; i <= UPSTREAMS_NUM; ++i) {
        pass_opening_pause();
        run_watch();
        ASSERT_EQ(g_upstreams.size(), i);
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
    }

    // that is enough
    pass_openings_period();
    run_watch();
    ASSERT_EQ(g_upstreams.size(), UPSTREAMS_NUM);
}

// Check that a lost session is not replaced at once if there have been several openings lately
TEST_F(UpstreamMuxTest, UpstreamsAreNotReplacedAtOnce) {
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD + 1; ++i) {
        ASSERT_NE(initiate_connection(), NON_ID);
    }
    for (size_t i = 2; i <= UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM; ++i) {
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), i);
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
    }

    ASSERT_NO_FATAL_FAILURE(notify_session_error(last_upstream_id(), VPN_EC_ERROR));
    for (size_t i = 0; i < 5; ++i) {
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM - 1) << i;
    }
    ASSERT_TRUE(this->failed_connections.empty());

    pass_openings_period();
    run_watch();
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
}

// Check that if new sessions are refused while the others work, they are tried less and less often
TEST_F(UpstreamMuxTest, RefusedExtraUpstreamsAreTriedLessOften) {
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD; ++i) {
        ASSERT_NE(initiate_connection(), NON_ID);
    }

    for (size_t i = 0; i < SessionOpenings::MAX_BACKOFF + 2; ++i) {
        Millis min_pause = SessionOpenings::MIN_PAUSE * (1 << std::min(i, SessionOpenings::MAX_BACKOFF));
        Millis max_random_pause = SessionOpenings::MAX_RANDOM_PAUSE * (1 << std::min(i, SessionOpenings::MAX_BACKOFF));
        // some time has passed by the real clock too
        SteadyClock::add_time_shift(min_pause - 2 * UpstreamMultiplexer::WATCH_PERIOD);
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), 1) << i;
        SteadyClock::add_time_shift(max_random_pause + 2 * UpstreamMultiplexer::WATCH_PERIOD);
        pass_openings_period();
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), 2) << i;

        // it does not matter whether it breaks before the session is open, before the endpoint has answered or soon after
        TestUpstreamInfo &refused_upstream = g_upstreams[last_upstream_id()];
        refused_upstream.has_answered = false;
        if (i % 3 != 0) {
            ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
        }
        if (i % 3 == 2) {
            refused_upstream.has_answered = true;
            refused_upstream.received_bytes_num = SessionOpenings::USEFUL_BYTES - 1;
            run_watch();
        }
        ASSERT_NO_FATAL_FAILURE(notify_session_error(last_upstream_id(), VPN_EC_ERROR));
    }

    // the first useful one clears the past
    SteadyClock::add_time_shift(
            (SessionOpenings::MIN_PAUSE + SessionOpenings::MAX_RANDOM_PAUSE) * (1 << SessionOpenings::MAX_BACKOFF));
    ASSERT_NE(initiate_connection(), NON_ID);
    ASSERT_EQ(g_upstreams.size(), 2);
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
    run_watch();
    pass_opening_pause();
    pass_openings_period();
    ASSERT_NE(initiate_connection(), NON_ID);
    ASSERT_EQ(g_upstreams.size(), 3);
}

// Check that the past is not forgotten when the client reconnects
TEST_F(UpstreamMuxTest, RefusedUpstreamsAreRememberedAfterReconnect) {
    static constexpr size_t CONNECTIONS_NUM = 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD;
    for (size_t i = 0; i < CONNECTIONS_NUM; ++i) {
        ASSERT_NE(initiate_connection(), NON_ID);
    }
    for (size_t i = 0; i < 3; ++i) {
        SteadyClock::add_time_shift(std::chrono::hours{1});
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), 2) << i;
        ASSERT_NO_FATAL_FAILURE(notify_session_error(last_upstream_id(), VPN_EC_ERROR));
    }

    SteadyClock::add_time_shift(std::chrono::hours{1});
    ASSERT_NO_FATAL_FAILURE(start_connecting());
    g_upstreams[last_upstream_id()].has_answered = false; // it has not proved useful yet
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
    for (size_t i = 0; i < CONNECTIONS_NUM; ++i) {
        ASSERT_NE(initiate_connection(), NON_ID);
    }
    pass_opening_pause();
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 1);
    SteadyClock::add_time_shift(8 * (SessionOpenings::MIN_PAUSE + SessionOpenings::MAX_RANDOM_PAUSE));
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);
}

// Check that new sessions which open and then hang are tried less and less often, and do not take the requests
// from the one that works
TEST_F(UpstreamMuxTest, UpstreamsHangingAfterOpeningAreTriedLessOften) {
    int working_upstream_id = g_upstreams.begin()->first;
    for (size_t i = 0; i < 2 * UpstreamMultiplexer::NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD; ++i) {
        ASSERT_NE(initiate_connection(), NON_ID);
    }

    this->vpn.upstream_config.health_check_timeout = 2 * UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    for (size_t i = 1; i <= 4; ++i) {
        pass_openings_period();
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), i + 1) << i;

        TestUpstreamInfo &hanging_upstream = g_upstreams[last_upstream_id()];
        hanging_upstream.has_answered = false;
        hanging_upstream.silence = Millis{0};
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
        uint64_t conn_id = initiate_connection();
        ASSERT_EQ(find_upstream(conn_id), working_upstream_id) << i;

        // is counted once, though it stays there
        hanging_upstream.silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
        run_event_loop(UpstreamMultiplexer::WATCH_PERIOD * 5 / 2);
        SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE * (1 << i) - UpstreamMultiplexer::WATCH_PERIOD * 4);
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), i + 1) << i;
    }
}

// Check that if one session after another goes silent after its first kilobytes, new ones are tried less and less
// often, although the endpoint answers on each of them
TEST_F(UpstreamMuxTest, UpstreamsCutAfterFirstKilobytesAreTriedLessOften) {
    for (size_t i = 1; i <= SessionOpenings::MAX_LOST_AT_ONCE + 3; ++i) {
        int cut_upstream_id = last_upstream_id();
        g_upstreams[cut_upstream_id].received_bytes_num = SessionOpenings::MIN_CUT_BYTES;
        ASSERT_NE(initiate_connection(), NON_ID);
        run_watch(); // sees that the endpoint answers
        g_upstreams[cut_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
        ASSERT_NE(initiate_connection(), NON_ID);
        run_watch(); // sees that it does not

        Millis waited = UpstreamMultiplexer::WATCH_PERIOD * 3;
        while (last_upstream_id() == cut_upstream_id) {
            SteadyClock::add_time_shift(UpstreamMultiplexer::WATCH_PERIOD);
            waited += UpstreamMultiplexer::WATCH_PERIOD;
            ASSERT_LT(waited, Millis{60000}) << i;
            ASSERT_NE(initiate_connection(), NON_ID);
        }
        if (i > SessionOpenings::MAX_LOST_AT_ONCE) {
            Millis pause = SessionOpenings::MIN_PAUSE * (1 << (i - SessionOpenings::MAX_LOST_AT_ONCE));
            ASSERT_GE(waited, pause - UpstreamMultiplexer::WATCH_PERIOD) << i;
            ASSERT_LE(waited, pause + UpstreamMultiplexer::WATCH_PERIOD) << i;
        }

        ASSERT_NO_FATAL_FAILURE(close_upstream(cut_upstream_id));
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
    }

    // the last one has turned out to be useful, so everything starts over
    int upstream_id = last_upstream_id();
    ASSERT_NE(initiate_connection(), NON_ID);
    run_watch();
    g_upstreams[upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE);
    ASSERT_NE(initiate_connection(), NON_ID);
    ASSERT_NE(last_upstream_id(), upstream_id);
}

// Check that an endpoint which refuses new sessions is not asked for one more by each request
TEST_F(UpstreamMuxTest, RefusedOpeningIsNotRepeatedByEachRequest) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    int silent_upstream_id = last_upstream_id();
    set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);

    pass_opening_pause();
    std::vector<uint64_t> requests = {initiate_connection()};
    ASSERT_EQ(g_upstreams.size(), 2);
    ASSERT_NO_FATAL_FAILURE(notify_session_error(last_upstream_id(), VPN_EC_ERROR));
    for (size_t i = 0; i < 3; ++i) {
        requests.push_back(initiate_connection());
        ASSERT_NE(requests.back(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), 1) << i;
    }

    // they wait for the next attempt
    pass_opening_pause();
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);
    int new_upstream_id = last_upstream_id();
    ASSERT_NE(new_upstream_id, silent_upstream_id);
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(new_upstream_id));
    for (uint64_t conn_id : requests) {
        ASSERT_EQ(find_upstream(conn_id), new_upstream_id) << conn_id;
    }
    ASSERT_TRUE(this->failed_connections.empty());
}

// Check that while no session answers, new ones are tried, the longer it takes the less often
TEST_F(UpstreamMuxTest, SpareUpstreams) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    pass_opening_pause();
    g_upstreams.begin()->second.silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;

    // nothing but the watch opens them here
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);
    run_event_loop(UpstreamMultiplexer::WATCH_PERIOD);
    ASSERT_EQ(g_upstreams.size(), 2);

    // it does not matter whether the previous one is still opening or has failed
    ASSERT_NO_FATAL_FAILURE(notify_session_error(last_upstream_id(), VPN_EC_ERROR));
    ASSERT_EQ(g_upstreams.size(), 1);
    SteadyClock::add_time_shift(2 * SessionOpenings::MIN_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);

    SteadyClock::add_time_shift(2 * SessionOpenings::MIN_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);
    SteadyClock::add_time_shift(2 * SessionOpenings::MIN_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 3);
    SteadyClock::add_time_shift(4 * SessionOpenings::MIN_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 3);

    // it does not start over if a session has opened and nothing has come on it
    int new_upstream_id = last_upstream_id();
    g_upstreams[new_upstream_id].has_answered = false;
    g_upstreams[new_upstream_id].silence = Millis{0};
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(new_upstream_id));
    run_watch();
    g_upstreams[new_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 3);

    // but it does if the endpoint has answered in the meantime
    g_upstreams[new_upstream_id].has_answered = true;
    g_upstreams[new_upstream_id].silence = std::nullopt;
    run_watch();
    g_upstreams[new_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
    ASSERT_NE(initiate_connection(), NON_ID);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 4);
}

// Check that the number of the spare sessions is limited
TEST_F(UpstreamMuxTest, SpareUpstreamsNumCap) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    run_watch();
    set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    ASSERT_NE(initiate_connection(), NON_ID);

    for (size_t i = 0; i < UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM + 4; ++i) {
        SteadyClock::add_time_shift(std::chrono::hours{1});
        run_event_loop(UpstreamMultiplexer::WATCH_PERIOD);
    }
    ASSERT_EQ(g_upstreams.size(), 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
}

// Check that the sessions which hang while opening do not keep the next one from being tried
TEST_F(UpstreamMuxTest, SpareUpstreamTakesPlaceOfHungOne) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    run_watch();
    set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    // the request itself opens the first one
    uint64_t conn_id = initiate_connection();
    ASSERT_NE(conn_id, NON_ID);

    std::vector<int> spares = {last_upstream_id()};
    while (spares.size() < UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM) {
        SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE * (1 << SessionOpenings::MAX_USELESS_SPARE_BACKOFF));
        run_watch();
        ASSERT_GT(last_upstream_id(), spares.back());
        spares.push_back(last_upstream_id());
    }
    ASSERT_EQ(g_upstreams.size(), 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);

    SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE * (1 << SessionOpenings::MAX_USELESS_SPARE_BACKOFF));
    run_watch();
    // the silent sessions stay, the one which has been waiting for the longest time makes room
    ASSERT_EQ(g_upstreams.size(), 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
    ASSERT_GT(last_upstream_id(), spares.back());
    ASSERT_EQ(g_upstreams.count(spares.front()), 0);
    for (size_t i = 1; i < spares.size(); ++i) {
        ASSERT_EQ(g_upstreams.count(spares[i]), 1) << i;
    }

    ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
    ASSERT_EQ(find_upstream(conn_id), last_upstream_id());
    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED));
}

// Check that a session is not taken for a hung one too early: a handshake may take seconds on a slow network
TEST_F(UpstreamMuxTest, YoungOpeningDoesNotMakeRoom) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    run_watch();
    set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    ASSERT_NE(initiate_connection(), NON_ID);

    // the others work for a moment and go silent too, the last one is still opening
    while (g_upstreams.size() < 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM) {
        size_t upstreams_num = g_upstreams.size();
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(last_upstream_id()));
        run_watch();
        set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
        SteadyClock::add_time_shift(2 * SessionOpenings::MIN_PAUSE);
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), upstreams_num + 1);
    }

    int opening_id = last_upstream_id();
    SteadyClock::add_time_shift(2 * SessionOpenings::MIN_PAUSE);
    ASSERT_TRUE(this->vpn.session_openings.is_spare_allowed(false));
    ASSERT_NE(initiate_connection(), NON_ID);
    ASSERT_EQ(last_upstream_id(), opening_id);

    SteadyClock::add_time_shift(SessionOpenings::CONNECTING_PAUSE - 2 * SessionOpenings::MIN_PAUSE);
    ASSERT_NE(initiate_connection(), NON_ID);
    ASSERT_GT(last_upstream_id(), opening_id);
    ASSERT_EQ(g_upstreams.count(opening_id), 0);
    ASSERT_EQ(g_upstreams.size(), 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
}

// Check that connecting is not cut short by that: it ends together with the first session
TEST_F(UpstreamMuxTest, FirstUpstreamKeepsItsPlaceWhileConnecting) {
    ASSERT_NO_FATAL_FAILURE(start_connecting());
    int first_id = last_upstream_id();

    for (size_t i = 0; i < 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM + 1; ++i) {
        SteadyClock::add_time_shift(
                SessionOpenings::CONNECTING_PAUSE * (1 << SessionOpenings::MAX_USELESS_SPARE_BACKOFF));
        run_watch();
    }
    ASSERT_EQ(g_upstreams.size(), 2 * UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
    ASSERT_EQ(g_upstreams.count(first_id), 1);
    ASSERT_EQ(this->events, 0);
}

// Check that connecting does not depend on a single session
TEST_F(UpstreamMuxTest, SpareUpstreamsWhileConnecting) {
    ASSERT_NO_FATAL_FAILURE(start_connecting());
    int first_id = last_upstream_id();

    // a handshake may take that long
    SteadyClock::add_time_shift(SessionOpenings::CONNECTING_PAUSE - UpstreamMultiplexer::WATCH_PERIOD * 2);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 1);

    SteadyClock::add_time_shift(SessionOpenings::CONNECTING_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);
    int second_id = last_upstream_id();

    // a failure of a spare one changes nothing
    ASSERT_NO_FATAL_FAILURE(notify_session_error(second_id, VPN_EC_ERROR));
    ASSERT_EQ(g_upstreams.size(), 1);
    ASSERT_EQ(this->events, 0);

    SteadyClock::add_time_shift(2 * SessionOpenings::CONNECTING_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);
    int third_id = last_upstream_id();

    ASSERT_NO_FATAL_FAILURE(notify_session_opened(third_id));
    ASSERT_TRUE(is_raised(SERVER_EVENT_SESSION_OPENED)) << std::hex << this->events;
    ASSERT_EQ(find_upstream(initiate_connection()), third_id);

    // now the first one is not special any more
    this->events = 0;
    ASSERT_NO_FATAL_FAILURE(notify_session_error(first_id, VPN_EC_ERROR));
    ASSERT_EQ(g_upstreams.size(), 1);
    ASSERT_EQ(this->events, 0);
    ASSERT_NE(initiate_connection(), NON_ID);
}

// Check that the spare sessions do not make connecting longer than the caller has asked for
TEST_F(UpstreamMuxTest, SpareUpstreamsDoNotProlongConnecting) {
    ASSERT_NO_FATAL_FAILURE(start_connecting());
    int first_id = last_upstream_id();

    for (size_t i = 2; i <= 3; ++i) {
        SteadyClock::add_time_shift((i - 1) * SessionOpenings::CONNECTING_PAUSE);
        run_watch();
        ASSERT_EQ(g_upstreams.size(), i);
    }

    ASSERT_NO_FATAL_FAILURE(notify_session_error(first_id, VPN_EC_ERROR));
    ASSERT_TRUE(g_upstreams.empty());
    ASSERT_TRUE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << this->events;

    pass_openings_period();
    run_watch();
    ASSERT_TRUE(g_upstreams.empty());
}

// Check that the longer connecting takes, the less often a new session is tried
TEST_F(UpstreamMuxTest, SpareUpstreamsGetRarerWhileConnecting) {
    ASSERT_NO_FATAL_FAILURE(start_connecting());

    SteadyClock::add_time_shift(4 * SessionOpenings::CONNECTING_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);

    SteadyClock::add_time_shift(SessionOpenings::CONNECTING_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);

    SteadyClock::add_time_shift(SessionOpenings::CONNECTING_PAUSE);
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 3);
}

// Check that a fatal error of a spare session ends connecting at once
TEST_F(UpstreamMuxTest, FatalErrorOnSpareUpstreamWhileConnecting) {
    ASSERT_NO_FATAL_FAILURE(start_connecting());

    pass_opening_pause();
    run_watch();
    ASSERT_EQ(g_upstreams.size(), 2);

    ASSERT_NO_FATAL_FAILURE(notify_session_error(last_upstream_id(), VPN_EC_CERTIFICATE_VERIFICATION_FAILED));
    ASSERT_TRUE(g_upstreams.empty());
    ASSERT_TRUE(is_raised(SERVER_EVENT_ERROR)) << std::hex << this->events;
    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << this->events;
}

// Check that a dead session is closed alone while others work
TEST_F(UpstreamMuxTest, HealthCheckErrorOnSomeUpstreams) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());

    while (g_upstreams.size() > 1) {
        size_t upstreams_num = g_upstreams.size();
        ASSERT_NO_FATAL_FAILURE(notify_health_check_error(g_upstreams.begin()->first));
        // the upstream which has raised the event must outlive the handler
        ASSERT_EQ(g_upstreams.size(), upstreams_num);
        run_event_loop_once();
        ASSERT_EQ(g_upstreams.size(), upstreams_num - 1);
    }
    ASSERT_FALSE(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR)) << std::hex << events;
    ASSERT_FALSE(is_raised(SERVER_EVENT_SESSION_CLOSED)) << std::hex << events;

    // there is nothing to replace the last one
    ASSERT_NO_FATAL_FAILURE(notify_health_check_error(g_upstreams.begin()->first));
    ASSERT_TRUE(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR)) << std::hex << events;
}

// Check that the whole session is considered dead if every upstream is
TEST_F(UpstreamMuxTest, HealthCheckErrorOnAllUpstreams) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());

    set_silence(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    ASSERT_NO_FATAL_FAILURE(notify_health_check_error(g_upstreams.begin()->first));
    ASSERT_TRUE(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR)) << std::hex << events;
    ASSERT_EQ(g_upstreams.size(), UpstreamMultiplexer::DEFAULT_UPSTREAMS_NUM);
}

// Check that a session which has just opened does not hide that the endpoint is out of reach
TEST_F(UpstreamMuxTest, HealthCheckErrorIsNotHiddenByFreshUpstream) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    int dead_upstream_id = last_upstream_id();

    for (int fresh_upstream_fate : {0, 1, 2}) {
        this->events = 0;
        g_upstreams[dead_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), 2);
        int fresh_upstream_id = last_upstream_id();
        TestUpstreamInfo &fresh_upstream = g_upstreams[fresh_upstream_id];
        fresh_upstream.has_answered = false;
        fresh_upstream.silence = Millis{0};
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(fresh_upstream_id));

        // it is not known yet
        ASSERT_NO_FATAL_FAILURE(notify_health_check_error(dead_upstream_id));
        run_watch();
        ASSERT_FALSE(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR)) << fresh_upstream_fate;
        ASSERT_EQ(g_upstreams.size(), 2);

        switch (fresh_upstream_fate) {
        case 0: // answers
            fresh_upstream.has_answered = true;
            fresh_upstream.silence = std::nullopt;
            break;
        case 1: // turns out to be silent too
            fresh_upstream.silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
            break;
        case 2: // there is always one which has just opened
            SteadyClock::add_time_shift(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
            break;
        }
        run_watch();
        ASSERT_EQ(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR), fresh_upstream_fate != 0) << fresh_upstream_fate;

        // it is reported once
        this->events = 0;
        run_watch();
        ASSERT_FALSE(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR)) << fresh_upstream_fate;

        g_upstreams[dead_upstream_id].silence = std::nullopt;
        while (g_upstreams.size() > 1) {
            ASSERT_NO_FATAL_FAILURE(close_upstream(last_upstream_id()));
        }
        // see that it answers again, otherwise the next one is opened later
        run_watch();
    }
}

// Check that a dead session is not given up for one which has just opened
TEST_F(UpstreamMuxTest, DeadUpstreamIsKeptUntilAnotherAnswers) {
    ASSERT_NO_FATAL_FAILURE(open_connection());
    int dead_upstream_id = last_upstream_id();
    g_upstreams[dead_upstream_id].silence =
            UpstreamMultiplexer::SILENT_SESSION_THRESHOLD + this->vpn.upstream_config.health_check_timeout;
    ASSERT_NE(initiate_connection(), NON_ID);
    ASSERT_EQ(g_upstreams.size(), 2);
    int fresh_upstream_id = last_upstream_id();
    g_upstreams[fresh_upstream_id].has_answered = false;
    g_upstreams[fresh_upstream_id].silence = Millis{0};
    ASSERT_NO_FATAL_FAILURE(notify_session_opened(fresh_upstream_id));
    run_watch();
    ASSERT_EQ(g_upstreams.count(dead_upstream_id), 1);

    g_upstreams[fresh_upstream_id].has_answered = true;
    run_watch();
    ASSERT_EQ(g_upstreams.count(dead_upstream_id), 0);
}

// Check that when a session is being closed, its requests go even to a session which is a little suspicious itself
TEST_F(UpstreamMuxTest, RequestsOfClosedUpstreamAreNotLost) {
    ASSERT_NO_FATAL_FAILURE(open_all_upstreams());
    uint64_t conn_id = initiate_connection();
    int dead_upstream_id = find_upstream(conn_id).value();
    set_silence((UpstreamMultiplexer::PING_THRESHOLD + UpstreamMultiplexer::SILENT_SESSION_THRESHOLD) / 2);
    g_upstreams[dead_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;

    ASSERT_NO_FATAL_FAILURE(notify_health_check_error(dead_upstream_id));
    run_event_loop_once();
    ASSERT_EQ(g_upstreams.count(dead_upstream_id), 0);
    ASSERT_TRUE(find_upstream(conn_id).has_value());
    ASSERT_TRUE(this->failed_connections.empty());
}

// Check that a failure of a health check which has not been reported yet is forgotten if the endpoint gets back to
// life on the same session. A refusal is an answer too, but it does not count.
TEST_F(UpstreamMuxTest, HealthCheckErrorIsForgottenIfUpstreamRevives) {
    for (bool is_refused : {false, true}) {
        this->events = 0;
        int upstream_id = g_upstreams.begin()->first;
        g_upstreams[upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
        pass_opening_pause();
        ASSERT_NE(initiate_connection(), NON_ID);
        ASSERT_EQ(g_upstreams.size(), 2);
        int fresh_upstream_id = last_upstream_id();
        g_upstreams[fresh_upstream_id].has_answered = false;
        g_upstreams[fresh_upstream_id].silence = Millis{0};
        ASSERT_NO_FATAL_FAILURE(notify_session_opened(fresh_upstream_id));

        if (is_refused) {
            g_upstreams[upstream_id].silence = std::nullopt;
        }
        ASSERT_NO_FATAL_FAILURE(notify_health_check_error(upstream_id));
        ASSERT_FALSE(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR)) << is_refused;

        g_upstreams[upstream_id].silence = std::nullopt;
        g_upstreams[fresh_upstream_id].silence = UpstreamMultiplexer::SILENT_SESSION_THRESHOLD;
        run_watch();
        ASSERT_EQ(is_raised(SERVER_EVENT_HEALTH_CHECK_ERROR), is_refused);

        ASSERT_NO_FATAL_FAILURE(close_upstream(fresh_upstream_id));
        run_watch();
    }
}

class SessionOpeningsTest : public testing::Test {
protected:
    static constexpr Millis MAX_PAUSE = SessionOpenings::MIN_PAUSE + SessionOpenings::MAX_RANDOM_PAUSE;

    SessionOpenings openings;

    void TearDown() override {
        SteadyClock::reset_time_shift();
    }
};

// Check that while some session works, there is a pause after each opening, and no more than a few of them in a row
TEST_F(SessionOpeningsTest, Extra) {
    ASSERT_TRUE(openings.is_extra_allowed());
    for (size_t i = 0; i < SessionOpenings::MAX_NUM; ++i) {
        openings.on_opening();
        SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE / 2);
        ASSERT_FALSE(openings.is_extra_allowed()) << i;
        SteadyClock::add_time_shift(MAX_PAUSE);
        ASSERT_EQ(openings.is_extra_allowed(), i + 1 < SessionOpenings::MAX_NUM) << i;
    }

    // one is allowed when a minute has passed since the first one, one more when it has since the second one
    SteadyClock::add_time_shift(SessionOpenings::PERIOD - SessionOpenings::MAX_NUM * MAX_PAUSE);
    ASSERT_TRUE(openings.is_extra_allowed());
    openings.on_opening();
    ASSERT_FALSE(openings.is_extra_allowed());
    SteadyClock::add_time_shift(MAX_PAUSE + SessionOpenings::MIN_PAUSE);
    ASSERT_TRUE(openings.is_extra_allowed());
}

// Check that the pause is not the same each time
TEST_F(SessionOpeningsTest, PauseIsRandom) {
    size_t allowed_num = 0;
    static constexpr size_t TRIES_NUM = 200;
    for (size_t i = 0; i < TRIES_NUM; ++i) {
        SteadyClock::add_time_shift(SessionOpenings::PERIOD);
        openings.on_opening();
        SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE + SessionOpenings::MAX_RANDOM_PAUSE / 2);
        allowed_num += openings.is_extra_allowed() ? 1 : 0;
    }
    ASSERT_GT(allowed_num, TRIES_NUM / 4);
    ASSERT_LT(allowed_num, 3 * TRIES_NUM / 4);
}

// Check that the pause doubles with each useless session until some session proves useful
TEST_F(SessionOpeningsTest, UselessSessions) {
    SteadyClock::time_point first_opened_at = SteadyClock::now();
    for (size_t i = 1; i <= SessionOpenings::MAX_BACKOFF + 1; ++i) {
        SteadyClock::add_time_shift(SessionOpenings::PERIOD);
        openings.on_opening();
        openings.on_useless(SteadyClock::now());
        size_t backoff = std::min(i, SessionOpenings::MAX_BACKOFF);
        SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE * (1 << backoff) - Millis{100});
        ASSERT_FALSE(openings.is_extra_allowed()) << i;
        SteadyClock::add_time_shift(SessionOpenings::MAX_RANDOM_PAUSE * (1 << backoff) + Millis{100});
        ASSERT_TRUE(openings.is_extra_allowed() || backoff < 5) << i; // otherwise there were too many within the period
    }

    // an old session which works says nothing about new ones
    SteadyClock::add_time_shift(SessionOpenings::PERIOD);
    openings.on_opening();
    openings.on_useful(first_opened_at);
    SteadyClock::add_time_shift(MAX_PAUSE);
    ASSERT_FALSE(openings.is_extra_allowed());

    openings.on_useful(SteadyClock::now());
    ASSERT_TRUE(openings.is_extra_allowed());
}

// Check that while no session works, the number of openings is not limited, but they get rarer
TEST_F(SessionOpeningsTest, Spare) {
    for (bool is_connecting : {false, true}) {
        Millis pause = is_connecting ? SessionOpenings::CONNECTING_PAUSE : SessionOpenings::MIN_PAUSE;
        openings.forget_spares();
        for (size_t i = 0; i <= SessionOpenings::MAX_SPARE_BACKOFF + 1; ++i) {
            openings.on_opening();
            Millis expected_pause = pause * (1 << std::min(i, SessionOpenings::MAX_SPARE_BACKOFF));
            SteadyClock::add_time_shift(expected_pause - Millis{100});
            ASSERT_FALSE(openings.is_spare_allowed(is_connecting)) << is_connecting << " " << i;
            SteadyClock::add_time_shift(Millis{100});
            ASSERT_TRUE(openings.is_spare_allowed(is_connecting)) << is_connecting << " " << i;
            openings.on_spare();
        }
    }
}

// Check that sessions which work for a moment and then stop make such openings rarer too, but not the first of them:
// it may be the network that went down
TEST_F(SessionOpeningsTest, SpareAfterUselessSessions) {
    for (size_t i = 0; i < SessionOpenings::MAX_LOST_AT_ONCE; ++i) {
        openings.on_useless(SteadyClock::now());
    }
    openings.on_opening();
    SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE);
    ASSERT_TRUE(openings.is_spare_allowed(false));

    openings.on_useless(SteadyClock::now());
    openings.on_opening();
    openings.forget_spares(); // the endpoint has answered
    SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE);
    ASSERT_FALSE(openings.is_spare_allowed(false));
    SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE);
    ASSERT_TRUE(openings.is_spare_allowed(false));

    // They make the pause longer than any number of tries without an answer
    for (size_t i = 0; i < 2 * SessionOpenings::MAX_USELESS_SPARE_BACKOFF; ++i) {
        openings.on_spare();
        openings.on_useless(SteadyClock::now());
    }
    openings.on_opening();
    static_assert(SessionOpenings::MAX_USELESS_SPARE_BACKOFF > SessionOpenings::MAX_SPARE_BACKOFF);
    SteadyClock::add_time_shift(
            SessionOpenings::MIN_PAUSE * (1 << SessionOpenings::MAX_USELESS_SPARE_BACKOFF) - Millis{100});
    ASSERT_FALSE(openings.is_spare_allowed(false));
    SteadyClock::add_time_shift(Millis{100});
    ASSERT_TRUE(openings.is_spare_allowed(false));

    openings.forget_spares();
    openings.on_useful(SteadyClock::now());
    openings.on_opening();
    SteadyClock::add_time_shift(SessionOpenings::MIN_PAUSE);
    ASSERT_TRUE(openings.is_spare_allowed(false));
}

// Check that it is noticed once if sessions which are opened one after another go silent after a little data
TEST_F(SessionOpeningsTest, Cut) {
    auto cut = [this](size_t received_bytes_num) {
        SteadyClock::time_point opened_at = SteadyClock::now();
        SteadyClock::add_time_shift(Millis{5000});
        return openings.on_cut(opened_at, received_bytes_num);
    };

    ASSERT_FALSE(cut(16 * 1024));
    ASSERT_FALSE(cut(SessionOpenings::MIN_CUT_BYTES - 1));
    ASSERT_FALSE(cut(SessionOpenings::MIN_CUT_BYTES));
    ASSERT_FALSE(cut(SessionOpenings::MAX_CUT_BYTES + 1));
    ASSERT_TRUE(cut(SessionOpenings::MAX_CUT_BYTES));
    ASSERT_FALSE(cut(16 * 1024));

    // starts over after a useful one
    openings.on_useful(SteadyClock::now());
    ASSERT_FALSE(cut(16 * 1024));
    ASSERT_FALSE(cut(16 * 1024));
    ASSERT_TRUE(cut(16 * 1024));

    // several sessions lost at the same moment count as one: it may be the network
    openings.on_useful(SteadyClock::now());
    SteadyClock::time_point opened_at = SteadyClock::now();
    SteadyClock::add_time_shift(Millis{5000});
    for (size_t i = 0; i < SessionOpenings::MIN_CUTS_NUM; ++i) {
        ASSERT_FALSE(openings.on_cut(opened_at + Millis{i}, 16 * 1024)) << i;
    }
}

// Check that the silence lasts from the first request that is not answered
TEST(EndpointSilenceTest, Duration) {
    EndpointSilence silence;
    ASSERT_FALSE(silence.has_answered());
    ASSERT_FALSE(silence.duration().has_value());

    silence.on_request();
    SteadyClock::add_time_shift(Millis{1000});
    silence.on_request();
    ASSERT_GE(silence.duration(), Millis{1000});
    ASSERT_LT(silence.duration(), Millis{2000});
    ASSERT_FALSE(silence.has_answered());

    silence.on_answer();
    ASSERT_FALSE(silence.duration().has_value());
    ASSERT_TRUE(silence.has_answered());
    SteadyClock::reset_time_shift();
}

// Check that the endpoint is not asked for a sign of life too often if it gives one each time
TEST(EndpointSilenceTest, PingInterval) {
    EndpointSilence silence;
    silence.on_request();
    ASSERT_TRUE(silence.on_ping());
    ASSERT_FALSE(silence.on_ping());
    silence.on_answer();

    SteadyClock::add_time_shift(EndpointSilence::MIN_PING_INTERVAL / 2);
    silence.on_request();
    ASSERT_EQ(silence.duration(), Millis{0});
    SteadyClock::add_time_shift(EndpointSilence::MIN_PING_INTERVAL / 2);
    ASSERT_LT(silence.duration(), Millis{1000});
    SteadyClock::add_time_shift(Millis{1000});
    ASSERT_GE(silence.duration(), Millis{1000});
    silence.on_answer();
    SteadyClock::reset_time_shift();
}

// Check that if the endpoint is asked all the same, the silence starts at once
TEST(EndpointSilenceTest, PingStartsSilence) {
    EndpointSilence silence;
    ASSERT_TRUE(silence.on_ping());
    ASSERT_TRUE(silence.duration().has_value());
    silence.on_answer();

    silence.on_request();
    ASSERT_TRUE(silence.on_ping());
    SteadyClock::add_time_shift(Millis{1000});
    ASSERT_GE(silence.duration(), Millis{1000});
    SteadyClock::reset_time_shift();
}

// Check that the time which the computer has slept is not taken for silence
TEST(EndpointSilenceTest, Wake) {
    EndpointSilence silence;
    silence.on_wake();
    ASSERT_FALSE(silence.duration().has_value());

    silence.on_request();
    SteadyClock::add_time_shift(Millis{100000});
    silence.on_wake();
    ASSERT_TRUE(silence.duration().has_value());
    ASSERT_LT(silence.duration(), Millis{1000});
    SteadyClock::reset_time_shift();
}
