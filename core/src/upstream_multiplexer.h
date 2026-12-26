#pragma once

#include <map>
#include <memory>
#include <optional>
#include <vector>
#include <string>
#include <string_view>
#include <unordered_map>

#include "common/clock.h"
#include "common/logger.h"
#include "multiplexable_upstream.h"

namespace ag {

struct UpstreamInfo;

class UpstreamMultiplexer : public ServerUpstream {
public:
    // Maximum number of upstreams. The fewer there are, the more the client looks like a browser, but if there was
    // only one, everything would stop together with it.
    static constexpr size_t DEFAULT_UPSTREAMS_NUM = 3;
    // Number of connection exceeding which a new upstream will be opened
    static constexpr size_t NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD = 8;
    // If nothing has come from the endpoint for this long after a request, the session is suspicious:
    // the endpoint is asked for a sign of life
    static constexpr Millis PING_THRESHOLD{1000};
    // If it does not give one, it is asked on the other sessions too, as they often die together.
    // Not earlier: signals sent on all of them at once are easy to notice for an observer.
    static constexpr Millis PING_ALL_THRESHOLD{2000};
    // A session on which the endpoint is silent for this long gets no new connections until it answers.
    // If it does not answer for the health check timeout more while some other session does, it is closed.
    static constexpr Millis SILENT_SESSION_THRESHOLD{3000};
    // How often the sessions are looked after while something is waiting for an answer
    static constexpr Millis WATCH_PERIOD{500};
    // How many requests may be moved away from a silent session. The endpoint does not see their cancellation until
    // the session comes back to life, and closes a session with more than 20 requests cancelled before it got to them.
    static constexpr size_t MAX_MOVED_CONNECTIONS_NUM = 16;

    using MakeUpstream = std::unique_ptr<MultiplexableUpstream> (*)(
            const VpnUpstreamProtocolConfig &protocol_config, int id, VpnClient *vpn, ServerHandler handler);

    UpstreamMultiplexer(
            int id, const VpnUpstreamProtocolConfig &protocol_config, size_t upstreams_num, MakeUpstream make_upstream);
    ~UpstreamMultiplexer() override;

    UpstreamMultiplexer() = delete;
    UpstreamMultiplexer(const UpstreamMultiplexer &) = delete;
    UpstreamMultiplexer &operator=(const UpstreamMultiplexer &) = delete;
    UpstreamMultiplexer(UpstreamMultiplexer &&) = delete;
    UpstreamMultiplexer &operator=(UpstreamMultiplexer &&) = delete;

private:
    struct ConnectionRequest {
        TunnelAddressPair addr;
        int proto;
        std::string app_name;
    };

    struct Connection {
        int upstream_id;
        int proto;
        std::optional<ConnectionRequest> unanswered_request; // Until the endpoint has answered
    };

    struct HealthCheckFailure {
        int upstream_id;
        bool was_silent; // Otherwise the endpoint has answered with a refusal
        VpnError error;
        SteadyClock::time_point time;
    };

    std::unordered_map<uint64_t, Connection> m_connections;
    std::unordered_map<int, std::unique_ptr<UpstreamInfo>> m_upstreams_pool;
    size_t m_max_upstreams_num = DEFAULT_UPSTREAMS_NUM;
    uint64_t m_last_use = 0; // How many times a connection was given to an upstream
    // Wait for any session able to serve them, in the order of arrival
    std::map<uint64_t, ConnectionRequest> m_pending_connections;
    // Closed by the client while they were pending, the event is to be raised
    std::vector<uint64_t> m_closed_pending_connections;
    MakeUpstream m_make_upstream;
    std::optional<VpnError> m_pending_error;
    bool m_session_open = false; // True if session has been opened at least once.
    event_loop::AutoTaskId m_watch_task_id;
    std::optional<int> m_first_upstream_id; // Connecting lasts no longer than its session is opening
    // Is reported unless the endpoint soon answers on a session which has just opened
    std::optional<HealthCheckFailure> m_health_check_failure;

    ag::Logger m_log{"UPSTREAM_MUX"};

    bool init(VpnClient *vpn, ServerHandler handler) override;
    void deinit() override;
    bool open_session(std::optional<Millis> timeout) override;
    void close_session() override;
    uint64_t open_connection(const TunnelAddressPair *addr, int proto, std::string_view app_name) override;
    void close_connection(uint64_t id, bool graceful, bool async) override;
    ssize_t send(uint64_t id, const uint8_t *data, size_t length) override;
    void consume(uint64_t id, size_t length) override;
    size_t available_to_send(uint64_t id) override;
    void update_flow_control(uint64_t id, TcpFlowCtrlInfo info) override;
    void do_health_check() override;
    void cancel_health_check() override;
    [[nodiscard]] VpnConnectionStats get_connection_stats() const override;
    void on_icmp_request(IcmpEchoRequestEvent &event) override;

    static void child_upstream_handler(void *arg, ServerEvent what, void *data);

    [[nodiscard]] MultiplexableUpstream *get_upstream_by_conn(uint64_t id) const;
    /**
     * Whether the connection was handed over from this upstream to another one
     */
    [[nodiscard]] bool is_moved_from(int upstream_id, uint64_t conn_id) const;
    /**
     * Pick the upstream with an open session which has got no new connections for the longest time. The ones which
     * are not suspicious go first, and among them the ones on which the endpoint has already answered. How many
     * connections they have says little, as most of them are idle, and parallel downloads are the faster the more
     * sessions they are spread over.
     * @param max_silence how long the endpoint may have been silent on the session, any time if has no value
     */
    [[nodiscard]] std::optional<int> select_open_upstream(
            std::optional<Millis> max_silence, std::optional<int> ignored_upstream = std::nullopt) const;
    /**
     * Whether it is certain that the endpoint answers on some session. The ones which have just opened may be used,
     * but do not prove that yet.
     * @param max_silence how long the endpoint may have been silent on the session
     */
    [[nodiscard]] bool is_endpoint_alive(Millis max_silence, std::optional<int> ignored_upstream = std::nullopt) const;
    /**
     * Whether no session has opened yet since `open_session`
     */
    [[nodiscard]] bool is_connecting() const;
    /**
     * Whether there are too few sessions for the connections
     * @param new_connections_num how many connections are about to be added
     */
    [[nodiscard]] bool need_new_upstream(size_t new_connections_num) const;
    /**
     * Remember whether opening the session was of any use. That it has opened, and even that the endpoint has answered
     * on it, is not enough: there are filters which let the beginning through and drop the rest.
     */
    void judge_session(UpstreamInfo &info, bool is_closed);
    bool open_new_upstream(std::optional<Millis> timeout);
    bool open_connection(uint64_t conn_id, const ConnectionRequest &request, std::optional<Millis> max_silence);
    void report_closed_pending_connections();
    void proceed_pending_connections();
    void fail_pending_connections(VpnError error);
    /**
     * Do not leave in the silent sessions what can be saved: the unanswered requests are repeated on another session,
     * the UDP flows are closed, so the next packet starts them anew
     */
    void rescue_connections();
    void serve_waiting_connections();
    /**
     * Open one more session while the others work, if it is needed and not too early. Nothing waits for it.
     * When it is too early, see `SessionOpenings`.
     */
    void open_extra_upstream(size_t new_connections_num);
    /**
     * Open one more session while no other works, if it is not too early
     */
    void open_spare_upstream();
    /**
     * Close the session which has been opening for the longest time. While some filter hangs a part of the new
     * connections, a few of them would otherwise take all the room until they time out, and keep the next one,
     * which may get through, from being tried.
     * @return whether there was one that has been opening long enough
     */
    bool close_hung_opening();
    void schedule_watch();
    void watch_sessions();
    void check_suspicious_sessions();
    void close_dead_sessions();
    void close_silent_upstreams(const std::vector<int> &ids);
    void settle_health_check_failure();
    void close_upstream(int upstream_id);
    void handle_sleep() override;
    void handle_wake() override;
    int kex_group_nid() const override;
};

} // namespace ag
