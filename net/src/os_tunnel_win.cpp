#include "os_tunnel_win.h"

#include <cstdarg>
#include <utility>

#include <magic_enum/magic_enum.hpp>
#include <openssl/sha.h>

#include <WS2tcpip.h>
#include <iphlpapi.h>
#include <mstcpip.h>
#include <netioapi.h>
#include <winreg.h>
#include <winsock2.h>
#include <winternl.h>
#include <ws2ipdef.h>

#include "common/guid_utils.h"
#include "common/socket_address.h"
#include "common/utils.h"
#include "net/network_manager.h"
#include "net/os_tunnel.h"
#include "vpn/utils.h"
#include "win_tun_interface_row.h"
#include "wintun_lines.h"

// Need to link with Iphlpapi.lib and Ws2_32.lib
#pragma comment(lib, "iphlpapi.lib")
#pragma comment(lib, "ws2_32.lib")

static WINTUN_CREATE_ADAPTER_FUNC *WintunCreateAdapter;
static WINTUN_CLOSE_ADAPTER_FUNC *WintunCloseAdapter;
static WINTUN_OPEN_ADAPTER_FUNC *WintunOpenAdapter;
static WINTUN_GET_ADAPTER_LUID_FUNC *WintunGetAdapterLUID;
static WINTUN_GET_RUNNING_DRIVER_VERSION_FUNC *WintunGetRunningDriverVersion;
static WINTUN_DELETE_DRIVER_FUNC *WintunDeleteDriver;
static WINTUN_SET_LOGGER_FUNC *WintunSetLogger;
static WINTUN_START_SESSION_FUNC *WintunStartSession;
static WINTUN_END_SESSION_FUNC *WintunEndSession;
static WINTUN_GET_READ_WAIT_EVENT_FUNC *WintunGetReadWaitEvent;
static WINTUN_RECEIVE_PACKET_FUNC *WintunReceivePacket;
static WINTUN_RELEASE_RECEIVE_PACKET_FUNC *WintunReleaseReceivePacket;
static WINTUN_ALLOCATE_SEND_PACKET_FUNC *WintunAllocateSendPacket;
static WINTUN_SEND_PACKET_FUNC *WintunSendPacket;

static const ag::Logger logger("OS_TUNNEL_WIN");
static const ag::Logger wintun_logger("WINTUN");
// Never destroyed: WinTUN cleans up on a thread of its own and can still have something to say while the process ends.
static ag::WintunLines &wintun_lines = *new ag::WintunLines;

static constexpr std::string_view WINREG_INTERFACES_PATH_V4 =
        R"(SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces)";
static constexpr std::string_view WINREG_INTERFACES_PATH_V6 =
        R"(SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters\Interfaces)";

static constexpr DWORD WINTUN_RING_CAPACITY = 0x1000000; // 16 MiB
static constexpr DWORD WINTUN_RING_CAPACITY_ZEROCOPY = WINTUN_MAX_RING_CAPACITY;

struct WintunThreadParams {
    HANDLE recv_event;
    HANDLE quit_event;
    void (*read_callback)(void *arg);
    void *read_callback_arg;
};

static void CALLBACK log_wintun(WINTUN_LOGGER_LEVEL level, DWORD64 /*timestamp*/, LPCWSTR log_line) {
    std::string line = ag::utils::from_wstring(log_line);
    dbglog(wintun_logger, "{} {}", magic_enum::enum_name(level), line);
    wintun_lines.add(std::move(line));
}

static bool initialize_wintun(HMODULE wintun) {
    if (!wintun) {
        return false;
    }
#define X(name) ((*(FARPROC *) &name = GetProcAddress(wintun, #name)) == NULL)
    if (X(WintunCreateAdapter) || X(WintunCloseAdapter) || X(WintunOpenAdapter) || X(WintunGetAdapterLUID)
            || X(WintunGetRunningDriverVersion) || X(WintunDeleteDriver) || X(WintunSetLogger) || X(WintunStartSession)
            || X(WintunEndSession) || X(WintunGetReadWaitEvent) || X(WintunReceivePacket)
            || X(WintunReleaseReceivePacket) || X(WintunAllocateSendPacket) || X(WintunSendPacket))
#undef X
    {
        DWORD last_error = GetLastError();
        FreeLibrary(wintun);
        SetLastError(last_error);
        return false;
    }
    WintunSetLogger(log_wintun);
    return true;
}

static GUID uuid_v5(std::string_view uuid_namespace, std::string_view uuid_data) {
    SHA_CTX ctx;
    uint8_t hash[SHA_DIGEST_LENGTH];
    SHA1_Init(&ctx);
    SHA1_Update(&ctx, uuid_namespace.data(), uuid_namespace.size());
    SHA1_Update(&ctx, uuid_data.data(), uuid_data.size());
    SHA1_Final(hash, &ctx);
    GUID guid;
    memcpy(&guid, hash, sizeof(guid));
    guid.Data3 = (guid.Data3 & 0x0FFF) | 0x5000;
    return guid;
}

static WINTUN_ADAPTER_HANDLE create_wintun_adapter(std::string_view adapter_name, std::string_view tunnel_type) {
    std::wstring adapter_name_wide = ag::utils::to_wstring(adapter_name);
    std::wstring tunnel_type_wide = ag::utils::to_wstring(tunnel_type);
    WINTUN_ADAPTER_HANDLE adapter = WintunOpenAdapter(adapter_name_wide.c_str());
    if (!adapter) {
        dbglog(logger, "WintunOpenAdapter: {}", ag::sys::strerror(ag::sys::last_error()));
        GUID guid = uuid_v5("VpnLibsTunnels", adapter_name);
        wintun_lines.take(); // those of the attempt to open it
        adapter = WintunCreateAdapter(adapter_name_wide.c_str(), tunnel_type_wide.c_str(), &guid);
        if (!adapter) {
            errlog(logger, "WintunCreateAdapter: {}", ag::sys::strerror(ag::sys::last_error()));
            for (const std::string &line : wintun_lines.take()) {
                warnlog(logger, "WinTUN: {}", line);
            }
            return nullptr;
        }
    }
    return adapter;
}

static void WINAPI send_wintun_packet(WINTUN_SESSION_HANDLE session, std::span<const evbuffer_iovec> chunks) {
    size_t sum_chunks_len = 0;
    for (size_t i = 0; i < chunks.size();) {
        sum_chunks_len += chunks[i++].iov_len;
    }
    BYTE *packet = WintunAllocateSendPacket(session, sum_chunks_len);
    if (packet) {
        BYTE *pos = packet;
        for (size_t i = 0; i < chunks.size(); pos += chunks[i++].iov_len) {
            std::memcpy(pos, chunks[i].iov_base, chunks[i].iov_len);
        }
        WintunSendPacket(session, packet);
    } else {
        warnlog(logger, "{}", ag::sys::strerror(ag::sys::last_error()));
    }
}

static void receive_wintun_packets(std::unique_ptr<WintunThreadParams> params) {
    HANDLE wait_handles[] = {params->quit_event, params->recv_event};
    while (WaitForMultipleObjects(std::size(wait_handles), wait_handles, false, INFINITE) != WAIT_OBJECT_0) {
        params->read_callback(params->read_callback_arg);
    }
}

static uint32_t get_wintun_adapter_index(WINTUN_ADAPTER_HANDLE Adapter) {
    NET_LUID_LH interface_luid;
    WintunGetAdapterLUID(Adapter, &interface_luid);
    NET_IFINDEX if_idx = 0;
    ConvertInterfaceLuidToIndex(&interface_luid, &if_idx);
    return if_idx;
}

static WINTUN_SESSION_HANDLE create_wintun_session(const ag::CidrRange &addr_v4, const ag::CidrRange &addr_v6,
        WINTUN_ADAPTER_HANDLE adapter, DWORD ring_capacity) {
    if (!addr_v4.valid()) {
        errlog(logger, "ipv4 address not specified");
        return nullptr;
    }
    ag::SocketAddress saddr_v4{{addr_v4.get_address().begin(), addr_v4.get_address().end()}, 0};
    MIB_UNICASTIPADDRESS_ROW address_v4_row;
    InitializeUnicastIpAddressEntry(&address_v4_row);
    WintunGetAdapterLUID(adapter, &address_v4_row.InterfaceLuid);
    address_v4_row.Address.Ipv4.sin_family = AF_INET;
    address_v4_row.Address.Ipv4.sin_addr = ((sockaddr_in *) saddr_v4.c_sockaddr())->sin_addr;
    address_v4_row.DadState = IpDadStatePreferred;
    auto last_error = CreateUnicastIpAddressEntry(&address_v4_row);
    if (last_error != ERROR_SUCCESS && last_error != ERROR_OBJECT_ALREADY_EXISTS) {
        SetLastError(last_error);
        errlog(logger, "Set ipv4: {}", ag::sys::strerror(ag::sys::last_error()));
        return nullptr;
    }
    if (addr_v6.valid()) {
        ag::SocketAddress saddr_v6{{addr_v6.get_address().begin(), addr_v6.get_address().end()}, 0};
        MIB_UNICASTIPADDRESS_ROW address_v6_row;
        InitializeUnicastIpAddressEntry(&address_v6_row);
        WintunGetAdapterLUID(adapter, &address_v6_row.InterfaceLuid);
        address_v6_row.Address.Ipv6.sin6_family = AF_INET6;
        address_v6_row.Address.Ipv6.sin6_addr = ((sockaddr_in6 *) saddr_v6.c_sockaddr())->sin6_addr;
        address_v6_row.DadState = IpDadStatePreferred;
        last_error = CreateUnicastIpAddressEntry(&address_v6_row);
        if (last_error != ERROR_SUCCESS && last_error != ERROR_OBJECT_ALREADY_EXISTS) {
            SetLastError(last_error);
            warnlog(logger, "Set ipv6: {}", ag::sys::strerror(ag::sys::last_error()));
        }
    }
    WINTUN_SESSION_HANDLE session = WintunStartSession(adapter, ring_capacity);
    if (!session) {
        errlog(logger, "Init session: {}", ag::sys::strerror(ag::sys::last_error()));
        return nullptr;
    }
    return session;
}

static void close_wintun(WINTUN_SESSION_HANDLE session, WINTUN_ADAPTER_HANDLE adapter) {
    if (session) {
        WintunEndSession(session);
    }
    if (adapter) {
        WintunCloseAdapter(adapter);
    }
}

ag::VpnError ag::VpnWinTunnel::init(
        const ag::VpnOsTunnelSettings *settings, const ag::VpnWinTunnelSettings *win_settings) {
    init_settings(settings);
    init_win_settings(win_settings);

    // The untunneled-traffic block goes first, before the adapter, DNS and routes exist, so no new connection
    // can leave directly while the tunnel is being set up. It needs only constants and the settings: the index
    // passed below is unused (the TUN addresses are fixed defaults) and the routed set is a pure function of
    // the route arrays. The core's own sockets stay permitted by the self permit that the firewall object
    // installs when it is constructed. A failed install fails the connect with nothing created.
    CidrRange ipv4_address = tunnel_utils::get_address_for_index(settings->ipv4_address, 0);
    CidrRange ipv6_address = tunnel_utils::get_address_for_index(settings->ipv6_address, 0);
    std::vector<ag::CidrRange> ipv4_routes;
    std::vector<ag::CidrRange> ipv6_routes;
    ag::tunnel_utils::get_setup_routes(
            ipv4_routes, ipv6_routes, m_settings->included_routes, m_settings->excluded_routes);
    if (win_settings->block_untunneled) {
        std::vector<uint16_t> excl_ports;
        if (win_settings->block_untunneled_exclude_ports) {
            for (std::string_view port_str : utils::split_by(win_settings->block_untunneled_exclude_ports, '|')) {
                if (auto port = utils::to_integer<uint16_t>(port_str)) {
                    excl_ports.emplace_back(*port);
                }
            }
        }
        if (auto err = m_firewall.block_untunneled(ipv4_address, ipv6_address, ipv4_routes, ipv6_routes, excl_ports)) {
            errlog(logger, "Failed to block incoming: {}", err->str());
            return {-1, "Failed to block incoming"};
        }
        // The app waits for this exact line before it declares the hold; it carries no address, port or route.
        infolog(logger, "Kill switch block installed");
        // Before the adapter exists, for the same reason as the block: devices of the hotspot must not get past the
        // tunnel while it is being set up. It writes its own lines and never fails the connect.
        m_share_guard.start();
    }
    if (m_win_settings->block_ipv6) {
        if (auto error = m_firewall.block_ipv6()) {
            errlog(logger, "Failed to block IPv6: {}", error->str());
            return {-1, "Failed to block IPv6"};
        }
    }

    bool wintun_init_success = initialize_wintun(win_settings->wintun_lib);
    if (!wintun_init_success) {
        return {-1, "Unable to init wintun library"};
    }
    m_wintun_adapter = create_wintun_adapter(settings->device_name, win_settings->tunnel_type);
    if (m_wintun_adapter == nullptr) {
        return {-1, "Unable to create wintun adapter"};
    }
    m_wintun_quit_event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (m_wintun_quit_event == nullptr) {
        errlog(logger, "{}", ag::sys::strerror(ag::sys::last_error()));
        return {-1, "Unable to create wintun quit event"};
    }
    m_if_index = get_wintun_adapter_index(m_wintun_adapter);
    m_share_guard.set_tun_index(m_if_index);
    // The session gets the addresses for the real adapter index, as before the block moved to the top.
    CidrRange tun_ipv4_address = tunnel_utils::get_address_for_index(settings->ipv4_address, m_if_index);
    CidrRange tun_ipv6_address = tunnel_utils::get_address_for_index(settings->ipv6_address, m_if_index);
    m_wintun_session = create_wintun_session(tun_ipv4_address, tun_ipv6_address, m_wintun_adapter,
            win_settings->zerocopy ? WINTUN_RING_CAPACITY_ZEROCOPY : WINTUN_RING_CAPACITY);
    if (m_wintun_session == nullptr) {
        return {-1, "Unable to create wintun session"};
    }
    if (!setup_interface()) {
        errlog(logger, "setup_interface: {}", ag::sys::strerror(ag::sys::last_error()));
        return {-1, "Failed to configure the WinTun interface"};
    }
    // Windows can switch weak host send back on for the TUN mid-session (adapter link-state changes); watch the TUN's
    // own rows and switch it off again. A failure to register only loses the watcher, it is not fatal.
    stop_interface_watcher(); // a second init() must not leave a registration behind
    if (DWORD error = NotifyIpInterfaceChange(
                AF_UNSPEC, &VpnWinTunnel::on_interface_change, this, FALSE, &m_if_change_handle);
            error != NO_ERROR) {
        warnlog(logger, "Interface change watcher is not registered: error={}", (uint32_t) error);
        m_if_change_handle = nullptr;
    }
    mark_tunnel_active();
    m_system_dns_setup_success = setup_dns();
    if (!m_system_dns_setup_success) {
        errlog(logger, "setup_dns: {}", ag::sys::strerror(ag::sys::last_error()));
        return {-1, "Unable to set dns for wintun session"};
    }
    if (!setup_routes(ipv4_routes, ipv6_routes)) {
        errlog(logger, "{}", ag::sys::strerror(ag::sys::last_error()));
        return {-1, "Unable to setup routes for wintun session"};
    }
    return {};
}

bool ag::VpnWinTunnel::setup_interface() {
    MIB_IPINTERFACE_ROW row{};
    row.InterfaceIndex = m_if_index;
    // set mtu for ipv4 and ipv6
    row.Family = AF_INET;
    if (DWORD error = GetIpInterfaceEntry(&row); error != ERROR_SUCCESS) {
        SetLastError(error);
        return false;
    }
    apply_tun_interface_row_settings(row, m_settings->mtu);
    if (DWORD error = SetIpInterfaceEntry(&row); error != ERROR_SUCCESS) {
        SetLastError(error);
        return false;
    }
    row.Family = AF_INET6;
    if (DWORD error = GetIpInterfaceEntry(&row); error == ERROR_SUCCESS) {
        // Has to be set separately for IPv6 -- not redundant.
        apply_tun_interface_row_settings(row, m_settings->mtu);
        error = SetIpInterfaceEntry(&row);
        if (error != ERROR_SUCCESS) {
            SetLastError(error);
            return false;
        }
    }
    return true;
}

bool ag::VpnWinTunnel::takes_foreign_ipv6() const {
    MIB_IPINTERFACE_ROW row{};
    row.Family = AF_INET6;
    row.InterfaceIndex = m_if_index;
    return GetIpInterfaceEntry(&row) == NO_ERROR && tun_row_needs_weak_host_reset(row);
}

void NETIOAPI_API_ ag::VpnWinTunnel::on_interface_change(
        PVOID ctx, PMIB_IPINTERFACE_ROW row, MIB_NOTIFICATION_TYPE type) {
    auto *self = (VpnWinTunnel *) ctx;
    if (self == nullptr || row == nullptr || type == MibInitialNotification || type == MibDeleteInstance) {
        return;
    }
    // Only the TUN's own interface is ever read for writing.
    if (row->InterfaceIndex != self->m_if_index) {
        return;
    }
    self->reassert_weak_host_send(row->Family);
}

void ag::VpnWinTunnel::stop_interface_watcher() {
    // Waits for a running callback, so it must not be called from one. It runs before anything the callback reads
    // (the index, the MTU in the settings, the budget) is released.
    if (m_if_change_handle != nullptr) {
        CancelMibChangeNotify2(m_if_change_handle);
        m_if_change_handle = nullptr;
    }
}

void ag::VpnWinTunnel::reassert_weak_host_send(ADDRESS_FAMILY family) {
    if (family != AF_INET && family != AF_INET6) {
        return;
    }
    // The notification row carries only the index and family: read the current state before deciding. Our own write
    // raises another notification; it then sees weak host send already off and stops, so there is no feedback loop.
    MIB_IPINTERFACE_ROW current{};
    current.Family = family;
    current.InterfaceIndex = m_if_index;
    if (GetIpInterfaceEntry(&current) != NO_ERROR || !tun_row_needs_weak_host_reset(current)) {
        return;
    }
    ReassertBudget::TakeResult taken;
    {
        std::scoped_lock lock(m_reassert_mutex);
        taken = m_reassert_budget.try_take(std::chrono::steady_clock::now());
    }
    if (taken == ReassertBudget::TakeResult::REFUSED_FIRST) {
        // Another program keeps turning it on; stop fighting for the rest of the window instead of spinning.
        warnlog(logger, "TUN weak host send keeps coming back; re-asserts paused for this minute");
    }
    if (taken != ReassertBudget::TakeResult::ALLOWED) {
        return;
    }
    apply_tun_interface_row_settings(current, m_settings->mtu);
    if (DWORD error = SetIpInterfaceEntry(&current); error != NO_ERROR) {
        // The budget bounds this line to ten per minute.
        warnlog(logger, "TUN weak host send could not be switched off again: error={}", (uint32_t) error);
        return;
    }
    uint64_t count = ++m_weak_host_resets;
    infolog(logger, "TUN weak host send was switched back on; switched it off again (count={})", count);
}

static DWORD set_dns_via_registry(std::string_view dns_list, std::string_view if_guid, bool ipv6 = false) {
    HKEY current_key{};
    DWORD error = ERROR_SUCCESS;
    std::string_view interfaces_path = ipv6 ? WINREG_INTERFACES_PATH_V6 : WINREG_INTERFACES_PATH_V4;
    error = RegOpenKeyExA(HKEY_LOCAL_MACHINE, interfaces_path.data(), 0, KEY_ALL_ACCESS, &current_key);
    if (error == ERROR_SUCCESS) {
        error = RegSetKeyValueA(current_key, if_guid.data(), "NameServer", REG_SZ, dns_list.data(), dns_list.size());
        RegCloseKey(current_key);
    }
    return error;
}

static IP_ADDRESS_PREFIX ip_address_prefix_from_cidr_range(const ag::CidrRange &route) {
    IP_ADDRESS_PREFIX value{};
    ag::SocketAddress addr({route.get_address().data(), route.get_address().size()}, 0);
    std::memcpy(&value.Prefix, addr.c_storage(), sizeof(SOCKADDR_INET));
    value.PrefixLength = route.get_prefix_len();
    return value;
}

static bool add_adapter_route(const ag::CidrRange &route, uint32_t if_index) {
    MIB_IPFORWARD_ROW2 row{};
    InitializeIpForwardEntry(&row);

    row.DestinationPrefix = ip_address_prefix_from_cidr_range(route);
    row.InterfaceIndex = if_index;
    row.Metric = 0;
    row.Protocol = MIB_IPPROTO_NETMGMT;

    DWORD error = CreateIpForwardEntry2(&row);
    if (error != ERROR_SUCCESS) {
        errlog(logger, "Cannot create route {}: {} ({})", route.to_string(), ag::sys::strerror(error), error);
        SetLastError(error);
        return false;
    }
    return true;
}

bool ag::VpnWinTunnel::setup_dns() {
    std::string dns_nameserver_list_v4;
    std::string dns_nameserver_list_v6;
    ag::tunnel_utils::get_setup_dns(dns_nameserver_list_v4, dns_nameserver_list_v6, m_settings->dns_servers);

    NET_LUID_LH interface_luid;
    WintunGetAdapterLUID(m_wintun_adapter, &interface_luid);
    GUID interface_guid;
    DWORD error = ConvertInterfaceLuidToGuid(&interface_luid, &interface_guid);
    if (error != ERROR_SUCCESS) {
        SetLastError(error);
        return false;
    }
    auto str_if_guid = guid_to_string(interface_guid);
    if (error = set_dns_via_registry(dns_nameserver_list_v4, str_if_guid, false); error != ERROR_SUCCESS) {
        SetLastError(error);
        return false;
    }
    if (error = set_dns_via_registry(dns_nameserver_list_v6, str_if_guid, true); error != ERROR_SUCCESS) {
        SetLastError(error);
        return false;
    }

    std::vector<ag::SocketAddress> dns_servers;
    dns_servers.reserve(m_settings->dns_servers.size);
    for (size_t i = 0; i != m_settings->dns_servers.size; i++) {
        dns_servers.emplace_back(ag::SocketAddress(m_settings->dns_servers.data[i]));
    }

    std::vector<ag::CidrRange> ipv4_routes;
    std::vector<ag::CidrRange> ipv6_routes;
    ag::tunnel_utils::get_setup_routes(
            ipv4_routes, ipv6_routes, m_settings->included_routes, m_settings->excluded_routes);

    // Add adapter DNS addresses to the list of destinations to restrict DNS traffic to,
    // to make sure that they are accessible even if not explicitly in the "included_routes" list.
    for (const ag::SocketAddress &dns_server : dns_servers) {
        std::vector<CidrRange> *routes;
        if (dns_server.is_ipv4()) {
            routes = &ipv4_routes;
        } else if (dns_server.is_ipv6()) {
            routes = &ipv6_routes;
        } else {
            continue;
        }
        routes->emplace_back(dns_server.addr(), dns_server.addr().size() * CHAR_BIT);
    }

    if (auto error = m_firewall.restrict_dns_to(ipv4_routes, ipv6_routes)) {
        errlog(logger, "Failed to restrict DNS traffic: {}", error->str());
        return false;
    }
    if (m_win_settings->block_outside_dns && !dns_servers.empty()) {
        m_dns_guard.start(interface_luid.Value);
    }

    for (const ag::SocketAddress &dns_server : dns_servers) {
        ag::CidrRange route{dns_server.addr(), dns_server.addr().length() * CHAR_BIT};
        if (!add_adapter_route(route, m_if_index)) {
            return false;
        }
    }

    return true;
}

bool ag::VpnWinTunnel::setup_routes(std::span<const CidrRange> ipv4_routes, std::span<const CidrRange> ipv6_routes) {
    for (auto &route : ipv4_routes) {
        if (!add_adapter_route(route, m_if_index)) {
            auto splitted = route.split();
            if (!splitted || !add_adapter_route(splitted->first, m_if_index)
                    || !add_adapter_route(splitted->second, m_if_index)) {
                return false;
            }
        }
    }

    if (MIB_IPINTERFACE_ROW row{.Family = AF_INET6, .InterfaceIndex = m_if_index};
            ERROR_SUCCESS == GetIpInterfaceEntry(&row)) {
        for (auto &route : ipv6_routes) {
            if (!add_adapter_route(route, m_if_index)) {
                auto splitted = route.split();
                if (!splitted || !add_adapter_route(splitted->first, m_if_index)
                        || !add_adapter_route(splitted->second, m_if_index)) {
                    return false;
                }
            }
        }
    }
    return true;
}

void ag::VpnWinTunnel::deinit() {
    stop_recv_packets(); // for case when it wasn't called manually
    stop_interface_watcher(); // before the adapter is closed
    close_wintun(m_wintun_session, m_wintun_adapter);
    m_wintun_session = nullptr;
    m_wintun_adapter = nullptr;
    m_system_dns_setup_success = false;
    clear_tunnel_active();
}

evutil_socket_t ag::VpnWinTunnel::get_fd() {
    return EVUTIL_INVALID_SOCKET;
}

std::string ag::VpnWinTunnel::get_name() {
    char buf[IF_NAMESIZE + 1] = "";
    char *res = if_indextoname(m_if_index, buf);
    return res ? res : "";
}

bool ag::VpnWinTunnel::get_system_dns_setup_success() const {
    return m_system_dns_setup_success;
}

std::optional<ag::VpnPacket> ag::VpnWinTunnel::recv_packet() {
    DWORD size;
    BYTE *data = WintunReceivePacket(m_wintun_session, &size);
    if (data == nullptr) {
        if (DWORD last_error = GetLastError(); last_error != ERROR_NO_MORE_ITEMS) {
            warnlog(logger, "WintunReceivePacket(): ({}) {}", last_error, ag::sys::strerror(last_error));
        }
        return std::nullopt;
    }
    if (m_win_settings->zerocopy) {
        return VpnPacket{
                .data = (uint8_t *) data,
                .size = (size_t) size,
                .destructor =
                        [](void *arg, uint8_t *data) {
                            WintunReleaseReceivePacket((WINTUN_SESSION_HANDLE) arg, data);
                        },
                .destructor_arg = m_wintun_session,
        };
    }
    VpnPacket packet{
            .data = (uint8_t *) std::malloc(size),
            .size = (size_t) size,
            .destructor =
                    [](void *, uint8_t *data) {
                        std::free(data);
                    },
    };
    std::memcpy(packet.data, data, packet.size);
    WintunReleaseReceivePacket(m_wintun_session, data);
    return packet;
}

void ag::VpnWinTunnel::start_recv_packets(void (*read_callback)(void *arg), void *read_callback_arg) {
    ResetEvent(m_wintun_quit_event);
    std::unique_ptr<WintunThreadParams> pass_params(new WintunThreadParams{
            WintunGetReadWaitEvent(m_wintun_session), m_wintun_quit_event, read_callback, read_callback_arg});
    m_recv_thread_handle = std::make_unique<std::thread>(receive_wintun_packets, std::move(pass_params));
}

void ag::VpnWinTunnel::send_packet(std::span<const evbuffer_iovec> chunks) {
    send_wintun_packet(m_wintun_session, chunks);
}

void ag::VpnWinTunnel::stop_recv_packets() {
    if (m_recv_thread_handle) {
        dbglog(logger, "Stopping receiving packets");
        SetEvent(m_wintun_quit_event);
        m_recv_thread_handle->join();
        m_recv_thread_handle.reset();
        dbglog(logger, "Stopped receiving packets");
    }
}
ag::VpnWinTunnel::~VpnWinTunnel() {
    stop_interface_watcher(); // also when init() failed after the registration
    close_wintun(m_wintun_session, m_wintun_adapter);
    clear_tunnel_active();
    CloseHandle(m_wintun_quit_event);
    m_share_guard.stop(); // last: until here a device's packets have no way past the tunnel
}

void *ag::vpn_win_tunnel_create(ag::VpnOsTunnelSettings *settings, ag::VpnWinTunnelSettings *win_settings) {
    auto *tunnel = new ag::VpnWinTunnel{};
    auto res = tunnel->init(settings, win_settings);
    if (res.code != 0) {
        dbglog(logger, "Error initializing tunnel: {}", res.text ? res.text : "(null)");
        delete tunnel;
        return nullptr;
    }
    return tunnel;
}

void ag::vpn_win_tunnel_destroy(void *win_tunnel) {
    delete (VpnWinTunnel *) win_tunnel;
}

static bool protect_with_bind(evutil_socket_t fd, const ag::SocketAddress *addr, uint32_t bound_if) {
    SOCKADDR_INET source_best{};
    MIB_IPFORWARD_ROW2 row{};

    if (int error = GetBestRoute2(
                nullptr, bound_if, nullptr, (const SOCKADDR_INET *) addr->c_storage(), 0, &row, &source_best);
            error != ERROR_SUCCESS) {
        dbglog(logger, "GetBestRoute2(): {}", ag::sys::strerror(error));
        return false;
    }

    ag::SocketAddress src_best((sockaddr *) &source_best);
    if (0 != bind(fd, src_best.c_sockaddr(), src_best.c_socklen())) {
        dbglog(logger, "Failed to bind socket to interface: {}", ag::sys::strerror(WSAGetLastError()));
        return false;
    }

    return true;
}

static bool protect_with_unicast_if(evutil_socket_t fd, const ag::SocketAddress *addr, uint32_t bound_if) {
    if (addr->is_ipv4()) {
        // WinSock expects IPv4 address in network byte order
        bound_if = htonl(bound_if);
        if (0 != setsockopt(fd, IPPROTO_IP, IP_UNICAST_IF, (char *) &bound_if, sizeof(bound_if))) {
            dbglog(logger, "setsockopt(IP_UNICAST_IF): {}", ag::sys::strerror(WSAGetLastError()));
            return false;
        }
    } else if (addr->is_ipv6()) {
        // IPV6_UNICAST_IF is 32-bit int in host byte order
        if (0 != setsockopt(fd, IPPROTO_IPV6, IPV6_UNICAST_IF, (char *) &bound_if, sizeof(bound_if))) {
            dbglog(logger, "setsockopt(IPV6_UNICAST_IF): {}", ag::sys::strerror(WSAGetLastError()));
            return false;
        }
    } else {
        dbglog(logger, "Unexpected address family: {}", addr->c_storage()->sa_family);
        return false;
    }
    return true;
}

bool ag::vpn_win_socket_protect(evutil_socket_t fd, const sockaddr *addr) {
    uint32_t bound_if = vpn_network_manager_get_outbound_interface();
    if (bound_if == 0) {
        return !vpn_network_manager_get_tunnel_active();
    }

    ag::SocketAddress sa(addr);
    const bool bind_protect_success = protect_with_bind(fd, &sa, bound_if);
    const bool unicast_protect_success = protect_with_unicast_if(fd, &sa, bound_if);
    if (!bind_protect_success && !unicast_protect_success) {
        warnlog(logger, "Failed to protect socket");
        return false;
    }

    return true;
}
