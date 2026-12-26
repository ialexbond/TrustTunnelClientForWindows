#pragma once

#include <cassert>
#include <optional>

#include "vpn/internal/server_upstream.h"

namespace ag {

/**
 * Extends `ServerUpstream` to make it usable by `upstream_multiplexer_t`
 */
class MultiplexableUpstream : public ServerUpstream {
public:
    MultiplexableUpstream(
            const VpnUpstreamProtocolConfig &protocol_config, int id, VpnClient *vpn, ServerHandler handler)
            : ServerUpstream(id, protocol_config)
            , m_id(id) {
        if (!ServerUpstream::init(vpn, handler)) {
            assert(0);
        }
    }

    ~MultiplexableUpstream() override = default;

    /**
     * Get total number of current connections
     */
    [[nodiscard]] virtual size_t connections_num() const = 0;

    /**
     * Create connection to peer. Result will be raised asynchronously with
     * `SERVER_EVENT_CONNECTION_OPENED` in case of success, or with `SERVER_EVENT_ERROR` in case of
     * error.
     * @param id the connection identifier
     * @param addr source and destination address pair
     * @param proto connection protocol
     * @param app_name name of the application that initiated this connection (optional)
     * @return true in case of success, false otherwise
     */
    [[nodiscard]] virtual bool open_connection(
            uint64_t id, const TunnelAddressPair *addr, int proto, std::string_view app_name) = 0;

    /**
     * Get upstream identifier
     */
    [[nodiscard]] int get_id() const {
        return m_id;
    }

    virtual void do_health_check() override {
        do_health_check(true);
    }

    virtual void do_health_check(bool need_result) = 0;

    /**
     * How long the endpoint has been silent since something that needs an answer was sent to it.
     * Has no value if nothing like that has been sent after the last received data.
     */
    [[nodiscard]] virtual std::optional<Millis> silence_duration() const {
        return std::nullopt;
    }

    /**
     * Whether anything has come from the endpoint since the session was opened. That a session has opened does not
     * tell this: what follows the TLS handshake may get lost on the way.
     */
    [[nodiscard]] virtual bool has_answered() const {
        return true;
    }

    /**
     * How much has come from the endpoint since the session was opened, the TLS handshake does not count
     */
    [[nodiscard]] virtual size_t received_bytes_num() const {
        return 0;
    }

    /**
     * Ask the endpoint for a sign of life: starts the silence unless it has already started, a reply ends it.
     * Repeated calls during the same silence have no effect.
     */
    virtual void ping() {
    }

protected:
    int m_id = 0;

private:
    void deinit() final {
    }

    uint64_t open_connection(const TunnelAddressPair *, int, std::string_view) final {
        return NON_ID;
    }
};

} // namespace ag
