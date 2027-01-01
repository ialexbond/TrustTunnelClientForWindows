#pragma once

#include <cstdint>
#include <list>
#include <memory>
#include <optional>
#include <string>
#include <unordered_map>
#include <vector>

#include "common/socket_address.h"
#include "net/dns_manager.h"
#include "vpn/event_loop.h"
#include "vpn/internal/client_listener.h"
#include "vpn/internal/direct_stats.h"
#include "vpn/internal/dns_proxy_accessor.h"
#include "vpn/internal/server_upstream.h"

#include "dns_client.h"
#include "dns_proxy_watch.h"

/*
                                 DNS traffic flow

   +-------------+
   | Application |
   +------|------+
          |
          |1                            +-----------------------2b-----------------------+
          v                             |                                                |
   +--------------+      4      +----------------+     4      +----------------+ +----------------+
   |ClientListener|------1----->|     Tunnel     |-----3----->| ServerUpstream | | BypassUpstream |
   +--------------+             +----------------+            +----------------+ +----------------+
          ^                         |        ^                        |                  |
          |4                        |1     2b|3                      3|4                 |
          |                         v        |                        v                  |
    +-----------+               +----------------+              +------------+           |
    | DNS proxy |<------4-------|   DnsHandler   |              |  Internet  |<----2b----+
    +-----------+               +----------------+              +------------+
                                         |                            ^
                                         |2a                          |
                                         v                          2a|
                               +------------------+                   |
                               | System DNS proxy |-------------------+
                               +------------------+

  An INCLUDED domain name is one NOT present in domain exclusions in GENERAL mode,
  or one PRESENT in domain exclusions in SELECTIVE mode.

  An EXCLUDED domain name is one PRESENT in domain exclusions in GENERAL mode,
  or one NOT present in domain exclusions in SELECTIVE mode.

  In the diagram above, ServerUpstream represents the `ServerUpstream` that is connected to a VPN endpoint.
  BypassUpstream represents the `DirectUpstream`, which is a local proxy.
  ClientListener represents both the `ClientListener` that handles application traffic and the SOCKS5
  listener that is configured as the DNS proxy's outbound proxy: `VpnClient::dns_proxy_listener`.

  User-configured DNS upstreams are specified by `VpnListenerConfig::dns_upstreams`.

  In general:

  1. An application sends a DNS message over UDP or TCP on port 53. These connections are always routed through a
     special upstream, implemented by DnsHandler, which parses and decides where to forward the DNS messages.

  2. If the queried domain name is EXCLUDED:
     a. If `DnsHandlerParameters::alt_exclusions_route` is `false`, the DNS message is forwarded to the "system"
        DNS proxy, configured with the system DNS servers as upstreams, and then sent over the Internet directly.
     b. If `DnsHandlerParameters::alt_exclusions_route` is `true`, the DNS message is sent to its original
        destination through the bypass upstream. DnsHandler acts as a `ClientListener` similarly to step 3,
        marking the connection request so that Tunnel routes it through the bypass upstream.

  3. If the queried domain name is INCLUDED, and there aren't any user-configured DNS upstreams,
     the DNS message is sent to its original destination. To achieve this, DnsHandler acts as a `ClientListener`:
     for each connection that it accepts as `ServerUpstream`, it opens a connection with the same protocol, source
     and destination addresses, app name, etc., as `ClientListener`. Tunnel knows to route this connection
     through ServerUpstream.

  4. If the queried domain name is INCLUDED, and there are user-configured DNS upstreams, the message is forwarded
     to the DNS proxy, which in turn forwards it over a SOCKS5 outbound proxy that is connected to
     `VpnClient::dns_proxy_listener`. Tunnel knows to route the connections coming from that listener through
     ServerUpstream.

  If the system DNS servers can't be determined, the public AdGuard DNS unfiltered servers are used as upstreams
  for the "system" DNS proxy.

  If ServerUpstream is not connected to a VPN endpoint, and the kill switch setting is off, then all DNS queries are
  treated as EXCLUDED. If the kill switch setting is on, DNS queries are dropped, except those for
  which `vpn_network_manager_check_app_request_domain` returns `true`, which are treated as EXCLUDED.

  DnsHandler is also responsible for parsing DNS responses and performing actions based on their content,
  such as adding exclusion suspects (see `DomainFilter::add_exclusion_suspect()`) or removing ECH parameters
  from HTTPS/SVCB RRs if the domain is in the domain exclusions list.
*/

namespace ag {

class DnsHandlerServerUpstreamBase : public ServerUpstream {
public:
    ~DnsHandlerServerUpstreamBase() override;

    DnsHandlerServerUpstreamBase(const DnsHandlerServerUpstreamBase &) = delete;
    DnsHandlerServerUpstreamBase &operator=(const DnsHandlerServerUpstreamBase &) = delete;

    DnsHandlerServerUpstreamBase(DnsHandlerServerUpstreamBase &&) = delete;
    DnsHandlerServerUpstreamBase &operator=(DnsHandlerServerUpstreamBase &&) = delete;

    /** Notify that connection with ID `upstream_conn_id` was generated by `VpnDnsResolver`. */
    void notify_vpn_resolver_connection(uint64_t upstream_conn_id);

    /** Return `true` if `upstream_conn_id` is the ID of a connection generated by `VpnDnsResolver`. */
    bool is_vpn_resolver_connection(uint64_t upstream_conn_id);

protected:
    struct ConnectionInfo;
    friend class DnsHandlerClientListenerBase;

    explicit DnsHandlerServerUpstreamBase(int id);

    void deinit() final;

    virtual void on_upstream_connection_closed(uint64_t id) = 0;
    virtual void on_dns_request(const ConnectionInfo &info, U8View message) = 0;

    void send_response(uint64_t upstream_conn_id, U8View message);

private:
    bool open_session(std::optional<Millis> timeout) final;
    void close_session() final;
    uint64_t open_connection(const TunnelAddressPair *addr, int proto, std::string_view app_name) final;
    void close_connection(uint64_t upstream_conn_id, bool graceful, bool async) final;
    ssize_t send(uint64_t upstream_conn_id, const uint8_t *data, size_t length) final;
    void consume(uint64_t upstream_conn_id, size_t length) final;
    size_t available_to_send(uint64_t upstream_conn_id) final;
    void update_flow_control(uint64_t upstream_conn_id, TcpFlowCtrlInfo info) final;
    void do_health_check() final;
    void cancel_health_check() override;
    VpnConnectionStats get_connection_stats() const final;
    void on_icmp_request(IcmpEchoRequestEvent &event) final;

    struct Connection {
        uint64_t id;
        int proto;
        TunnelAddressPair addrs;
        std::string app_name;
        bool read_enabled;
        bool vpn_resolver_connection;
        int unanswered_dns_requests = 0;

        std::vector<uint8_t> snd_buf; // TCP connections only.
        std::vector<uint8_t> rcv_buf; // TCP connections only.

        Connection(uint64_t id, int proto, TunnelAddressPair addrs, std::string app_name);
    };

    std::vector<uint64_t> m_new_connections;
    std::vector<uint64_t> m_closed_connections;
    std::unordered_map<uint64_t, Connection> m_connections;

    event_loop::AutoTaskId m_task;

    static void on_async_task(void *arg, TaskId task_id);

    // Return `false` on fatal error.
    bool raise_read(Connection &conn);
};

class DnsHandlerClientListenerBase : public ClientListener {
public:
    ~DnsHandlerClientListenerBase() override;

    DnsHandlerClientListenerBase(const DnsHandlerClientListenerBase &) = delete;
    DnsHandlerClientListenerBase &operator=(const DnsHandlerClientListenerBase &) = delete;

    DnsHandlerClientListenerBase(DnsHandlerClientListenerBase &&) = delete;
    DnsHandlerClientListenerBase &operator=(DnsHandlerClientListenerBase &&) = delete;

protected:
    DnsHandlerClientListenerBase();

    void deinit() final;

    virtual void on_dns_response(uint64_t upstream_conn_id, U8View message) = 0;

    // Return an existing or new `listener_conn_id`.
    uint64_t send_as_listener(
            const DnsHandlerServerUpstreamBase::ConnectionInfo &info, U8View message, bool force_bypass);

    void close_listener_connection_by_upstream_conn_id(uint64_t listener_conn_id);

private:
    void complete_connect_request(uint64_t id, ClientConnectResult result) final;
    void close_connection(uint64_t listener_conn_id, bool graceful, bool async) final;
    ssize_t send(uint64_t listener_conn_id, const uint8_t *data, size_t length) final;
    void consume(uint64_t listener_conn_id, size_t n) final;
    TcpFlowCtrlInfo flow_control_info(uint64_t listener_conn_id) final;
    void turn_read(uint64_t id, bool read_enabled) final;

    struct Connection {
        uint64_t listener_conn_id;
        uint64_t upstream_conn_id;
        int proto;
        bool read_enabled;
        std::vector<uint8_t> rcv_buf;                // TCP connections only.
        std::vector<uint8_t> snd_buf;                // TCP connections only.
        std::list<std::vector<uint8_t>> udp_pending; // UDP payloads waiting until reading is on.

        Connection(uint64_t listener_conn_id, uint64_t upstream_conn_id, int proto);
    };

    std::vector<uint64_t> m_closed_connections;
    std::vector<uint64_t> m_dead_connections;               // Closed for the handler as well, only to be erased.
    std::vector<uint64_t> m_connections_to_send;            // Connection IDs to raise buffered data on.
    std::unordered_map<uint64_t, Connection> m_connections; // Listener connection ID > Connection.
    std::unordered_map<uint64_t, uint64_t> m_conn_id_by_upstream_conn_id;

    event_loop::AutoTaskId m_task;

    static void on_async_task(void *arg, TaskId task_id);

    // Return `false` on fatal error.
    bool raise_read(Connection &conn);
};

/** The resolver class a DNS query is counted under in the "[DNSSTAT]" line. */
enum class DnsStatClass : uint8_t {
    VPN,    // the user DNS proxy or the VPN endpoint
    SYS4,   // the system DNS proxy of the IPv4 servers
    SYS6,   // the system DNS proxy of the IPv6 servers
    PUB,    // the first step of the public DNS chain (not sent by this code yet)
    PUB_CF, // the second step of the public DNS chain (not sent by this code yet)
    RES,    // a query of the core's own pre-resolve; counted apart whichever route it takes
};

/**
 * A query that waits for its answer. The class and the direct flag are fixed when the query is sent,
 * so a change of the exclusions before the answer cannot move the count into another class.
 */
struct PendingDnsQuery {
    uint64_t upstream_conn_id;
    DnsStatClass cls;
    bool direct; // the name is not routed through the VPN; never set for `DnsStatClass::RES`
    bool tcp = false; // its answer says nothing about the UDP sockets of the DNS proxy
};

struct DnsHandlerParameters {
    /** Address of the SOCKS5 listener to be used as outbound proxy for the DNS proxy. */
    SocketAddress dns_proxy_listener_address;
    /** Username for the SOCKS5 listener used as outbound proxy for the DNS proxy. */
    std::string dns_proxy_listener_username;
    /** Password for the SOCKS5 listener used as outbound proxy for the DNS proxy. */
    std::string dns_proxy_listener_password;
    /** User-provided DNS server addresses specified in `ag::VpnListenerConfig::dns_upstreams`. */
    std::vector<DnsProxyAccessor::Upstream> dns_upstreams;
    /** Cert verify callback for the DNS proxies. */
    CertVerifyHandler cert_verify_handler = {};
    /**
     * If `true`, queries for excluded domains go through the bypass upstream to
     * their original destination instead of being redirected to the system DNS proxy.
     */
    bool alt_exclusions_route = false;
    /** Counters for the numbers-only "[DNSSTAT]" line; owned by `Tunnel`, outlives the handler. */
    DnsStats *stats = nullptr;
};

class DnsHandler : public DnsHandlerServerUpstreamBase, public DnsHandlerClientListenerBase {
public:
    explicit DnsHandler(int id, DnsHandlerParameters parameters);
    ~DnsHandler() override;

    DnsHandler(const DnsHandler &) = delete;
    DnsHandler &operator=(const DnsHandler &) = delete;

    DnsHandler(DnsHandler &&) = delete;
    DnsHandler &operator=(DnsHandler &&) = delete;

    bool initialize(VpnClient *vpn, ServerHandler upstream_handler, ClientHandler listener_handler);

    bool update_parameters(DnsHandlerParameters parameters);

    void on_network_change();

    /** Make the system DNS proxies anew, with the servers of the system as they are now. */
    void restart_system_dns_proxy();

    /** A test seam: tests shorten the period instead of sleeping. */
    Millis silent_period = DnsProxyWatch::SILENT_PERIOD;

private:
    DnsHandlerParameters m_parameters;

    std::optional<DnsChangeSubscriptionId> m_dns_change_subscription_id;

    std::unique_ptr<DnsProxyAccessor> m_dns_proxy;
    std::unique_ptr<DnsClient> m_client;

    std::unique_ptr<DnsProxyAccessor> m_system_dns_proxy;
    std::unique_ptr<DnsClient> m_system_client;

    std::unique_ptr<DnsProxyAccessor> m_system_dns_proxy_ipv6;
    std::unique_ptr<DnsClient> m_system_client_ipv6;

    using PendingByClientId = std::unordered_map<uint16_t, PendingDnsQuery>;
    PendingByClientId m_upstream_conn_id_by_client_id;
    PendingByClientId m_upstream_conn_id_by_system_client_id;
    PendingByClientId m_upstream_conn_id_by_system_client_ipv6_id;
    /** Queries sent through the listener path (no user DNS), by upstream connection and DNS message ID. */
    std::unordered_map<uint64_t, std::unordered_map<uint16_t, PendingDnsQuery>> m_pending_listener_queries;

    /** What the running system DNS proxies were made from. */
    SystemDnsServers m_system_servers;
    uint32_t m_system_outbound_interface = 0;

    DnsProxyWatch m_user_watch;
    DnsProxyWatch m_system_watch;
    DnsProxyWatch m_system_ipv6_watch;
    event_loop::AutoTaskId m_user_remake_task;
    event_loop::AutoTaskId m_system_remake_task;

    DnsProxyWatch &watch_of(const PendingByClientId &map);
    void watch_sent(const PendingByClientId &map);
    /** The two system proxies are made together, whichever of them asks for it. */
    void schedule_remake(bool user, Millis after);

    bool start_dns_proxy();
    bool start_system_dns_proxy();

    static void client_handler(void *arg, DnsClientEvent what, void *data);
    static void system_client_handler(void *arg, DnsClientEvent what, void *data);
    static void system_client_ipv6_handler(void *arg, DnsClientEvent what, void *data);

    void client_handler(PendingByClientId &map, DnsClientEvent what, void *data);

    // Counters of the "[DNSSTAT]" line. All of them do nothing without `DnsHandlerParameters::stats`.
    DnsClassCounters *stat_class(DnsStatClass cls);
    void stat_sent(const PendingDnsQuery &query);
    void stat_unsent(const PendingDnsQuery &query);
    void stat_answered(const PendingDnsQuery &query, U8View message);
    void stat_lost(const PendingDnsQuery &query);
    void stat_lost_all(PendingByClientId &map);
    void stat_listener_answered(uint64_t upstream_conn_id, U8View message);
    void stat_listener_closed(uint64_t upstream_conn_id);

    static void on_dns_change(void *arg);

#ifdef __APPLE__
    /**
     * Raise `VPN_EVENT_CHECK_LOCAL_NETWORK_PERMISSION` when a DNS query fails in a way that may
     * indicate that the application is missing the Local Network permission.
     */
    void raise_check_local_network_permission();
#endif // __APPLE__

    void on_upstream_connection_closed(uint64_t upstream_conn_id) override;

    void send_request(bool system_proxy, bool ipv6, bool tcp, uint64_t upstream_conn_id, U8View message, bool direct,
            bool res);
    void send_request_as_listener(const ConnectionInfo &info, U8View message, bool force_bypass);
    void forward_response(uint64_t upstream_conn_id, U8View message);

    void shutdown();

    void on_dns_request(const ConnectionInfo &info, U8View message) override;
    void on_dns_response(uint64_t upstream_conn_id, U8View message) override;
};

} // namespace ag
