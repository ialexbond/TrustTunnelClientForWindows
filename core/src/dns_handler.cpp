#include "dns_handler.h"

#include <algorithm>
#include <cassert>
#include <tuple>
#include <utility>

#include "common/logger.h"
#include "common/net_utils.h"
#include "common/utils.h"
#include "net/dns_utils.h"
#include "vpn/internal/vpn_client.h"
#include "vpn/internal/wire_utils.h"
#include "vpn/utils.h"

static ag::Logger g_logger{"DNS_HANDLER"};

static constexpr auto DNS_CLIENT_TIMEOUT = ag::Secs{30};
static constexpr size_t CONN_MAX_BUFFERED = 128 * 1024;
static constexpr size_t MAX_UDP_QUEUE_SIZE = 10;

#define log_upstream(ups_, lvl_, fmt_, ...) lvl_##log(g_logger, "[upstream] " fmt_, ##__VA_ARGS__)
#define log_listener(ups_, lvl_, fmt_, ...) lvl_##log(g_logger, "[listener] " fmt_, ##__VA_ARGS__)
#define log_handler(ups_, lvl_, fmt_, ...) lvl_##log(g_logger, fmt_, ##__VA_ARGS__)

#ifdef NDEBUG
#define assert_use(x) ((void) (x))
#else
#define assert_use(x) assert(x)
#endif

static bool are_same_servers(const ag::SystemDnsServers &lh, const ag::SystemDnsServers &rh) {
    return lh.fallback == rh.fallback && lh.bootstrap == rh.bootstrap
            && std::ranges::equal(lh.main, rh.main, [](const ag::SystemDnsServer &a, const ag::SystemDnsServer &b) {
                   return a.address == b.address && a.resolved_host == b.resolved_host;
               });
}

struct ag::DnsHandlerServerUpstreamBase::ConnectionInfo {
    uint64_t upstream_conn_id;
    int proto;
    const TunnelAddressPair *addrs;
    std::string_view app_name;

    friend std::string format_as(const ConnectionInfo &info) {
        return AG_FMT("[R:{}] {} -> {} proto: {} app: {}", info.upstream_conn_id, info.addrs->src,
                tunnel_addr_to_str(&info.addrs->dst), info.proto, info.app_name);
    }
};

static void write_dns_message_to(std::vector<uint8_t> &out, ag::U8View message) {
    uint16_t size = message.size();
    size = htons(size);
    out.insert(out.end(), (uint8_t *) &size, (uint8_t *) &size + sizeof(size));
    out.insert(out.end(), message.data(), message.data() + ntohs(size));
}

void ag::DnsHandlerServerUpstreamBase::notify_vpn_resolver_connection(uint64_t upstream_conn_id) {
    auto it = m_connections.find(upstream_conn_id);
    if (it == m_connections.end()) {
        log_upstream(this, warn, "Connection R:{} does not exist", upstream_conn_id);
        return;
    }
    it->second.vpn_resolver_connection = true;
}

bool ag::DnsHandlerServerUpstreamBase::is_vpn_resolver_connection(uint64_t upstream_conn_id) {
    auto it = m_connections.find(upstream_conn_id);
    if (it == m_connections.end()) {
        log_upstream(this, warn, "Connection R:{} does not exist", upstream_conn_id);
        return false;
    }
    return it->second.vpn_resolver_connection;
}

ag::DnsHandlerServerUpstreamBase::DnsHandlerServerUpstreamBase(int id)
        : ServerUpstream(id) {
}

ag::DnsHandlerServerUpstreamBase::~DnsHandlerServerUpstreamBase() = default;

void ag::DnsHandlerServerUpstreamBase::deinit() {
}

void ag::DnsHandlerServerUpstreamBase::send_response(uint64_t upstream_conn_id, U8View message) {
    auto it = m_connections.find(upstream_conn_id);
    if (it == m_connections.end()) {
        log_upstream(this, dbg, "Connection R:{} does not exist", upstream_conn_id);
        return;
    }
    if (it->second.proto == IPPROTO_UDP) {
        if (it->second.read_enabled) {
            ServerReadEvent event{
                    .id = upstream_conn_id,
                    .data = message.data(),
                    .length = message.length(),
            };
            this->handler.func(this->handler.arg, SERVER_EVENT_READ, &event);
            if (event.result <= 0) {
                it = m_connections.find(upstream_conn_id);
                if (it == m_connections.end()) {
                    log_upstream(this, info, "Failed to send UDP: handler returned {}, connection R:{} is gone",
                            event.result, upstream_conn_id);
                } else {
                    log_upstream(this, info, "Failed to send UDP {} ({}) <- {}: handler returned {}",
                            it->second.addrs.src, it->second.app_name, tunnel_addr_to_str(&it->second.addrs.dst),
                            event.result);
                }
            } else {
                it = m_connections.find(upstream_conn_id);
                if (it != m_connections.end()) {
                    auto &conn = it->second;
                    if (--conn.unanswered_dns_requests == 0) {
                        log_upstream(this, dbg,
                                "[R:{}] All DNS requests answered for connection {} -> {} proto: {} app: {}",
                                upstream_conn_id, conn.addrs.src, tunnel_addr_to_str(&conn.addrs.dst), conn.proto,
                                conn.app_name);
                        close_connection(upstream_conn_id, /*graceful*/ false, /*async*/ false);
                    }
                }
            }
        } else {
            log_upstream(this, info, "Failed to send UDP {} ({}) <- {}: read disabled", it->second.addrs.src,
                    it->second.app_name, tunnel_addr_to_str(&it->second.addrs.dst));
        }
    } else {
        write_dns_message_to(it->second.rcv_buf, message);
        if (!raise_read(it->second)) {
            close_connection(upstream_conn_id, /*graceful*/ false, /*async*/ false);
        }
    }
}

bool ag::DnsHandlerServerUpstreamBase::open_session(std::optional<Millis> /*timeout*/) {
    return true;
}

void ag::DnsHandlerServerUpstreamBase::close_session() {
}

uint64_t ag::DnsHandlerServerUpstreamBase::open_connection(
        const TunnelAddressPair *addr, int proto, std::string_view app_name) {
    if (addr->dstport() != utils::PLAIN_DNS_PORT_NUMBER) {
        assert(0);
        return NON_ID;
    }
    uint64_t id = this->vpn->upstream_conn_id_generator.get();
    auto [it, placed] = m_connections.emplace(std::piecewise_construct, std::forward_as_tuple(id),
            std::forward_as_tuple(id, proto, *addr, std::string(app_name)));
    assert_use(placed);
    m_new_connections.push_back(id);
    if (!m_task.has_value()) {
        m_task = event_loop::submit(this->vpn->parameters.ev_loop, {this, on_async_task});
    }
    return it->second.id;
}

void ag::DnsHandlerServerUpstreamBase::close_connection(uint64_t upstream_conn_id, bool /*graceful*/, bool async) {
    if (std::erase_if(m_new_connections, [&](uint64_t id_) {
            return id_ == upstream_conn_id;
        })) {
        return;
    }

    auto it = m_connections.find(upstream_conn_id);
    if (it == m_connections.end()) {
        log_upstream(this, warn, "Connection R:{} does not exist", upstream_conn_id);
        return;
    }

    m_connections.erase(it);

    on_upstream_connection_closed(upstream_conn_id);

    if (!async) {
        this->handler.func(this->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &upstream_conn_id);
        return;
    }

    m_closed_connections.push_back(upstream_conn_id);
    if (!m_task.has_value()) {
        m_task = event_loop::submit(this->vpn->parameters.ev_loop, {this, on_async_task});
    }
}

ssize_t ag::DnsHandlerServerUpstreamBase::send(uint64_t upstream_conn_id, const uint8_t *data, size_t length) {
    auto it = m_connections.find(upstream_conn_id);
    if (it == m_connections.end()) {
        log_upstream(this, warn, "Connection R:{} does not exist", upstream_conn_id);
        return -1;
    }

    ConnectionInfo info{
            .upstream_conn_id = upstream_conn_id,
            .proto = it->second.proto,
            .addrs = &it->second.addrs,
            .app_name = it->second.app_name,
    };

    if (it->second.proto == IPPROTO_UDP) {
        ++it->second.unanswered_dns_requests;
        on_dns_request(info, {data, length});
        return length; // NOLINT(bugprone-narrowing-conversions,cppcoreguidelines-narrowing-conversions)
    }

    it->second.snd_buf.insert(it->second.snd_buf.end(), data, data + length);
    wire_utils::Reader reader{{it->second.snd_buf.begin(), it->second.snd_buf.end()}};
    int read = 0;
    for (;;) {
        auto msg_size = reader.get_u16();
        if (!msg_size.has_value()) {
            break;
        }
        auto msg = reader.get_bytes(*msg_size);
        if (!msg.has_value()) {
            break;
        }
        read += 2 + *msg_size;
        on_dns_request(info, *msg);
    }
    it->second.snd_buf.erase(it->second.snd_buf.begin(), it->second.snd_buf.begin() + read);

    return length; // NOLINT(bugprone-narrowing-conversions,cppcoreguidelines-narrowing-conversions)
}

void ag::DnsHandlerServerUpstreamBase::consume(uint64_t /*upstream_conn_id*/, size_t /*length*/) {
    // No op
}

size_t ag::DnsHandlerServerUpstreamBase::available_to_send(uint64_t /*upstream_conn_id*/) {
    return SIZE_MAX;
}

void ag::DnsHandlerServerUpstreamBase::update_flow_control(uint64_t upstream_conn_id, TcpFlowCtrlInfo info) {
}

void ag::DnsHandlerServerUpstreamBase::do_health_check() {
    assert(0);
}

void ag::DnsHandlerServerUpstreamBase::cancel_health_check() {
    assert(0);
}

ag::VpnConnectionStats ag::DnsHandlerServerUpstreamBase::get_connection_stats() const {
    assert(0);
    return {};
}

void ag::DnsHandlerServerUpstreamBase::on_icmp_request(IcmpEchoRequestEvent & /*event*/) {
    assert(0);
}

ag::DnsHandlerServerUpstreamBase::Connection::Connection(
        uint64_t id, int proto, TunnelAddressPair addrs, std::string app_name)
        : id(id)
        , proto{proto}
        , addrs(std::move(addrs))
        , app_name(std::move(app_name))
        , read_enabled{true}
        , vpn_resolver_connection{false} {
}

void ag::DnsHandlerServerUpstreamBase::on_async_task(void *arg, TaskId /*task_id*/) {
    auto *self = (DnsHandlerServerUpstreamBase *) arg;
    self->m_task.release();

    std::vector<uint64_t> to_open;
    to_open.swap(self->m_new_connections);
    for (uint64_t id : to_open) {
        self->handler.func(self->handler.arg, SERVER_EVENT_CONNECTION_OPENED, &id);
    }

    std::vector<uint64_t> to_close;
    to_close.swap(self->m_closed_connections);
    for (uint64_t id : to_close) {
        self->handler.func(self->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &id);
    }
}

bool ag::DnsHandlerServerUpstreamBase::raise_read(Connection &conn) {
    if (!conn.read_enabled) {
        return true;
    }
    ServerReadEvent event{
            .id = conn.id,
            .data = conn.rcv_buf.data(),
            .length = conn.rcv_buf.size(),
    };
    this->handler.func(this->handler.arg, SERVER_EVENT_READ, &event);
    if (event.result < 0) {
        log_upstream(this, info, "Failed to send TCP data as upstream: handler returned {}", event.result);
        return false;
    }
    assert(size_t(event.result) <= conn.rcv_buf.size());
    conn.rcv_buf.erase(conn.rcv_buf.begin(), conn.rcv_buf.begin() + event.result);
    if (conn.rcv_buf.size() > CONN_MAX_BUFFERED) {
        log_upstream(this, warn, "Receive buffer for connection R:{} (({}) {} -> {}) is getting too long", conn.id,
                conn.app_name, conn.addrs.src, tunnel_addr_to_str(&conn.addrs.dst));
        return false;
    }
    return true;
}

ag::DnsHandlerClientListenerBase::DnsHandlerClientListenerBase() = default;

ag::DnsHandlerClientListenerBase::~DnsHandlerClientListenerBase() = default;

void ag::DnsHandlerClientListenerBase::deinit() {
}

uint64_t ag::DnsHandlerClientListenerBase::send_as_listener(
        const DnsHandlerServerUpstreamBase::ConnectionInfo &info, U8View message, bool force_bypass) {
    auto id_it = m_conn_id_by_upstream_conn_id.find(info.upstream_conn_id);
    if (id_it == m_conn_id_by_upstream_conn_id.end()) {
        uint64_t listener_conn_id = vpn->listener_conn_id_generator.get();

        auto [new_conn_it, placed] =
                m_connections.emplace(std::piecewise_construct, std::forward_as_tuple(listener_conn_id),
                        std::forward_as_tuple(listener_conn_id, info.upstream_conn_id, info.proto));
        assert_use(placed);
        m_conn_id_by_upstream_conn_id.emplace(info.upstream_conn_id, listener_conn_id);

        uint32_t flags = 0;
        if (force_bypass) {
            flags |= CCRF_DNS_HANDLER_BYPASS;
        }

        ClientConnectRequest event{
                .id = listener_conn_id,
                .protocol = info.proto,
                .src = &info.addrs->src,
                .dst = &info.addrs->dst,
                .flags = flags,
        };
        this->handler.func(this->handler.arg, CLIENT_EVENT_CONNECT_REQUEST, &event);

        if (new_conn_it->second.proto == IPPROTO_UDP) {
            new_conn_it->second.udp_pending.emplace_back(message.begin(), message.end());
        } else {
            write_dns_message_to(new_conn_it->second.snd_buf, message);
        }

        return new_conn_it->second.listener_conn_id;
    }

    auto it = m_connections.find(id_it->second);
    assert(it != m_connections.end());
    assert(it->second.proto == IPPROTO_UDP || it->second.proto == IPPROTO_TCP);

    if (it->second.proto == IPPROTO_UDP) {
        if (it->second.read_enabled) {
            ClientRead event{
                    .id = it->second.listener_conn_id,
                    .data = message.data(),
                    .length = message.length(),
            };
            this->handler.func(this->handler.arg, CLIENT_EVENT_READ, &event);
            if (event.result <= 0) {
                log_upstream(this, info, "Failed to send UDP {} ({}) -> {}: handler returned {}", info.addrs->src,
                        info.app_name, tunnel_addr_to_str(&info.addrs->dst), event.result);
            }
        } else if (it->second.udp_pending.size() < MAX_UDP_QUEUE_SIZE) {
            it->second.udp_pending.emplace_back(message.begin(), message.end());
        } else {
            log_upstream(this, info, "Failed to send UDP {} ({}) -> {}: read disabled", info.addrs->src, info.app_name,
                    tunnel_addr_to_str(&info.addrs->dst));
        }
    } else {
        write_dns_message_to(it->second.snd_buf, message);
        if (!raise_read(it->second)) {
            close_connection(it->second.listener_conn_id, /*graceful*/ false, /*async*/ true);
        }
    }

    return it->second.listener_conn_id;
}

void ag::DnsHandlerClientListenerBase::complete_connect_request(uint64_t id, ClientConnectResult result) {
    auto it = m_connections.find(id);
    if (it == m_connections.end()) {
        log_listener(this, warn, "Connection L:{} does not exist", id);
        return;
    }

    if (result != CCR_PASS) {
        log_listener(this, dbg, "Connection L:{} rejected: {}", id, magic_enum::enum_name(result));
        close_connection(id, /*graceful*/ false, /*async*/ false);
        return;
    }

    it->second.read_enabled = true;
    handler.func(handler.arg, CLIENT_EVENT_CONNECTION_ACCEPTED, &id);

    if (!raise_read(it->second)) {
        close_connection(id, /*graceful*/ false, /*async*/ false);
    }
}

void ag::DnsHandlerClientListenerBase::close_listener_connection_by_upstream_conn_id(uint64_t upstream_conn_id) {
    auto id_it = m_conn_id_by_upstream_conn_id.find(upstream_conn_id);
    if (id_it == m_conn_id_by_upstream_conn_id.end()) {
        // We might not have a connection as listener if we've never opened it.
        log_listener(this, dbg, "Connection for upstream connection R:{} does not exist", upstream_conn_id);
        return;
    }
    close_connection(id_it->second, /*graceful*/ false, /*async*/ false);
}

void ag::DnsHandlerClientListenerBase::close_connection(uint64_t listener_conn_id, bool /*graceful*/, bool async) {
    auto it = m_connections.find(listener_conn_id);
    if (it == m_connections.end()) {
        log_listener(this, warn, "Connection L:{} does not exist", listener_conn_id);
        return;
    }

    // The program may go on asking from the same port, and its next query needs a connection that is alive
    if (auto id_it = m_conn_id_by_upstream_conn_id.find(it->second.upstream_conn_id);
            id_it != m_conn_id_by_upstream_conn_id.end() && id_it->second == listener_conn_id) {
        m_conn_id_by_upstream_conn_id.erase(id_it);
    }

    // The entry itself goes with the task: the callers up the stack may still be using it
    (async ? m_closed_connections : m_dead_connections).push_back(listener_conn_id);
    if (!m_task.has_value()) {
        m_task = event_loop::submit(this->vpn->parameters.ev_loop, {this, on_async_task});
    }

    if (!async) {
        this->handler.func(this->handler.arg, CLIENT_EVENT_CONNECTION_CLOSED, &listener_conn_id);
    }
}

ssize_t ag::DnsHandlerClientListenerBase::send(uint64_t listener_conn_id, const uint8_t *data, size_t length) {
    auto it = m_connections.find(listener_conn_id);
    if (it == m_connections.end()) {
        log_listener(this, warn, "Connection L:{} does not exist", listener_conn_id);
        return -1;
    }

    if (it->second.proto == IPPROTO_UDP) {
        on_dns_response(it->second.upstream_conn_id, {data, length});
        return length; // NOLINT(bugprone-narrowing-conversions,cppcoreguidelines-narrowing-conversions)
    }

    it->second.rcv_buf.insert(it->second.rcv_buf.end(), data, data + length);
    wire_utils::Reader reader{{it->second.rcv_buf.begin(), it->second.rcv_buf.end()}};
    int read = 0;
    for (;;) {
        auto msg_size = reader.get_u16();
        if (!msg_size.has_value()) {
            break;
        }
        auto msg = reader.get_bytes(*msg_size);
        if (!msg.has_value()) {
            break;
        }
        read += 2 + static_cast<int>(msg->size());
        on_dns_response(it->second.upstream_conn_id, *msg);
    }
    it->second.rcv_buf.erase(it->second.rcv_buf.begin(), it->second.rcv_buf.begin() + read);

    return length; // NOLINT(bugprone-narrowing-conversions,cppcoreguidelines-narrowing-conversions)
}

void ag::DnsHandlerClientListenerBase::consume(uint64_t /*listener_conn_id*/, size_t /*n*/) {
    // No op
}

ag::TcpFlowCtrlInfo ag::DnsHandlerClientListenerBase::flow_control_info(uint64_t /*listener_conn_id*/) {
    return TcpFlowCtrlInfo{DEFAULT_SEND_BUFFER_SIZE, DEFAULT_SEND_WINDOW_SIZE};
}

void ag::DnsHandlerClientListenerBase::turn_read(uint64_t id, bool read_enabled) {
    auto it = m_connections.find(id);
    if (it == m_connections.end()) {
        log_listener(this, warn, "Connection L:{} does not exist", id);
        return;
    }
    const bool has_unsent = !it->second.snd_buf.empty() || !it->second.udp_pending.empty();
    if (!it->second.read_enabled && read_enabled && has_unsent) {
        m_connections_to_send.push_back(id);
        if (!m_task.has_value()) {
            m_task = event_loop::submit(this->vpn->parameters.ev_loop, {this, on_async_task});
        }
    }
    it->second.read_enabled = read_enabled;
}

ag::DnsHandlerClientListenerBase::Connection::Connection(
        uint64_t listener_conn_id, uint64_t upstream_conn_id, int proto)
        : listener_conn_id(listener_conn_id)
        , upstream_conn_id{upstream_conn_id}
        , proto{proto}
        , read_enabled{false} {
}

void ag::DnsHandlerClientListenerBase::on_async_task(void *arg, TaskId /*task_id*/) {
    auto *self = (DnsHandlerClientListenerBase *) arg;
    self->m_task.release();

    std::vector<uint64_t> to_close;
    to_close.swap(self->m_closed_connections);
    for (uint64_t id : to_close) {
        if (self->m_connections.contains(id)) {
            self->handler.func(self->handler.arg, CLIENT_EVENT_CONNECTION_CLOSED, &id);
            self->m_dead_connections.push_back(id);
        }
    }

    std::vector<uint64_t> to_erase;
    to_erase.swap(self->m_dead_connections);
    for (uint64_t id : to_erase) {
        self->m_connections.erase(id);
    }

    std::vector<uint64_t> to_send;
    to_send.swap(self->m_connections_to_send);
    for (uint64_t id : to_send) {
        if (auto it = self->m_connections.find(id); it != self->m_connections.end()) {
            if (!self->raise_read(it->second)) {
                self->close_connection(it->second.listener_conn_id, /*graceful*/ false, /*async*/ false);
            }
        }
    }
}

bool ag::DnsHandlerClientListenerBase::raise_read(Connection &conn) {
    if (!conn.read_enabled) {
        return true;
    }

    if (conn.proto == IPPROTO_UDP) {
        // Each of them may use up the window, the rest then waits for the next one
        while (conn.read_enabled && !conn.udp_pending.empty()) {
            auto &message = conn.udp_pending.front();
            ClientRead event{
                    .id = conn.listener_conn_id,
                    .data = message.data(),
                    .length = message.size(),
            };
            this->handler.func(this->handler.arg, CLIENT_EVENT_READ, &event);
            if (event.result <= 0) {
                log_listener(this, info, "Failed to send pending UDP messages: handler returned {}", event.result);
                conn.udp_pending.clear();
                break;
            }
            conn.udp_pending.pop_front();
        }
        return true;
    }

    if (conn.snd_buf.empty()) {
        return true;
    }

    ClientRead event{
            .id = conn.listener_conn_id,
            .data = conn.snd_buf.data(),
            .length = conn.snd_buf.size(),
    };
    this->handler.func(this->handler.arg, CLIENT_EVENT_READ, &event);
    if (event.result < 0) {
        log_listener(this, info, "Failed to send TCP data as client: handler returned {}", event.result);
        return false;
    }
    assert(size_t(event.result) <= conn.snd_buf.size());
    conn.snd_buf.erase(conn.snd_buf.begin(), conn.snd_buf.begin() + event.result);

    if (conn.snd_buf.size() > CONN_MAX_BUFFERED) {
        log_listener(this, warn, "Send buffer for connection L:{} is getting too long", conn.listener_conn_id);
        return false;
    }

    return true;
}

ag::DnsHandler::DnsHandler(int id, DnsHandlerParameters parameters)
        : DnsHandlerServerUpstreamBase(id)
        , m_parameters{std::move(parameters)} {
}

ag::DnsHandler::~DnsHandler() {
    shutdown();
}

bool ag::DnsHandler::initialize(VpnClient *vpn, ServerHandler upstream_handler, ClientHandler listener_handler) {
    if (!DnsHandlerServerUpstreamBase::init(vpn, upstream_handler)) {
        assert(0);
    }

    if (InitResult::SUCCESS != DnsHandlerClientListenerBase::init(vpn, listener_handler)) {
        assert(0);
    }

    if (m_parameters.cert_verify_handler.func == nullptr) {
        log_handler(this, err, "Cert verify handler is not set");
        return false;
    }

    if (!start_dns_proxy()) {
        shutdown();
        return false;
    }

    if (!start_system_dns_proxy()) {
        shutdown();
        return false;
    }

    m_dns_change_subscription_id = dns_manager_subscribe_servers_change(
            vpn->parameters.network_manager->dns, vpn->parameters.ev_loop, on_dns_change, this);
    return true;
}

bool ag::DnsHandler::update_parameters(DnsHandlerParameters parameters) {
    if (parameters.cert_verify_handler.func == nullptr) {
        log_handler(this, err, "Cert verify handler is not set");
        return false;
    }
    log_handler(this, dbg, "Restarting DNS proxy with new parameters");
    m_parameters = std::move(parameters);
    m_user_remake_task.reset();
    if (!start_dns_proxy()) {
        return false;
    }
    m_user_watch.on_started();
    return true;
}

bool ag::DnsHandler::start_dns_proxy() {
    stat_lost_all(m_upstream_conn_id_by_client_id);
    m_client.reset();
    if (m_dns_proxy) {
        m_dns_proxy->stop();
        m_dns_proxy.reset();
    }

    if (m_parameters.dns_upstreams.empty()) {
        log_handler(this, info, "User DNS servers are empty");
        return true;
    }

    if (m_parameters.dns_proxy_listener_address.is_any() || !m_parameters.dns_proxy_listener_address.is_loopback()) {
        log_handler(this, warn, "DNS proxy listener address is invalid: {}", m_parameters.dns_proxy_listener_address);
        return false;
    }

    m_dns_proxy = std::make_unique<DnsProxyAccessor>(
            DnsProxyAccessor::Parameters{.upstreams = std::move(m_parameters.dns_upstreams),
                    .socks_listener_address = m_parameters.dns_proxy_listener_address,
                    .socks_listener_username = m_parameters.dns_proxy_listener_username,
                    .socks_listener_password = m_parameters.dns_proxy_listener_password,
                    .cert_verify_handler = m_parameters.cert_verify_handler,
#if defined(__APPLE__)
                    .check_local_network_permission =
                            [this] {
                                this->raise_check_local_network_permission();
                            },
#endif // __APPLE__
#if defined(__APPLE__) && TARGET_OS_IPHONE
                    .qos_settings = {.qos_class = ServerUpstream::vpn->parameters.qos_settings.qos_class,
                            .relative_priority = ServerUpstream::vpn->parameters.qos_settings.relative_priority}
#endif // __APPLE__ && TARGET_OS_IPHONE
            });

    if (!m_dns_proxy->start()) {
        m_dns_proxy.reset();
        log_handler(this, err, "Failed to start DNS proxy");
        return false;
    }

    SocketAddress tcp_addr = m_dns_proxy->get_listen_address(utils::TP_TCP);
    SocketAddress udp_addr = m_dns_proxy->get_listen_address(utils::TP_UDP);
    log_handler(this, info, "DNS proxy listening on {}/TCP, {}/UDP", tcp_addr, udp_addr);

    m_client = std::make_unique<DnsClient>(DnsClientParameters{
            .ev_loop = ServerUpstream::vpn->parameters.ev_loop,
            .socket_manager = ServerUpstream::vpn->parameters.network_manager->socket,
            .handler = {.func = client_handler, .arg = this},
            .tcp_server_address = tcp_addr,
            .udp_server_address = udp_addr,
            .request_timeout = DNS_CLIENT_TIMEOUT,
            .tag = "user-dns-proxy",
    });

    if (!m_client->init()) {
        m_client.reset();
        log_handler(this, err, "Failed to initialize DNS client");
        return false;
    }

    return true;
}

// `start_system_dns_proxy()` MUST leave the client in a consistent/operable state on failure
// (with possibly broken DNS). Next start might succeed and recover DNS functionality.
bool ag::DnsHandler::start_system_dns_proxy() {
    SystemDnsServers servers = dns_manager_get_system_servers(ServerUpstream::vpn->parameters.network_manager->dns);
    m_system_servers = servers;
    m_system_outbound_interface = vpn_network_manager_get_outbound_interface();

    bool used_fallback_servers = false;
    if (servers.main.empty()) {
        log_handler(this, info, "System DNS servers empty");
        used_fallback_servers = true;
        servers = {};
        for (std::string_view address : AG_UNFILTERED_DNS_IPS_V4) {
            servers.main.emplace_back(SystemDnsServer{.address = std::string{address}});
        }
        for (std::string_view address : AG_UNFILTERED_DNS_IPS_V6) {
            servers.main.emplace_back(SystemDnsServer{.address = std::string{address}});
        }
    }

    SystemDnsServers servers_v6;
    for (auto it = servers.main.begin(); it != servers.main.end();) {
        SocketAddress address{it->address};
        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        if ((it->resolved_host.has_value() && it->resolved_host->is_ipv6()) || (address.valid() && address.is_ipv6())) {
            servers_v6.main.emplace_back(std::move(*it));
            it = servers.main.erase(it);
            continue;
        }
        ++it;
    }
    using T = std::pair<std::vector<std::string> &, std::vector<std::string> &>;
    for (auto &[from, to] : {T{servers.bootstrap, servers_v6.bootstrap}, T{servers.fallback, servers_v6.fallback}}) {
        for (auto it = from.begin(); it != from.end();) {
            SocketAddress address{*it};
            if (address.valid() && address.is_ipv6()) {
                to.emplace_back(std::move(*it));
                it = from.erase(it);
                continue;
            }
            ++it;
        }
    }

    assert(!servers.main.empty() || !servers_v6.main.empty());

    // Facts of the server list, overwritten on every start: how many servers and whether the unfiltered
    // fallback replaced an empty list. Numbers only.
    if (m_parameters.stats) {
        m_parameters.stats->sys4n = servers.main.size();
        m_parameters.stats->sys6n = servers_v6.main.size();
        m_parameters.stats->sysfb = used_fallback_servers ? 1 : 0;
    }

    using P = std::tuple<SystemDnsServers *, std::unique_ptr<DnsProxyAccessor> &, std::unique_ptr<DnsClient> &,
            std::string, PendingByClientId &>;
    for (auto &[servers, proxy, client, tag, map] :
            {P{&servers, m_system_dns_proxy, m_system_client, "system-dns-proxy",
                     m_upstream_conn_id_by_system_client_id},
                    P{&servers_v6, m_system_dns_proxy_ipv6, m_system_client_ipv6, "system-dns-proxy-ipv6",
                            m_upstream_conn_id_by_system_client_ipv6_id}}) {
        client.reset();
        if (proxy) {
            proxy->stop();
            proxy.reset();
        }
        // Queries still waiting for an answer are gone with the old proxy; count them so the per-class
        // invariant q == a + bad + unsent + lost holds across a restart.
        stat_lost_all(map);

        if (servers->main.empty()) {
            continue;
        }
        std::vector<DnsProxyAccessor::Upstream> upstreams;
        for (auto &server : servers->main) {
            upstreams.emplace_back(DnsProxyAccessor::Upstream{
                    .address = std::move(server.address),
                    .resolved_host = server.resolved_host,
            });
        }
        proxy = std::make_unique<DnsProxyAccessor>(DnsProxyAccessor::Parameters{.upstreams = std::move(upstreams),
                .fallbacks = std::move(servers->fallback),
                .bootstraps = std::move(servers->bootstrap),
                .cert_verify_handler = m_parameters.cert_verify_handler,
#if defined(__APPLE__)
                .check_local_network_permission =
                        [this] {
                            this->raise_check_local_network_permission();
                        },
#endif // __APPLE__
#if defined(__APPLE__) && TARGET_OS_IPHONE
                .qos_settings = {.qos_class = ServerUpstream::vpn->parameters.qos_settings.qos_class,
                        .relative_priority = ServerUpstream::vpn->parameters.qos_settings.relative_priority}
#endif // __APPLE__ && TARGET_OS_IPHONE
        });

        if (!proxy->start()) {
            proxy.reset();
            log_handler(this, err, "Failed to start system{} DNS proxy", servers == &servers_v6 ? " (IPv6)" : "");
            return false;
        }

        SocketAddress tcp_addr = proxy->get_listen_address(utils::TP_TCP);
        SocketAddress udp_addr = proxy->get_listen_address(utils::TP_UDP);
        log_handler(this, info, "System{} DNS proxy listening on {}/TCP, {}/UDP",
                servers == &servers_v6 ? " (IPv6)" : "", tcp_addr, udp_addr);

        client = std::make_unique<DnsClient>(DnsClientParameters{
                .ev_loop = ServerUpstream::vpn->parameters.ev_loop,
                .socket_manager = ServerUpstream::vpn->parameters.network_manager->socket,
                .handler = {.func = (servers == &servers_v6) ? system_client_ipv6_handler : system_client_handler,
                        .arg = this},
                .tcp_server_address = tcp_addr,
                .udp_server_address = udp_addr,
                .request_timeout = DNS_CLIENT_TIMEOUT,
                .tag = AG_FMT("system-dns-proxy{}", servers == &servers_v6 ? "-ipv6" : ""),
        });

        if (!client->init()) {
            client.reset();
            log_handler(this, err, "Failed to initialize DNS client");
            return false;
        }
    }

    return true;
}

void ag::DnsHandler::client_handler(void *arg, DnsClientEvent what, void *data) {
    auto *self = (DnsHandler *) arg;
    self->client_handler(self->m_upstream_conn_id_by_client_id, what, data);
}

void ag::DnsHandler::system_client_handler(void *arg, DnsClientEvent what, void *data) {
    auto *self = (DnsHandler *) arg;
    self->client_handler(self->m_upstream_conn_id_by_system_client_id, what, data);
}

void ag::DnsHandler::system_client_ipv6_handler(void *arg, DnsClientEvent what, void *data) {
    auto *self = (DnsHandler *) arg;
    self->client_handler(self->m_upstream_conn_id_by_system_client_ipv6_id, what, data);
}

void ag::DnsHandler::client_handler(PendingByClientId &map, DnsClientEvent what, void *data) {
    switch (what) {
    case DNS_CLIENT_RESPONSE: {
        auto *event = (DnsClientResponse *) data;
        auto node = map.extract(event->id);
        assert(!node.empty());
        // The class was fixed when the query was sent; never recompute it here.
        stat_answered(node.mapped(), event->data);
        // An empty one is the timeout of the client
        if (!event->data.empty() && !node.mapped().tcp) {
            watch_of(map).on_answer();
        }
        if (!event->data.empty()) {
            forward_response(node.mapped().upstream_conn_id, event->data);
        } else {
            log_handler(this, info, "{}DNS proxy request id={} failed",
                    &map == &m_upstream_conn_id_by_system_client_id                ? "System "
                            : &map == &m_upstream_conn_id_by_system_client_ipv6_id ? "System (IPv6) "
                                                                                   : "",
                    event->id);
        }
        break;
    }
    case DNS_CLIENT_PROTECT:
        ServerUpstream::vpn->parameters.handler.func(
                ServerUpstream::vpn->parameters.handler.arg, vpn_client::EVENT_PROTECT_SOCKET, data);
        break;
    }
}

void ag::DnsHandler::on_dns_change(void *arg) {
    auto *self = (DnsHandler *) arg;
    // The DNS manager notifies of every list it is given, a new one or not. After a return of the session the proxies
    // already run with it, and to start them again would lose the lookups that have just been queued.
    if ((self->m_system_client || self->m_system_client_ipv6)
            && self->m_system_outbound_interface == vpn_network_manager_get_outbound_interface()
            && are_same_servers(self->m_system_servers,
                    dns_manager_get_system_servers(self->ServerUpstream::vpn->parameters.network_manager->dns))) {
        log_handler(self, dbg, "System DNS servers are the same");
        return;
    }
    self->restart_system_dns_proxy();
}

#ifdef __APPLE__
void ag::DnsHandler::raise_check_local_network_permission() {
    ServerUpstream::vpn->parameters.handler.func(
            ServerUpstream::vpn->parameters.handler.arg, vpn_client::EVENT_CHECK_LOCAL_NETWORK_PERMISSION, nullptr);
}
#endif // __APPLE__

void ag::DnsHandler::on_network_change() {
    // System proxy has to be restarted with a new `outbound_interface`.
    // Assume `vpn_network_manager_set_outbound_interface` has been called before `vpn_notify_network_change`.
    restart_system_dns_proxy();
}

void ag::DnsHandler::restart_system_dns_proxy() {
    log_handler(this, info, "Restarting system DNS proxy");
    if (m_parameters.stats) {
        ++m_parameters.stats->sysrst;
    }
    m_system_remake_task.reset();
    // The IPv4 client alone is enough: it takes the queries of the IPv6 one as well
    if (start_system_dns_proxy() || m_system_client) {
        m_system_watch.on_started();
        m_system_ipv6_watch.on_started();
    } else {
        schedule_remake(/*user*/ false, m_system_watch.on_start_failed());
    }
}

ag::DnsProxyWatch &ag::DnsHandler::watch_of(const PendingByClientId &map) {
    return &map == &m_upstream_conn_id_by_client_id                ? m_user_watch
            : &map == &m_upstream_conn_id_by_system_client_ipv6_id ? m_system_ipv6_watch
                                                                   : m_system_watch;
}

void ag::DnsHandler::watch_sent(const PendingByClientId &map) {
    DnsProxyWatch &watch = watch_of(map);
    if (!watch.on_query(SteadyClock::now(), silent_period)) {
        return;
    }
    const bool user = &watch == &m_user_watch;
    log_handler(this, info, "Resolvers anew: cause=2 user={} ipv6={}", int(user), int(&watch == &m_system_ipv6_watch));
    // Not here: the caller still uses the client that the remake destroys
    schedule_remake(user, Millis{0});
}

void ag::DnsHandler::schedule_remake(bool user, Millis after) {
    (user ? m_user_remake_task : m_system_remake_task) = event_loop::schedule(
            ServerUpstream::vpn->parameters.ev_loop,
            [this, user] {
                (user ? m_user_remake_task : m_system_remake_task).release();
                if (!user) {
                    restart_system_dns_proxy();
                    return;
                }
                // This one works through the tunnel. Without a session there is nothing to repair, and its return makes
                // the proxy anew.
                if (ServerUpstream::vpn->tunnel->endpoint_upstream_connected
                        && !ServerUpstream::vpn->restart_dns_proxy_listener()) {
                    schedule_remake(/*user*/ true, m_user_watch.on_start_failed());
                }
            },
            after);
}

void ag::DnsHandler::on_upstream_connection_closed(uint64_t upstream_conn_id) {
    stat_listener_closed(upstream_conn_id);
    close_listener_connection_by_upstream_conn_id(upstream_conn_id);
}

void ag::DnsHandler::send_request(bool system_proxy, bool ipv6, bool tcp, uint64_t upstream_conn_id, U8View message,
        bool direct, bool res) {
    auto &client = !system_proxy ? m_client : (ipv6 && m_system_client_ipv6) ? m_system_client_ipv6 : m_system_client;
    // The class is chosen here, once, and travels with the pending query to its answer.
    PendingDnsQuery query{
            .upstream_conn_id = upstream_conn_id,
            .cls = res                                  ? DnsStatClass::RES
                    : !system_proxy                     ? DnsStatClass::VPN
                    : (ipv6 && m_system_client_ipv6)    ? DnsStatClass::SYS6
                                                        : DnsStatClass::SYS4,
            .direct = direct && !res,
            .tcp = tcp,
    };
    stat_sent(query);
    if (!client) {
        log_handler(this, dbg, "No DNS client, system: {}, ipv6: {}", system_proxy, ipv6);
        stat_unsent(query);
        return;
    }
    auto request_id = client->send(message, tcp);
    if (!request_id.has_value()) {
        log_handler(this, info, "Dropping DNS request: failed to send to {}DNS proxy", system_proxy ? "system " : "");
        stat_unsent(query);
        return;
    }
    auto &map = !system_proxy                ? m_upstream_conn_id_by_client_id
            : (ipv6 && m_system_client_ipv6) ? m_upstream_conn_id_by_system_client_ipv6_id
                                             : m_upstream_conn_id_by_system_client_id;
    auto [_, placed] = map.emplace(*request_id, query);
    assert_use(placed);
    // The TCP side connects again by itself, and its answers would hide a dead UDP socket.
    if (!tcp) {
        watch_sent(map);
    }
}

void ag::DnsHandler::send_request_as_listener(const ConnectionInfo &info, U8View message, bool force_bypass) {
    uint64_t listener_conn_id = send_as_listener(info, message, force_bypass);
    log_handler(this, dbg, "[L:{}] {}", listener_conn_id, info);
}

void ag::DnsHandler::shutdown() {
    if (m_dns_change_subscription_id.has_value()) {
        dns_manager_unsubscribe_servers_change(
                ServerUpstream::vpn->parameters.network_manager->dns, *m_dns_change_subscription_id);
    }
    m_user_remake_task.reset();
    m_system_remake_task.reset();
    DnsHandlerServerUpstreamBase::deinit();
    DnsHandlerClientListenerBase::deinit();
    m_pending_listener_queries.clear();
    m_client.reset();
    m_system_client.reset();
    m_system_client_ipv6.reset();
    if (m_dns_proxy) {
        m_dns_proxy->stop();
        m_dns_proxy.reset();
    }
    if (m_system_dns_proxy) {
        m_system_dns_proxy->stop();
        m_system_dns_proxy.reset();
    }
    if (m_system_dns_proxy_ipv6) {
        m_system_dns_proxy_ipv6->stop();
        m_system_dns_proxy_ipv6.reset();
    }
}

void ag::DnsHandler::on_dns_request(const ConnectionInfo &info, U8View message) {
    auto decode_result = dns_utils::decode_packet(message);

    if (auto *error = std::get_if<dns_utils::Error>(&decode_result)) {
        log_handler(this, info, "{} dropping unparseable DNS request, error: {}", info, error->description);
        return;
    }

    // Note: now obsolete inverse queries (RFC 1035) will result in `dns_utils::InapplicablePacket`.
    // The DNS proxy doesn't support them.
    if (!std::holds_alternative<dns_utils::DecodedRequest>(decode_result)) {
        send_request_as_listener(info, message, /*bypass*/ false);
        return;
    }

    auto &request = std::get<dns_utils::DecodedRequest>(decode_result);
    bool ipv6 = std::holds_alternative<SocketAddress>(info.addrs->dst)
            && std::get<SocketAddress>(info.addrs->dst).is_ipv6();
    bool tcp = (info.proto == IPPROTO_TCP);
    // The core's own pre-resolve is counted apart (`res_*`), on whichever route it goes.
    bool res = m_parameters.stats && is_vpn_resolver_connection(info.upstream_conn_id);

    DomainFilterMatchStatus status = ServerUpstream::vpn->domain_filter.match_domain(request.name);
    bool included = (ServerUpstream::vpn->exclusions_mode == VPN_MODE_GENERAL) ? (status != DFMS_EXCLUSION)
                                                                               : (status == DFMS_EXCLUSION);

    if (!ServerUpstream::vpn->tunnel->endpoint_upstream_connected) {
        if (!ServerUpstream::vpn->kill_switch_on) {
            // The connections wait too. An address given by the DNS of the home would be used through the tunnel
            // afterwards, and for a blocked site it may be a false one. Windows repeats the query by itself.
            if (included && ServerUpstream::vpn->holding_for_tunnel
                    && !vpn_network_manager_check_app_request_domain(request.name.c_str())) {
                log_handler(
                        this, dbg, "{} qname: {} dropped: not connected, waiting for the tunnel", info, request.name);
                return;
            }
            if (m_parameters.alt_exclusions_route) {
                log_handler(this, dbg, "{} qname: {} -> direct upstream (not connected)", info, request.name);
                send_request_as_listener(info, message, /*bypass*/ true);
                return;
            }
            log_handler(this, dbg, "{} qname: {} -> system DNS proxy (not connected)", info, request.name);
            send_request(/*system proxy*/ true, ipv6, tcp, info.upstream_conn_id, message, /*direct*/ false, res);
            return;
        }
        if (vpn_network_manager_check_app_request_domain(request.name.c_str())) {
            if (m_parameters.alt_exclusions_route) {
                log_handler(
                        this, dbg, "{} qname: {} -> direct upstream (not connected, app request)", info, request.name);
                send_request_as_listener(info, message, /*bypass*/ true);
                return;
            }
            log_handler(this, dbg, "{} qname: {} -> system DNS proxy (not connected, app request)", info, request.name);
            send_request(/*system proxy*/ true, ipv6, tcp, info.upstream_conn_id, message, /*direct*/ false, res);
            return;
        }
        log_handler(this, dbg, "{} qname: {} dropped: not connected, kill switch enabled", info, request.name);
        return;
    }

    if (included && m_client) {
        log_handler(this, dbg, "{} qname: {} -> DNS proxy", info, request.name);
        send_request(/*system proxy*/ false, ipv6, tcp, info.upstream_conn_id, message, /*direct*/ false, res);
    } else if (!included && !m_parameters.alt_exclusions_route) {
        log_handler(this, dbg, "{} qname: {} -> system DNS proxy", info, request.name);
        if (m_parameters.stats && !res) {
            ++m_parameters.stats->dir_q;
        }
        send_request(/*system proxy*/ true, ipv6, tcp, info.upstream_conn_id, message, /*direct*/ true, res);
    } else {
        bool bypass = !included;
        log_handler(this, dbg, "{} qname: {} -> {}{}", info, request.name, tunnel_addr_to_str(&info.addrs->dst),
                bypass ? " (direct upstream)" : "");
        if (m_parameters.stats) {
            // The product never sets `alt_exclusions_route` (the app does not expose it), so the bypass branch
            // is counted only to make a surprise visible: `alt_q` and nothing else, no answer is tracked.
            // Queries that go through the listener to the VPN are tracked, to count their answers.
            if (res || !bypass) {
                PendingDnsQuery query{info.upstream_conn_id, res ? DnsStatClass::RES : DnsStatClass::VPN, false};
                stat_sent(query);
                auto [pending_it, placed] =
                        m_pending_listener_queries[info.upstream_conn_id].try_emplace(request.id, query);
                if (!placed) {
                    // The same DNS ID again on one connection (a retransmit): the first copy will not be answered.
                    stat_lost(pending_it->second);
                    pending_it->second = query;
                }
            } else {
                ++m_parameters.stats->alt_q;
            }
        }
        send_request_as_listener(info, message, bypass);
    }
}

// Called for answers that came back through the listener path (no user DNS proxy); answers of the DNS proxies
// go straight to `forward_response()` from `client_handler()`, where their class is already counted.
void ag::DnsHandler::on_dns_response(uint64_t upstream_conn_id, U8View message) {
    stat_listener_answered(upstream_conn_id, message);
    forward_response(upstream_conn_id, message);
}

void ag::DnsHandler::forward_response(uint64_t upstream_conn_id, U8View message) {
    dns_utils::LdnsBufferPtr pkt_buffer;
    auto decode_result = dns_utils::decode_packet(message);
    if (auto *response = std::get_if<dns_utils::DecodedReply>(&decode_result)) {
        if (std::ranges::any_of(response->names, [&](const std::string &name) {
                auto status = ServerUpstream::vpn->domain_filter.match_domain(name);
                return status == DFMS_EXCLUSION || status == DFMS_DEFAULT_OVERRIDE;
            })) {
            // Add exclusion suspects.
            for (const auto &addr : response->addresses) {
                ServerUpstream::vpn->domain_filter.add_exclusion_suspect(
                        SocketAddress({addr.ip.data(), addr.ip.size()}, 0),
                        is_vpn_resolver_connection(upstream_conn_id)
                                ? std::max(addr.ttl, Tunnel::EXCLUSIONS_RESOLVE_PERIOD)
                                : addr.ttl);
            }
            // Remove ECH parameters.
            if (dns_utils::remove_svcparam_echconfig(response->pkt.get())) {
                pkt_buffer = dns_utils::encode_pkt(response->pkt.get());
                if (pkt_buffer) {
                    message = {ldns_buffer_at(pkt_buffer.get(), 0), ldns_buffer_position(pkt_buffer.get())};
                }
            }
        }
    }
    send_response(upstream_conn_id, message);
}

// ---- Counters of the "[DNSSTAT]" line. They touch integers only: never a name, an address or a port. ----

ag::DnsClassCounters *ag::DnsHandler::stat_class(DnsStatClass cls) {
    DnsStats *stats = m_parameters.stats;
    if (!stats) {
        return nullptr;
    }
    switch (cls) {
    case DnsStatClass::VPN:
        return &stats->vpn;
    case DnsStatClass::SYS4:
        return &stats->sys4;
    case DnsStatClass::SYS6:
        return &stats->sys6;
    case DnsStatClass::PUB:
        return &stats->pub;
    case DnsStatClass::PUB_CF:
        return &stats->pub_cf;
    case DnsStatClass::RES:
        return &stats->res;
    }
    return nullptr;
}

void ag::DnsHandler::stat_sent(const PendingDnsQuery &query) {
    if (DnsClassCounters *counters = stat_class(query.cls)) {
        ++counters->q;
    }
}

void ag::DnsHandler::stat_unsent(const PendingDnsQuery &query) {
    if (DnsClassCounters *counters = stat_class(query.cls)) {
        ++counters->unsent;
        if (query.direct) {
            ++m_parameters.stats->dir_bad;
        }
    }
}

void ag::DnsHandler::stat_lost(const PendingDnsQuery &query) {
    if (DnsClassCounters *counters = stat_class(query.cls)) {
        ++counters->lost;
        if (query.direct) {
            ++m_parameters.stats->dir_bad;
        }
    }
}

void ag::DnsHandler::stat_lost_all(PendingByClientId &map) {
    for (const auto &[_, query] : map) {
        stat_lost(query);
    }
    map.clear();
}

// An empty `message` is a failure of the DNS client (the 30 s timeout or a closed socket). A SERVFAIL or REFUSED
// answer is counted as bad too: the DNS proxy turns "every upstream failed" into a SERVFAIL packet, and that is
// exactly the home-DNS failure the counters have to show.
void ag::DnsHandler::stat_answered(const PendingDnsQuery &query, U8View message) {
    DnsClassCounters *counters = stat_class(query.cls);
    if (!counters) {
        return;
    }
    static constexpr size_t DNS_HEADER_SIZE = 12;
    static constexpr uint8_t RCODE_MASK = 0x0f;
    static constexpr uint8_t RCODE_SERVFAIL = 2;
    static constexpr uint8_t RCODE_REFUSED = 5;
    uint8_t rcode = message.size() >= DNS_HEADER_SIZE ? (message[3] & RCODE_MASK) : RCODE_SERVFAIL;
    bool bad = message.empty() || rcode == RCODE_SERVFAIL || rcode == RCODE_REFUSED;
    DnsStats &stats = *m_parameters.stats;
    if (bad) {
        ++counters->bad;
        if (query.direct) {
            ++stats.dir_bad;
        }
        return;
    }
    ++counters->a;
    if (!query.direct) {
        return;
    }
    switch (query.cls) {
    case DnsStatClass::VPN:
        ++stats.dir_vpn;
        break;
    case DnsStatClass::SYS4:
        ++stats.dir_sys4;
        break;
    case DnsStatClass::SYS6:
        ++stats.dir_sys6;
        break;
    case DnsStatClass::PUB:
    case DnsStatClass::PUB_CF:
        ++stats.dir_pub;
        break;
    case DnsStatClass::RES:
        break;
    }
}

void ag::DnsHandler::stat_listener_answered(uint64_t upstream_conn_id, U8View message) {
    if (!m_parameters.stats || message.size() < sizeof(uint16_t)) {
        return;
    }
    auto conn_it = m_pending_listener_queries.find(upstream_conn_id);
    if (conn_it == m_pending_listener_queries.end()) {
        return;
    }
    uint16_t id = uint16_t(message[0] << 8) | message[1];
    auto node = conn_it->second.extract(id);
    if (conn_it->second.empty()) {
        m_pending_listener_queries.erase(conn_it);
    }
    if (!node.empty()) {
        stat_answered(node.mapped(), message);
    }
}

void ag::DnsHandler::stat_listener_closed(uint64_t upstream_conn_id) {
    auto conn_it = m_pending_listener_queries.find(upstream_conn_id);
    if (conn_it == m_pending_listener_queries.end()) {
        return;
    }
    for (const auto &[_, query] : conn_it->second) {
        stat_lost(query);
    }
    m_pending_listener_queries.erase(conn_it);
}
