#include "upstream_multiplexer.h"

#include <algorithm>
#include <atomic>
#include <cassert>
#include <tuple>

#include <magic_enum/magic_enum.hpp>

#include "common/net_utils.h"
#include "vpn/internal/vpn_client.h"

#define log_mux(mux_, lvl_, fmt_, ...) lvl_##log((mux_)->m_log, "[{}] " fmt_, (mux_)->id, ##__VA_ARGS__)
#define log_ups(mux_, ups_id_, lvl_, fmt_, ...)                                                                        \
    lvl_##log((mux_)->m_log, "[{}] [U:{}] " fmt_, (mux_)->id, ups_id_, ##__VA_ARGS__)
#define log_conn(mux_, cid_, lvl_, fmt_, ...)                                                                          \
    lvl_##log((mux_)->m_log, "[{}] [R:{}] " fmt_, (mux_)->id, cid_, ##__VA_ARGS__)
#define log_ups_conn(mux_, ups_id_, cid_, lvl_, fmt_, ...)                                                             \
    lvl_##log((mux_)->m_log, "[{}] [U:{}] [R:{}] " fmt_, (mux_)->id, ups_id_, cid_, ##__VA_ARGS__)

namespace ag {

struct UpstreamCtx {
    UpstreamMultiplexer *mux;
    int id;
};

enum UpstreamState {
    US_OPENING_SESSION,
    US_SESSION_OPENED,
    // Does not answer, is about to be closed
    US_CLOSING_SESSION,
};

struct UpstreamInfo {
    UpstreamInfo(const UpstreamMultiplexer::MakeUpstream &make_upstream,
            const VpnUpstreamProtocolConfig &protocol_config, int id, VpnClient *vpn,
            decltype(ServerHandler::func) handler, std::unique_ptr<UpstreamCtx> ctx)
            : upstream(make_upstream(protocol_config, id, vpn, {handler, ctx.get()}))
            , ctx(std::move(ctx)) {
    }

    /**
     * Whether the session is open and the endpoint has been silent on it for less than the given time
     */
    [[nodiscard]] bool answers_within(Millis max_silence) const {
        return state == US_SESSION_OPENED && upstream->silence_duration().value_or(Millis{0}) < max_silence;
    }

    /**
     * Whether new connections may be opened on the session
     */
    [[nodiscard]] bool is_responsive() const {
        return answers_within(UpstreamMultiplexer::SILENT_SESSION_THRESHOLD);
    }

    UpstreamState state = US_OPENING_SESSION;
    uint64_t last_use = 0;            // Number of the last connection given to it, the order of use
    size_t moved_connections_num = 0; // During the current silence
    bool is_checked = false;          // Whether it was pinged since some session failed to answer a ping
    bool is_useful = false;           // Whether enough has come on it
    bool is_useless = false;          // Whether it was closed or went silent before that
    SteadyClock::time_point opened_at = SteadyClock::now();
    std::unique_ptr<MultiplexableUpstream> upstream;
    std::unique_ptr<UpstreamCtx> ctx;
    event_loop::AutoTaskId deferred_task_id;
};

UpstreamMultiplexer::UpstreamMultiplexer(
        int id, const VpnUpstreamProtocolConfig &protocol_config, size_t upstreams_num, MakeUpstream make_upstream)
        : ServerUpstream(id, protocol_config)
        , m_max_upstreams_num((upstreams_num == 0) ? DEFAULT_UPSTREAMS_NUM : upstreams_num)
        , m_make_upstream(make_upstream) {
    m_upstreams_pool.reserve(m_max_upstreams_num);
}

UpstreamMultiplexer::~UpstreamMultiplexer() = default;

bool UpstreamMultiplexer::init(VpnClient *vpn, ServerHandler handler) {
    if (!this->ServerUpstream::init(vpn, handler)) {
        log_mux(this, err, "Failed to initialize base upstream");
        deinit();
        return false;
    }

    return true;
}

void UpstreamMultiplexer::deinit() {
}

bool UpstreamMultiplexer::open_session(std::optional<Millis> timeout) {
    log_mux(this, trace, "...");

    if (!m_upstreams_pool.empty()) {
        log_mux(this, warn, "Invalid state");
        assert(0);
        return false;
    }

    if (!open_new_upstream(timeout)) {
        log_mux(this, warn, "Failed to open session");
        return false;
    }

    m_first_upstream_id = m_upstreams_pool.begin()->first;
    this->vpn->session_openings.forget_spares();
    schedule_watch();
    return true;
}

static void clear_upstreams_map(std::unordered_map<int, std::unique_ptr<UpstreamInfo>> &map) {
    for (auto it = map.begin(); it != map.end();) {
        // Extend `UpstreamCtx`'s lifetime until the upstream has been deleted:
        // upstream's destructor may raise events that use the `UpstreamCtx`.
        std::unique_ptr<UpstreamCtx> ctx = std::move(it->second->ctx);
        it = map.erase(it);
    }
}

void UpstreamMultiplexer::close_session() {
    for (auto &[_, info] : m_upstreams_pool) {
        info->upstream->close_session();
    }
    clear_upstreams_map(m_upstreams_pool);
    m_connections.clear();
    m_session_open = false;
    m_watch_task_id.reset();
    m_health_check_failure.reset();

    fail_pending_connections({utils::AG_ECONNRESET, "Session closed"});

    m_pending_error.reset();
}

uint64_t UpstreamMultiplexer::open_connection(const TunnelAddressPair *addr, int proto, std::string_view app_name) {
    if (m_upstreams_pool.empty()) {
        log_mux(this, dbg, "Session closed");
        return NON_ID;
    }

    uint64_t conn_id = this->vpn->upstream_conn_id_generator.get();
    ConnectionRequest request = {*addr, proto, std::string(app_name)};

    if (select_open_upstream(SILENT_SESSION_THRESHOLD).has_value()) {
        // A new session is opened for the connections to come. This one does not wait for it: the opening may hang
        // until the session timeout expires, and would hang everything behind it.
        open_extra_upstream(/*new_connections_num=*/1);
        return open_connection(conn_id, request, SILENT_SESSION_THRESHOLD) ? conn_id : NON_ID;
    }

    log_conn(this, conn_id, trace, "Postpone connection until some session is able to serve it");
    m_pending_connections.emplace(conn_id, std::move(request));
    open_spare_upstream();
    schedule_watch();
    return conn_id;
}

void UpstreamMultiplexer::close_connection(uint64_t id, bool graceful, bool async) {
    if (auto i = m_pending_connections.find(id); i != m_pending_connections.end()) {
        // The endpoint does not know about this connection yet, and there is no need to tell it
        log_conn(this, id, dbg, "Closing postponed connection");
        m_pending_connections.erase(i);
        if (async) {
            m_closed_pending_connections.push_back(id);
            schedule_watch();
        } else {
            this->handler.func(this->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &id);
        }
        return;
    }

    if (auto i = m_connections.find(id); i != m_connections.end()) {
        // The upstream may close it later, the request must not be repeated in the meantime
        i->second.unanswered_request.reset();
    }

    MultiplexableUpstream *upstream = get_upstream_by_conn(id);
    if (upstream != nullptr) {
        upstream->close_connection(id, graceful, async);
    } else {
        log_conn(this, id, dbg, "Connection was not found");
    }
}

ssize_t UpstreamMultiplexer::send(uint64_t id, const uint8_t *data, size_t length) {
    ssize_t result = -1;

    MultiplexableUpstream *upstream = get_upstream_by_conn(id);
    if (upstream != nullptr) {
        result = upstream->send(id, data, length);
        if (!m_watch_task_id.has_value()) {
            // Look it up again: a failed write may close the session
            upstream = get_upstream_by_conn(id);
            if (upstream != nullptr && upstream->silence_duration().has_value()) {
                schedule_watch();
            }
        }
    } else {
        log_conn(this, id, dbg, "Connection was not found");
    }

    return result;
}

void UpstreamMultiplexer::consume(uint64_t id, size_t length) {
    MultiplexableUpstream *upstream = get_upstream_by_conn(id);
    if (upstream != nullptr) {
        upstream->consume(id, length);
    } else {
        log_conn(this, id, dbg, "Connection was not found");
    }
}

size_t UpstreamMultiplexer::available_to_send(uint64_t id) {
    ssize_t result = 0;

    MultiplexableUpstream *upstream = get_upstream_by_conn(id);
    if (upstream != nullptr) {
        result = static_cast<ssize_t>(upstream->available_to_send(id));
    } else {
        log_conn(this, id, dbg, "Connection was not found");
    }

    return result;
}

void UpstreamMultiplexer::update_flow_control(uint64_t id, TcpFlowCtrlInfo info) {
    MultiplexableUpstream *upstream = get_upstream_by_conn(id);
    if (upstream != nullptr) {
        upstream->update_flow_control(id, info);
    } else {
        log_conn(this, id, dbg, "Connection was not found");
    }
}

void UpstreamMultiplexer::do_health_check() {
    cancel_health_check();

    bool started = false;
    for (auto &[_, info] : m_upstreams_pool) {
        if (info->state == US_SESSION_OPENED) {
            // Which of the failures concerns the whole session is decided when they come, see the event handler
            info->upstream->do_health_check(/*need_result=*/true);
            started = true;
        }
    }

    if (!started) {
        log_mux(this, warn, "No health check has been started: there are no open sessions");
        return;
    }

    schedule_watch();
}

void UpstreamMultiplexer::cancel_health_check() {
    m_health_check_failure.reset();
    for (auto &[_, info] : m_upstreams_pool) {
        info->upstream->cancel_health_check();
    }
}

VpnConnectionStats UpstreamMultiplexer::get_connection_stats() const {
    static constexpr auto PICK_WORST_RTT = [](uint32_t lh, uint32_t rh) -> uint32_t {
        return std::max(lh, rh);
    };

    static constexpr auto PICK_WORST_LOSS_RATIO = [](double lh, double rh) -> double {
        return std::max(lh, rh);
    };

    VpnConnectionStats stats = {};

    for (const auto &[_, i] : m_upstreams_pool) {
        if (i->state == US_SESSION_OPENED) {
            VpnConnectionStats i_stats = i->upstream->get_connection_stats();
            stats = {
                    PICK_WORST_RTT(stats.rtt_us, i_stats.rtt_us),
                    PICK_WORST_LOSS_RATIO(stats.packet_loss_ratio, i_stats.packet_loss_ratio),
            };
        }
    }

    return stats;
}

void UpstreamMultiplexer::on_icmp_request(IcmpEchoRequestEvent &event) {
    std::optional<int> id = select_open_upstream(SILENT_SESSION_THRESHOLD);
    if (!id.has_value()) {
        id = select_open_upstream(/*max_silence=*/std::nullopt);
    }
    if (id.has_value()) {
        m_upstreams_pool.at(*id)->upstream->on_icmp_request(event);
        return;
    }
    log_mux(this, dbg, "Failed to find a connected upstream");
    assert(0);
    event.result = -1;
}

void UpstreamMultiplexer::close_upstream(int upstream_id) {
    log_ups(this, upstream_id, dbg, "...");

    auto it = m_upstreams_pool.find(upstream_id);
    if (it == m_upstreams_pool.end()) {
        log_ups(this, upstream_id, warn, "Upstream not found");
        assert(0);
        return;
    }

    judge_session(*it->second, /*is_closed=*/true);
    m_upstreams_pool.erase(it);

    if (!m_session_open && upstream_id == m_first_upstream_id && !m_upstreams_pool.empty()) {
        // The caller of `open_session` has set how long it may take, the spare sessions must not prolong it
        log_mux(this, dbg, "Failed to connect, closing spare upstreams");
        for (auto &[_, info] : m_upstreams_pool) {
            info->upstream->close_session();
        }
        clear_upstreams_map(m_upstreams_pool);
    }

    log_mux(this, dbg, "Remaining upstreams={}, connections={}, pending connections={}", m_upstreams_pool.size(),
            m_connections.size(), m_pending_connections.size());
    if (!m_upstreams_pool.empty()) {
        if (!m_pending_connections.empty()) {
            schedule_watch();
        }
        return;
    }

    log_mux(this, dbg, "All child upstreams are closed");
    m_session_open = false;
    m_watch_task_id.reset();
    m_health_check_failure.reset();
    fail_pending_connections({ag::utils::AG_ECONNREFUSED, "Session closed"});
    if (m_pending_error.has_value()) {
        // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
        ServerError error = {NON_ID, std::exchange(m_pending_error, std::nullopt).value()};
        this->handler.func(this->handler.arg, SERVER_EVENT_ERROR, &error);
    } else {
        this->handler.func(this->handler.arg, SERVER_EVENT_SESSION_CLOSED, nullptr);
    }
}

static bool is_fatal_error(const VpnError &error) {
    return error.code == VPN_EC_AUTH_REQUIRED || error.code == VPN_EC_CERTIFICATE_VERIFICATION_FAILED
            || error.code == VPN_EC_CERTIFICATE_NOT_YET_VALID;
}

void UpstreamMultiplexer::child_upstream_handler(void *arg, ServerEvent what, void *data) {
    auto *ctx = (UpstreamCtx *) arg;
    UpstreamMultiplexer *mux = ctx->mux;

    auto pool_it = mux->m_upstreams_pool.find(ctx->id);
    if (pool_it == mux->m_upstreams_pool.end()) {
        log_ups(mux, ctx->id, warn, "Got event on closed or non-existent upstream: {}", magic_enum::enum_name(what));
        assert(0);
        return;
    }

    switch (what) {
    case SERVER_EVENT_SESSION_OPENED:
        if (!std::exchange(mux->m_session_open, true)) {
            mux->handler.func(mux->handler.arg, SERVER_EVENT_SESSION_OPENED, data);
        }

        pool_it->second->state = US_SESSION_OPENED;
        mux->schedule_watch(); // See whether the endpoint answers on it
        mux->serve_waiting_connections();
        break;
    case SERVER_EVENT_SESSION_CLOSED:
        mux->close_upstream(ctx->id);
        break;
    case SERVER_EVENT_CONNECTION_CLOSED: {
        uint64_t id = *(uint64_t *) data;
        if (mux->is_moved_from(ctx->id, id)) {
            break;
        }
        assert(mux->m_connections.count(id) != 0);
        mux->m_connections.erase(id);
        log_mux(mux, dbg, "Remaining upstreams={} connections={} pending connections={}", mux->m_upstreams_pool.size(),
                mux->m_connections.size(), mux->m_pending_connections.size());
        mux->handler.func(mux->handler.arg, what, data);
        break;
    }
    case SERVER_EVENT_READ: {
        mux->handler.func(mux->handler.arg, what, data);
        break;
    }
    case SERVER_EVENT_CONNECTION_OPENED: {
        uint64_t id = *(uint64_t *) data;
        if (mux->is_moved_from(ctx->id, id)) {
            break;
        }
        if (auto i = mux->m_connections.find(id); i != mux->m_connections.end()) {
            i->second.unanswered_request.reset();
        }
        mux->handler.func(mux->handler.arg, what, data);
        break;
    }
    case SERVER_EVENT_DATA_SENT:
    case SERVER_EVENT_GET_AVAILABLE_TO_SEND:
    case SERVER_EVENT_ECHO_REPLY:
        mux->handler.func(mux->handler.arg, what, data);
        break;
    case SERVER_EVENT_HEALTH_CHECK_ERROR: {
        const auto *error = (VpnError *) data;
        if (!mux->is_endpoint_alive(SILENT_SESSION_THRESHOLD, ctx->id)) {
            if (!mux->m_health_check_failure.has_value()) {
                bool is_silent = !pool_it->second->is_responsive();
                mux->m_health_check_failure = {ctx->id, is_silent, *error, SteadyClock::now()};
                mux->schedule_watch();
            }
            mux->settle_health_check_failure();
            break;
        }

        // Another session works, so the endpoint is reachable: only this session is dead
        log_mux(mux, info, "Upstream id={} does not answer while others do, closing it: ({}) {}", ctx->id, error->code,
                error->text);
        // The upstream may be in the middle of processing its input
        UpstreamInfo *info = pool_it->second.get();
        info->state = US_CLOSING_SESSION;
        info->deferred_task_id = event_loop::submit(mux->vpn->parameters.ev_loop, [mux, id = ctx->id]() {
            auto i = mux->m_upstreams_pool.find(id);
            if (i == mux->m_upstreams_pool.end()) {
                return;
            }
            i->second->deferred_task_id.release();
            mux->close_silent_upstreams({id});
        });
        break;
    }
    case SERVER_EVENT_ERROR: {
        const ServerError *event = (ServerError *) data;
        if (event->id != NON_ID && mux->is_moved_from(ctx->id, event->id)) {
            break;
        }
        if (event->id != NON_ID) {
            // An error on connection also means that some data was received.
            mux->m_connections.erase(event->id);
            log_mux(mux, dbg, "Remaining upstreams={} connections={} pending connections={}",
                    mux->m_upstreams_pool.size(), mux->m_connections.size(), mux->m_pending_connections.size());
            mux->handler.func(mux->handler.arg, SERVER_EVENT_ERROR, data);
        } else if (is_fatal_error(event->error)) {
            log_mux(mux, info, "Error on upstream id={} is fatal, closing all upstreams: ({}) {}", ctx->id,
                    event->error.code, event->error.text);
            if (event->error.code != 0) {
                mux->m_pending_error = event->error;
            }
            while (!mux->m_upstreams_pool.empty()) {
                const auto it = mux->m_upstreams_pool.begin();
                it->second->upstream->close_session();
                auto upstream_id = it->first;
                mux->close_upstream(upstream_id);
            }
        } else {
            log_mux(mux, info, "Error on upstream id={} is non-fatal, closing upstream: ({}) {}", ctx->id,
                    event->error.code, event->error.text);
            pool_it->second->upstream->close_session();
            mux->close_upstream(ctx->id);
        }
        break;
    }
    }
}

MultiplexableUpstream *UpstreamMultiplexer::get_upstream_by_conn(uint64_t id) const {
    auto it_id = m_connections.find(id);
    if (it_id == m_connections.end()) {
        log_conn(this, id, dbg, "Connection not found");
        return nullptr;
    }

    auto pool_it = m_upstreams_pool.find(it_id->second.upstream_id);
    if (pool_it == m_upstreams_pool.end()) {
        log_ups_conn(this, it_id->second.upstream_id, id, dbg, "Upstream for connection not found");
        return nullptr;
    }

    return pool_it->second->upstream.get();
}

bool UpstreamMultiplexer::is_moved_from(int upstream_id, uint64_t conn_id) const {
    auto i = m_connections.find(conn_id);
    return i != m_connections.end() && i->second.upstream_id != upstream_id;
}

std::optional<int> UpstreamMultiplexer::select_open_upstream(
        std::optional<Millis> max_silence, std::optional<int> ignored_upstream) const {
    // Whether it is suspicious, whether nothing has come from the endpoint yet, how recently it was used
    using Rank = std::tuple<bool, bool, uint64_t>;
    std::optional<int> result;
    Rank result_rank;

    for (const auto &[id, info] : m_upstreams_pool) {
        if (id == ignored_upstream
                || !(max_silence.has_value() ? info->answers_within(*max_silence)
                                             : info->state == US_SESSION_OPENED)) {
            continue;
        }

        Rank rank{!info->answers_within(PING_THRESHOLD), !info->upstream->has_answered(), info->last_use};
        if (!result.has_value() || rank < result_rank) {
            result = id;
            result_rank = rank;
        }
    }

    return result;
}

bool UpstreamMultiplexer::is_endpoint_alive(Millis max_silence, std::optional<int> ignored_upstream) const {
    return std::any_of(m_upstreams_pool.begin(), m_upstreams_pool.end(), [&](const auto &i) {
        return i.first != ignored_upstream && i.second->answers_within(max_silence)
                && i.second->upstream->has_answered();
    });
}

bool UpstreamMultiplexer::is_connecting() const {
    return !m_session_open && !m_upstreams_pool.empty();
}

bool UpstreamMultiplexer::need_new_upstream(size_t new_connections_num) const {
    // Silent sessions get no new connections, so they need a replacement
    size_t usable_num = 0;
    size_t connections_num = m_pending_connections.size() + new_connections_num;
    for (const auto &[_, info] : m_upstreams_pool) {
        if (info->state == US_OPENING_SESSION || info->is_responsive()) {
            usable_num += 1;
            connections_num += info->upstream->connections_num();
        }
    }

    return usable_num < m_max_upstreams_num && m_upstreams_pool.size() < 2 * m_max_upstreams_num
            && connections_num > usable_num * NEW_UPSTREAM_CONNECTIONS_NUM_THRESHOLD;
}

void UpstreamMultiplexer::judge_session(UpstreamInfo &info, bool is_closed) {
    if (info.is_useful) {
        return;
    }

    SessionOpenings &openings = this->vpn->session_openings;
    size_t received_bytes_num = info.upstream->received_bytes_num();
    if (received_bytes_num >= SessionOpenings::USEFUL_BYTES) {
        // Even if it seemed to be useless because of a long silence
        info.is_useful = true;
        openings.on_useful(info.opened_at);
        return;
    }

    bool is_silent = !is_closed && info.state == US_SESSION_OPENED && !info.is_responsive();
    if (info.is_useless || !(is_closed || is_silent)) {
        return;
    }

    info.is_useless = true;
    openings.on_useless(info.opened_at);
    if (is_silent && openings.on_cut(info.opened_at, received_bytes_num)) {
        log_mux(this, warn, "Endpoint goes silent on each new session after some {} bytes, they may be cut on the way",
                received_bytes_num);
    }
}

bool UpstreamMultiplexer::open_new_upstream(std::optional<Millis> timeout) {
    static std::atomic<int> next_upstream_id = 0;
    int id = next_upstream_id.fetch_add(1, std::memory_order_relaxed);
    assert(m_upstreams_pool.count(id) == 0);
    this->vpn->session_openings.on_opening();

    std::unique_ptr<UpstreamCtx> ctx = std::make_unique<UpstreamCtx>(UpstreamCtx{this, id});
    std::unique_ptr<UpstreamInfo> info = std::make_unique<UpstreamInfo>(
            // NOLINTNEXTLINE(bugprone-unchecked-optional-access)
            m_make_upstream, this->PROTOCOL_CONFIG.value(), id, this->vpn, &child_upstream_handler, std::move(ctx));
    if (!info->upstream->open_session(timeout)) {
        log_ups(this, id, warn, "Failed to open session");
        this->vpn->session_openings.on_useless(SteadyClock::now());
        return false;
    }

    log_ups(this, id, dbg, "Opening new upstream");
    m_upstreams_pool[id] = std::move(info);
    return true;
}

bool UpstreamMultiplexer::open_connection(
        uint64_t conn_id, const ConnectionRequest &request, std::optional<Millis> max_silence) {
    std::optional<int> failed_upstream;
    for (std::optional<int> upstream_id = select_open_upstream(max_silence); upstream_id.has_value();
            upstream_id = select_open_upstream(max_silence, failed_upstream)) {
        UpstreamInfo &info = *m_upstreams_pool.at(*upstream_id);
        info.last_use = ++m_last_use;
        if (info.upstream->open_connection(conn_id, &request.addr, request.proto, request.app_name)) {
            log_ups_conn(this, *upstream_id, conn_id, trace, "Using open upstream");
            m_connections.insert_or_assign(conn_id, Connection{*upstream_id, request.proto, request});
            schedule_watch();
            return true;
        }

        log_ups_conn(this, *upstream_id, conn_id, dbg, "Failed to open connection on upstream");
        if (std::exchange(failed_upstream, upstream_id).has_value()) {
            break;
        }
    }

    return false;
}

void UpstreamMultiplexer::report_closed_pending_connections() {
    for (uint64_t conn_id : std::exchange(m_closed_pending_connections, {})) {
        this->handler.func(this->handler.arg, SERVER_EVENT_CONNECTION_CLOSED, &conn_id);
    }
}

void UpstreamMultiplexer::proceed_pending_connections() {
    // Take them one by one: the handler may open and close other connections
    while (!m_pending_connections.empty() && select_open_upstream(PING_THRESHOLD).has_value()) {
        auto node = m_pending_connections.extract(m_pending_connections.begin());
        if (!open_connection(node.key(), node.mapped(), PING_THRESHOLD)) {
            ServerError err_event = {node.key(), {ag::utils::AG_ECONNREFUSED, "Failed to connect"}};
            this->handler.func(this->handler.arg, SERVER_EVENT_ERROR, &err_event);
        }
    }
}

void UpstreamMultiplexer::fail_pending_connections(VpnError error) {
    report_closed_pending_connections();
    while (!m_pending_connections.empty()) {
        auto node = m_pending_connections.extract(m_pending_connections.begin());
        ServerError err_event = {node.key(), error};
        this->handler.func(this->handler.arg, SERVER_EVENT_ERROR, &err_event);
    }
}

void UpstreamMultiplexer::rescue_connections() {
    std::vector<uint64_t> stuck;
    for (const auto &[conn_id, conn] : m_connections) {
        if (conn.proto != IPPROTO_UDP && !conn.unanswered_request.has_value()) {
            continue;
        }
        auto i = m_upstreams_pool.find(conn.upstream_id);
        if (i != m_upstreams_pool.end() && !i->second->is_responsive()) {
            stuck.push_back(conn_id);
        }
    }

    for (uint64_t conn_id : stuck) {
        // Look everything up each time: the handlers called below may close it
        auto i = m_connections.find(conn_id);
        if (i == m_connections.end()) {
            continue;
        }
        int silent_upstream_id = i->second.upstream_id;
        auto pool_it = m_upstreams_pool.find(silent_upstream_id);
        if (pool_it == m_upstreams_pool.end()) {
            continue;
        }

        if (i->second.proto == IPPROTO_UDP) {
            log_ups_conn(this, silent_upstream_id, conn_id, dbg, "Closing UDP flow, as the endpoint is silent");
            pool_it->second->upstream->close_connection(conn_id, false, false);
            continue;
        }

        // The last chance for its requests
        bool is_closing = pool_it->second->state == US_CLOSING_SESSION;
        bool is_limit_reached = !is_closing && pool_it->second->moved_connections_num >= MAX_MOVED_CONNECTIONS_NUM;
        if (!i->second.unanswered_request.has_value() || is_limit_reached) {
            continue;
        }

        ConnectionRequest request = *i->second.unanswered_request;
        if (!open_connection(conn_id, request, is_closing ? SILENT_SESSION_THRESHOLD : PING_THRESHOLD)) {
            continue;
        }

        log_ups_conn(this, silent_upstream_id, conn_id, dbg, "Request is not answered, repeating it on another upstream");
        // The events that the silent upstream raises here are ignored: the connection belongs to another one
        if (pool_it = m_upstreams_pool.find(silent_upstream_id); pool_it != m_upstreams_pool.end()) {
            pool_it->second->moved_connections_num += 1;
            pool_it->second->upstream->close_connection(conn_id, false, false);
        }
    }
}

void UpstreamMultiplexer::serve_waiting_connections() {
    report_closed_pending_connections();

    if (select_open_upstream(PING_THRESHOLD).has_value()) {
        proceed_pending_connections();
        rescue_connections();
        open_extra_upstream(/*new_connections_num=*/0);
        return;
    }

    bool is_silent = std::any_of(m_upstreams_pool.begin(), m_upstreams_pool.end(), [](const auto &i) {
        return i.second->state == US_SESSION_OPENED && !i.second->is_responsive();
    });
    if (is_connecting() || is_silent || !m_pending_connections.empty()) {
        open_spare_upstream();
    }
}

void UpstreamMultiplexer::open_extra_upstream(size_t new_connections_num) {
    if (this->vpn->session_openings.is_extra_allowed() && need_new_upstream(new_connections_num)) {
        open_new_upstream(std::nullopt);
    }
}

void UpstreamMultiplexer::open_spare_upstream() {
    // How long to go on is not decided here: connecting is limited by the caller of `open_session`,
    // and if the endpoint is out of reach, the health check fails
    SessionOpenings &openings = this->vpn->session_openings;
    if (openings.is_spare_allowed(is_connecting())
            && (m_upstreams_pool.size() < 2 * m_max_upstreams_num || close_hung_opening())) {
        log_mux(this, dbg, "No session answers, trying one more");
        openings.on_spare();
        open_new_upstream(std::nullopt);
    }
}

bool UpstreamMultiplexer::close_hung_opening() {
    auto hung = m_upstreams_pool.end();
    for (auto i = m_upstreams_pool.begin(); i != m_upstreams_pool.end(); ++i) {
        // Connecting ends together with the first session
        if (i->second->state != US_OPENING_SESSION || (is_connecting() && i->first == m_first_upstream_id)) {
            continue;
        }
        if (hung == m_upstreams_pool.end() || i->second->opened_at < hung->second->opened_at) {
            hung = i;
        }
    }

    // One that has just started does not hang yet
    if (hung == m_upstreams_pool.end()
            || SteadyClock::now() - hung->second->opened_at < SessionOpenings::CONNECTING_PAUSE) {
        return false;
    }

    int id = hung->first;
    log_ups(this, id, dbg, "Session hangs while opening, making room for another one");
    hung->second->upstream->close_session();
    close_upstream(id);
    return true;
}

void UpstreamMultiplexer::schedule_watch() {
    if (m_watch_task_id.has_value()) {
        return;
    }

    m_watch_task_id = event_loop::schedule(
            this->vpn->parameters.ev_loop,
            [this]() {
                m_watch_task_id.release();
                watch_sessions();
            },
            WATCH_PERIOD);
}

void UpstreamMultiplexer::watch_sessions() {
    if (is_endpoint_alive(PING_THRESHOLD)) {
        this->vpn->session_openings.forget_spares();
    }
    for (auto &[_, info] : m_upstreams_pool) {
        judge_session(*info, /*is_closed=*/false);
    }

    bool is_waiting = is_connecting() || !m_pending_connections.empty() || !m_closed_pending_connections.empty()
            || m_health_check_failure.has_value() || need_new_upstream(/*new_connections_num=*/0)
            || std::any_of(m_upstreams_pool.begin(), m_upstreams_pool.end(), [](const auto &i) {
                   return i.second->state == US_SESSION_OPENED && i.second->upstream->silence_duration().has_value();
               });
    if (is_waiting) {
        // First, as the handlers called below may close the session and cancel the task
        schedule_watch();
    }

    check_suspicious_sessions();
    close_dead_sessions();
    if (is_waiting) {
        serve_waiting_connections();
        settle_health_check_failure();
    }
}

void UpstreamMultiplexer::check_suspicious_sessions() {
    bool is_any_unanswered = std::any_of(m_upstreams_pool.begin(), m_upstreams_pool.end(), [](const auto &i) {
        return i.second->state == US_SESSION_OPENED && !i.second->answers_within(PING_ALL_THRESHOLD);
    });

    std::vector<int> to_ping;
    for (const auto &[id, info] : m_upstreams_pool) {
        if (info->is_responsive()) {
            info->moved_connections_num = 0;
        }
        bool is_checked = std::exchange(info->is_checked, is_any_unanswered);
        if (info->state == US_SESSION_OPENED
                && (!info->answers_within(PING_THRESHOLD) || (is_any_unanswered && !is_checked))) {
            to_ping.push_back(id);
        }
    }

    for (int id : to_ping) {
        // A write may fail and close the session, so look it up each time
        if (auto i = m_upstreams_pool.find(id); i != m_upstreams_pool.end()) {
            i->second->upstream->ping();
        }
    }
}

void UpstreamMultiplexer::close_dead_sessions() {
    Millis max_silence = SILENT_SESSION_THRESHOLD + this->vpn->upstream_config.health_check_timeout;
    std::vector<int> dead;
    for (const auto &[id, info] : m_upstreams_pool) {
        if (info->state == US_SESSION_OPENED && !info->answers_within(max_silence)) {
            dead.push_back(id);
        }
    }

    // If no session answers, the endpoint is likely out of reach. That is the business of the health check.
    if (dead.empty() || !is_endpoint_alive(PING_THRESHOLD)) {
        return;
    }

    for (int id : dead) {
        log_ups(this, id, info, "Endpoint does not answer on this session while it does on others, closing it");
    }
    close_silent_upstreams(dead);
}

void UpstreamMultiplexer::close_silent_upstreams(const std::vector<int> &ids) {
    for (int id : ids) {
        if (auto i = m_upstreams_pool.find(id); i != m_upstreams_pool.end()) {
            i->second->state = US_CLOSING_SESSION;
        }
    }

    // Everything that can be repeated goes to the other sessions first
    rescue_connections();

    for (int id : ids) {
        // The handlers called above may have closed it
        if (auto i = m_upstreams_pool.find(id); i != m_upstreams_pool.end()) {
            i->second->upstream->close_session();
            close_upstream(id);
        }
    }
}

void UpstreamMultiplexer::settle_health_check_failure() {
    if (!m_health_check_failure.has_value()) {
        return;
    }

    // If the endpoint refused the check, that it answers on the same session proves nothing
    int upstream_id = m_health_check_failure->upstream_id;
    std::optional<int> refused_upstream_id;
    if (!m_health_check_failure->was_silent) {
        refused_upstream_id = upstream_id;
    }
    if (is_endpoint_alive(SILENT_SESSION_THRESHOLD, refused_upstream_id)) {
        log_ups(this, upstream_id, dbg, "Health check has failed, but endpoint answers");
        m_health_check_failure.reset();
        return;
    }

    // A session which has just opened may turn out to work
    if (select_open_upstream(SILENT_SESSION_THRESHOLD, upstream_id).has_value()
            && SteadyClock::now() - m_health_check_failure->time < SILENT_SESSION_THRESHOLD) {
        return;
    }

    VpnError error = m_health_check_failure->error;
    m_health_check_failure.reset();
    // The last thing to do here: the client is about to close the session
    this->handler.func(this->handler.arg, SERVER_EVENT_HEALTH_CHECK_ERROR, &error);
}

void UpstreamMultiplexer::handle_sleep() {
    log_mux(this, dbg, "...");

    for (auto &[_, info] : m_upstreams_pool) {
        info->upstream->handle_sleep();
    }

    log_mux(this, dbg, "Done");
}

void UpstreamMultiplexer::handle_wake() {
    log_mux(this, dbg, "...");

    this->vpn->session_openings.forget_spares();
    for (auto &[_, info] : m_upstreams_pool) {
        info->upstream->handle_wake();
    }

    log_mux(this, dbg, "Done");
}

int UpstreamMultiplexer::kex_group_nid() const {
    for (const auto &[_, info] : m_upstreams_pool) {
        if (info->state == US_SESSION_OPENED) {
            return info->upstream->kex_group_nid();
        }
    }
    return NID_undef;
}

} // namespace ag
