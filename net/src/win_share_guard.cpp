#include "win_share_guard.h"

#include <iterator>
#include <system_error>
#include <utility>

#include "common/guid_utils.h"
#include "common/logger.h"

static const ag::Logger logger("SHARE_GUARD");

static constexpr const wchar_t *EVENT_VARIABLE = L"TT_SHARE_GUARD_EVENT";

// The library waits without a limit for another program's transaction. The guard must not: the connect and the
// disconnect can stand behind it.
static constexpr uint32_t TRANSACTION_WAIT_MS = 2000;

// Not constant, because Windows takes a pointer to a changeable text. Nobody changes it.
static wchar_t display_name[] = L"TrustTunnel hotspot sharing";

// The switches below have no default, so the compiler can name a value that was forgotten. The zero key or type behind
// them is refused by Windows, which makes a failed guard and not a silent hole.

static GUID layer_key(ag::ShareGuardLayer layer) {
    switch (layer) {
    case ag::ShareGuardLayer::FORWARD_V4:
        return FWPM_LAYER_IPFORWARD_V4;
    case ag::ShareGuardLayer::FORWARD_V6:
        return FWPM_LAYER_IPFORWARD_V6;
    case ag::ShareGuardLayer::ACCEPT_V4:
        return FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4;
    }
    return {};
}

static FWPM_FILTER_CONDITION0 make_condition(
        const ag::ShareGuardCondition &condition, std::list<FWP_V4_ADDR_AND_MASK> &ranges) {
    FWPM_FILTER_CONDITION0 out{};
    out.matchType = condition.equal ? FWP_MATCH_EQUAL : FWP_MATCH_NOT_EQUAL;
    switch (condition.field) {
    case ag::ShareGuardField::SOURCE_INTERFACE:
        out.fieldKey = FWPM_CONDITION_SOURCE_INTERFACE_INDEX;
        out.conditionValue.type = FWP_UINT32;
        out.conditionValue.uint32 = condition.value;
        break;
    case ag::ShareGuardField::DESTINATION_INTERFACE:
        out.fieldKey = FWPM_CONDITION_DESTINATION_INTERFACE_INDEX;
        out.conditionValue.type = FWP_UINT32;
        out.conditionValue.uint32 = condition.value;
        break;
    case ag::ShareGuardField::PROTOCOL:
        out.fieldKey = FWPM_CONDITION_IP_PROTOCOL;
        out.conditionValue.type = FWP_UINT8;
        out.conditionValue.uint8 = (UINT8) condition.value;
        break;
    case ag::ShareGuardField::LOCAL_PORT:
        out.fieldKey = FWPM_CONDITION_IP_LOCAL_PORT;
        out.conditionValue.type = FWP_UINT16;
        out.conditionValue.uint16 = (UINT16) condition.value;
        break;
    case ag::ShareGuardField::LOCAL_ADDRESS:
    case ag::ShareGuardField::REMOTE_ADDRESS:
        out.fieldKey = condition.field == ag::ShareGuardField::LOCAL_ADDRESS ? FWPM_CONDITION_IP_LOCAL_ADDRESS
                                                                             : FWPM_CONDITION_IP_REMOTE_ADDRESS;
        ranges.push_back({.addr = condition.value, .mask = condition.mask});
        out.conditionValue.type = FWP_V4_ADDR_MASK;
        out.conditionValue.v4AddrMask = &ranges.back();
        break;
    }
    return out;
}

ag::ShareGuardFilter::ShareGuardFilter(const ShareGuardRule &rule, const GUID &sublayer) {
    for (const ShareGuardCondition &condition : rule.conditions) {
        conditions.push_back(make_condition(condition, ranges));
    }
    filter.displayData.name = display_name;
    filter.layerKey = layer_key(rule.layer);
    filter.subLayerKey = sublayer;
    filter.weight.type = FWP_EMPTY; // Windows orders them itself: no two of our filters see the same packet
    filter.numFilterConditions = (UINT32) conditions.size();
    filter.filterCondition = conditions.data();
    switch (rule.verdict) {
    case ShareGuardVerdict::BLOCK: // final without any flag
        filter.action.type = FWP_ACTION_BLOCK;
        filter.flags = FWPM_FILTER_FLAG_NONE;
        break;
    case ShareGuardVerdict::HARD_PERMIT:
        filter.action.type = FWP_ACTION_PERMIT;
        filter.flags = FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT;
        break;
    }
}

/** Adds both sublayers inside the caller's transaction. */
static DWORD add_sublayers(HANDLE engine, const ag::ShareGuardSublayers &sublayers) {
    for (ag::ShareGuardVerdict verdict : {ag::ShareGuardVerdict::BLOCK, ag::ShareGuardVerdict::HARD_PERMIT}) {
        FWPM_SUBLAYER0 sublayer{};
        sublayer.subLayerKey = sublayers.of(verdict);
        sublayer.displayData.name = display_name;
        sublayer.weight = ag::share_guard_sublayer_weight(verdict);
        if (DWORD error = FwpmSubLayerAdd0(engine, &sublayer, nullptr); error != ERROR_SUCCESS) {
            return error;
        }
    }
    return ERROR_SUCCESS;
}

/** Adds the filters for this tunnel index inside the caller's transaction. */
static DWORD add_filters(HANDLE engine, const ag::ShareGuardSublayers &sublayers, uint32_t tun_index,
        std::vector<uint64_t> &ids) {
    for (const ag::ShareGuardRule &rule : ag::share_guard_rules(tun_index)) {
        const ag::ShareGuardFilter made{rule, sublayers.of(rule.verdict)};
        UINT64 id = 0;
        if (DWORD error = FwpmFilterAdd0(engine, &made.filter, nullptr, &id); error != ERROR_SUCCESS) {
            return error;
        }
        ids.push_back(id);
    }
    return ERROR_SUCCESS;
}

ag::WinShareGuard::~WinShareGuard() {
    stop();
}

void ag::WinShareGuard::start() {
    if (m_signal != nullptr) {
        return; // a second init() of the same tunnel object; set_tun_index() brings the new index
    }
    // No variable means an app that does not share. A foreign name is not opened, and it is not worth a line: the app
    // ends its wait for the armed guard by itself.
    wchar_t name[128];
    DWORD length = GetEnvironmentVariableW(EVENT_VARIABLE, name, (DWORD) std::size(name));
    if (length == 0 || length >= std::size(name) || !is_share_guard_event_name({name, length})) {
        return;
    }
    m_signal = OpenEventW(SYNCHRONIZE, FALSE, name);
    if (m_signal == nullptr) {
        DWORD error = GetLastError();
        std::scoped_lock lock(m_mutex);
        report(error);
        return;
    }
    m_quit = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (m_quit == nullptr) {
        DWORD error = GetLastError();
        CloseHandle(m_signal);
        m_signal = nullptr;
        std::scoped_lock lock(m_mutex);
        report(error);
        return;
    }
    // Sharing went on while the core was down (a reconnect, a server switch). The filters have to stand before the
    // adapter is made, so this is not left to the thread.
    if (WaitForSingleObject(m_signal, 0) == WAIT_OBJECT_0) {
        std::scoped_lock lock(m_mutex);
        apply(true);
    }
    try {
        m_thread = std::thread(&WinShareGuard::run, this);
    } catch (const std::system_error &e) {
        // Without the thread nobody would take the filters away when the app stops sharing.
        stop();
        std::scoped_lock lock(m_mutex);
        report((DWORD) e.code().value());
    }
}

void ag::WinShareGuard::set_tun_index(uint32_t index) {
    std::scoped_lock lock(m_mutex);
    m_tun_index = index;
    if (m_engine != nullptr) {
        apply(true); // at once: until then the devices are blocked
    }
}

void ag::WinShareGuard::stop() {
    if (m_quit != nullptr) {
        SetEvent(m_quit);
    }
    if (m_thread.joinable()) {
        m_thread.join(); // without the mutex, the thread may be waiting for it
    }
    {
        std::scoped_lock lock(m_mutex);
        apply(false);
    }
    for (HANDLE *event : {&m_signal, &m_quit}) {
        if (*event != nullptr) {
            CloseHandle(*event);
            *event = nullptr;
        }
    }
}

void ag::WinShareGuard::run() {
    const HANDLE quit_or_signal[] = {m_quit, m_signal};
    while (true) {
        uint32_t wait_ms = 0;
        {
            std::scoped_lock lock(m_mutex);
            wait_ms = share_guard_wait_ms(m_engine != nullptr, !m_failures.empty());
        }
        DWORD woke = wait_ms == SHARE_GUARD_NO_LIMIT
                ? WaitForMultipleObjects((DWORD) std::size(quit_or_signal), quit_or_signal, FALSE, INFINITE)
                : WaitForSingleObject(m_quit, wait_ms);
        if (woke == WAIT_OBJECT_0) {
            return;
        }
        DWORD signal = woke == WAIT_FAILED ? WAIT_FAILED : WaitForSingleObject(m_signal, 0);
        DWORD error = signal == WAIT_FAILED ? GetLastError() : ERROR_SUCCESS;
        std::scoped_lock lock(m_mutex);
        if (signal == WAIT_FAILED) {
            report(error); // the filters stay as they are until stop()
            return;
        }
        apply(signal == WAIT_OBJECT_0);
    }
}

void ag::WinShareGuard::apply(bool wanted) {
    const bool failed_before = !m_failures.empty();
    const ShareGuardAction action = plan_share_guard(m_engine != nullptr, m_armed_index, wanted, m_tun_index);
    DWORD error = ERROR_SUCCESS;
    switch (action) {
    case ShareGuardAction::NONE:
        break;
    case ShareGuardAction::ARM:
        error = arm();
        break;
    case ShareGuardAction::REARM:
        error = rearm();
        break;
    case ShareGuardAction::RELEASE:
        error = release();
        break;
    }
    if (error != ERROR_SUCCESS) {
        report(error);
        return;
    }
    m_failures.clear();
    // The app waits for these exact texts. An ordinary change of the tunnel index is not news to it; filters that stand
    // as wanted after a failure are.
    if (action == ShareGuardAction::RELEASE) {
        infolog(logger, "Share guard released");
    } else if (m_engine != nullptr && (action == ShareGuardAction::ARM || failed_before)) {
        infolog(logger, "Share guard armed");
    }
}

DWORD ag::WinShareGuard::arm() {
    FWPM_SESSION0 session{};
    session.flags = FWPM_SESSION_FLAG_DYNAMIC; // Windows removes everything of this session when the process ends
    session.txnWaitTimeoutInMSec = TRANSACTION_WAIT_MS;
    HANDLE engine = nullptr;
    if (DWORD error = FwpmEngineOpen0(nullptr, RPC_C_AUTHN_WINNT, nullptr, &session, &engine);
            error != ERROR_SUCCESS) {
        return error;
    }

    const ShareGuardSublayers sublayers{.block = random_guid(), .permit = random_guid()};
    std::vector<uint64_t> ids;
    DWORD error = FwpmTransactionBegin0(engine, 0);
    if (error == ERROR_SUCCESS) {
        error = add_sublayers(engine, sublayers);
        if (error == ERROR_SUCCESS) {
            error = add_filters(engine, sublayers, m_tun_index, ids);
        }
        if (error == ERROR_SUCCESS) {
            error = FwpmTransactionCommit0(engine);
        }
        if (error != ERROR_SUCCESS) {
            FwpmTransactionAbort0(engine);
        }
    }
    if (error != ERROR_SUCCESS) {
        FwpmEngineClose0(engine);
        return error;
    }

    m_engine = engine;
    m_sublayers = sublayers;
    m_filter_ids = std::move(ids);
    m_armed_index = m_tun_index;
    return ERROR_SUCCESS;
}

/**
 * At an error the old filters stay in force, as long as Windows keeps the session: to close it here would let the devices
 * out past the tunnel.
 */
DWORD ag::WinShareGuard::rearm() {
    if (DWORD error = FwpmTransactionBegin0(m_engine, 0); error != ERROR_SUCCESS) {
        return error;
    }
    std::vector<uint64_t> ids;
    DWORD error = add_filters(m_engine, m_sublayers, m_tun_index, ids);
    for (auto it = m_filter_ids.begin(); error == ERROR_SUCCESS && it != m_filter_ids.end(); ++it) {
        error = FwpmFilterDeleteById0(m_engine, *it);
    }
    if (error == ERROR_SUCCESS) {
        error = FwpmTransactionCommit0(m_engine);
    }
    if (error != ERROR_SUCCESS) {
        FwpmTransactionAbort0(m_engine);
        return error;
    }
    m_filter_ids = std::move(ids);
    m_armed_index = m_tun_index;
    return ERROR_SUCCESS;
}

DWORD ag::WinShareGuard::release() {
    // Ends the session, and with it the sublayers and every filter. The handle is worth nothing afterwards either way.
    DWORD error = FwpmEngineClose0(m_engine);
    m_engine = nullptr;
    m_sublayers = {};
    m_filter_ids.clear();
    m_armed_index = 0;
    return error;
}

/** The caller holds the mutex. */
void ag::WinShareGuard::report(DWORD code) {
    if (note_share_guard_failure(m_failures, code)) {
        warnlog(logger, "Share guard failed: code={}", code);
    }
}
