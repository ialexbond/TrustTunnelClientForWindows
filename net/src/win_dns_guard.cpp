#include "win_dns_guard.h"

#include <iterator>
#include <string>
#include <utility>

#include "common/guid_utils.h"
#include "common/logger.h"

static const ag::Logger logger("DNS_GUARD");

static constexpr uint16_t DNS_PORT = 53;

// The connect stands behind it, and without a limit it would wait for another program's transaction forever.
static constexpr uint32_t TRANSACTION_WAIT_MS = 2000;

// Not constant, because Windows takes a pointer to a changeable text. Nobody changes it.
static wchar_t display_name[] = L"TrustTunnel DNS inside the tunnel";

ag::DnsGuardFilter::DnsGuardFilter(
        DnsGuardRule rule, const GUID &layer, const GUID &sublayer, FWP_BYTE_BLOB *app_id, uint64_t luid)
        : luid{luid} {
    FWPM_FILTER_CONDITION0 program{.fieldKey = FWPM_CONDITION_ALE_APP_ID, .matchType = FWP_MATCH_EQUAL};
    program.conditionValue.type = FWP_BYTE_BLOB_TYPE;
    program.conditionValue.byteBlob = app_id;
    conditions.push_back(program);

    FWPM_FILTER_CONDITION0 port{.fieldKey = FWPM_CONDITION_IP_REMOTE_PORT, .matchType = FWP_MATCH_EQUAL};
    port.conditionValue.type = FWP_UINT16;
    port.conditionValue.uint16 = DNS_PORT;
    conditions.push_back(port);

    switch (rule) {
    case DnsGuardRule::PERMIT_LOOPBACK: {
        FWPM_FILTER_CONDITION0 flags{.fieldKey = FWPM_CONDITION_FLAGS, .matchType = FWP_MATCH_FLAGS_ALL_SET};
        flags.conditionValue.type = FWP_UINT32;
        flags.conditionValue.uint32 = FWP_CONDITION_FLAG_IS_LOOPBACK;
        conditions.push_back(flags);
        break;
    }
    case DnsGuardRule::PERMIT_TUNNEL: {
        FWPM_FILTER_CONDITION0 adapter{
                .fieldKey = FWPM_CONDITION_IP_LOCAL_INTERFACE, .matchType = FWP_MATCH_EQUAL};
        adapter.conditionValue.type = FWP_UINT64;
        adapter.conditionValue.uint64 = &this->luid;
        conditions.push_back(adapter);
        break;
    }
    case DnsGuardRule::BLOCK:
        break;
    }

    filter.displayData.name = display_name;
    filter.layerKey = layer;
    filter.subLayerKey = sublayer;
    // Within a sublayer the first match in the order of the weights decides
    filter.weight.type = FWP_UINT8;
    filter.weight.uint8 = rule == DnsGuardRule::BLOCK ? 1 : 2;
    filter.numFilterConditions = (UINT32) conditions.size();
    filter.filterCondition = conditions.data();
    filter.action.type = rule == DnsGuardRule::BLOCK ? FWP_ACTION_BLOCK : FWP_ACTION_PERMIT;
}

std::vector<std::pair<ag::DnsGuardRule, GUID>> ag::dns_guard_rules() {
    std::vector<std::pair<DnsGuardRule, GUID>> rules;
    for (const GUID &layer : {FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWPM_LAYER_ALE_AUTH_CONNECT_V6}) {
        for (DnsGuardRule rule : {DnsGuardRule::PERMIT_LOOPBACK, DnsGuardRule::PERMIT_TUNNEL, DnsGuardRule::BLOCK}) {
            rules.emplace_back(rule, layer);
        }
    }
    return rules;
}

FWP_BYTE_BLOB *ag::dns_guard_app_id() {
    wchar_t folder[MAX_PATH];
    UINT length = GetSystemDirectoryW(folder, (UINT) std::size(folder));
    if (length == 0 || length >= std::size(folder)) {
        return nullptr;
    }
    std::wstring path = std::wstring{folder, length} + L"\\svchost.exe";
    FWP_BYTE_BLOB *app_id = nullptr;
    if (DWORD error = FwpmGetAppIdFromFileName0(path.c_str(), &app_id); error != ERROR_SUCCESS) {
        SetLastError(error);
        return nullptr;
    }
    return app_id;
}

ag::WinDnsGuard::~WinDnsGuard() {
    stop();
}

void ag::WinDnsGuard::start(uint64_t luid) {
    stop();
    if (DWORD error = arm(luid); error != ERROR_SUCCESS) {
        warnlog(logger, "DNS guard failed: code={}", error);
        return;
    }
    infolog(logger, "DNS guard armed");
}

void ag::WinDnsGuard::stop() {
    if (m_engine != nullptr) {
        FwpmEngineClose0(m_engine); // takes the sublayer and every filter with it
        m_engine = nullptr;
    }
}

DWORD ag::WinDnsGuard::arm(uint64_t luid) {
    FWP_BYTE_BLOB *app_id = dns_guard_app_id();
    if (app_id == nullptr) {
        return GetLastError();
    }

    FWPM_SESSION0 session{};
    session.flags = FWPM_SESSION_FLAG_DYNAMIC; // Windows removes everything of this session when the process ends
    session.txnWaitTimeoutInMSec = TRANSACTION_WAIT_MS;
    HANDLE engine = nullptr;
    DWORD error = FwpmEngineOpen0(nullptr, RPC_C_AUTHN_WINNT, nullptr, &session, &engine);
    if (error != ERROR_SUCCESS) {
        FwpmFreeMemory0((void **) &app_id);
        return error;
    }

    error = FwpmTransactionBegin0(engine, 0);
    if (error == ERROR_SUCCESS) {
        FWPM_SUBLAYER0 sublayer{};
        sublayer.subLayerKey = random_guid();
        sublayer.displayData.name = display_name;
        sublayer.weight = 0xFFFF; // asked first, so that no other product's permit comes before the block
        error = FwpmSubLayerAdd0(engine, &sublayer, nullptr);
        for (const auto &[rule, layer] : dns_guard_rules()) {
            if (error != ERROR_SUCCESS) {
                break;
            }
            const DnsGuardFilter made{rule, layer, sublayer.subLayerKey, app_id, luid};
            error = FwpmFilterAdd0(engine, &made.filter, nullptr, nullptr);
        }
        if (error == ERROR_SUCCESS) {
            error = FwpmTransactionCommit0(engine);
        }
        if (error != ERROR_SUCCESS) {
            FwpmTransactionAbort0(engine);
        }
    }
    FwpmFreeMemory0((void **) &app_id);
    if (error != ERROR_SUCCESS) {
        FwpmEngineClose0(engine);
        return error;
    }
    m_engine = engine;
    return ERROR_SUCCESS;
}
