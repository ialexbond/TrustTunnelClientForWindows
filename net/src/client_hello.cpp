#include "client_hello.h"

#include <algorithm>
#include <cstddef>

namespace ag {

static constexpr size_t RECORD_HEADER_SIZE = 5;
static constexpr uint8_t RECORD_TYPE_HANDSHAKE = 22;
static constexpr uint8_t HANDSHAKE_TYPE_CLIENT_HELLO = 1;

static void append_record(std::vector<uint8_t> &out, Uint8View header, Uint8View payload) {
    out.insert(out.end(), header.begin(), header.begin() + 3); // type and version
    out.push_back(uint8_t(payload.size() >> 8));
    out.push_back(uint8_t(payload.size()));
    out.insert(out.end(), payload.begin(), payload.end());
}

std::vector<uint8_t> split_client_hello(Uint8View flight, std::string_view server_name) {
    if (flight.size() <= RECORD_HEADER_SIZE || flight[0] != RECORD_TYPE_HANDSHAKE
            || flight[RECORD_HEADER_SIZE] != HANDSHAKE_TYPE_CLIENT_HELLO) {
        return {};
    }
    Uint8View payload = flight.substr(RECORD_HEADER_SIZE);
    if (payload.size() != (size_t(flight[3]) << 8 | flight[4])) {
        return {};
    }

    // The name as the extension has it: its type, its length and itself
    std::vector<uint8_t> entry = {0, uint8_t(server_name.size() >> 8), uint8_t(server_name.size())};
    size_t name_offset = entry.size();
    entry.insert(entry.end(), server_name.begin(), server_name.end());
    auto it = std::search(payload.begin(), payload.end(), entry.begin(), entry.end());
    if (server_name.size() < 2 || it == payload.end()) {
        return {};
    }
    size_t cut = size_t(it - payload.begin()) + name_offset + server_name.size() / 2;

    std::vector<uint8_t> out;
    out.reserve(flight.size() + RECORD_HEADER_SIZE);
    append_record(out, flight, payload.substr(0, cut));
    append_record(out, flight, payload.substr(cut));
    return out;
}

} // namespace ag
