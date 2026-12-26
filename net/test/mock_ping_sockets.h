#pragma once

#ifdef VPNLIBS_LIVE_TEST
#error "mock_ping_sockets.h must not be included in live tests"
#endif

#include <memory>
#include <optional>
#include <string>
#include <unordered_map>
#include <unordered_set>

#ifdef _WIN32
#undef max
#undef min
#endif

#include <openssl/ssl.h>

#include "common/socket_address.h"
#include "net/quic_connector.h"
#include "net/tcp_socket.h"
#include "net/utils.h"
#include "vpn/event_loop.h"

namespace ag::test::mock_ping_sockets {

class MockState {
public:
    static MockState &instance() {
        static MockState state;
        return state;
    }

    void reset() {
        tcp_tls_profiles.clear();
        tcp_connect_errors.clear();
        tcp_silent_connections.clear();
        tcp_reset_after_silence = false;
        tcp_closed.clear();
        tcp_connections.clear();
        quic_connect_errors.clear();
        default_tcp_connect_error = ag::utils::AG_ECONNREFUSED;
        default_quic_connect_error = ag::utils::AG_ECONNREFUSED;
    }

    void set_tcp_error(const SocketAddress &addr, int error) {
        tcp_connect_errors[addr.str()] = error;
    }

    void set_tcp_silent_connections(const SocketAddress &addr, int num, bool then_reset) {
        tcp_silent_connections[addr.str()] = num;
        tcp_reset_after_silence = then_reset;
    }

    /** The first connection gets a reset in answer to its ClientHello, and there is no way to the peer any more */
    bool on_tcp_silence(const SocketAddress &addr) {
        if (tcp_reset_after_silence) {
            tcp_connect_errors[addr.str()] = ag::utils::AG_ECONNREFUSED;
        }
        return tcp_reset_after_silence;
    }

    void set_tcp_closed(const SocketAddress &addr) {
        tcp_closed.insert(addr.str());
    }

    bool is_tcp_closed(const SocketAddress &addr) const {
        return tcp_closed.contains(addr.str());
    }

    /** Returns true if the ClientHello of this connection gets no answer */
    bool on_tcp_connect(const SocketAddress &addr) {
        ++tcp_connections[addr.str()];
        return tcp_silent_connections[addr.str()]-- > 0;
    }

    int get_tcp_connections_num(const SocketAddress &addr) {
        return tcp_connections[addr.str()];
    }

    void set_quic_error(const SocketAddress &addr, int error) {
        quic_connect_errors[addr.str()] = error;
    }

    int get_tcp_error(const SocketAddress &addr) const {
        auto it = tcp_connect_errors.find(addr.str());
        return it == tcp_connect_errors.end() ? default_tcp_connect_error : it->second;
    }

    int get_quic_error(const SocketAddress &addr) const {
        auto it = quic_connect_errors.find(addr.str());
        return it == quic_connect_errors.end() ? default_quic_connect_error : it->second;
    }

    void set_default_tcp_error(int error) {
        default_tcp_connect_error = error;
    }

    void record_tcp_tls_profile(const SocketAddress &addr, std::string_view profile) {
        tcp_tls_profiles[addr.str()] = profile;
    }

    std::string get_tcp_tls_profile(const SocketAddress &addr) const {
        auto it = tcp_tls_profiles.find(addr.str());
        return it == tcp_tls_profiles.end() ? std::string{} : it->second;
    }

    void set_default_quic_error(int error) {
        default_quic_connect_error = error;
    }

private:
    std::unordered_map<std::string, std::string> tcp_tls_profiles;
    std::unordered_map<std::string, int> tcp_connect_errors;
    std::unordered_map<std::string, int> tcp_silent_connections;
    bool tcp_reset_after_silence = false;
    std::unordered_set<std::string> tcp_closed;
    std::unordered_map<std::string, int> tcp_connections;
    std::unordered_map<std::string, int> quic_connect_errors;
    int default_tcp_connect_error = ag::utils::AG_ECONNREFUSED;
    int default_quic_connect_error = ag::utils::AG_ECONNREFUSED;
};

inline void reset() {
    MockState::instance().reset();
}

inline void set_tcp_error(const SocketAddress &addr, int error) {
    MockState::instance().set_tcp_error(addr, error);
}

/**
 * The first `num` connections to `addr` are established, but their ClientHello gets no answer.
 * With `then_reset` they are closed, and new ones cannot be started.
 */
inline void set_tcp_silent_connections(const SocketAddress &addr, int num, bool then_reset = false) {
    MockState::instance().set_tcp_silent_connections(addr, num, then_reset);
}

/** The peer closes each connection after its ClientHello. */
inline void set_tcp_closed(const SocketAddress &addr) {
    MockState::instance().set_tcp_closed(addr);
}

inline int get_tcp_connections_num(const SocketAddress &addr) {
    return MockState::instance().get_tcp_connections_num(addr);
}

inline void set_quic_error(const SocketAddress &addr, int error) {
    MockState::instance().set_quic_error(addr, error);
}

inline void set_default_tcp_error(int error) {
    MockState::instance().set_default_tcp_error(error);
}

inline void set_default_quic_error(int error) {
    MockState::instance().set_default_quic_error(error);
}

inline int get_tcp_error(const SocketAddress &addr) {
    return MockState::instance().get_tcp_error(addr);
}

inline int get_quic_error(const SocketAddress &addr) {
    return MockState::instance().get_quic_error(addr);
}

/** The name of the ClientHello profile that the last TCP connection to `addr` used, or empty if none. */
inline std::string get_tcp_tls_profile(const SocketAddress &addr) {
    return MockState::instance().get_tcp_tls_profile(addr);
}

} // namespace ag::test::mock_ping_sockets

namespace ag {

struct TcpSocket {
    TcpSocketParameters parameters;
    std::shared_ptr<bool> alive = std::make_shared<bool>(true);
    SSL *ssl = nullptr;
    bool is_closed = false;
};

TcpSocket *tcp_socket_create(const TcpSocketParameters *parameters) {
    auto *socket = new TcpSocket{};
    socket->parameters = *parameters;
    return socket;
}

void tcp_socket_destroy(TcpSocket *socket) {
    if (socket->ssl != nullptr) {
        SSL_free(socket->ssl);
    }
    *socket->alive = false;
    delete socket;
}

void tcp_socket_set_rst(TcpSocket *, bool) {
}

tcp_socket::PeekResult tcp_socket_peek(TcpSocket *socket) {
    if (socket->is_closed) {
        return tcp_socket::Eof{};
    }
    return tcp_socket::NoData{};
}

struct MockTcpConnectedTask {
    std::weak_ptr<bool> alive;
    TcpSocketHandler handler;
    TcpSocketEvent event;
    std::optional<TcpSocketEvent> next_event;
};

VpnError tcp_socket_connect(TcpSocket *socket, const TcpSocketConnectParameters *param) {
    if (param->ssl != nullptr) {
        test::mock_ping_sockets::MockState::instance().record_tcp_tls_profile(
                *param->peer, ssl_get_tls_client_profile_name(param->ssl));
    }
    int error = test::mock_ping_sockets::get_tcp_error(*param->peer);
    if (error != 0) {
        return {.code = error, .text = "mock tcp connect failed"};
    }

    if (socket->ssl != nullptr) {
        SSL_free(socket->ssl);
    }
    socket->ssl = param->ssl;

    TcpSocketEvent event = TCP_SOCKET_EVENT_CONNECTED;
    std::optional<TcpSocketEvent> next_event;
    if (test::mock_ping_sockets::MockState::instance().on_tcp_connect(*param->peer)) {
        event = TCP_SOCKET_EVENT_NO_ANSWER;
        if (test::mock_ping_sockets::MockState::instance().on_tcp_silence(*param->peer)) {
            next_event = TCP_SOCKET_EVENT_ERROR;
        }
    } else if (test::mock_ping_sockets::MockState::instance().is_tcp_closed(*param->peer)) {
        event = TCP_SOCKET_EVENT_NO_ANSWER;
        next_event = TCP_SOCKET_EVENT_READABLE;
        socket->is_closed = true;
    }
    vpn_event_loop_submit(socket->parameters.ev_loop,
            {
                    .arg = new MockTcpConnectedTask{socket->alive, socket->parameters.handler, event, next_event},
                    .action =
                            [](void *arg, TaskId) {
                                auto *task = static_cast<MockTcpConnectedTask *>(arg);
                                auto alive = task->alive.lock();
                                if (alive && *alive && task->handler.handler != nullptr) {
                                    task->handler.handler(task->handler.arg, task->event, nullptr);
                                    if (task->next_event.has_value()) {
                                        VpnError error = {ag::utils::AG_ECONNRESET, "Reset"};
                                        task->handler.handler(task->handler.arg, *task->next_event, &error);
                                    }
                                }
                            },
                    .finalize =
                            [](void *arg) {
                                delete static_cast<MockTcpConnectedTask *>(arg);
                            },
            });
    return {.code = 0, .text = "mock tcp connect started"};
}

struct QuicConnector {
    QuicConnectorParameters parameters;
    std::shared_ptr<bool> alive = std::make_shared<bool>(true);
};

QuicConnector *quic_connector_create(const QuicConnectorParameters *parameters) {
    auto *connector = new QuicConnector{};
    connector->parameters = *parameters;
    return connector;
}

struct MockQuicReadyTask {
    std::weak_ptr<bool> alive;
    QuicConnectorHandler handler;
};

VpnError quic_connector_connect(QuicConnector *connector, const QuicConnectorConnectParameters *parameters) {
    if (parameters->ssl != nullptr) {
        SSL_free(parameters->ssl);
    }
    int error = test::mock_ping_sockets::get_quic_error(*parameters->peer);
    if (error != 0) {
        return {.code = error, .text = "mock quic connect failed"};
    }

    vpn_event_loop_submit(connector->parameters.ev_loop,
            {
                    .arg = new MockQuicReadyTask{connector->alive, connector->parameters.handler},
                    .action =
                            [](void *arg, TaskId) {
                                auto *task = static_cast<MockQuicReadyTask *>(arg);
                                auto alive = task->alive.lock();
                                if (alive && *alive && task->handler.handler != nullptr) {
                                    task->handler.handler(task->handler.arg, QUIC_CONNECTOR_EVENT_READY, nullptr);
                                }
                            },
                    .finalize =
                            [](void *arg) {
                                delete static_cast<MockQuicReadyTask *>(arg);
                            },
            });
    return {.code = 0, .text = "mock quic connect started"};
}

void quic_connector_destroy(QuicConnector *connector) {
    *connector->alive = false;
    delete connector;
}

std::unique_ptr<QuicConnectorResult> quic_connector_get_result(QuicConnector *) {
    // The mock never produces a handoff result.
    return nullptr;
}

} // namespace ag
