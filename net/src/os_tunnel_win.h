#pragma once

#include <atomic>
#include <cstdint>
#include <list>
#include <mutex>

#include <wintun.h>

#include "net/os_tunnel.h"
#include "vpn/utils.h"

#include "common/wfp_firewall.h"
#include "win_dns_guard.h"
#include "win_share_guard.h"
#include "win_tun_interface_row.h"

namespace ag {

class VpnWinTunnel : public ag::VpnOsTunnel {
public:
    VpnError init(const VpnOsTunnelSettings *settings, const VpnWinTunnelSettings *win_settings) override;
    void start_recv_packets(void (*read_callback)(void *arg), void *read_callback_arg) override;
    void stop_recv_packets() override;
    void send_packet(std::span<const evbuffer_iovec> chunks) override;
    std::optional<VpnPacket> recv_packet() override;
    void deinit() override;
    /** Return EVUTIL_INVALID_SOCKET */
    evutil_socket_t get_fd() override;
    std::string get_name() override;
    bool get_system_dns_setup_success() const override;
    bool takes_foreign_ipv6() const override;

    VpnWinTunnel() = default;
    ~VpnWinTunnel() override;

    VpnWinTunnel(const VpnWinTunnel &) = delete;
    VpnWinTunnel &operator=(const VpnWinTunnel &) = delete;

    VpnWinTunnel(VpnWinTunnel &&) = delete;
    VpnWinTunnel &operator=(VpnWinTunnel &&) = delete;

private:
    void init_win_settings(const VpnWinTunnelSettings *win_settings) {
        m_win_settings.reset(vpn_win_tunnel_settings_clone(win_settings));
    }
    bool setup_interface();
    bool setup_dns();
    bool setup_routes(std::span<const CidrRange> v4, std::span<const CidrRange> v6);
    /**
     * Called by Windows on a system thread when any interface row changes. Switches weak host send off again when it
     * comes back on the TUN's own row; never touches any other interface.
     */
    static void NETIOAPI_API_ on_interface_change(PVOID ctx, PMIB_IPINTERFACE_ROW row, MIB_NOTIFICATION_TYPE type);
    void reassert_weak_host_send(ADDRESS_FAMILY family);
    void stop_interface_watcher();
    DeclPtr<VpnWinTunnelSettings, &vpn_win_tunnel_settings_destroy> m_win_settings;

    WINTUN_ADAPTER_HANDLE m_wintun_adapter{nullptr};
    WINTUN_SESSION_HANDLE m_wintun_session{nullptr};
    HANDLE m_wintun_quit_event{nullptr};
    std::unique_ptr<std::thread> m_recv_thread_handle{};

    WfpFirewall m_firewall{L"AdGuard VPN"};
    WinDnsGuard m_dns_guard;
    // The destructor stops it before the firewall object goes: its permit never outlives the block it is made for.
    WinShareGuard m_share_guard;

    // Watcher of the TUN's interface rows. m_if_index and the MTU are fixed after init(); the budget is shared with the
    // system callback thread and guarded by the mutex.
    HANDLE m_if_change_handle{nullptr};
    std::mutex m_reassert_mutex;
    ReassertBudget m_reassert_budget;
    std::atomic<uint64_t> m_weak_host_resets{0};
};

} // namespace ag
