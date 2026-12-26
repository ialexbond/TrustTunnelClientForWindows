// An endpoint may refuse a ClientHello that lies in two TLS records: the official one does so if it has a rule on
// the client random. The session must not fail for that, and lose its turn: the endpoint is there.

#include "vpn/platform.h"

#include <algorithm>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "common/logger.h"
#include "common/socket_address.h"
#include "http2_upstream.h"
#include "net/network_manager.h"
#include "net/utils.h"
#include "vpn/event_loop.h"
#include "vpn/internal/vpn_client.h"

#include <event2/util.h>

using namespace ag;

class Http2ClientHelloTest : public testing::Test {
public:
    static constexpr Millis MOMENT{100};

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    VpnClient vpn{vpn_client::Parameters{
            .ev_loop = ev_loop.get(),
            .network_manager = network_manager.get(),
            .handler = {.func = [](void *, vpn_client::Event, void *) {}},
    }};
    std::vector<ServerEvent> events;
    Http2Upstream upstream{VpnUpstreamProtocolConfig{}, 0, &vpn,
            ServerHandler{[](void *arg, ServerEvent what, void *) {
                ((Http2ClientHelloTest *) arg)->events.push_back(what);
            }, this}};
    evutil_socket_t listener = -1;

    void SetUp() override {
        Logger::set_log_level(LOG_LEVEL_TRACE);

        SocketAddress any{sockaddr_from_str("127.0.0.1:0")};
        listener = socket(AF_INET, SOCK_STREAM, 0);
        ASSERT_GE(listener, 0);
        ASSERT_EQ(0, bind(listener, any.c_sockaddr(), any.c_socklen()));
        ASSERT_EQ(0, listen(listener, 8));

        SocketAddress address = local_socket_address_from_fd(listener);
        VpnEndpoint endpoint = {.address = *address.c_storage(), .name = "example.org"};
        vpn.upstream_config.endpoint = vpn_endpoint_clone(&endpoint);
        vpn.upstream_config.anti_dpi = true;
    }

    void TearDown() override {
        session().close_session();
        evutil_closesocket(listener);
    }

    ServerUpstream &session() {
        return upstream;
    }

    void run_for(Millis period) {
        vpn_event_loop_exit(ev_loop.get(), period);
        vpn_event_loop_run(ev_loop.get());
    }

    /** The endpoint closes the next connection without a word. Returns the number of TLS records in the ClientHello */
    int refuse() {
        run_for(MOMENT);
        evutil_socket_t peer = accept(listener, nullptr, nullptr);
        std::string data(UINT16_MAX, '\0');
        data.resize(std::max(0, int(recv(peer, data.data(), int(data.size()), 0))));
        evutil_closesocket(peer);
        run_for(MOMENT);

        int records_num = 0;
        for (size_t i = 0; i + 5 <= data.size(); i += 5 + (size_t(uint8_t(data[i + 3])) << 8 | uint8_t(data[i + 4]))) {
            ++records_num;
        }
        return records_num;
    }
};

TEST_F(Http2ClientHelloTest, SessionGoesOnWithTheUsualOne) {
    ASSERT_TRUE(session().open_session());
    EXPECT_EQ(1, refuse());
    EXPECT_EQ(std::vector{SERVER_EVENT_SESSION_CLOSED}, events);

    events.clear();
    ASSERT_TRUE(session().open_session());
    EXPECT_EQ(2, refuse());
    EXPECT_TRUE(events.empty());
    EXPECT_EQ(1, refuse());
    EXPECT_EQ(std::vector{SERVER_EVENT_SESSION_CLOSED}, events);

    events.clear();
    ASSERT_TRUE(session().open_session());
    EXPECT_EQ(1, refuse());
    EXPECT_EQ(std::vector{SERVER_EVENT_SESSION_CLOSED}, events);
}
