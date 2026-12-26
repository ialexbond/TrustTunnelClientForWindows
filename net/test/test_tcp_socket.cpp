#include <functional>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "common/logger.h"
#include "common/socket_address.h"
#include "net/network_manager.h"
#include "net/tcp_socket.h"
#include "net/utils.h"
#include "vpn/event_loop.h"
#include "vpn/utils.h"

using namespace ag;

static constexpr Millis SOCKET_TIMEOUT{200};
static constexpr uint8_t ALPN[] = {2, 'h', '2'};

static constexpr Millis ANSWER_TIMEOUT{1500}; // of a ClientHello
static constexpr Millis MOMENT{100};

// The peer accepts connections and says no word of its own
class TcpSocketTest : public testing::Test {
public:
    struct Events {
        int connected = 0;
        int no_answer = 0;
        std::vector<int> errors;
        std::function<void()> on_error;
    };

    TcpSocketTest() {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);
    }

    ~TcpSocketTest() override {
        if (this->listener >= 0) {
            evutil_closesocket(this->listener);
        }
    }

    void SetUp() override {
        SocketAddress any{sockaddr_from_str("127.0.0.1:0")};
        this->listener = socket(AF_INET, SOCK_STREAM, 0);
        ASSERT_GE(this->listener, 0);
        ASSERT_EQ(0, bind(this->listener, any.c_sockaddr(), any.c_socklen()));
        ASSERT_EQ(0, listen(this->listener, 8));
        this->peer = local_socket_address_from_fd(this->listener);
    }

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> loop{vpn_event_loop_create()};
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    evutil_socket_t listener = -1;
    SocketAddress peer;

    // A connection that has sent its ClientHello
    struct Client {
        Events events;
        DeclPtr<TcpSocket, &tcp_socket_destroy> socket;
        evutil_socket_t peer = -1; // the other end of it
        int records_num = 0;       // of TLS in the ClientHello

        explicit Client(TcpSocketTest *test, bool anti_dpi = true) {
            this->socket.reset(test->make_socket(&this->events, 10 * ANSWER_TIMEOUT, true, anti_dpi));
            test->run_for(MOMENT);
            this->peer = accept(test->listener, nullptr, nullptr);
            std::string data(UINT16_MAX, '\0');
            data.resize(std::max(0, int(recv(this->peer, data.data(), int(data.size()), 0))));
            for (size_t i = 0; i + 5 <= data.size();
                    i += 5 + (size_t(uint8_t(data[i + 3])) << 8 | uint8_t(data[i + 4]))) {
                ++this->records_num;
            }
            EXPECT_EQ(this->records_num == 1, data.find("example.org") != std::string::npos);
            EXPECT_FALSE(tcp_socket_is_client_hello_refused(this->socket.get()));
        }

        void answer(std::vector<uint8_t> data) const {
            EXPECT_EQ(int(data.size()), send(this->peer, (char *) data.data(), int(data.size()), 0));
        }

        void hang_up(bool with_reset = false) {
            struct linger linger = {.l_onoff = with_reset, .l_linger = 0};
            setsockopt(this->peer, SOL_SOCKET, SO_LINGER, (char *) &linger, sizeof(linger));
            evutil_closesocket(std::exchange(this->peer, -1));
        }

        ~Client() {
            if (this->peer >= 0) {
                hang_up();
            }
        }
    };

    TcpSocket *make_socket(Events *events, Millis timeout, bool tls, bool anti_dpi = false) {
        TcpSocketParameters parameters = {
                .ev_loop = this->loop.get(),
                .handler = {.handler = handler, .arg = events},
                .timeout = timeout,
                .socket_manager = this->network_manager->socket,
        };
        SslPtr ssl;
        if (tls) {
            auto r = make_ssl(nullptr, nullptr, {ALPN, std::size(ALPN)}, "example.org", MSPT_TLS);
            ssl = std::move(std::get<SslPtr>(r));
        }
        TcpSocketConnectParameters connect_parameters = {
                .peer = &this->peer, .ssl = ssl.release(), .anti_dpi = anti_dpi};
        TcpSocket *socket = tcp_socket_create(&parameters);
        EXPECT_EQ(0, tcp_socket_connect(socket, &connect_parameters).code);
        return socket;
    }

    void run_for(Millis period) {
        vpn_event_loop_exit(this->loop.get(), period);
        vpn_event_loop_run(this->loop.get());
    }

private:
    static void handler(void *arg, TcpSocketEvent what, void *data) {
        auto *events = (Events *) arg;
        if (what == TCP_SOCKET_EVENT_CONNECTED) {
            ++events->connected;
        } else if (what == TCP_SOCKET_EVENT_ERROR) {
            events->errors.push_back(((VpnError *) data)->code);
            if (events->on_error) {
                events->on_error();
            }
        } else if (what == TCP_SOCKET_EVENT_NO_ANSWER) {
            ++events->no_answer;
        }
    }
};

// The connection is established, but the TLS handshake gets no answer
TEST_F(TcpSocketTest, UnansweredHandshakeTimesOut) {
    Events events;
    DeclPtr<TcpSocket, &tcp_socket_destroy> socket{make_socket(&events, SOCKET_TIMEOUT, true)};

    run_for(3 * SOCKET_TIMEOUT);

    ASSERT_FALSE(events.errors.empty());
    EXPECT_EQ(utils::AG_ETIMEDOUT, events.errors.front());
    EXPECT_EQ(0, events.connected);
}

// Sockets with a disabled timeout must not touch the timeouts of the others
TEST_F(TcpSocketTest, TimeoutOfAnotherSocketIsKept) {
    static constexpr uint8_t DATA[] = {'x'};

    Events first_events;
    DeclPtr<TcpSocket, &tcp_socket_destroy> first{make_socket(&first_events, SOCKET_TIMEOUT, false)};
    run_for(SOCKET_TIMEOUT / 4);
    ASSERT_EQ(1, first_events.connected);
    tcp_socket_set_timeout(first.get(), Millis{});

    Events second_events;
    DeclPtr<TcpSocket, &tcp_socket_destroy> second{make_socket(&second_events, SOCKET_TIMEOUT, true)};
    run_for(SOCKET_TIMEOUT / 4); // the handshake has started, and the timeout is counted anew
    ASSERT_EQ(0, tcp_socket_write(first.get(), DATA, std::size(DATA)).code);

    run_for(3 * SOCKET_TIMEOUT);

    EXPECT_TRUE(first_events.errors.empty());
    ASSERT_FALSE(second_events.errors.empty());
    EXPECT_EQ(utils::AG_ETIMEDOUT, second_events.errors.front());
}

// The owner may give up on all of its sockets once the first of them times out
TEST_F(TcpSocketTest, AllSocketsAreDestroyedInTimeoutHandler) {
    Events first_events;
    Events second_events;
    DeclPtr<TcpSocket, &tcp_socket_destroy> first{make_socket(&first_events, SOCKET_TIMEOUT, true)};
    DeclPtr<TcpSocket, &tcp_socket_destroy> second{make_socket(&second_events, SOCKET_TIMEOUT, true)};
    first_events.on_error = second_events.on_error = [&first, &second] {
        first.reset();
        second.reset();
    };

    run_for(3 * SOCKET_TIMEOUT);

    EXPECT_EQ(1, first_events.errors.size() + second_events.errors.size());
}

// A filter may have dropped the ClientHello for the name in it
TEST_F(TcpSocketTest, UnansweredClientHelloIsSplitNextTime) {
    Client first{this};
    EXPECT_EQ(1, first.records_num);
    run_for(ANSWER_TIMEOUT - 4 * MOMENT);
    EXPECT_EQ(0, first.events.no_answer);
    EXPECT_EQ(1, Client(this).records_num); // the first one still has time

    run_for(4 * MOMENT);
    EXPECT_EQ(1, first.events.no_answer);
    EXPECT_TRUE(first.events.errors.empty());
    EXPECT_EQ(2, Client(this).records_num);
    EXPECT_EQ(1, Client(this, /*anti_dpi*/ false).records_num);
}

// Not every server understands it
TEST_F(TcpSocketTest, RefusedSplitClientHelloIsNotRepeated) {
    Client first{this};
    first.hang_up(); // also without an answer
    run_for(MOMENT);
    EXPECT_EQ(1, first.events.no_answer);

    Client second{this};
    EXPECT_EQ(2, second.records_num);
    second.answer({SSL3_RT_ALERT, 3, 3, 0, 2, SSL3_AL_FATAL, SSL_AD_DECODE_ERROR});
    run_for(MOMENT);
    EXPECT_EQ(1, second.events.errors.size());
    EXPECT_EQ(0, second.events.no_answer);

    Client third{this};
    EXPECT_EQ(1, third.records_num);
    third.hang_up();
    run_for(MOMENT);
    EXPECT_EQ(1, third.events.no_answer);
    EXPECT_EQ(1, Client(this).records_num);
}

// An endpoint does so if it wants to find the client random in the first record
class ClosedClientHelloTest : public TcpSocketTest, public testing::WithParamInterface<bool> {};

TEST_P(ClosedClientHelloTest, SplitOneIsNotRepeated) {
    for (int records_num : {1, 2, 1, 1}) {
        Client client{this};
        EXPECT_EQ(records_num, client.records_num);
        client.hang_up(/*with_reset*/ GetParam());
        run_for(MOMENT);
        EXPECT_EQ(1, client.events.no_answer);
        EXPECT_EQ(records_num == 2, tcp_socket_is_client_hello_refused(client.socket.get()));
    }
}

INSTANTIATE_TEST_SUITE_P(WithReset, ClosedClientHelloTest, testing::Bool());

TEST_F(TcpSocketTest, SilenceAfterSplitClientHelloBringsTheUsualOne) {
    for (int records_num : {1, 2, 1, 2}) {
        Client client{this};
        EXPECT_EQ(records_num, client.records_num);
        run_for(ANSWER_TIMEOUT);
        EXPECT_EQ(1, client.events.no_answer);
    }
}

TEST_F(TcpSocketTest, LateAnswerBringsTheClientHelloBack) {
    Client first{this};
    run_for(ANSWER_TIMEOUT);
    EXPECT_EQ(1, first.events.no_answer);
    EXPECT_EQ(2, Client(this).records_num);

    first.answer({SSL3_RT_HANDSHAKE, 3, 3, 0, 122, SSL3_MT_SERVER_HELLO}); // the first piece of it
    run_for(MOMENT);
    EXPECT_TRUE(first.events.errors.empty());
    EXPECT_EQ(1, Client(this).records_num);
}
