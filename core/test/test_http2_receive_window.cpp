// How much the endpoint may send on a stream before it has to wait for the client. It gets new credit when half of the
// window has been read, so the window decides how fast a stream is on a long way. All QUIC sites of a session share the one
// stream that carries its UDP packets.

#include "vpn/platform.h"

#include <chrono>

#include <gtest/gtest.h>

#include "common/logger.h"
#include "common/socket_address.h"
#include "http2_upstream.h"
#include "vpn/event_loop.h"
#include "vpn/internal/vpn_client.h"

#include <event2/event.h>
#include <event2/util.h>
#include <nghttp2/nghttp2.h>

namespace ag {

static constexpr int32_t MEGABYTE = 1024 * 1024;

class Http2ReceiveWindowTest : public ::testing::Test {
public:
    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> ev_loop{vpn_event_loop_create()};
    VpnClient vpn{vpn_client::Parameters{.ev_loop = ev_loop.get()}};
    Http2Upstream upstream{
            VpnUpstreamProtocolConfig{}, 0, &vpn, ServerHandler{[](void *, ServerEvent, void *) {}, nullptr}};
    DeclPtr<nghttp2_session, &nghttp2_session_del> endpoint;
    evutil_socket_t endpoint_fd = -1;
    bool ping_seen = false;

    void SetUp() override {
        Logger::set_log_level(LOG_LEVEL_TRACE);

#ifdef _WIN32
        constexpr int FAMILY = AF_INET;
#else
        constexpr int FAMILY = AF_UNIX;
#endif
        evutil_socket_t fds[2] = {-1, -1};
        ASSERT_EQ(0, evutil_socketpair(FAMILY, SOCK_STREAM, 0, fds));
        endpoint_fd = fds[1];
        ASSERT_EQ(0, evutil_make_socket_nonblocking(endpoint_fd));
        TcpSocketParameters parameters = {
                .ev_loop = ev_loop.get(),
                .handler = {.handler = Http2Upstream::net_handler, .arg = &upstream},
        };
        upstream.m_socket.reset(tcp_socket_create(&parameters));
        ASSERT_EQ(0, tcp_socket_acquire_fd(upstream.m_socket.get(), fds[0]).code);

        nghttp2_session_callbacks *callbacks = nullptr;
        ASSERT_EQ(0, nghttp2_session_callbacks_new(&callbacks));
        nghttp2_session_callbacks_set_on_frame_recv_callback(
                callbacks, [](nghttp2_session *, const nghttp2_frame *frame, void *arg) {
                    ((Http2ReceiveWindowTest *) arg)->ping_seen |= frame->hd.type == NGHTTP2_PING;
                    return 0;
                });
        nghttp2_session *session = nullptr;
        ASSERT_EQ(0, nghttp2_session_server_new(&session, callbacks, this));
        nghttp2_session_callbacks_del(callbacks);
        endpoint.reset(session);
        ASSERT_EQ(0, nghttp2_submit_settings(session, NGHTTP2_FLAG_NONE, nullptr, 0));

        ASSERT_TRUE(upstream.establish_http_session());
    }

    void TearDown() override {
        upstream.close_session();
        evutil_closesocket(endpoint_fd);
    }

    /** What the client has written reaches the endpoint. The ping goes last and shows that nothing is missing */
    void deliver_to_endpoint() {
        ping_seen = false;
        http_session_send_ping(upstream.m_session.get());
        for (auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5); !ping_seen;) {
            ASSERT_LT(std::chrono::steady_clock::now(), deadline);
            event_base_loop(vpn_event_loop_get_base(ev_loop.get()), EVLOOP_NONBLOCK);
            char buffer[4096];
            if (int n = (int) recv(endpoint_fd, buffer, sizeof(buffer), 0); n > 0) {
                ASSERT_EQ(n, nghttp2_session_mem_recv(endpoint.get(), (uint8_t *) buffer, n));
            }
        }
    }

    /** The settings of the endpoint, and its answer to ours, reach the client */
    void answer_settings() {
        deliver_to_endpoint();
        const uint8_t *data = nullptr;
        for (ssize_t n; 0 < (n = nghttp2_session_mem_send(endpoint.get(), &data));) {
            ASSERT_EQ(n, http_session_input(upstream.m_session.get(), data, n));
        }
    }

    /** How much the client has got when all of this has come through the socket */
    size_t receive(const uint8_t *data, size_t length) {
        size_t expected = upstream.received_bytes_num() + length;
        tcp_socket_set_read_enabled(upstream.m_socket.get(), true);
        EXPECT_EQ((int) length, send(endpoint_fd, (const char *) data, (int) length, 0));
        for (auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
                upstream.received_bytes_num() < expected && std::chrono::steady_clock::now() < deadline;) {
            event_base_loop(vpn_event_loop_get_base(ev_loop.get()), EVLOOP_NONBLOCK);
        }
        return upstream.received_bytes_num();
    }

    /** How much the endpoint may send on the stream that has just been opened for this connection */
    int32_t open_and_get_credit(uint64_t conn_id, int proto) {
        TunnelAddressPair addr = {SocketAddress("10.0.0.2:4000"), SocketAddress("203.0.113.7:443")};
        EXPECT_TRUE(upstream.open_connection(conn_id, &addr, proto, "browser"));
        deliver_to_endpoint();
        uint64_t stream_id = (proto == IPPROTO_UDP) ? upstream.m_udp_mux.get_stream_id().value()
                                                    : upstream.m_tcp_connections.at(conn_id).stream_id;
        return nghttp2_session_get_stream_remote_window_size(endpoint.get(), (int32_t) stream_id);
    }
};

} // namespace ag

using ag::Http2ReceiveWindowTest;

TEST_F(Http2ReceiveWindowTest, StreamsStartWithARoomyWindow) {
    answer_settings();
    EXPECT_EQ(ag::MEGABYTE, open_and_get_credit(1, IPPROTO_TCP));
    EXPECT_EQ(ag::MEGABYTE, open_and_get_credit(2, IPPROTO_UDP));
}

// The choice of the session, and the decision to open one more, rest on how much each of them has brought
TEST_F(Http2ReceiveWindowTest, ReceivedBytesAreCounted) {
    deliver_to_endpoint();
    size_t sent = 0;
    const uint8_t *data = nullptr;
    for (ssize_t n; 0 < (n = nghttp2_session_mem_send(endpoint.get(), &data));) {
        sent += n;
        EXPECT_EQ(sent, receive(data, n));
    }
    EXPECT_GT(sent, 0);
}

// The first packets go out together with our settings, before the endpoint has answered
TEST_F(Http2ReceiveWindowTest, FirstStreamsDoNotWaitForTheEndpoint) {
    EXPECT_EQ(ag::MEGABYTE, open_and_get_credit(1, IPPROTO_TCP));
    EXPECT_EQ(ag::MEGABYTE, open_and_get_credit(2, IPPROTO_UDP));
}
