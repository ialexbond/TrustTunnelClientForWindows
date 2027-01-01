#include <algorithm>
#include <functional>
#include <vector>

#include <gtest/gtest.h>

#include "common/logger.h"
#include "common/socket_address.h"
#include "net/network_manager.h"
#include "net/socks5_listener.h"
#include "vpn/event_loop.h"
#include "vpn/utils.h"

using namespace ag;

class Socks5ListenerTest : public testing::Test {
public:
    // Far above the number of connections, so that nothing else can be taken for an id
    static constexpr uint64_t FIRST_ID = 1000;

    DeclPtr<VpnEventLoop, &vpn_event_loop_destroy> loop{vpn_event_loop_create()};
    DeclPtr<VpnNetworkManager, &vpn_network_manager_destroy> network_manager{vpn_network_manager_get()};
    DeclPtr<Socks5Listener, &socks5_listener_destroy> listener;
    std::vector<evutil_socket_t> clients;
    uint64_t next_id = FIRST_ID;
    std::vector<uint64_t> closed;
    std::function<void()> on_closed;

    Socks5ListenerTest() {
        ag::Logger::set_log_level(ag::LOG_LEVEL_TRACE);
    }

    void SetUp() override {
        Socks5ListenerConfig config = {
                .ev_loop = this->loop.get(),
                .timeout = Millis{10000},
                .socket_manager = this->network_manager->socket,
        };
        Socks5ListenerHandler listener_handler = {handler, this};
        this->listener.reset(socks5_listener_create(&config, &listener_handler));
        ASSERT_NE(nullptr, this->listener.get());
        ASSERT_EQ(SOCKS5L_START_SUCCESS, socks5_listener_start(this->listener.get()));
    }

    void TearDown() override {
        for (evutil_socket_t fd : this->clients) {
            evutil_closesocket(fd);
        }
    }

    // Open connections and wait until the listener has taken them
    void connect_clients(size_t number) {
        const SocketAddress *address = socks5_listener_listen_address(this->listener.get());
        for (size_t i = 0; i < number; ++i) {
            evutil_socket_t fd = socket(AF_INET, SOCK_STREAM, 0);
            ASSERT_GE(fd, 0);
            this->clients.push_back(fd);
            ASSERT_EQ(0, connect(fd, address->c_sockaddr(), address->c_socklen()));
        }
        for (int i = 0; i < 100 && this->next_id < FIRST_ID + number; ++i) {
            vpn_event_loop_exit(this->loop.get(), Millis{10});
            vpn_event_loop_run(this->loop.get());
        }
        ASSERT_EQ(FIRST_ID + number, this->next_id);
    }

private:
    static void handler(void *arg, Socks5ListenerEvent what, void *data) {
        auto *self = (Socks5ListenerTest *) arg;
        if (what == SOCKS5L_EVENT_GENERATE_CONN_ID) {
            *(uint64_t *) data = self->next_id++;
        } else if (what == SOCKS5L_EVENT_CONNECTION_CLOSED) {
            self->closed.push_back(((Socks5ConnectionClosedEvent *) data)->id);
            if (self->on_closed) {
                self->on_closed();
            }
        }
    }
};

// The ids are shared with the other listeners: a wrong one closes a connection of theirs
TEST_F(Socks5ListenerTest, StopReportsTheIdsOfItsConnections) {
    ASSERT_NO_FATAL_FAILURE(connect_clients(5));
    socks5_listener_stop(listener.get());
    std::sort(closed.begin(), closed.end());
    ASSERT_EQ((std::vector<uint64_t>{1000, 1001, 1002, 1003, 1004}), closed);
}

TEST_F(Socks5ListenerTest, ConnectionsClosedDuringStopAreReportedOnce) {
    ASSERT_NO_FATAL_FAILURE(connect_clients(5));
    on_closed = [this] {
        if (closed.size() == 1) {
            for (uint64_t id = FIRST_ID; id < next_id; ++id) {
                socks5_listener_close_connection(listener.get(), id, /*graceful*/ false);
            }
        }
    };
    socks5_listener_stop(listener.get());
    std::sort(closed.begin(), closed.end());
    ASSERT_EQ((std::vector<uint64_t>{1000, 1001, 1002, 1003, 1004}), closed);
}
