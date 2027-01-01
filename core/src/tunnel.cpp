#include "vpn/internal/tunnel.h"

#include <algorithm>
#include <atomic>
#include <bitset>
#include <cassert>
#include <optional>
#include <utility>
#include <vector>

#include <magic_enum/magic_enum.hpp>

#include "common/net_utils.h"
#include "connection_statistics.h"
#include "dns_handler.h"
#include "fake_upstream.h"
#include "net/quic_utils.h"
#include "net/utils.h"
#include "socks_listener.h"
#include "vpn/internal/utils.h"
#include "vpn/internal/vpn_client.h"
#include "vpn/utils.h"

#define log_tun(tun_, lvl_, fmt_, ...) lvl_##log((tun_)->log, "[{}] " fmt_, (tun_)->id, ##__VA_ARGS__)
#define log_conn(tun_, conn_, lvl_, fmt_, ...)                                                                         \
    lvl_##log((tun_)->log, "[{}] [L:{}-R:{}] " fmt_, (tun_)->id, (int64_t) (conn_)->client_id,                         \
            (int64_t) (conn_)->server_id, ##__VA_ARGS__)

// TODO: either remove quic blocking code or fix it to correctly tell QUIC libraries that connection is unreachable.
#define BLOCK_OLD_QUIC_CONNS 1

namespace ag {

static std::atomic_int g_next_tunnel_id = 0; // NOLINT(cppcoreguidelines-avoid-non-const-global-variables)

struct CompleteConnectRequestCtx {
    Tunnel *tunnel = nullptr;
    uint64_t listener_conn_id = NON_ID;
    int err_code = -1;
};

// Func: void(VpnConnection *)
// Call `func` for each value in `table`.
template <typename Func>
void vpn_connections_foreach(const khash_t(connections_by_id) * table, Func &&func) {
    auto f = std::forward<Func>(func);
    for (auto it = kh_begin(table); it != kh_end(table); ++it) {
        if (!kh_exist(table, it)) {
            continue;
        }
        VpnConnection *conn = kh_value(table, it);
        f(conn);
    }
}

static VpnConnection *vpn_connection_get_by_id(const khash_t(connections_by_id) * table, uint64_t id) {
    VpnConnection *conn = nullptr;

    khiter_t iter = kh_get(connections_by_id, table, id);
    if (iter != kh_end(table)) {
        conn = kh_value(table, iter);
    }

    return conn;
}

static void vpn_connection_put(khash_t(connections_by_id) * table, uint64_t id, VpnConnection *conn) {
    int r = 0;
    khiter_t iter = kh_put(connections_by_id, table, id, &r);
    assert(r >= 0);
    if (r >= 0) {
        kh_value(table, iter) = conn;
    }
}

static void vpn_connection_remove(khash_t(connections_by_id) * table, uint64_t id) {
    khiter_t iter = kh_get(connections_by_id, table, id);
    if (iter != kh_end(table)) {
        kh_del(connections_by_id, table, iter);
    }
}

static void add_connection(Tunnel *tunnel, VpnConnection *conn) {
    assert(conn->client_id != NON_ID || conn->server_id != NON_ID);

    if (conn->client_id != NON_ID) {
        vpn_connection_put(tunnel->connections.by_client_id, conn->client_id, conn);
    }
    if (conn->server_id != NON_ID) {
        vpn_connection_put(tunnel->connections.by_server_id, conn->server_id, conn);
    }
}

static void cancel_destination_resolve(Tunnel *self, VpnConnection *conn) {
    auto it = std::find_if(
            self->dns_resolve_waiters.begin(), self->dns_resolve_waiters.end(), [id = conn->client_id](const auto &i) {
                return i.second.conn_client_id == id;
            });
    if (it != self->dns_resolve_waiters.end()) {
        self->dns_resolver->cancel(it->first);
        self->dns_resolve_waiters.erase(it);
    }
}

// A direct connect that took this long to fail is counted as slow (mg_bad_slow); it is also the last time bucket.
static constexpr std::chrono::milliseconds SLOW_DIRECT_CONNECT{3000};

// True when `upstream` is the direct path. A missing upstream is never the direct path, so a torn-down
// session cannot make every connection look direct.
static bool is_bypass_upstream(const Tunnel *tunnel, const std::shared_ptr<ServerUpstream> &upstream) {
    return upstream != nullptr && upstream == tunnel->vpn->bypass_upstream;
}

// Time since the connect request of `conn` was raised. A connection that never got a request time reads as zero.
static std::chrono::milliseconds elapsed_since_request(const VpnConnection *conn) {
    if (conn == nullptr || conn->requested_at == std::chrono::high_resolution_clock::time_point{}) {
        return std::chrono::milliseconds{0};
    }
    return std::chrono::duration_cast<std::chrono::milliseconds>(
            std::chrono::high_resolution_clock::now() - conn->requested_at);
}

// A direct connection that opened and was closed without a single byte coming back.
static void count_direct_connection_without_reply(Tunnel *tunnel, const VpnConnection *conn) {
    bool opened = conn->state == CONNS_WAITING_ACCEPT || conn->state == CONNS_CONNECTED;
    if (opened && conn->incoming_bytes == 0 && is_bypass_upstream(tunnel, conn->upstream.lock())) {
        ++tunnel->direct_stats.dc_noreply;
    }
}

static void destroy_connection(Tunnel *tunnel, uint64_t client_id, uint64_t server_id) {
    assert(client_id != NON_ID || server_id != NON_ID);

    VpnConnection *conn = nullptr;
    if (client_id != NON_ID) {
        conn = vpn_connection_get_by_id(tunnel->connections.by_client_id, client_id);
    }
    if (conn == nullptr && server_id != NON_ID) {
        conn = vpn_connection_get_by_id(tunnel->connections.by_server_id, server_id);
    }

    if (conn != nullptr) {
        if (conn->state == CONNS_WAITING_RESOLVE) {
            cancel_destination_resolve(tunnel, conn);
        }

        vpn_connection_remove(tunnel->connections.by_client_id, conn->client_id);
        vpn_connection_remove(tunnel->connections.by_server_id, conn->server_id);

        if (conn->proto == IPPROTO_UDP && tunnel->udp_close_wait_hostname_cache) {
            std::scoped_lock l(tunnel->udp_close_wait_hostname_cache->mtx);
            tunnel->udp_close_wait_hostname_cache->val.insert(conn->addr, conn->domain_extractor_result);
        }

        log_conn(tunnel, conn, dbg, "Destroyed (download={}, upload={})", conn->incoming_bytes, conn->outgoing_bytes);
        count_direct_connection_without_reply(tunnel, conn);

        if (conn->flags.test(CONNF_MONITOR_STATS)) {
            tunnel->statistics_monitor->unregister_conn(conn->client_id, /*do_report*/ true);
        }
        if (!conn->listener.expired() && conn->listener.lock().get() == tunnel->vpn->client_listener.get()) {
            VpnTunnelConnectionClosedEvent event{
                    .id = conn->client_id,
            };
            const vpn_client::Handler &handler = tunnel->vpn->parameters.handler;
            handler.func(handler.arg, vpn_client::EVENT_CONNECTION_CLOSED, &event);
        }

        assert(nullptr == vpn_connection_get_by_id(tunnel->connections.by_client_id, conn->client_id));
        assert(nullptr == vpn_connection_get_by_id(tunnel->connections.by_server_id, conn->server_id));
        delete conn;
    } else {
        log_tun(tunnel, dbg, "Trying to destroy non-existent connection: L:{}-R:{}", client_id, server_id);
        return;
    }

    log_tun(tunnel, dbg, "Remaining connections: client-side={} server-side={}",
            (int) kh_size(tunnel->connections.by_client_id), (int) kh_size(tunnel->connections.by_server_id));
}

static ClientConnectResult server_error_to_connect_result(int err) {
    switch (err) {
    case 0:
        return CCR_PASS;
    case ag::utils::AG_ETIMEDOUT:
        return CCR_DROP;
    case AG_ENETUNREACH:
    case AG_EHOSTUNREACH:
        return CCR_UNREACH;
    default:
        return CCR_REJECT;
    }
}

static void complete_connect_request_task(void *arg, TaskId) {
    auto *ctx = (CompleteConnectRequestCtx *) arg;
    Tunnel *tunnel = ctx->tunnel;

    VpnConnection *conn = vpn_connection_get_by_id(tunnel->connections.by_client_id, ctx->listener_conn_id);
    if (conn == nullptr) {
        log_tun(tunnel, dbg, "Connection not found: L:{}", ctx->listener_conn_id);
        assert(0);
        return;
    }

    conn->complete_connect_request_task.release();

    std::shared_ptr<ClientListener> listener = conn->listener.lock();
    if (listener == nullptr) {
        log_conn(tunnel, conn, dbg, "Listener was deleted");
        destroy_connection(tunnel, ctx->listener_conn_id, NON_ID);
        return;
    }

    switch (conn->state) {
    case CONNS_WAITING_RESOLVE:
    case CONNS_WAITING_RESPONSE:
    case CONNS_WAITING_ACTION: {
        ClientConnectResult result = server_error_to_connect_result(ctx->err_code);
        listener->complete_connect_request(conn->client_id, result);
        if (result != CCR_PASS) {
            // Relookup connection since complete_connect_request may lead to it's close.
            conn = vpn_connection_get_by_id(tunnel->connections.by_client_id, ctx->listener_conn_id);
            if (conn != nullptr) {
                conn->state = CONNS_REJECTED;
            }
        }
        break;
    }
    case CONNS_REJECTED:
    case CONNS_WAITING_ACCEPT:
    case CONNS_CONNECTED:
    case CONNS_CONNECTED_MIGRATING:
    case CONNS_WAITING_RESPONSE_MIGRATING:
        log_conn(tunnel, conn, dbg, "Invalid connection state: {}", magic_enum::enum_name(conn->state));
        listener->close_connection(ctx->listener_conn_id, false, false);
        assert(0);
        break;
    }
}

static void close_client_side_connection(Tunnel *self, VpnConnection *conn, int err_code, bool async) {
    std::shared_ptr<ClientListener> listener = conn->listener.lock();
    if (listener == nullptr) {
        log_conn(self, conn, dbg, "Listener was deleted");
        destroy_connection(self, conn->client_id, conn->server_id);
        return;
    }

    switch (conn->state) {
    case CONNS_WAITING_ACCEPT:
    case CONNS_CONNECTED:
    case CONNS_CONNECTED_MIGRATING:
    case CONNS_REJECTED:
        // will be deleted in connection closed event
        listener->close_connection(conn->client_id, err_code == 0, async);
        break;
    case CONNS_WAITING_RESOLVE:
    case CONNS_WAITING_RESPONSE:
    case CONNS_WAITING_ACTION:
        err_code = (err_code == 0) ? ag::utils::AG_ECONNREFUSED : err_code;
        if (!async) {
            auto result = server_error_to_connect_result(err_code);
            uint64_t conn_client_id = conn->client_id;
            listener->complete_connect_request(conn->client_id, result);
            if (result != CCR_PASS) {
                conn = vpn_connection_get_by_id(self->connections.by_client_id, conn_client_id);
                if (conn != nullptr) {
                    conn->state = CONNS_REJECTED;
                }
            }
            break;
        }

        if (conn->complete_connect_request_task.has_value()) {
            break;
        }

        conn->complete_connect_request_task = event_loop::submit(self->vpn->parameters.ev_loop,
                {
                        new CompleteConnectRequestCtx{self, conn->client_id, err_code},
                        complete_connect_request_task,
                        [](void *arg) {
                            delete (CompleteConnectRequestCtx *) arg;
                        },
                });
        break;
    case CONNS_WAITING_RESPONSE_MIGRATING:
        // do nothing
        break;
    }
}

// Block a QUIC/UDP connection whose domain the scanner couldn't determine. Instead of bypassing it,
// reject the client side as unreachable so the client application is notified with an ICMP/ICMPv6
// destination-unreachable message for its following packets (see the unreachable handling in
// `ip_hooks`). This lets QUIC apps like Instagram recover from NAT rebinding instead of hanging. The
// server-side connection is torn down and the tunnel stops tracking the connection; the TCP/IP stack
// keeps the client side briefly to answer retransmits and then times it out.
static void block_client_side_connection_unreachable(Tunnel *self, VpnConnection *conn) {
    std::shared_ptr<ClientListener> listener = conn->listener.lock();
    if (listener == nullptr) {
        log_conn(self, conn, dbg, "Listener was deleted");
        destroy_connection(self, conn->client_id, conn->server_id);
        return;
    }

    listener->turn_read(conn->client_id, false);
    listener->reject_connection_unreachable(conn->client_id);

    if (std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock();
            upstream != nullptr && conn->server_id != NON_ID) {
        upstream->update_flow_control(conn->server_id, {});
        upstream->close_connection(conn->server_id, false, true);
    }

    destroy_connection(self, conn->client_id, conn->server_id);
}

static void close_client_side(Tunnel *tunnel, ServerUpstream *upstream) {
    if (tunnel->connections.by_client_id == nullptr) {
        return;
    }
    kh_connections_by_id_t *table = tunnel->connections.by_client_id;

    // `close_client_side_connection()` might insert new connections into the table,
    // leading to undefined behaviour if called within the foreach loop
    std::vector<uint64_t> ids;
    ids.reserve(kh_size(table));

    vpn_connections_foreach(table, [&](VpnConnection *conn) {
        if (!conn->upstream.expired() && conn->upstream.lock().get() == upstream) {
            ids.push_back(conn->client_id);
        }
    });

    for (uint64_t id : ids) {
        if (VpnConnection *conn = vpn_connection_get_by_id(table, id)) {
            conn->flags.set(CONNF_SESSION_CLOSED);
            close_client_side_connection(tunnel, conn, -1, false);
        }
    }
}

enum TunnelDomainLookupAction {
    TDLA_DONE,      // domain lookup has nothing more to do
    TDLA_PASS,      // domain lookup wants to process the next packet, the current one can be sent
    TDLA_DROP,      // domain lookup wants to process the next packet, the current one can be dropped
    TDLA_SHUTDOWN,  // domain lookup realized that connection should've been routed to another upstream
    TDLA_BLOCK,     // domain lookup realized that connection shouldn't be processed
    TDLA_WANT_MORE, // the same as `ALUA_PASS`, but waiting for a packet divided by AntiDpi
};

#if BLOCK_OLD_QUIC_CONNS
// RFC 9000 section 17.3.1: header form 0 and the fixed bit 1. The smallest packet worth reading holds the flags
// byte, a connection ID and the packet number with the protected payload, so shorter data is not taken for QUIC.
// OpenVPN with a key of its own for every client (tls-crypt-v2) opens with a byte that a QUIC short header can begin
// with as well. Behind it stand the 8 bytes of the session and the number of the packet, which starts at 1, or at
// 0x0f000001 since OpenVPN 2.6. In a QUIC packet these bytes are encrypted, so they look like that by chance only.
static bool is_openvpn_v3_reset(U8View packet) {
    static constexpr uint8_t CONTROL_HARD_RESET_CLIENT_V3 = 10 << 3;
    static constexpr size_t PACKET_NUMBER_POS = 1 + 8;
    return packet.size() > PACKET_NUMBER_POS + 2 && packet[0] == CONTROL_HARD_RESET_CLIENT_V3
            && (packet[PACKET_NUMBER_POS] & 0xF0) == 0 && packet[PACKET_NUMBER_POS + 1] == 0
            && packet[PACKET_NUMBER_POS + 2] == 0;
}

static bool is_quic_short_header(U8View packet) {
    static constexpr size_t MIN_SHORT_HEADER_PACKET_LEN = 21;
    static constexpr uint8_t FORM_AND_FIXED_BITS = 0xC0;
    static constexpr uint8_t SHORT_HEADER_BITS = 0x40;
    return packet.size() >= MIN_SHORT_HEADER_PACKET_LEN && (packet[0] & FORM_AND_FIXED_BITS) == SHORT_HEADER_BITS
            && !is_openvpn_v3_reset(packet);
}
#endif

static std::variant<TunnelDomainLookupAction, DomainExtractorResult> domain_lookup_process_udp(
        Tunnel *tunnel, VpnConnection *conn, DomainExtractorPacketDirection dir, const uint8_t *data, size_t length) {
    // parse quic header
    auto quic_header = ag::quic_utils::parse_quic_header({data, length});
    if (quic_header.has_value()) {
        if (quic_header->type == ag::quic_utils::ZERO_RTT) {
            return TDLA_DROP;
        }
        if (quic_header->type == ag::quic_utils::INITIAL) {
            // quic traffic
            auto quic_data = ag::quic_utils::prepare_for_domain_lookup({data, length}, quic_header.value());
            if (!quic_data.has_value()) {
                // no data for domain lookup
                return TDLA_DONE;
            }
            DomainExtractorResult result =
                    conn->domain_extractor.proceed(dir, conn->proto, quic_data->data(), quic_data->size());
            if (result.status == DES_NOTFOUND) {
                // The QUIC/domain scanner examined the connection and gave up finding a domain. Block
                // it instead of bypassing it, so that the client gets an ICMP unreachable and QUIC apps
                // (e.g. Instagram) can recover from NAT rebinding instead of hanging.
                log_conn(tunnel, conn, dbg, "QUIC domain scanner returned unknown, blocking connection");
                ++tunnel->direct_stats.quic_rej_unknown;
                return TDLA_BLOCK;
            }
            return result;
        }
    }

    if (tunnel->udp_close_wait_hostname_cache) {
        std::scoped_lock l(tunnel->udp_close_wait_hostname_cache->mtx);
        if (auto value = tunnel->udp_close_wait_hostname_cache->val.get(conn->addr); value) {
            log_conn(tunnel, conn, dbg, "Found cached result for pass_through_lookuper");
            return DomainExtractorResult{*value};
        }
    }

#if BLOCK_OLD_QUIC_CONNS
    // get destination port
    const SocketAddress *dst = std::get_if<SocketAddress>(&conn->addr.dst);
    assert(dst != nullptr);
    auto dst_port = dst->port();
    // Check if destination is default quic port. Only what the client sends with a QUIC short header is judged here:
    // WireGuard, OpenVPN, DTLS, STUN and the own protocols of programs use UDP/443 too, and refusing everything
    // that is no Initial cut them off without a word.
    if (dst_port == ag::quic_utils::DEFAULT_QUIC_PORT && dir == DEPD_OUTGOING
            && is_quic_short_header({data, length})) {
        // A resumed stream (new source port or a long idle) has no Initial to read a name from. When the program
        // reached this server under a direct-list name, the stream goes the same way instead of being cut.
        if (auto name = tunnel->vpn->domain_filter.known_direct_host(*dst, conn->app_name)) {
            log_conn(tunnel, conn, dbg, "Resumed QUIC stream follows the direct name of the same program");
            ++tunnel->direct_stats.quic_known;
            return DomainExtractorResult{.status = DES_FOUND, .domain = std::move(*name)};
        }
        // expected to get quic initial, but got a stream nobody can name, block it
        ++tunnel->direct_stats.quic_rej_old;
        return TDLA_BLOCK;
    }
#endif
    // simple udp traffic
    return TDLA_DONE;
}

constexpr VpnConnectAction vpn_mode_to_action(VpnMode mode);
constexpr VpnConnectAction invert_action(VpnConnectAction action);

static TunnelDomainLookupAction pass_through_domain_lookup(
        Tunnel *tunnel, VpnConnection *conn, DomainExtractorPacketDirection dir, const uint8_t *data, size_t length) {
    DomainExtractor *domain_extractor = &conn->domain_extractor;
    DomainExtractorResult r;
    TunnelDomainLookupAction action = TDLA_DONE;
    DomainFilter *filter = &tunnel->vpn->domain_filter;
    if (conn->proto == IPPROTO_UDP) {
        auto result = domain_lookup_process_udp(tunnel, conn, dir, data, length);
        if (auto *result_action = std::get_if<TunnelDomainLookupAction>(&result)) {
            return *result_action;
        }
        r = std::get<DomainExtractorResult>(result);
    } else {
        // tcp traffic
        r = domain_extractor->proceed(dir, conn->proto, data, length);
    }
    conn->domain_extractor_result = r;

    switch (r.status) {
    case DES_NOTFOUND:
        log_conn(tunnel, conn, dbg, "Gave up to find domain name");
        domain_extractor->reset();
        if (conn->flags.test(CONNF_SUSPECT_EXCLUSION)) {
            conn->action = VPN_CA_FORCE_REDIRECT;
            action = TDLA_SHUTDOWN;
        } else {
            ++tunnel->direct_stats.noname;
        }
        break;
    case DES_FOUND: {
        log_conn(tunnel, conn, dbg, "Found domain in {} data: {}", (dir == DEPD_OUTGOING) ? "outgoing" : "incoming",
                r.domain);
        // Cache the name before checking the address: explicit domain overrides must beat GeoIP.
        filter->add_resolved_tag(conn->make_tag(), r.domain);
        auto match = filter->match_tag(conn->make_tag());
        if (match.status == DFMS_EXCLUSION || match.status == DFMS_DEFAULT_OVERRIDE) {
            auto default_action = vpn_mode_to_action(filter->get_mode());
            conn->action = match.status == DFMS_DEFAULT_OVERRIDE ? default_action : invert_action(default_action);
            action = TDLA_SHUTDOWN;
        }
        domain_extractor->reset();
        break;
    }
    case DES_PASS:
        action = TDLA_PASS;
        break;
    case DES_WANT_MORE:
        action = TDLA_WANT_MORE;
        break;
    }

    return action;
}

static bool is_domain_scannable_port(const Tunnel *self, uint16_t port) {
    return self->vpn->exclusions_scannable_ports.contains(port);
}

static void dns_resolver_handler(void *arg, ClientEvent what, void *data) {
    auto *self = (Tunnel *) arg;
    self->listener_handler(self->dns_resolver, what, data);
}

// Send buffered data, if there is any, possibly not completely,
// and turn listener read on/off.
//
// Return `false` on fatal error, `true` otherwise.
//
// Caller should check `conn->buffered_packets` after this function returns
// if handling a listener read event.
static bool send_buffered_data(const Tunnel *self, uint64_t conn_client_id) {
    VpnConnection *conn = vpn_connection_get_by_id(self->connections.by_client_id, conn_client_id);
    if (conn == nullptr) {
        log_tun(self, dbg, "Connection not found: [L:{}]", conn_client_id);
        return false;
    }

    conn->send_buffered_task.release();

    std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock();
    if (upstream == nullptr) {
        log_conn(self, conn, dbg, "Upstream was deleted");
        return false;
    }

    std::shared_ptr<ClientListener> listener = conn->listener.lock();
    if (listener == nullptr) {
        log_conn(self, conn, dbg, "Listener was deleted");
        return false;
    }

    bool sent_zero_bytes = false;
    for (auto it = conn->buffered_packets.begin(); it != conn->buffered_packets.end();) {
        auto &packet = *it;
        log_conn(self, conn, trace, "Sending {} bytes from buffered packets", packet.size());
        ssize_t r = upstream->send(conn->server_id, packet.data(), packet.size());
        if (r >= 0 && size_t(r) == packet.size()) {
            conn->outgoing_bytes += r;
            if (conn->flags.test(CONNF_MONITOR_STATS)) {
                self->statistics_monitor->update_upload(conn_client_id, r);
            }
            it = conn->buffered_packets.erase(it);
            continue;
        }

        if (r < 0) {
            log_conn(self, conn, dbg, "Failed to send data: error={}", r);
            return false;
        }

        if (r == 0) {
            log_conn(self, conn, dbg, "Sent partially: 0 bytes out of {}, turning off client reads", packet.size());
            sent_zero_bytes = true;
            break;
        }

        log_conn(self, conn, dbg, "Sent partially: {} bytes out of {}", r, packet.size());
        packet.erase(packet.begin(), packet.begin() + r);
        break;
    }

    size_t server_can_send = upstream->available_to_send(conn->server_id);
    log_conn(self, conn, trace, "Can send to server side: {} bytes, upstream sent zero bytes: {}", server_can_send,
            sent_zero_bytes);
    listener->turn_read(conn->client_id, server_can_send > 0 && !sent_zero_bytes);
    upstream->update_flow_control(conn->server_id, listener->flow_control_info(conn_client_id));
    return true;
}

static VpnAddress tunnel_to_vpn_address(const TunnelAddress *tunnel);
static VpnFinalConnectionAction get_final_action(VpnMode mode, VpnConnectAction action) {
    if (action == VPN_CA_DEFAULT) {
        switch (mode) {
        case VPN_MODE_GENERAL:
            return VpnFinalConnectionAction::VPN_FCA_TUNNEL;
        case VPN_MODE_SELECTIVE:
            return VpnFinalConnectionAction::VPN_FCA_BYPASS;
        }
    }
    if (action == VPN_CA_FORCE_BYPASS) {
        return VpnFinalConnectionAction::VPN_FCA_BYPASS;
    }
    if (action == VPN_CA_FORCE_REDIRECT) {
        return VpnFinalConnectionAction::VPN_FCA_TUNNEL;
    }
    return VpnFinalConnectionAction::VPN_FCA_REJECT;
}

static void report_connection_info(const Tunnel *self, VpnConnection *conn, const char *domain) {
    // Don't report connection info for loopback, DNS, or already reported connections. Also don't report if we are
    // looking up the domain.
    if (conn->flags.test(CONNF_PLAIN_DNS_CONNECTION) || conn->flags.test(CONNF_LOOKINGUP_DOMAIN)
            || conn->flags.test(CONNF_CONN_INFO_SENT)) {
        return;
    }

    if (const SocketAddress *dst = std::get_if<SocketAddress>(&conn->addr.dst); dst && dst->is_loopback()) {
        return;
    }

    conn->flags.set(CONNF_CONN_INFO_SENT);
    VpnConnectionInfoEvent info;
    info.src = conn->addr.src.c_storage();
    if (const SocketAddress *dst = std::get_if<SocketAddress>(&conn->addr.dst)) {
        info.dst = dst->c_storage();
        info.domain = domain;
    } else {
        info.dst = nullptr;
        info.domain = std::get<NamePort>(conn->addr.dst).name.c_str();
    }
    info.proto = conn->proto;
    info.action = get_final_action(self->vpn->domain_filter.get_mode(), conn->action.value_or(VPN_CA_DEFAULT));

    if (info.domain && info.domain[0] == '\0') {
        info.domain = nullptr;
    }

    self->vpn->parameters.handler.func(self->vpn->parameters.handler.arg, vpn_client::EVENT_CONNECTION_INFO, &info);
}

static std::optional<DnsHandlerParameters> make_dns_handler_parameters(Tunnel *self) {
    DnsHandlerParameters parameters{
            .cert_verify_handler = self->vpn->parameters.cert_verify_handler,
            .alt_exclusions_route = self->vpn->listener_config.dns_alt_exclusions_route,
            .stats = &self->dns_stats,
    };
    if (self->vpn->listener_config.dns_upstreams.size && self->vpn->dns_proxy_listener) {
        for (size_t i = 0; i < self->vpn->listener_config.dns_upstreams.size; ++i) {
            parameters.dns_upstreams.emplace_back(
                    DnsProxyAccessor::Upstream{.address = self->vpn->listener_config.dns_upstreams.data[i]});
        }
        parameters.dns_proxy_listener_address =
                ((SocksListener *) self->vpn->dns_proxy_listener.get())->get_listen_address();
        parameters.dns_proxy_listener_username = std::string(vpn_client::DNS_PROXY_LISTENER_USERNAME);
        parameters.dns_proxy_listener_password = self->vpn->dns_proxy_listener_password;
    }
    return parameters;
}

static void schedule_send_buffered_data(Tunnel *tunnel, VpnConnection *conn) {
    struct Ctx {
        Tunnel *tunnel;
        uint64_t conn_client_id;
    };
    conn->send_buffered_task = event_loop::submit(tunnel->vpn->parameters.ev_loop,
            {
                    new Ctx{tunnel, conn->client_id},
                    [](void *arg, TaskId) {
                        auto *ctx = (Ctx *) arg;

                        send_buffered_data(ctx->tunnel, ctx->conn_client_id);
                    },
                    [](void *arg) {
                        delete (Ctx *) arg;
                    },
            });
}

// Forgets the probe in flight and returns its id. The id is kept as retired, so a callback that arrives after the
// verdict is ignored instead of tripping the unknown-id checks of the generic handlers.
static uint64_t retire_direct_probe(Tunnel *self) {
    uint64_t id = std::exchange(self->direct_probe_id, NON_ID);
    self->direct_probe_task.reset();
    self->direct_probe_is_reprobe = false;
    if (id != NON_ID) {
        self->direct_probe_retired_id = id;
        self->vpn->own_sockets.remove(id);
    }
    return id;
}

static void close_direct_probe(Tunnel *self, bool async) {
    uint64_t id = retire_direct_probe(self);
    if (id == NON_ID) {
        return;
    }
    if (const std::shared_ptr<ServerUpstream> &bypass = self->vpn->bypass_upstream; bypass != nullptr) {
        bypass->close_connection(id, false, async);
    }
}

// A re-probe that ends without a loop: direct IPv6 is back, until a connection loops after all. Called before the probe
// is retired, and only for the endings that are not a loop (a loop clears the flag first) and not a cancellation
// (recompute, deinit).
static void note_clean_direct_probe(Tunnel *self) {
    if (!self->direct_probe_is_reprobe) {
        return;
    }
    self->direct_probe_is_reprobe = false;
    ++self->direct_stats.v6_back;
    self->direct_ipv6_back_at = std::chrono::steady_clock::now();
}

// The answer stays in the stats: the listener is gone by the time a session prints its last line.
static bool tun_setting_loops_direct_ipv6(const Tunnel *self) {
    if (self->vpn == nullptr || self->vpn->client_listener == nullptr) {
        return false;
    }
    bool loops = self->vpn->client_listener->loops_direct_ipv6();
    self->direct_stats.v6_set = loops ? 1 : 0;
    return loops;
}

static void switch_direct_ipv6_off(Tunnel *self);

// Opens the one loop probe, replacing any in flight. EC-78: when a profile's IPv6 routes do not cover the prefix of
// `DIRECT_IPV6_PROBE_TARGET` the probe does not loop, and the guard on the first real direct connect is then the
// safety net. `reprobe` marks a probe run after a loop verdict, so a clean end
// counts `v6_back`.
static void start_direct_probe(Tunnel *self, bool reprobe) {
    close_direct_probe(self, true);

    const std::shared_ptr<ServerUpstream> &bypass = self->vpn->bypass_upstream;
    // Without a listener there is no TUN to loop the probe into: the first recompute runs before it exists,
    // so its answer cannot reflect a loop. The listener's start probes instead (EC-74).
    if (bypass == nullptr || !bypass->ip_version_availability.test(IPV6) || self->vpn->client_listener == nullptr) {
        return;
    }
    if (tun_setting_loops_direct_ipv6(self)) {
        // Nothing to find out, and the probe would miss it
        switch_direct_ipv6_off(self);
        return;
    }

    TunnelAddressPair addr(SocketAddress{}, SocketAddress(DIRECT_IPV6_PROBE_TARGET));
    uint64_t id = bypass->open_connection(&addr, IPPROTO_TCP, {});
    if (id == NON_ID) {
        // The socket could not be opened or protected: there is nothing to learn. A re-probe has put direct IPv6 back.
        if (reprobe) {
            self->direct_ipv6_back_at = std::chrono::steady_clock::now();
        }
        return;
    }
    self->direct_probe_id = id;
    self->direct_probe_is_reprobe = reprobe;
    ++self->direct_stats.probe_q;
    // A probe that does not loop is closed after the window and leaves no trace but the counter.
    self->direct_probe_task = event_loop::schedule(self->vpn->parameters.ev_loop,
            {
                    self,
                    [](void *arg, TaskId) {
                        auto *self = (Tunnel *) arg;
                        self->direct_probe_task.release();
                        note_clean_direct_probe(self);
                        close_direct_probe(self, true);
                    },
            },
            self->direct_probe_window);
}

// Puts back only the IPv6 bit a loop verdict switched off. IPv4 is never touched.
static void restore_direct_ipv6_bit(Tunnel *self) {
    if (!self->direct_ipv6_looped || self->vpn->bypass_upstream == nullptr) {
        return;
    }
    IpVersionSet availability = self->vpn->bypass_upstream->ip_version_availability;
    availability.set(IPV6);
    self->vpn->bypass_upstream->update_ip_availability(availability);
}

// After a loop verdict, try direct IPv6 again later: the loop may come from a setting Windows switched back on,
// which the TUN layer switches off again.
static void schedule_direct_reprobe(Tunnel *self, std::chrono::milliseconds delay) {
    self->direct_reprobe_task.reset();
    self->direct_reprobe_task = event_loop::schedule(self->vpn->parameters.ev_loop,
            {
                    self,
                    [](void *arg, TaskId) {
                        auto *self = (Tunnel *) arg;
                        self->direct_reprobe_task.release();
                        // A recompute already voided the verdict: nothing to give back.
                        if (!self->direct_ipv6_looped) {
                            return;
                        }
                        if (tun_setting_loops_direct_ipv6(self)) {
                            // Reading a setting disturbs nobody, so this pause does not grow
                            schedule_direct_reprobe(self, self->direct_reprobe_delays.front());
                            return;
                        }
                        restore_direct_ipv6_bit(self);
                        self->direct_ipv6_looped = false;
                        start_direct_probe(self, true);
                    },
            },
            delay);
}

// The probe belongs to no client flow, so the lookups of the generic handlers would not find it. Returns `true`
// when the event was the probe's and is fully handled.
static bool handle_direct_probe_event(Tunnel *self, ServerEvent what, void *data) {
    uint64_t id = NON_ID;
    switch (what) {
    case SERVER_EVENT_CONNECTION_OPENED:
    case SERVER_EVENT_CONNECTION_CLOSED:
        id = *(uint64_t *) data;
        break;
    case SERVER_EVENT_ERROR:
        id = ((const ServerError *) data)->id;
        break;
    default:
        return false;
    }
    if (id == NON_ID) {
        return false;
    }
    if (id != self->direct_probe_id) {
        return id == self->direct_probe_retired_id;
    }
    if (what == SERVER_EVENT_CONNECTION_OPENED) {
        // The connect completed, so nothing looped it back. The probe has nothing to say: close it.
        note_clean_direct_probe(self);
        close_direct_probe(self, true);
    } else {
        // The upstream has dropped the probe itself (an error, or a close it was asked for). A looped probe's own
        // error arrives here too, but the loop match cleared the re-probe flag first.
        note_clean_direct_probe(self);
        retire_direct_probe(self);
    }
    return true;
}

void Tunnel::upstream_handler(const std::shared_ptr<ServerUpstream> &upstream, ServerEvent what, void *data) {
    if (handle_direct_probe_event(this, what, data)) {
        return;
    }
    switch (what) {
    case SERVER_EVENT_SESSION_OPENED:
        if (upstream.get() == this->vpn->endpoint_upstream.get()) {
            assert(!this->endpoint_upstream_connected);
            this->endpoint_upstream_connected = true;
        }
        break;
    case SERVER_EVENT_HEALTH_CHECK_ERROR:
        // Health check results are handled by `VpnClient`.
        break;
    case SERVER_EVENT_SESSION_CLOSED:
        close_client_side(this, upstream.get());
        break;
    case SERVER_EVENT_CONNECTION_OPENED: {
        uint64_t id = *(uint64_t *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_server_id, id);
        if (conn == nullptr) {
            log_tun(this, warn, "Got server connect result for inexistent or already closed connection: {}", id);
            upstream->close_connection(id, false, true);
            assert(0);
            break;
        }

        if (upstream.get() != conn->upstream.lock().get()) {
            log_conn(this, conn, warn, "Upstream mismatch");
            upstream->close_connection(id, false, true);
            assert(0);
            break;
        }

        std::shared_ptr<ClientListener> listener = conn->listener.lock();
        if (listener == nullptr) {
            log_conn(this, conn, dbg, "Listener was deleted");
            upstream->close_connection(id, false, true);
            assert(0);
            break;
        }

        switch (conn->state) {
        case CONNS_WAITING_RESPONSE: {
            log_conn(this, conn, dbg, "Successfully made tunnel ({})",
                    upstream.get() == this->vpn->endpoint_upstream.get()         ? "endpoint upstream"
                            : upstream.get() == this->vpn->bypass_upstream.get() ? "bypass upstream"
                            : upstream.get() == this->fake_upstream.get()        ? "fake upstream"
                            : upstream.get() == this->dns_handler.get()          ? "DNS handler upstream"
                                                                                 : "unknown upstream");
            if (is_bypass_upstream(this, upstream)) {
                ++this->direct_stats.dc_ok;
                add_direct_connect_time(this->direct_stats, elapsed_since_request(conn));
            }
            report_connection_info(this, conn, conn->domain_extractor_result.domain.c_str());
            conn->state = CONNS_WAITING_ACCEPT;
            listener->complete_connect_request(conn->client_id, CCR_PASS);
            break;
        }
        case CONNS_WAITING_RESPONSE_MIGRATING: {
            VpnConnection *src_conn =
                    vpn_connection_get_by_id(this->connections.by_client_id, conn->migrating_client_id);
            if (is_bypass_upstream(this, upstream)) {
                // The switched connection has no request time of its own: time the source connection.
                ++this->direct_stats.mg_ok;
                if (src_conn != nullptr) {
                    add_direct_connect_time(this->direct_stats, elapsed_since_request(src_conn));
                }
            }
            if (src_conn == nullptr) {
                log_conn(this, conn, dbg, "Migrating connection closed while had being connecting to another upstream");
                upstream->close_connection(id, false, true);
                break;
            }

            std::swap(conn->client_id, src_conn->client_id);
            conn->state = CONNS_CONNECTED;
            conn->migrating_client_id = NON_ID;
            add_connection(this, conn);
            if (conn->proto == IPPROTO_UDP) {
                std::swap(((UdpVpnConnection *) conn)->buffered_packets,
                        ((UdpVpnConnection *) src_conn)->buffered_packets);
            }

            if (std::shared_ptr<ServerUpstream> src_conn_upstream = src_conn->upstream.lock();
                    src_conn_upstream != nullptr) {
                src_conn_upstream->close_connection(src_conn->server_id, false, false);
            }

            log_conn(this, conn, dbg, "Upstream has been switched successfully");
            if (!conn->buffered_packets.empty()) {
                schedule_send_buffered_data(this, conn);
                break;
            }

            listener->turn_read(conn->client_id, true);
            upstream->update_flow_control(conn->server_id, listener->flow_control_info(conn->client_id));
            break;
        }
        case CONNS_REJECTED: {
            log_conn(this, conn, dbg, "Connection was rejected while waiting for upstream response, state={}, event={}",
                    magic_enum::enum_name(conn->state), magic_enum::enum_name(what));
            upstream->close_connection(id, false, true);
            break;
        }
        default:
            log_conn(this, conn, err, "Connection has invalid state: {} (event={})", magic_enum::enum_name(conn->state),
                    magic_enum::enum_name(what));
            assert(0);
            upstream->close_connection(id, false, true);
            break;
        }
        break;
    }
    case SERVER_EVENT_CONNECTION_CLOSED: {
        uint64_t id = *(uint64_t *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_server_id, id);
        if (conn == nullptr) {
            log_tun(this, dbg, "Got close event for nonexistent or already closed connection: R:{}", id);
            destroy_connection(this, NON_ID, id);
            break;
        }

        log_conn(this, conn, dbg, "Connection closed");
        if (std::shared_ptr<ClientListener> listener;
                nullptr != vpn_connection_get_by_id(this->connections.by_client_id, conn->client_id)
                && nullptr != (listener = conn->listener.lock())) {
            vpn_connection_remove(this->connections.by_server_id, conn->server_id);
            listener->turn_read(conn->client_id, false);
            close_client_side_connection(this, conn, 0, false);
        } else {
            destroy_connection(this, conn->client_id, conn->server_id);
        }
        break;
    }
    case SERVER_EVENT_READ: {
        auto *event = (ServerReadEvent *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_server_id, event->id);
        if (conn == nullptr) {
            log_tun(this, dbg, "Got data from server for inexistent or already closed connection: {}", event->id);
            event->result = -1;
            assert(0);
            break;
        }

        if (upstream.get() != conn->upstream.lock().get()) {
            log_conn(this, conn, warn, "Upstream mismatch");
            event->result = -1;
            assert(0);
            break;
        }

        std::shared_ptr<ClientListener> listener = conn->listener.lock();
        if (listener == nullptr) {
            log_conn(this, conn, dbg, "Listener was deleted");
            event->result = -1;
            assert(0);
            break;
        }

        log_conn(this, conn, trace, "Received {} bytes from server", event->length);

        if (conn->flags.test(CONNF_LOOKINGUP_DOMAIN)) {
            TunnelDomainLookupAction action =
                    pass_through_domain_lookup(this, conn, DEPD_INCOMING, event->data, event->length);
            log_conn(this, conn, dbg, "tdla={}", magic_enum::enum_name(action));
            switch (action) {
            case TDLA_DONE:
                conn->flags.reset(CONNF_LOOKINGUP_DOMAIN);
                break;
            case TDLA_PASS:
            case TDLA_WANT_MORE:
            case TDLA_DROP:
                break;
            case TDLA_SHUTDOWN:
                log_conn(this, conn, dbg, "Server: Connection had been routed {}, closing it to re-route",
                        (upstream.get() == this->vpn->endpoint_upstream.get())         ? "through VPN endpoint"
                                : (upstream.get() == this->vpn->bypass_upstream.get()) ? "directly to target host"
                                : (upstream.get() == this->fake_upstream.get())        ? "through fake endpoint"
                                                                                       : "through unknown endpoint");
                close_client_side_connection(this, conn, 0, false);
                return;
            case TDLA_BLOCK:
                log_conn(this, conn, dbg, "Blocking QUIC connection (unknown domain), rejecting as unreachable");
                block_client_side_connection_unreachable(this, conn);
                return;
            }
        }

        event->result = (int) listener->send(conn->client_id, event->data, event->length);
        if (event->result == 0) {
            upstream->update_flow_control(conn->server_id, {});
        } else if (event->result > 0) {
            conn->incoming_bytes += event->result;
            if (conn->flags.test(CONNF_MONITOR_STATS)) {
                this->statistics_monitor->update_download(conn->client_id, event->result);
            }
            TcpFlowCtrlInfo info = listener->flow_control_info(conn->client_id);
            log_conn(this, conn, trace, "Can send to client side: {} bytes", info.send_buffer_size);
            upstream->update_flow_control(conn->server_id, info);
        } else {
            log_conn(this, conn, dbg, "Failed to send data from server");
            // connection will be closed inside upstream
        }
        break;
    }
    case SERVER_EVENT_DATA_SENT: {
        const ServerDataSentEvent *event = (ServerDataSentEvent *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_server_id, event->id);
        if (conn == nullptr) {
            break;
        }

        if (upstream.get() != conn->upstream.lock().get()) {
            log_conn(this, conn, warn, "Upstream mismatch");
            upstream->close_connection(id, false, true);
            assert(0);
            break;
        }

        std::shared_ptr<ClientListener> listener = conn->listener.lock();
        if (listener == nullptr) {
            log_conn(this, conn, dbg, "Listener was deleted");
            upstream->close_connection(id, false, true);
            assert(0);
            break;
        }

        switch (conn->state) {
        case CONNS_CONNECTED: {
            listener->consume(conn->client_id, event->length);

            size_t server_can_send = upstream->available_to_send(conn->server_id);
            listener->turn_read(conn->client_id, server_can_send > 0);

            if (event->length > 0) {
                log_conn(this, conn, trace, "{} bytes sent to server (can send to server side: {} bytes)",
                        event->length, server_can_send);
            }

            if (!conn->buffered_packets.empty()) {
                schedule_send_buffered_data(this, conn);
                break;
            }
            break;
        }
        default:
            // do nothing
            break;
        }
        break;
    }
    case SERVER_EVENT_GET_AVAILABLE_TO_SEND: {
        auto *event = (ServerAvailableToSendEvent *) data;
        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_server_id, event->id);
        if (conn == nullptr) {
            break;
        }
        if (std::shared_ptr<ClientListener> listener = conn->listener.lock(); listener != nullptr) {
            event->length = listener->flow_control_info(conn->client_id).send_buffer_size;
        }
        break;
    }
    case SERVER_EVENT_ERROR: {
        const ServerError *event = (ServerError *) data;

        if (event->id == NON_ID) {
            close_client_side(this, upstream.get());
            break;
        }

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_server_id, event->id);
        if (conn == nullptr) {
            destroy_connection(this, NON_ID, event->id);
            break;
        }

        bool need_close_client_side = true;

        switch (conn->state) {
        case CONNS_WAITING_RESPONSE: {
            log_conn(this, conn, dbg, "Failed to make tunnel: {} ({})", safe_to_string_view(event->error.text),
                    event->error.code);
            if (is_bypass_upstream(this, conn->upstream.lock())) {
                ++this->direct_stats.dc_bad;
                add_direct_connect_time(this->direct_stats, elapsed_since_request(conn));
            }
            break;
        }
        case CONNS_WAITING_RESPONSE_MIGRATING: {
            log_conn(this, conn, dbg, "Failed to switch upstream: {} ({})", safe_to_string_view(event->error.text),
                    event->error.code);

            VpnConnection *src_conn =
                    vpn_connection_get_by_id(this->connections.by_client_id, conn->migrating_client_id);
            if (is_bypass_upstream(this, conn->upstream.lock())) {
                // EC-24: a migration to the direct path that fails only after seconds shows a stalled direct path.
                ++this->direct_stats.mg_bad;
                if (src_conn != nullptr) {
                    std::chrono::milliseconds elapsed = elapsed_since_request(src_conn);
                    add_direct_connect_time(this->direct_stats, elapsed);
                    if (elapsed >= SLOW_DIRECT_CONNECT) {
                        ++this->direct_stats.mg_bad_slow;
                    }
                }
            }
            // EC-73: the source connection is on its own upstream, which is usually not the one that raised
            // the error. Take it out of the server table first, so its later close event cannot act twice.
            std::shared_ptr<ServerUpstream> src_upstream;
            uint64_t src_client_id = NON_ID;
            if (src_conn != nullptr) {
                src_upstream = src_conn->upstream.lock();
                src_client_id = src_conn->client_id;
                uint64_t src_server_id = src_conn->server_id;
                vpn_connection_remove(this->connections.by_server_id, src_server_id);
                if (src_upstream != nullptr) {
                    src_upstream->close_connection(src_server_id, false, true);
                }
            }

            uint64_t failed_server_id = conn->server_id;
            if (std::shared_ptr<ServerUpstream> conn_upstream = conn->upstream.lock(); conn_upstream != nullptr) {
                conn_upstream->close_connection(failed_server_id, false, true);
            }
            // No client side knows this connection, and an upstream that has raised an error for it may have forgotten
            // it already and send no close event: nothing else would take it out of the server table.
            destroy_connection(this, NON_ID, failed_server_id);

            // The early-acked client side must not hang waiting for a connection that failed: reset it at once.
            // Closing may delete the source connection, so look it up again and do this last.
            if (src_client_id != NON_ID) {
                if (VpnConnection *src = vpn_connection_get_by_id(this->connections.by_client_id, src_client_id)) {
                    close_client_side_connection(this, src, event->error.code != 0 ? event->error.code : -1, false);
                }
            }
            need_close_client_side = false;
            break;
        }
        default:
            log_conn(this, conn, dbg, "Server closed connection in state: {}, with error: {} ({})",
                    magic_enum::enum_name(conn->state), safe_to_string_view(event->error.text), event->error.code);
            break;
        }

        if (need_close_client_side) {
            if (nullptr != vpn_connection_get_by_id(this->connections.by_client_id, conn->client_id)) {
                vpn_connection_remove(this->connections.by_server_id, conn->server_id);
                close_client_side_connection(this, conn, event->error.code, false);
            } else {
                destroy_connection(this, conn->client_id, conn->server_id);
            }
        }

        break;
    }
    case SERVER_EVENT_ECHO_REPLY: {
        auto &reply = *(IcmpEchoReply *) data;
        switch (this->icmp_manager.register_reply(reply)) {
        case IM_MSGS_PASS:
            this->vpn->client_listener->process_icmp_reply(reply);
            break;
        case IM_MSGS_DROP:
            break;
        }
        break;
    }
    }
}

constexpr VpnConnectAction vpn_mode_to_action(VpnMode mode) {
    VpnConnectAction action = VPN_CA_DEFAULT;

    switch (mode) {
    case VPN_MODE_GENERAL:
        action = VPN_CA_FORCE_REDIRECT;
        break;
    case VPN_MODE_SELECTIVE:
        action = VPN_CA_FORCE_BYPASS;
        break;
    }

    return action;
}

constexpr VpnConnectAction invert_action(VpnConnectAction action) {
    switch (action) {
    case VPN_CA_DEFAULT:
    case VPN_CA_REJECT:
        break;
    case VPN_CA_FORCE_BYPASS:
        action = VPN_CA_FORCE_REDIRECT;
        break;
    case VPN_CA_FORCE_REDIRECT:
        action = VPN_CA_FORCE_BYPASS;
        break;
    }

    return action;
}

static std::shared_ptr<ServerUpstream> select_upstream(
        const Tunnel *self, VpnConnectAction action, VpnConnection *conn) {
    switch (action) {
    case VPN_CA_DEFAULT:
        if (conn != nullptr) {
            if (conn->listener.lock().get() == self->dns_handler.get()) {
                return select_upstream(self, VPN_CA_FORCE_REDIRECT, nullptr);
            }
            if (conn->flags.test(CONNF_PLAIN_DNS_CONNECTION)) {
                return self->dns_handler;
            }
        }
        if (const SocketAddress *dst; // NOLINT(cppcoreguidelines-init-variables)
                conn != nullptr && conn->flags.test(CONNF_LOOKINGUP_DOMAIN) && !conn->flags.test(CONNF_FAKE_CONNECTION)
                && (conn->flags.test(CONNF_SUSPECT_EXCLUSION) || self->vpn->exclusions_tcp_early_ack_enabled)
                && nullptr != (dst = std::get_if<SocketAddress>(&conn->addr.dst))
                && is_domain_scannable_port(self, dst->port())) {
            return self->fake_upstream;
        }
        return select_upstream(self, vpn_mode_to_action(self->vpn->domain_filter.get_mode()), nullptr);
    case VPN_CA_FORCE_BYPASS:
        return self->vpn->bypass_upstream;
        break;
    case VPN_CA_FORCE_REDIRECT:
        return self->vpn->endpoint_upstream;
        break;
    case VPN_CA_REJECT:
        assert(0);
        break;
    }
    return nullptr;
}

/**
 * @return The result code which should be set to the event
 */
[[nodiscard]] static ssize_t initiate_connection_migration(
        Tunnel *self, VpnConnection *conn, std::shared_ptr<ServerUpstream> upstream, U8View packet) {
    if (upstream == nullptr) {
        log_conn(self, conn, dbg, "Can't start migration due to upstream isn't selected");
        return -1;
    }

    log_conn(self, conn, dbg, "Migrating to {} upstream",
            (upstream.get() == self->vpn->endpoint_upstream.get())         ? "VPN endpoint"
                    : (upstream.get() == self->vpn->bypass_upstream.get()) ? "direct"
                    : (upstream.get() == self->fake_upstream.get())        ? "fake"
                                                                           : "unknown");

    // EC-75: the direct path cannot carry this flow (no native IPv6, or a loop switched it off). A connect could
    // only fail, after seconds, while the early-acked browser flow hangs. Fail now: both callers reset the client
    // side at once and the browser falls back to IPv4. The name is already cached for this program, so its next
    // flow to this address is refused at SYN by `is_destination_reachable`. The flow is never moved to the VPN.
    // Known limit: one fast reset per address and program per tag-cache lifetime.
    if (const auto *dst = std::get_if<SocketAddress>(&conn->addr.dst); is_bypass_upstream(self, upstream)
            && dst != nullptr && get_ip_version(*dst) == IPV6 && !upstream->ip_version_availability.test(IPV6)) {
        log_conn(self, conn, dbg, "Direct path lacks IPv6, failing the migration before any connect");
        ++self->direct_stats.mg_rej_v6;
        return -1;
    }

    uint64_t server_id = upstream->open_connection(&conn->addr, conn->proto, {});
    if (server_id == NON_ID) {
        log_conn(self, conn, dbg, "Couldn't open connection on new upstream");
        return -1;
    }

    size_t processed = 0;

    VpnConnection *sw_conn = VpnConnection::make(NON_ID, conn->addr, conn->proto);
    sw_conn->server_id = server_id;
    sw_conn->listener = conn->listener;
    sw_conn->upstream = upstream;
    sw_conn->state = CONNS_WAITING_RESPONSE_MIGRATING;
    sw_conn->flags.set(CONNF_LOOKINGUP_DOMAIN, conn->flags.test(CONNF_LOOKINGUP_DOMAIN));
    sw_conn->migrating_client_id = conn->client_id;
    sw_conn->app_name = conn->app_name;
    sw_conn->domain_extractor_result = conn->domain_extractor_result;
    add_connection(self, sw_conn);
    if (conn->proto == IPPROTO_UDP) {
        // do not turn off reads on migrating UDP connections,
        // because otherwise the unread packets might be dropped
        conn->buffered_packets.emplace_back(packet.begin(), packet.end());
        processed = packet.size();
    } else {
        sw_conn->buffered_packets = std::move(conn->buffered_packets);
        if (std::shared_ptr<ClientListener> listener = conn->listener.lock(); listener != nullptr) {
            listener->turn_read(conn->client_id, false);
        } else {
            log_conn(self, conn, dbg, "Listener was deleted");
            return -1;
        }
    }

    conn->state = CONNS_CONNECTED_MIGRATING;
    if (std::shared_ptr<ServerUpstream> conn_upstream = conn->upstream.lock(); conn_upstream != nullptr) {
        conn_upstream->update_flow_control(conn->server_id, {});
    }

    self->do_health_check(upstream);

    log_conn(self, sw_conn, trace, "Connecting...");
    return static_cast<ssize_t>(processed);
}

// A site rule that says "default" leaves the requested action in force, with one exception: in the selective
// mode a program the client tried and failed to identify goes into the tunnel instead of direct. This runs after
// the site rules on purpose, so an exclusion or a default-route override keeps its meaning.
// The suspect path (an address that may hide an excluded host) decides later, once the on-wire name is known,
// and applies the same rule through `suspect_default_action`.
static std::optional<VpnConnectAction> default_site_action(const Tunnel *self, const VpnConnection *conn,
        std::optional<VpnConnectAction> requested, bool owner_unknown, VpnMode mode) {
    if (owner_unknown && mode == VPN_MODE_SELECTIVE) {
        log_conn(self, conn, dbg, "Unknown owner, routing through the tunnel");
        return VPN_CA_FORCE_REDIRECT;
    }
    return requested;
}

// The action of a suspect connection whose on-wire name matched no site rule ("default"): the selective-mode
// rule of `default_site_action` for an unidentified owner, otherwise the plain default.
static VpnConnectAction suspect_default_action(const Tunnel *self, const VpnConnection *conn) {
    if (conn->flags.test(CONNF_OWNER_UNKNOWN) && self->vpn->domain_filter.get_mode() == VPN_MODE_SELECTIVE) {
        log_conn(self, conn, dbg, "Unknown owner, routing through the tunnel");
        return VPN_CA_FORCE_REDIRECT;
    }
    return VPN_CA_DEFAULT;
}

// D-06 (EC-25): a direct route that was read from a name in the tag cache must not send a new connection direct
// unread when the rules also route sites through the VPN, because that name may sit on a shared address. Where the
// port allows a scan, the new connection's own name decides (a scan that finds none goes through the VPN).
static bool rescan_cached_direct_name(const Tunnel *self, const DomainFilterMatchResult &match,
        std::optional<VpnConnectAction> route, uint16_t dst_port) {
    return route == VPN_CA_FORCE_BYPASS && match.name_from_cache && is_domain_scannable_port(self, dst_port)
            && self->vpn->domain_filter.has_vpn_domain_rules();
}

std::optional<VpnConnectAction> Tunnel::finalize_connect_action(ConnectRequestResult request_result) const {
    VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, request_result.id);
    if (conn == nullptr) {
        log_tun(this, dbg, "Got complete connect request result for inexistent or already closed connection: {}",
                request_result.id);
        return std::nullopt;
    }

    if (!request_result.appname.empty()) {
        conn->app_name = std::move(request_result.appname);
    }
#ifdef _WIN32
    std::string_view process_name = conn->app_name;
    if (auto backslash_pos = process_name.rfind('\\'); backslash_pos != std::string_view::npos) {
        process_name.remove_prefix(backslash_pos + 1);
        conn->app_name = process_name;
    }
#endif
    conn->uid = request_result.uid;

    const DomainFilter *filter = &this->vpn->domain_filter;
    if ((request_result.action.has_value() && request_result.action.value() != VPN_CA_DEFAULT)
            || conn->flags.test(CONNF_PLAIN_DNS_CONNECTION)) {
        conn->action = request_result.action;
    } else if (const SocketAddress *dst = std::get_if<SocketAddress>(&conn->addr.dst); dst != nullptr) {
        DomainFilterMatchResult filter_result = filter->match_tag(conn->make_tag());
        switch (filter_result.status) {
        case DFMS_DEFAULT:
            conn->action = default_site_action(
                    this, conn, request_result.action, request_result.owner_unknown, filter->get_mode());
            break;
        case DFMS_DEFAULT_OVERRIDE:
            conn->action = vpn_mode_to_action(filter->get_mode());
            if (rescan_cached_direct_name(this, filter_result, conn->action, dst->port())) {
                conn->action.reset();
                conn->flags.set(CONNF_SUSPECT_EXCLUSION);
                conn->flags.set(CONNF_OWNER_UNKNOWN, request_result.owner_unknown);
                break;
            }
            report_connection_info(this, conn, filter_result.domain ? filter_result.domain->c_str() : nullptr);
            if (filter_result.domain.has_value() && conn->action == VPN_CA_FORCE_BYPASS) {
                ++this->direct_stats.tag_direct;
            }
            break;
        case DFMS_EXCLUSION: {
            log_conn(this, conn, dbg, "Connection will be excluded");
            conn->action = invert_action(vpn_mode_to_action(this->vpn->domain_filter.get_mode()));
            if (rescan_cached_direct_name(this, filter_result, conn->action, dst->port())) {
                conn->action.reset();
                conn->flags.set(CONNF_SUSPECT_EXCLUSION);
                conn->flags.set(CONNF_OWNER_UNKNOWN, request_result.owner_unknown);
                break;
            }
            report_connection_info(
                    this, conn, filter_result.domain.has_value() ? filter_result.domain->c_str() : nullptr);
            // A remembered name sends the flow direct without scanning it again. Known limit (D-19, owner-approved):
            // in a profile without VPN domain rules this fast path stays for the 60 s of the tag cache, so an
            // unlisted second name on a shared address may go direct for that long; `tag_direct` counts it.
            if (filter_result.domain.has_value() && conn->action == VPN_CA_FORCE_BYPASS) {
                ++this->direct_stats.tag_direct;
            }
            break;
        }
        case DFMS_SUSPECT_EXCLUSION:
            if (is_domain_scannable_port(this, dst->port())) {
                log_conn(this, conn, dbg, "Connection may target excluded host");
                conn->flags.set(CONNF_SUSPECT_EXCLUSION);
                conn->flags.set(CONNF_OWNER_UNKNOWN, request_result.owner_unknown);
            } else {
                // An unidentifiable target might be an explicit VPN exception; prefer VPN.
                conn->action = VPN_CA_FORCE_REDIRECT;
            }
            break;
        }
    } else if (const NamePort *dst = std::get_if<NamePort>(&conn->addr.dst); dst != nullptr) {
        switch (this->vpn->domain_filter.match_domain(dst->name)) {
        case DFMS_SUSPECT_EXCLUSION:
#ifndef NDEBUG
            assert(0);
            break;
#else
            [[fallthrough]];
#endif
        case DFMS_DEFAULT:
            conn->action = default_site_action(
                    this, conn, request_result.action, request_result.owner_unknown, filter->get_mode());
            break;
        case DFMS_DEFAULT_OVERRIDE:
            conn->action = vpn_mode_to_action(filter->get_mode());
            report_connection_info(this, conn, dst->name.c_str());
            break;
        case DFMS_EXCLUSION:
            conn->action = invert_action(vpn_mode_to_action(this->vpn->domain_filter.get_mode()));
            report_connection_info(this, conn, dst->name.c_str());
            break;
        }
    }

    log_conn(this, conn, dbg, "Final action: {}",
            conn->action.has_value() ? magic_enum::enum_name(conn->action.value()) : "<none>");
    return conn->action;
}

static std::optional<SocketAddress> select_resolved_destination_address(
        const Tunnel *self, const VpnConnection *conn, std::span<SocketAddress> addresses) {
    for (SocketAddress address : addresses) {
        log_conn(self, conn, dbg, "Checking: {}", address.host_str(/*ipv6_brackets=*/true));

        address.set_port(std::get<NamePort>(conn->addr.dst).port);
        VpnConnectAction action = VPN_CA_DEFAULT;
        // if the action was default, check if the address matches exclusions
        if (!conn->flags.test(CONNF_FORCIBLY_BYPASSED) && !conn->flags.test(CONNF_FORCIBLY_REDIRECTED)) {
            DomainFilterMatchResult filter_result = self->vpn->domain_filter.match_tag(SockAddrTag{address});
            switch (filter_result.status) {
            case DFMS_DEFAULT:
                // neither the domain name nor resolved address matched against exclusions,
                // continue with the default action
            case DFMS_SUSPECT_EXCLUSION:
                // we already know the domain name, so ignore suspicions
                break;
            case DFMS_EXCLUSION:
                log_conn(self, conn, dbg, "Resolved address matches exclusions");
                action = invert_action(vpn_mode_to_action(self->vpn->domain_filter.get_mode()));
                break;
            case DFMS_DEFAULT_OVERRIDE:
                action = vpn_mode_to_action(self->vpn->domain_filter.get_mode());
                break;
            }
        }

        std::shared_ptr<ServerUpstream> upstream = select_upstream(self, action, nullptr);
        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        if (upstream != nullptr && upstream->ip_version_availability.test(get_ip_version(address).value())) {
            return address;
        }

        log_conn(self, conn, dbg, "{} is unreachable", address);
    }

    return std::nullopt;
}

static void on_destination_resolve_result(void *arg, VpnDnsResolveId id, VpnDnsResolverResult result) {
    auto *self = (Tunnel *) arg;

    auto it = self->dns_resolve_waiters.find(id);
    if (it == self->dns_resolve_waiters.end()) {
        log_tun(self, dbg, "Resolve result waiter isn't found: id={}", id);
        self->dns_resolver->cancel(id);
        return;
    }

    // `close_client_side_connection()` can invalidate `it`
    DnsResolveWaiter &waiter = it->second;
    VpnConnection *conn = vpn_connection_get_by_id(self->connections.by_client_id, waiter.conn_client_id);
    if (conn == nullptr) {
        log_tun(self, dbg, "Connection is closed: resolve_id={} conn_id=[L:{}]", id, waiter.conn_client_id);
        self->dns_resolver->cancel(id);
        self->dns_resolve_waiters.erase(it);
        return;
    }

    if (conn->state != CONNS_WAITING_RESOLVE) {
        log_conn(self, conn, dbg, "Connection has invalid state: {}", magic_enum::enum_name(conn->state));
        self->dns_resolver->cancel(id);
        self->dns_resolve_waiters.erase(it);
        close_client_side_connection(self, conn, ag::utils::AG_ECONNREFUSED, false);
        return;
    }

    if (std::holds_alternative<VpnDnsResolverFailure>(result)) {
        log_conn(self, conn, dbg, "Couldn't resolve destination hostname");
        self->dns_resolve_waiters.erase(it);
        close_client_side_connection(self, conn, 0, false);
        return;
    }

    self->dns_resolver->cancel(id);
    self->dns_resolve_waiters.erase(it);

    std::optional<SocketAddress> maybe_address =
            select_resolved_destination_address(self, conn, std::get<VpnDnsResolverSuccess>(result).addresses);
    if (!maybe_address.has_value()) {
        log_conn(self, conn, dbg, "Suitable address not found");
        close_client_side_connection(self, conn, 0, false);
        return;
    }

    SocketAddress &address = maybe_address.value();
    address.set_port(std::get<NamePort>(conn->addr.dst).port);
    log_conn(self, conn, dbg, "Resolved address: {}", address);

    VpnConnectAction action = VPN_CA_DEFAULT;
    if (conn->flags.test(CONNF_FORCIBLY_BYPASSED)) {
        action = VPN_CA_FORCE_BYPASS;
    } else if (conn->flags.test(CONNF_FORCIBLY_REDIRECTED)) {
        action = VPN_CA_FORCE_REDIRECT;
    } else {
        DomainFilterMatchResult filter_result = self->vpn->domain_filter.match_tag(SockAddrTag{address});
        switch (filter_result.status) {
        case DFMS_DEFAULT:
            // neither the domain name nor resolved address matched against exclusions,
            // continue with the default action
        case DFMS_SUSPECT_EXCLUSION:
            // we already know the domain name, so ignore suspicions
            break;
        case DFMS_EXCLUSION:
            log_conn(self, conn, dbg, "Resolved address matches exclusions");
            action = invert_action(vpn_mode_to_action(self->vpn->domain_filter.get_mode()));
            break;
        case DFMS_DEFAULT_OVERRIDE:
            action = vpn_mode_to_action(self->vpn->domain_filter.get_mode());
            break;
        }
    }

    std::shared_ptr<ServerUpstream> upstream = select_upstream(self, action, nullptr);
    conn->action = action;
    conn->upstream = upstream;
    conn->addr.dst = address;
    if (upstream != nullptr) {
        conn->server_id = upstream->open_connection(&conn->addr, conn->proto, conn->app_name);
    }
    if (conn->server_id != NON_ID) {
        conn->state = CONNS_WAITING_RESPONSE;
        log_conn(self, conn, trace, "Connecting...");
        add_connection(self, conn);
        self->do_health_check(upstream);
    } else {
        close_client_side_connection(self, conn, 0, false);
    }
}

static bool need_resolve_hostname(const Tunnel *self, VpnConnectAction action, const VpnConnection *conn) {
    const auto *dst = std::get_if<NamePort>(&conn->addr.dst);
    if (dst == nullptr) {
        return false;
    }

    if (conn->listener.lock() == self->vpn->dns_proxy_listener) {
        // Allow connections with domain as destination address from DnsLibs.
        // This prevents route looping requests from DnsLibs bootstrapper.
        return false;
    }

    // adjust action to an effective value
    switch (action) {
    case VPN_CA_DEFAULT:
        switch (self->vpn->domain_filter.match_domain(dst->name)) {
        case DFMS_DEFAULT:
        case DFMS_DEFAULT_OVERRIDE:
            action = vpn_mode_to_action(self->vpn->domain_filter.get_mode());
            break;
        case DFMS_EXCLUSION:
        case DFMS_SUSPECT_EXCLUSION:
            action = invert_action(vpn_mode_to_action(self->vpn->domain_filter.get_mode()));
            break;
        }
        break;
    case VPN_CA_FORCE_BYPASS:
    case VPN_CA_FORCE_REDIRECT:
    case VPN_CA_REJECT:
        break;
    }

    switch (action) {
    case VPN_CA_DEFAULT:
    case VPN_CA_REJECT:
        assert(0); // should not get here
        return false;
    case VPN_CA_FORCE_BYPASS:
        return true;
    case VPN_CA_FORCE_REDIRECT:
        return self->vpn->dns_proxy_listener != nullptr;
    }
}

/**
 * The fake upstream advertises every IP version and the migration to a real upstream after the first
 * packet has no availability check. Without refusing here, an early-acknowledged flow that no real
 * upstream can carry is accepted and then closed with no data, so a browser (secure DNS over IPv6)
 * does not fall back to IPv4. A null real upstream means "unknown" and never counts as "lacks".
 *
 * In General mode the default route is the endpoint, so an endpoint without the version is enough
 * even when the direct path has it. The accepted cost: a direct-listed site that has only IPv6
 * addresses is refused over IPv6 on a PC with native IPv6, as the suspect-exclusion rule in
 * is_destination_reachable already does.
 *
 * The refusal is kept for an address that is known as direct too (a DNS answer of a direct-list name, or an
 * address rule that a "through the VPN" domain rule defers). Accepting such a flow is not safe either: an IPv6
 * address shared by a direct site and a VPN-routed site (common on CDNs) would be accepted, scanned to the
 * VPN-routed name and closed with no data, and that site would then never fall back to IPv4.
 * Known limit: a direct-list site reachable only over IPv6 does not open while the VPN server lacks IPv6.
 * Every such refusal is counted in `v6_rej`.
 *
 * Selective mode defaults to the direct path, so there both real upstreams must lack the version.
 * The decision never reads Kill Switch.
 *
 * @return True if the flow must be refused with the unreachable status instead of being accepted
 */
static bool early_ack_flow_unservable(const Tunnel *self, IpVersion ipv) {
    const auto &endpoint = self->vpn->endpoint_upstream;
    const auto &bypass = self->vpn->bypass_upstream;
    bool endpoint_lacks = endpoint != nullptr && !endpoint->ip_version_availability.test(ipv);
    bool bypass_lacks = bypass != nullptr && !bypass->ip_version_availability.test(ipv);
    if (self->vpn->domain_filter.get_mode() == VPN_MODE_GENERAL) {
        return endpoint_lacks;
    }
    return endpoint_lacks && bypass_lacks;
}

static bool is_destination_reachable(const Tunnel *self, VpnConnection *conn, ServerUpstream *upstream) {
    const SocketAddress *dst = std::get_if<SocketAddress>(&conn->addr.dst);
    if (!dst) {
        // Let's assume a hostname+port pair is reachable.
        return true;
    }

    std::optional<IpVersion> ipv = get_ip_version(*dst);
    if (!ipv) {
        // Let's assume an invalid address is unreachable.
        return false;
    }

    if (conn->flags.test(CONNF_SUSPECT_EXCLUSION)
            // if upstream is not yet connected, it will be decided later whether to
            // reject or bypass the connection
            && ((self->vpn->endpoint_upstream != nullptr
                        && !self->vpn->endpoint_upstream->ip_version_availability.test(*ipv))
                    || (self->vpn->bypass_upstream != nullptr
                            && !self->vpn->bypass_upstream->ip_version_availability.test(*ipv)))) {
        // Suspecting that the connection targets an excluded domain, the library
        // accepts it creating a fake connection, reads some outgoing packets to find
        // out if the guess is true, and in case it is, the connection is migrated
        // to the needed upstream. At this point, the library is no longer able to
        // notify the client of the unreachable status.
        //
        // To avoid that, all suspicious connections are rejected with the unreachable
        // status if an IP version is not available on any of the "real" upstreams.
        if (*ipv == IPV6) {
            // Two causes, two counters: `v6_rej` is the VPN server lacking IPv6, `v6_dir_rej` the direct path
            // lacking it while the VPN server has it (a loop verdict or a PC without native IPv6).
            if (self->vpn->endpoint_upstream != nullptr
                    && !self->vpn->endpoint_upstream->ip_version_availability.test(*ipv)) {
                ++self->direct_stats.v6_rej;
            } else {
                ++self->direct_stats.v6_dir_rej;
            }
        }
        return false;
    }

    if (upstream != nullptr && upstream == self->fake_upstream.get() && early_ack_flow_unservable(self, *ipv)) {
        if (*ipv == IPV6) {
            ++self->direct_stats.v6_rej;
        }
        return false;
    }

    if (upstream != nullptr && !upstream->ip_version_availability.test(*ipv)) {
        if (*ipv == IPV6 && upstream == self->vpn->bypass_upstream.get()) {
            // An explicit direct route (a process rule, a cached direct name) that the direct path cannot carry.
            ++self->direct_stats.v6_dir_rej;
        }
        return false;
    }

    return true;
}

void Tunnel::complete_connect_request(uint64_t id, std::optional<VpnConnectAction> action) {
    VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, id);
    if (conn == nullptr) {
        log_tun(this, dbg, "Got complete connect request result for inexistent or already closed connection: {}", id);
        return;
    }

    if (vpn_handler_profiling_enabled()) {
        auto now = std::chrono::high_resolution_clock::now();
        int64_t dt = std::chrono::duration_cast<std::chrono::nanoseconds>(now - conn->requested_at).count();
        if (int64_t threshold = vpn_handler_profiling_threshold_ns(); dt > threshold) {
            log_tun(this, warn, "Connection request [L:{}] completed after {} ms, threshold: {} ms", conn->client_id,
                    dt / 1'000'000.0, threshold / 1'000'000.0);
        }
    }

    switch (action.value_or(VPN_CA_DEFAULT)) {
    case VPN_CA_FORCE_BYPASS:
        conn->flags.set(CONNF_FORCIBLY_BYPASSED);
        break;
    case VPN_CA_FORCE_REDIRECT:
        conn->flags.set(CONNF_FORCIBLY_REDIRECTED);
        break;
    case VPN_CA_DEFAULT:
        conn->flags.set(CONNF_LOOKINGUP_DOMAIN,
                std::holds_alternative<SocketAddress>(conn->addr.dst) && !conn->flags.test(CONNF_PLAIN_DNS_CONNECTION));
        action = VPN_CA_DEFAULT;
        break;
    case VPN_CA_REJECT:
        close_client_side_connection(this, conn, utils::AG_ECONNREFUSED, true);
        return;
    }

    // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
    std::shared_ptr<ServerUpstream> upstream = select_upstream(this, action.value(), conn);
    if (!is_destination_reachable(this, conn, upstream.get())) {
        log_conn(this, conn, dbg, "Closing as destination is considered unreachable");
        close_client_side_connection(this, conn, AG_ENETUNREACH, true);
        return;
    }

    if (need_resolve_hostname(this, action.value(), conn)) { // NOLINT(bugprone-unchecked-optional-access)
        std::optional<VpnDnsResolveId> resolve_id =
                this->dns_resolver->resolve(VDRQ_FOREGROUND, std::get<NamePort>(conn->addr.dst).name,
                        VpnDnsResolver::RecordTypeSet{}.set(), {on_destination_resolve_result, this});
        if (!resolve_id.has_value()) {
            log_conn(this, conn, dbg, "Failed to start target name resolving");
            close_client_side_connection(this, conn, ag::utils::AG_ECONNREFUSED, true);
            return;
        }

        log_conn(this, conn, dbg, "Started resolving destination hostname");
        this->dns_resolve_waiters.emplace(resolve_id.value(), DnsResolveWaiter{.conn_client_id = conn->client_id});
        conn->state = CONNS_WAITING_RESOLVE;
        return;
    }

    conn->upstream = upstream;
    if (!this->endpoint_upstream_connected && upstream.get() == this->vpn->endpoint_upstream.get()) {
        log_conn(this, conn, dbg, "Rejecting connection redirected to endpoint we're not connected to");
        conn->upstream.reset();
        close_client_side_connection(this, conn, 0, true);
        return;
    }

    if (upstream != nullptr) {
        conn->flags.set(CONNF_FAKE_CONNECTION, this->fake_upstream.get() == upstream.get());
        conn->server_id = upstream->open_connection(&conn->addr, conn->proto, conn->app_name);
        if (conn->server_id == NON_ID) {
            log_conn(this, conn, dbg, "Upstream failed to open connection");
        }
    } else {
        log_conn(this, conn, dbg, "Upstream was not selected");
    }

    if (conn->server_id != NON_ID) {
        conn->state = CONNS_WAITING_RESPONSE;
        log_conn(this, conn, dbg, "Connecting...");
        add_connection(this, conn);
        if (conn->flags.test(CONNF_PLAIN_DNS_CONNECTION)) {
            if (conn->listener.lock().get() == this->dns_resolver.get()) {
                this->dns_handler->notify_vpn_resolver_connection(conn->server_id);
            }
        }
        do_health_check(upstream);
    } else {
        close_client_side_connection(this, conn, 0, true);
    }
}

void Tunnel::reset_connections(int uid) {
    log_tun(this, dbg, "Resetting connections with uid {}", uid);
    khash_t(connections_by_id) *table = this->connections.by_client_id;

    // `close_client_side_connection()` might insert new connections into the table,
    // leading to undefined behaviour if called within the foreach loop
    std::vector<uint64_t> ids;
    ids.reserve(kh_size(table));

    vpn_connections_foreach(table, [&](VpnConnection *conn) {
        std::shared_ptr<ClientListener> listener = conn->listener.lock();
        if ((uid == -1 || conn->uid == uid) && listener.get() != this->dns_resolver.get()
                && (listener.get() != this->dns_handler.get()
                        || !this->dns_handler->is_vpn_resolver_connection(conn->client_id))) {
            ids.push_back(conn->client_id);
        }
    });

    for (uint64_t id : ids) {
        if (VpnConnection *conn = vpn_connection_get_by_id(table, id)) {
            close_client_side_connection(this, conn, -1, false);
        }
    }
}

void Tunnel::reset_connections(ClientListener *listener) {
    log_tun(this, dbg, "Resetting connections by listener");

    khash_t(connections_by_id) *table = this->connections.by_client_id;
    std::vector<uint64_t> ids;
    ids.reserve(kh_size(table));

    vpn_connections_foreach(table, [&](VpnConnection *conn) {
        if (conn->listener.lock().get() == listener) {
            ids.push_back(conn->client_id);
        }
    });

    for (uint64_t conn_id : ids) {
        if (VpnConnection *conn = vpn_connection_get_by_id(table, conn_id); conn != nullptr) {
            close_client_side_connection(this, conn, -1, false);
        }
    }
}

void Tunnel::reset_connection(uint64_t client_id) {
    if (VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, client_id)) {
        log_tun(this, dbg, "Resetting connection with client id: {}", client_id);
        close_client_side_connection(this, conn, -1, false);
    } else {
        log_tun(this, dbg, "Connection with client id: {} not found", client_id);
    }
}

void Tunnel::on_before_endpoint_disconnect(ServerUpstream *upstream) {
    if (this->vpn->endpoint_upstream.get() != upstream) {
        return;
    }
    this->dns_resolver->stop_resolving();
    this->repeat_exclusions_resolve_task.reset();

    std::vector<uint64_t> ids;
    vpn_connections_foreach(this->connections.by_client_id, [&ids](VpnConnection *conn) {
        ids.push_back(conn->client_id);
    });

    for (uint64_t id : ids) {
        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, id);
        if (conn != nullptr) {
            close_client_side_connection(this, conn, -1, false);
        }
    }

    this->endpoint_upstream_connected = false;
}

void Tunnel::on_after_endpoint_disconnect(ServerUpstream *upstream) { // NOLINT(readability-make-member-function-const)
    if (this->connections.by_client_id == nullptr) {
        return;
    }

    vpn_connections_foreach(this->connections.by_client_id, [upstream](VpnConnection *conn) {
        if (conn->upstream.lock().get() == upstream) {
            conn->flags.set(CONNF_SESSION_CLOSED);
            if (std::shared_ptr<ClientListener> listener = conn->listener.lock(); listener != nullptr) {
                listener->turn_read(conn->client_id, false);
            }
        }
    });

    if (upstream == this->vpn->endpoint_upstream.get()) {
        if (this->dns_resolver != nullptr) {
            this->dns_resolver->deinit();
        }

        if (this->fake_upstream != nullptr) {
            // just re-open the session to close all the currently open fake connections
            this->fake_upstream->close_session();
            this->fake_upstream->open_session();
        }
    }
}

void Tunnel::on_exclusions_updated() {
    // exclusions are resolved in background
    this->dns_resolver->stop_resolving_queues(1 << VDRQ_BACKGROUND);

    if (this->vpn->endpoint_upstream != nullptr && this->vpn->exclusions_preresolve_enabled) {
        std::vector<std::string_view> names = this->vpn->domain_filter.get_resolvable_exclusions();
        size_t end = std::min((size_t) this->vpn->exclusions_preresolve_max_queries, names.size());
        for (size_t i = 0; i < end; ++i) {
            if (!this->dns_resolver->resolve(VDRQ_BACKGROUND, std::string(names[i])).has_value()) {
                log_tun(this, dbg, "Failed to start resolve of {}", names[i]);
            }
        }
    } else {
        log_tun(this, dbg, "Skipping exclusions resolve: {}",
                this->vpn->exclusions_preresolve_enabled ? "not connected to endpoint" : "disabled");
    }

    using namespace std::chrono;
    this->repeat_exclusions_resolve_task = event_loop::schedule(this->vpn->parameters.ev_loop,
            {
                    this,
                    [](void *arg, TaskId) {
                        auto *self = (Tunnel *) arg;
                        self->repeat_exclusions_resolve_task.release();
                        self->on_exclusions_updated();
                    },
            },
            EXCLUSIONS_RESOLVE_PERIOD);
}

bool Tunnel::should_complete_immediately(uint64_t client_id) const {
    const VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, client_id);
    // In general mode, conection requests suspected to be to an exclusion host should be completed
    // immediately -- don't wait for recovery to bypass a connection. In selective mode, it's the opposite.
    // Connections to the plain DNS port should be completed immediately: PlainDnsManager should decide
    // whether to reject or bypass a plain DNS request.
    return conn
            && (conn->flags.test(CONNF_SUSPECT_EXCLUSION) == (vpn->exclusions_mode == VPN_MODE_GENERAL)
                    || conn->addr.dstport() == utils::PLAIN_DNS_PORT_NUMBER);
}

static VpnAddress tunnel_to_vpn_address(const TunnelAddress *tunnel) {
    VpnAddress vpn = {};

    if (const SocketAddress *addr = std::get_if<SocketAddress>(tunnel); addr != nullptr) {
        vpn.type = VPN_AT_ADDR;
        memcpy(&vpn.addr, addr, sizeof(vpn.addr));
    } else if (const NamePort *addr = std::get_if<NamePort>(tunnel); addr != nullptr) {
        vpn.type = VPN_AT_HOST;
        vpn.host.name = {(char *) addr->name.c_str(), uint32_t(addr->name.length())};
        vpn.host.port = addr->port;
    } else {
        assert(0);
    }

    return vpn;
}

// EC-71: the answer to a looped SYN goes back through the TUN to an address of the physical adapter and is
// dropped, so the core's own socket would only fail after its connect timeout. Fail it here, in the same turn,
// through the same error path a real connect error takes, then close the socket.
static void fail_own_direct_connection(Tunnel *self, uint64_t server_id) {
    self->vpn->own_sockets.remove(server_id);
    std::shared_ptr<ServerUpstream> bypass = self->vpn->bypass_upstream;
    if (bypass == nullptr) {
        return;
    }
    ServerError error = {server_id, {AG_ENETUNREACH, "no route"}};
    self->upstream_handler(bypass, SERVER_EVENT_ERROR, &error);
    bypass->close_connection(server_id, false, true);
}

// A loop of an IPv6 direct socket shows that the direct path cannot carry IPv6 on this PC right now. Say so for
// the rest of the session, so the next IPv6 flow is refused at SYN and the browser falls back to IPv4.
// IPv4 is never switched off: a loop there only fails fast, a browser has no other family to fall back to.
static void switch_direct_ipv6_off(Tunnel *self) {
    const std::shared_ptr<ServerUpstream> &bypass = self->vpn->bypass_upstream;
    // Only a loop that finds direct IPv6 on is a verdict. A stale socket's loop that arrives after a recompute
    // already switched IPv6 off (no native IPv6) must not make a network change give IPv6 back. A second loop
    // after a verdict keeps the flag the first one set.
    if (bypass == nullptr || !bypass->ip_version_availability.test(IPV6)) {
        return;
    }
    self->direct_ipv6_looped = true;
    IpVersionSet availability = bypass->ip_version_availability;
    availability.reset(IPV6);
    bypass->update_ip_availability(availability);
    ++self->direct_stats.v6_off;
    // A re-probe still in flight no longer tests anything: the verdict is back.
    self->direct_probe_is_reprobe = false;
    // Direct IPv6 that lasted was no mistake: the delays start anew. A loop soon after it came back is one the probe
    // did not find, and the next try would cost a program a connection again: the delays go on growing.
    if (auto back_at = std::exchange(self->direct_ipv6_back_at, std::nullopt);
            back_at.has_value() && std::chrono::steady_clock::now() - *back_at >= self->direct_ipv6_held) {
        self->direct_reprobe_step = 0;
    }
    size_t index = std::min(self->direct_reprobe_step, self->direct_reprobe_delays.size() - 1);
    ++self->direct_reprobe_step;
    schedule_direct_reprobe(self, self->direct_reprobe_delays[index]);
}

// The connect request is the core's own direct socket looping into the TUN. Refuse it as unreachable, never
// route it anywhere else: a flow the user put on the direct path must not ride the VPN (D-06).
static void refuse_looped_own_connection(Tunnel *self, VpnConnection *conn, uint64_t own_server_id, bool ipv6) {
    log_conn(self, conn, dbg, "Refusing a flow that is the core's own direct connection looping into the TUN");
    ++self->direct_stats.loop_rej;
    close_client_side_connection(self, conn, AG_ENETUNREACH, true);
    fail_own_direct_connection(self, own_server_id);
    if (ipv6) {
        switch_direct_ipv6_off(self);
    }
}

// @note: close server-side connections with a context switch here to avoid calling server-side
// close while we are still in its handler
// no need to do it in `upstream_handler`, it's safe to do it on one side
void Tunnel::listener_handler(const std::shared_ptr<ClientListener> &listener, ClientEvent what, void *data) {
    switch (what) {
    case CLIENT_EVENT_CONNECT_REQUEST: {
        const ClientConnectRequest *client_event = (ClientConnectRequest *) data;

        TunnelAddressPair client_event_addr = {client_event->src, *client_event->dst};
        if (const auto *addr = std::get_if<NamePort>(client_event->dst); addr != nullptr) {
            if (utils::is_valid_ip4(addr->name)) {
                SocketAddress dst(addr->name, addr->port);
                client_event_addr = {client_event->src, &dst};
            } else if (utils::is_valid_ip6(addr->name)) {
                SocketAddress dst(addr->name, addr->port);
                client_event_addr = {client_event->src, &dst};
            }
        }

        VpnConnection *conn = VpnConnection::make(client_event->id, client_event_addr, client_event->protocol);
        conn->listener = listener;
        conn->app_name = client_event->app_name;
        conn->flags.set(CONNF_FIRST_PACKET);
        // The request time feeds the profiling log and the direct connect time counters.
        conn->requested_at = std::chrono::high_resolution_clock::now();

        log_conn(this, conn, dbg, "New client connection request: {}->{} (proto: {})", *client_event->src,
                tunnel_addr_to_str(&client_event_addr.dst), client_event->protocol);

        add_connection(this, conn);

        if (listener.get() == this->dns_resolver.get()) {
            this->complete_connect_request(conn->client_id, std::nullopt);
            return;
        }

        if (listener.get() == this->vpn->dns_proxy_listener.get()) {
            this->complete_connect_request(conn->client_id, VPN_CA_FORCE_REDIRECT);
            return;
        }

        if (listener.get() == this->dns_handler.get()) {
            VpnConnectAction action =
                    (client_event->flags & CCRF_DNS_HANDLER_BYPASS) ? VPN_CA_FORCE_BYPASS : VPN_CA_FORCE_REDIRECT;
            this->complete_connect_request(conn->client_id, action);
            return;
        }

        // EC-71 / EC-72: the connect request of one of the core's own connecting direct sockets, read back from the
        // TUN. The tuple decides, not the owner: the owner lookup runs only with process rules and names every
        // unresolved flow with the core's own name, so a name or PID check would miss loops or refuse real flows.
        if (const auto *flow_dst = std::get_if<SocketAddress>(&client_event_addr.dst); flow_dst != nullptr) {
            if (std::optional<uint64_t> own = this->vpn->own_sockets.match(
                        client_event->protocol, *client_event->src, *flow_dst)) {
                if (*own == this->direct_probe_id) {
                    ++this->direct_stats.probe_loop;
                    // Not a clean end any more, even if the probe's own error is handled before the verdict.
                    this->direct_probe_is_reprobe = false;
                }
                refuse_looped_own_connection(this, conn, *own, get_ip_version(*flow_dst) == IPV6);
                return;
            }
        }

        // Plain DNS connections are routed by `PlainDnsManager`
        if (!conn->flags.test(CONNF_PLAIN_DNS_CONNECTION)) {
            if (const auto *addr = std::get_if<SocketAddress>(client_event->dst);
                    addr != nullptr && addr->is_loopback()) {
                log_conn(this, conn, dbg, "Routing loopback connection directly");
                this->complete_connect_request(conn->client_id, VPN_CA_FORCE_BYPASS);
                return;
            }
        }

        VpnAddress dst = tunnel_to_vpn_address(&client_event_addr.dst);
        VpnConnectRequestEvent vpn_event = {client_event->id, client_event->protocol, client_event->src->c_sockaddr(),
                &dst, conn->app_name.c_str()};
        // result will come in `complete_connect_request`
        vpn->parameters.handler.func(vpn->parameters.handler.arg, vpn_client::EVENT_CONNECT_REQUEST, &vpn_event);
        break;
    }
    case CLIENT_EVENT_CONNECTION_ACCEPTED: {
        uint64_t id = *(uint64_t *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, id);
        if (conn == nullptr) {
            log_tun(this, dbg, "Got accepted event for inexistent or already closed connection: {}", id);
            assert(0);
            break;
        }

        if (conn->state != CONNS_WAITING_ACCEPT) {
            log_conn(this, conn, dbg, "Connection has invalid state: {} (event={}), will be closed",
                    magic_enum::enum_name(conn->state), magic_enum::enum_name(what));
            close_client_side_connection(this, conn, -1, true);
            break;
        }

        conn->state = CONNS_CONNECTED;
        listener->turn_read(id, true);

        if (std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock(); upstream != nullptr) {
            upstream->update_flow_control(conn->server_id, listener->flow_control_info(conn->client_id));

            if (listener.get() == this->vpn->client_listener.get()
                    && conn->upstream.lock().get() == this->vpn->endpoint_upstream.get()) {
                conn->flags.set(CONNF_MONITOR_STATS);
                this->statistics_monitor->register_conn(id);
            }
        }
        break;
    }
    case CLIENT_EVENT_CONNECTION_CLOSED: {
        uint64_t id = *(uint64_t *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, id);
        if (conn == nullptr) {
            break;
        }

        log_conn(this, conn, dbg, "Connection closed");
        if (conn->flags.test(CONNF_SESSION_CLOSED)
                || nullptr == vpn_connection_get_by_id(this->connections.by_server_id, conn->server_id)) {
            destroy_connection(this, id, conn->server_id);
            break;
        }

        std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock();
        if (upstream == nullptr) {
            destroy_connection(this, id, conn->server_id);
            break;
        }

        if (conn->state == CONNS_CONNECTED) {
            upstream->update_flow_control(conn->server_id, {});
        }

        vpn_connection_remove(this->connections.by_client_id, id);
        upstream->close_connection(conn->server_id, true, true);

        break;
    }
    case CLIENT_EVENT_READ: {
        auto *event = (ClientRead *) data;
        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, event->id);
        if (conn == nullptr) {
            log_tun(this, dbg, "Got data from client for inexistent or already closed connection: {}", event->id);
            event->result = -1;
            assert(0);
            break;
        }

        std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock();
        if (upstream == nullptr) {
            log_conn(this, conn, dbg, "Upstream was deleted");
            event->result = -1;
            assert(0);
            break;
        }

        do_health_check(upstream);

        if (conn->flags.test(CONNF_LOOKINGUP_DOMAIN)) {
            bool migrate_to_another_upstream = false;
            TunnelDomainLookupAction action =
                    pass_through_domain_lookup(this, conn, DEPD_OUTGOING, event->data, event->length);
            log_conn(this, conn, dbg, "tdla={}", magic_enum::enum_name(action));
            switch (action) {
            case TDLA_DONE:
                conn->flags.reset(CONNF_LOOKINGUP_DOMAIN);
                break;
            case TDLA_PASS:
                break;
            case TDLA_DROP: {
                log_conn(this, conn, trace, "Dropping packet without closing connection, length: {}", event->length);
                event->result = static_cast<int>(event->length);
                return;
            }
            case TDLA_WANT_MORE: {
                // If tunnel faced with Anti-Dpi which can split ClientHello into parts, it needs to wait other parts
                // of ClientHello message (max - 3 parts)
                static constexpr int MAX_LOOKUP_ATTEMPTS = 3;
                if (conn->lookup_attempts_num++ < MAX_LOOKUP_ATTEMPTS) {
                    log_conn(this, conn, trace, "Adding pending packet, length: {}", event->length);
                    conn->buffered_packets.emplace_back(event->data, event->data + event->length);
                    event->result = static_cast<int>(event->length);
                    return;
                }
                log_conn(this, conn, trace, "Exceeded the number of domain lookup attempts");
                break;
            }
            case TDLA_SHUTDOWN:
                conn->flags.reset(CONNF_LOOKINGUP_DOMAIN);
                migrate_to_another_upstream = true;
                break;
            case TDLA_BLOCK:
                log_conn(this, conn, dbg, "Blocking QUIC connection (unknown domain), rejecting as unreachable");
                block_client_side_connection_unreachable(this, conn);
                // Report the packet as consumed so the TCP/IP stack keeps the (now unreachable) client
                // connection instead of closing it; retransmits are answered with ICMP by `ip_hooks`.
                event->result = static_cast<int>(event->length);
                return;
            }

            report_connection_info(this, conn, conn->domain_extractor_result.domain.c_str());
            if (migrate_to_another_upstream) {
                if (!conn->flags.test(CONNF_FIRST_PACKET)) {
                    log_conn(this, conn, dbg, "Can't switch upstream in the middle of handshake");
                    listener->turn_read(conn->client_id, false);
                    upstream->update_flow_control(conn->server_id, {});
                    upstream->close_connection(conn->server_id, false, true);
                    break;
                }
                // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
                auto upstream_to_migrate = select_upstream(this, conn->action.value(), conn);
                log_conn(this, conn, dbg, "Client: Connection had been routed {}, migrating to {}",
                        (upstream.get() == this->vpn->endpoint_upstream.get())         ? "through VPN endpoint"
                                : (upstream.get() == this->vpn->bypass_upstream.get()) ? "directly to target host"
                                : (upstream.get() == this->fake_upstream.get())        ? "through fake endpoint"
                                                                                       : "through unknown endpoint",
                        (upstream_to_migrate.get() == this->vpn->endpoint_upstream.get())         ? "Endpoint upstream"
                                : (upstream_to_migrate.get() == this->vpn->bypass_upstream.get()) ? "Bypass upstream"
                                : (upstream_to_migrate.get() == this->fake_upstream.get())        ? "Fake upstream"
                                                                                                  : "unknown upstream");
                // NOLINTNEXTLINE(bugprone-narrowing-conversions,cppcoreguidelines-narrowing-conversions)
                event->result = initiate_connection_migration(
                        this, conn, std::move(upstream_to_migrate), {event->data, event->length});
                if (event->result < 0) {
                    listener->turn_read(conn->client_id, false);
                    close_client_side_connection(this, conn, utils::AG_ECONNRESET, /*async*/ true);
                    break;
                }
                conn->flags.reset(CONNF_FAKE_CONNECTION);
                break;
            }
        }

        if (conn->flags.test(CONNF_FAKE_CONNECTION)) {
            // assume that SNI (in case of TLS) or host name (in case of plain HTTP) comes in
            // the first packet
            log_conn(this, conn, dbg,
                    "Couldn't find domain name for suspect-to-be-exclusion connection, routing it as usual ({})",
                    encode_to_hex({event->data, std::min(event->length, size_t(517))}));
            conn->flags.reset(CONNF_SUSPECT_EXCLUSION);
            // The domain lookup is over, so the re-selection must not pick the fake upstream again with early ack
            // on (37.2 D-22; a TLS client that dials an IP literal sends no SNI, RFC 6066 section 3)
            conn->flags.reset(CONNF_LOOKINGUP_DOMAIN);
            VpnConnectAction fallback_action = suspect_default_action(this, conn);
            if (fallback_action != VPN_CA_DEFAULT) {
                // Keep the reported action in step with the chosen upstream.
                conn->action = fallback_action;
            }
            event->result = static_cast<int>(initiate_connection_migration(
                    this, conn, select_upstream(this, fallback_action, conn), {event->data, event->length}));
            if (event->result < 0) {
                listener->turn_read(conn->client_id, false);
                close_client_side_connection(this, conn, utils::AG_ECONNRESET, /*async*/ true);
            }
            // Do not trigger migration on further reads.
            conn->flags.reset(CONNF_FAKE_CONNECTION);
            break;
        }

        conn->flags.reset(CONNF_FIRST_PACKET);

        switch (conn->state) {
        case CONNS_CONNECTED: {
            if (!conn->buffered_packets.empty()) {
                if (!send_buffered_data(this, conn->client_id)) {
                    // Listener should handle send error by closing connection.
                    event->result = -1;
                    return;
                }
                if (!conn->buffered_packets.empty()) {
                    // Listener should wait, buffered data will be sent out on SERVER_EVENT_DATA_SENT.
                    event->result = 0;
                    return;
                }
            }
            log_conn(this, conn, trace, "Sending {} bytes", event->length);
            event->result = (int) upstream->send(conn->server_id, event->data, event->length);
            if (event->result > 0 || (size_t) event->result == event->length) {
                conn->outgoing_bytes += event->result;
                if (conn->flags.test(CONNF_MONITOR_STATS)) {
                    this->statistics_monitor->update_upload(conn->client_id, event->result);
                }
                size_t server_can_send = upstream->available_to_send(conn->server_id);
                log_conn(this, conn, trace, "Can send to server side: {} bytes", server_can_send);
                listener->turn_read(conn->client_id, server_can_send > 0);
                // Refresh the upstream read state like `send_buffered_data` does, so that a
                // pending destination EOF is processed when the client sends data.
                upstream->update_flow_control(conn->server_id, listener->flow_control_info(conn->client_id));
            } else if (event->result == 0) {
                listener->turn_read(conn->client_id, false);
            } else if (event->result < 0) {
                log_conn(this, conn, dbg, "Failed to send data from client");
                // connection will be closed inside listener
            }
            break;
        }
        case CONNS_CONNECTED_MIGRATING: {
            if (conn->proto == IPPROTO_UDP) {
                conn->buffered_packets.emplace_back(event->data, event->data + event->length);
                break;
            }
            [[fallthrough]];
        }
        default:
            log_conn(this, conn, err, "Connection has invalid state: {} (event={})",
                    magic_enum::enum_name(conn->state).data(), magic_enum::enum_name(what).data());
            assert(0);
            event->result = -1;
            break;
        }

        break;
    }
    case CLIENT_EVENT_DATA_SENT: {
        const ClientDataSentEvent *event = (ClientDataSentEvent *) data;

        VpnConnection *conn = vpn_connection_get_by_id(this->connections.by_client_id, event->id);
        if (conn == nullptr) {
            log_tun(this, dbg, "Got client sent data event for inexistent or already closed connection: {}", event->id);
            assert(0);
            break;
        }

        std::shared_ptr<ServerUpstream> upstream = conn->upstream.lock();
        if (upstream == nullptr || conn->server_id == NON_ID) {
            // sometimes client can poll on not yet established connections
            break;
        }

        upstream->consume(conn->server_id, event->length);

        TcpFlowCtrlInfo info = listener->flow_control_info(conn->client_id);
        upstream->update_flow_control(conn->server_id, info);

        // Issue a health check, if possible. If client is waiting for more data from
        // upstream, and the connection is dead, client might end up waiting indefinitely.
        do_health_check(upstream);

        if (event->length > 0) {
            log_conn(this, conn, trace, "{} bytes sent to client (can send to client side: {} bytes)", event->length,
                    info.send_buffer_size);
        }
        break;
    }
    case CLIENT_EVENT_OUTPUT: {
        vpn_client::Handler *vpn_handler = &this->vpn->parameters.handler;
        vpn_handler->func(vpn_handler->arg, vpn_client::EVENT_OUTPUT, data);
        break;
    }
    case CLIENT_EVENT_ICMP_ECHO_REQUEST: {
        auto *event = (IcmpEchoRequestEvent *) data;
        if (!this->vpn->may_send_icmp_request()) {
            log_tun(this, dbg, "Cannot send ICMP requests at the moment");
            event->result = -1;
            break;
        }

        switch (this->icmp_manager.register_request(event->request)) {
        case IM_MSGS_PASS: {
            VpnConnectAction action = VPN_CA_DEFAULT;
            switch (this->vpn->domain_filter.match_tag({event->request.peer}).status) {
            case DFMS_DEFAULT:
            case DFMS_SUSPECT_EXCLUSION:
                break;
            case DFMS_EXCLUSION:
                action = invert_action(vpn_mode_to_action(this->vpn->domain_filter.get_mode()));
                break;
            case DFMS_DEFAULT_OVERRIDE:
                action = vpn_mode_to_action(this->vpn->domain_filter.get_mode());
                break;
            }
            if (std::shared_ptr<ServerUpstream> upstream = select_upstream(this, action, nullptr);
                    upstream != nullptr) {
                upstream->on_icmp_request(*event);
                do_health_check(upstream);
            }
            break;
        }
        case IM_MSGS_DROP:
            event->result = -1;
            break;
        }

        break;
    }
    }
}

void Tunnel::on_icmp_reply_ready(void *arg, const IcmpEchoReply &reply) {
    auto *self = (Tunnel *) arg;
    self->vpn->client_listener->process_icmp_reply(reply);
}

bool Tunnel::update_dns_handler_parameters() {
    auto parameters = make_dns_handler_parameters(this);
    if (!parameters.has_value()) {
        return false;
    }
    return this->dns_handler->update_parameters(std::move(*parameters));
}

void Tunnel::restart_system_dns_proxy() {
    if (this->dns_handler) {
        this->dns_handler->restart_system_dns_proxy();
    }
}

void Tunnel::on_bypass_availability_recomputed() {
    // A recompute replaced the availability the loop verdict was written into, so the verdict is void, and so is
    // the backoff that followed it.
    this->direct_ipv6_looped = false;
    this->direct_reprobe_task.reset();
    this->direct_reprobe_step = 0;
    this->direct_ipv6_back_at.reset();
    start_direct_probe(this, false);
}

void Tunnel::on_network_change() {
    if (this->dns_handler) {
        this->dns_handler->on_network_change();
    }
    // The network the loop was seen on may be gone. Put back only the IPv6 bit the loop switched off (never
    // touch IPv4), then probe again: a network where direct IPv6 works gets it back, a looping one loses it again.
    restore_direct_ipv6_bit(this);
    this->on_bypass_availability_recomputed();
}

void Tunnel::do_health_check(const std::shared_ptr<ServerUpstream> &upstream, bool force) {
    // Health checks on non-endpoint upstreams are noops: don't waste time on `event_base_gettimeofday_cached`.
    if (this->sleeping || upstream != this->vpn->endpoint_upstream) {
        return;
    }

    timeval now_tv{};
    if (int ret = event_base_gettimeofday_cached(vpn_event_loop_get_base(this->vpn->parameters.ev_loop), &now_tv);
            ret < 0) {
        log_tun(this, warn, "Failed to event_base_gettimeofday_cached: {}", ret);
        return;
    }

    // Check the time constraint.
    if (!force) {
        auto now_ms = timeval_to_ms(now_tv);
        auto last_ms = timeval_to_ms(this->last_health_check_at);
        if (now_ms < last_ms
                || int64_t(now_ms - last_ms)
                        < std::chrono::duration_cast<Millis>(this->vpn->upstream_config.timeout).count()) {
            return;
        }
    }

    upstream->do_health_check();
    this->last_health_check_at = now_tv;
    log_tun(this, dbg, "Health check issued");
}

void Tunnel::handle_sleep() {
    this->sleeping = true;
    this->vpn->endpoint_upstream->cancel_health_check();
}

void Tunnel::handle_wake() {
    this->sleeping = false;
    do_health_check(this->vpn->endpoint_upstream, /*force*/ true);
}

static void fake_upstream_handler(void *arg, ServerEvent what, void *data) {
    auto *self = (Tunnel *) arg;
    self->upstream_handler(self->fake_upstream, what, data);
}

static void dns_upstream_upstream_handler(void *arg, ServerEvent what, void *data) {
    auto *self = (Tunnel *) arg;
    self->upstream_handler(self->dns_handler, what, data);
}

static void dns_upstream_listener_handler(void *arg, ClientEvent what, void *data) {
    auto *self = (Tunnel *) arg;
    self->listener_handler(self->dns_handler, what, data);
}

static void raise_statistics(Tunnel *self, const ConnectionStatistics &stats) {
    VpnTunnelConnectionStatsEvent event = {
            .id = stats.id,
            .upload = stats.upload,
            .download = stats.download,
    };
    const vpn_client::Handler &handler = self->vpn->parameters.handler;
    handler.func(handler.arg, vpn_client::EVENT_CONNECTION_STATS, &event);
}

// `v6_dir` and `v6_set` are states, not counts: read them right before every print. An unchanged state leaves the
// periodic snapshot equal, so an idle session still prints nothing. A torn-down direct path or listener keeps the last
// value, so the final line reports the state of the session instead of an empty one.
static void refresh_direct_session_facts(const Tunnel &tunnel) {
    if (tunnel.vpn != nullptr && tunnel.vpn->bypass_upstream != nullptr) {
        tunnel.direct_stats.v6_dir = tunnel.vpn->bypass_upstream->ip_version_availability.test(IPV6) ? 1 : 0;
    }
    tun_setting_loops_direct_ipv6(&tunnel);
}

// The periodic pair of lines without the end marker, to tell whether anything changed since the last print.
static std::string periodic_stats_snapshot(const Tunnel &tunnel, uint64_t ks) {
    refresh_direct_session_facts(tunnel);
    return format_dnsstat_line(tunnel.dns_stats, ks, false) + '\n' + format_dirstat_line(tunnel.direct_stats, false);
}

void Tunnel::print_stats(bool end) {
    uint64_t ks = (this->vpn != nullptr && this->vpn->kill_switch_on) ? 1 : 0;
    if (!end) {
        std::string snapshot = periodic_stats_snapshot(*this, ks);
        if (snapshot == this->last_printed_stats) {
            return;
        }
        this->last_printed_stats = std::move(snapshot);
    }
    if (end) {
        refresh_direct_session_facts(*this);
    }
    // Numbers only: both formatters take integers and literal keys, never a name or an address.
    log_tun(this, info, "{}", format_dnsstat_line(this->dns_stats, ks, end));
    log_tun(this, info, "{}", format_dirstat_line(this->direct_stats, end));
}

static void schedule_stats_task(Tunnel *self) {
    self->stats_task = event_loop::schedule(self->vpn->parameters.ev_loop,
            {
                    self,
                    [](void *arg, TaskId) {
                        auto *tunnel = (Tunnel *) arg;
                        tunnel->stats_task.release();
                        tunnel->print_stats(false);
                        schedule_stats_task(tunnel);
                    },
            },
            Tunnel::STATS_PERIOD);
}

bool Tunnel::init(VpnClient *vpn) {
    this->vpn = vpn;
    if (!this->icmp_manager.init({vpn->parameters.ev_loop}, {on_icmp_reply_ready, this})) {
        return false;
    }

    this->dns_resolver = std::make_unique<VpnDnsResolver>();
    if (this->dns_resolver->init(this->vpn, {dns_resolver_handler, this}) != ClientListener::InitResult::SUCCESS) {
        log_tun(this, warn, "Failed to initialize exclusions DNS resolver");
        this->deinit();
        assert(0);
        return false;
    }

    this->fake_upstream = std::make_unique<FakeUpstream>(VpnClient::next_upstream_id());
    if (!this->fake_upstream->init(this->vpn, {fake_upstream_handler, this}) || !this->fake_upstream->open_session()) {
        log_tun(this, warn, "Failed to initialize fake upstream");
        this->deinit();
        assert(0);
        return false;
    }

    auto dns_handler_parameters = make_dns_handler_parameters(this);
    if (!dns_handler_parameters.has_value()) {
        this->deinit();
        assert(0);
        return false;
    }
    this->dns_handler = std::make_shared<DnsHandler>(VpnClient::next_upstream_id(), std::move(*dns_handler_parameters));
    if (!this->dns_handler->initialize(
                this->vpn, {dns_upstream_upstream_handler, this}, {dns_upstream_listener_handler, this})) {
        log_tun(this, warn, "Failed to initialize the DNS handler");
        this->deinit();
        assert(0);
        return false;
    }

    this->statistics_monitor =
            std::make_unique<ConnectionStatisticsMonitor>(vpn->parameters.ev_loop, [this](ConnectionStatistics stats) {
                raise_statistics(this, stats);
            });

    // An idle session prints nothing: the first periodic print compares against the all-zero state.
    this->last_printed_stats = periodic_stats_snapshot(*this, vpn->kill_switch_on ? 1 : 0);
    schedule_stats_task(this);

    return true;
}

static void clean_connection_table(Tunnel *tunnel, khash_t(connections_by_id) * table) {
    if (table != nullptr) {
        vpn_connections_foreach(table, [tunnel](VpnConnection *conn) {
            destroy_connection(tunnel, conn->client_id, conn->server_id);
        });
    }
}

void Tunnel::deinit() {
    log_tun(this, dbg, "...");

    this->endpoint_upstream_connected = false;

    // Before the tables are cleaned: no late callback may find a probe, and no re-probe may start after the session.
    this->direct_reprobe_task.reset();
    if (this->vpn != nullptr) {
        close_direct_probe(this, false);
    }
    clean_connection_table(this, this->connections.by_client_id);
    clean_connection_table(this, this->connections.by_server_id);

    if (this->dns_resolver != nullptr) {
        this->dns_resolver->deinit();
        this->dns_resolver.reset();
    }
    this->repeat_exclusions_resolve_task.reset();
    this->stats_task.reset();
    if (this->fake_upstream != nullptr) {
        this->fake_upstream->deinit();
        this->fake_upstream.reset();
    }
    this->icmp_manager.deinit();
    if (this->vpn != nullptr) {
        // The session total, after the connection tables are cleaned so closing connections are counted.
        this->print_stats(true);
    }
    this->dns_handler.reset();
    this->statistics_monitor.reset();

    log_tun(this, dbg, "Done");
}

Tunnel::Tunnel()
        : connections({kh_init(connections_by_id), kh_init(connections_by_id)})
        , id(g_next_tunnel_id++) {
}

Tunnel::~Tunnel() {
    kh_destroy(connections_by_id, load_and_null(this->connections.by_client_id));
    kh_destroy(connections_by_id, load_and_null(this->connections.by_server_id));
}

} // namespace ag
