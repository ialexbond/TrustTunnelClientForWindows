#include <iterator>
#include <string>
#include <variant>
#include <vector>

#include <gtest/gtest.h>

#include "client_hello.h"
#include "net/tls.h"
#include "net/utils.h"

#include <openssl/bio.h>
#include <openssl/ssl.h>

using namespace ag;

static constexpr char NAME[] = "vpn.example.org";
static constexpr uint8_t H2_ALPN[] = {2, 'h', '2'};

// The one that the connections to the endpoint send
static std::vector<uint8_t> make_client_hello(const char *server_name) {
    auto r = make_ssl(nullptr, nullptr, {H2_ALPN, std::size(H2_ALPN)}, server_name, MSPT_TLS);
    SslPtr ssl = std::move(std::get<SslPtr>(r));
    SSL_set0_wbio(ssl.get(), BIO_new(BIO_s_mem()));
    SSL_connect(ssl.get());

    const uint8_t *data = nullptr;
    size_t size = 0;
    EXPECT_TRUE(BIO_mem_contents(SSL_get_wbio(ssl.get()), &data, &size));
    return {data, data + size};
}

// The one that a connection over HTTP/3 sends, as the TLS library hands it to QUIC
static std::vector<uint8_t> make_quic_client_hello() {
    static constexpr uint8_t H3_ALPN[] = {2, 'h', '3'};
    static constexpr auto TAKE_SECRET = [](SSL *, ssl_encryption_level_t, const SSL_CIPHER *, const uint8_t *, size_t) {
        return 1;
    };
    static const SSL_QUIC_METHOD METHOD = {
            .set_read_secret = TAKE_SECRET,
            .set_write_secret = TAKE_SECRET,
            .add_handshake_data =
                    [](SSL *ssl, ssl_encryption_level_t, const uint8_t *data, size_t size) {
                        auto *hello = (std::vector<uint8_t> *) SSL_get_app_data(ssl);
                        hello->insert(hello->end(), data, data + size);
                        return 1;
                    },
            .flush_flight =
                    [](SSL *) {
                        return 1;
                    },
            .send_alert =
                    [](SSL *, ssl_encryption_level_t, uint8_t) {
                        return 1;
                    },
    };
    auto r = make_ssl(nullptr, nullptr, {H3_ALPN, std::size(H3_ALPN)}, NAME, MSPT_NGTCP2);
    SslPtr ssl = std::move(std::get<SslPtr>(r));
    std::vector<uint8_t> hello;
    SSL_set_app_data(ssl.get(), &hello);
    SSL_set_quic_method(ssl.get(), &METHOD);
    static constexpr uint8_t ANY_TRANSPORT_PARAMS[] = {0}; // without any the library refuses to begin
    SSL_set_quic_transport_params(ssl.get(), ANY_TRANSPORT_PARAMS, std::size(ANY_TRANSPORT_PARAMS));
    SSL_connect(ssl.get());
    return hello;
}

// The signature algorithms that a ClientHello message names, in their order
static std::vector<uint16_t> read_signature_algorithms(Uint8View hello) {
    auto number = [&](size_t pos) {
        return pos + 2 <= hello.size() ? size_t(hello[pos]) << 8 | hello[pos + 1] : 0;
    };
    size_t pos = 4 + 2 + SSL3_RANDOM_SIZE;                  // type, length, version, random
    pos += 1 + (pos < hello.size() ? hello[pos] : 0);       // session id
    pos += 2 + number(pos);                                 // ciphers
    pos += 1 + (pos < hello.size() ? hello[pos] : 0);       // compression
    for (pos += 2; pos + 4 <= hello.size(); pos += 4 + number(pos + 2)) {
        if (number(pos) != TLSEXT_TYPE_signature_algorithms) {
            continue;
        }
        std::vector<uint16_t> algorithms;
        for (size_t i = 0; i < number(pos + 4); i += 2) {
            algorithms.push_back(uint16_t(number(pos + 6 + i)));
        }
        return algorithms;
    }
    return {};
}

static bool is_grease(uint16_t value) {
    return (value & 0x0F0F) == 0x0A0A && value >> 8 == (value & 0xFF);
}

static std::string to_string(Uint8View bytes) {
    return {bytes.begin(), bytes.end()};
}

struct Record {
    std::string type_and_version;
    std::string payload;
};

static std::vector<Record> get_records(Uint8View flight) {
    std::vector<Record> records;
    while (flight.size() >= 5) {
        size_t length = size_t(flight[3]) << 8 | flight[4];
        records.push_back({to_string(flight.substr(0, 3)), to_string(flight.substr(5, length))});
        flight = flight.substr(std::min(5 + length, flight.size()));
    }
    EXPECT_TRUE(flight.empty());
    return records;
}

// The name that a server finds in the flight
static std::string read_server_name(const std::vector<uint8_t> &flight) {
    DeclPtr<SSL_CTX, &SSL_CTX_free> ctx{SSL_CTX_new(TLS_method())};
    DeclPtr<SSL, &SSL_free> ssl{SSL_new(ctx.get())};
    SSL_set0_rbio(ssl.get(), BIO_new_mem_buf(flight.data(), int(flight.size())));
    SSL_set0_wbio(ssl.get(), BIO_new(BIO_s_mem()));
    SSL_accept(ssl.get()); // fails for want of a certificate, but the ClientHello has been read by then
    return std::string{safe_to_string_view(SSL_get_servername(ssl.get(), TLSEXT_NAMETYPE_host_name))};
}

// Recorded from Chrome 159: a GREASE value stands before the signature algorithms over TCP and is missing over QUIC.
TEST(ClientHello, GreaseBeforeTheSignatureAlgorithmsIsForTcpOnly) {
    std::vector<uint8_t> flight = make_client_hello(NAME);
    ASSERT_GT(flight.size(), 5u);
    std::vector<uint16_t> tcp = read_signature_algorithms({flight.data() + 5, flight.size() - 5});
    ASSERT_GT(tcp.size(), 1u);
    EXPECT_TRUE(is_grease(tcp[0]));

    std::vector<uint8_t> hello = make_quic_client_hello();
    static constexpr uint16_t OF_CHROME[] = {
            0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0201};
    EXPECT_EQ(std::vector(std::begin(OF_CHROME), std::end(OF_CHROME)),
            read_signature_algorithms({hello.data(), hello.size()}));
}

TEST(ClientHello, SplitInTheMiddleOfTheName) {
    std::vector<uint8_t> usual = make_client_hello(NAME);
    std::vector<uint8_t> split = split_client_hello({usual.data(), usual.size()}, NAME);

    std::vector<Record> before = get_records({usual.data(), usual.size()});
    std::vector<Record> after = get_records({split.data(), split.size()});
    ASSERT_EQ(1, before.size());
    ASSERT_EQ(2, after.size());
    EXPECT_EQ(before[0].type_and_version, after[0].type_and_version);
    EXPECT_EQ(before[0].type_and_version, after[1].type_and_version);
    EXPECT_EQ(before[0].payload, after[0].payload + after[1].payload);

    EXPECT_NE(std::string::npos, before[0].payload.find(NAME));
    EXPECT_TRUE(after[0].payload.ends_with("vpn.exa"));
    EXPECT_TRUE(after[1].payload.starts_with("mple.org"));
    EXPECT_EQ(std::string::npos, to_string({split.data(), split.size()}).find(NAME));
}

TEST(ClientHello, ServerFindsTheNameInTheSplitOne) {
    std::vector<uint8_t> usual = make_client_hello(NAME);
    std::vector<uint8_t> split = split_client_hello({usual.data(), usual.size()}, NAME);

    EXPECT_EQ(NAME, read_server_name(usual));
    EXPECT_EQ(NAME, read_server_name(split));
}

TEST(ClientHello, OtherFlightsAreLeftAlone) {
    std::vector<uint8_t> usual = make_client_hello(NAME);
    Uint8View flight{usual.data(), usual.size()};
    EXPECT_TRUE(split_client_hello(flight, "").empty());
    EXPECT_TRUE(split_client_hello(flight, "example.org").empty()); // only a part of the name there
    EXPECT_TRUE(split_client_hello(flight, "other.example.org").empty());
    EXPECT_TRUE(split_client_hello(flight.substr(0, flight.size() - 1), NAME).empty());
    EXPECT_TRUE(split_client_hello(flight.substr(0, 5), NAME).empty());
    EXPECT_TRUE(split_client_hello({}, NAME).empty());

    std::vector<uint8_t> split = split_client_hello(flight, NAME);
    EXPECT_TRUE(split_client_hello({split.data(), split.size()}, NAME).empty());

    std::vector<uint8_t> alert = usual;
    alert[0] = SSL3_RT_ALERT;
    EXPECT_TRUE(split_client_hello({alert.data(), alert.size()}, NAME).empty());
    std::vector<uint8_t> server_hello = usual;
    server_hello[5] = SSL3_MT_SERVER_HELLO;
    EXPECT_TRUE(split_client_hello({server_hello.data(), server_hello.size()}, NAME).empty());
}

// A message that missed its last one to three bytes was taken for a whole one, and the parser went on in the memory
// behind the record: the first answer of a server could end the client.
TEST(ClientHello, ParserWaitsForTheLastBytesOfAMessage) {
    constexpr size_t RECORD_HEADER_SIZE = 5;
    const std::vector<uint8_t> hello = make_client_hello(NAME);
    for (size_t missing = 1; missing <= 5; ++missing) {
        std::vector<uint8_t> flight(hello.begin(), hello.end() - ptrdiff_t(missing));
        const size_t length = flight.size() - RECORD_HEADER_SIZE;
        flight[3] = uint8_t(length >> 8);
        flight[4] = uint8_t(length);

        TlsReader reader = {};
        tls_input(&reader, flight.data(), flight.size());
        EXPECT_EQ(TLS_RMORE, tls_parse(&reader)) << missing;
        EXPECT_TRUE(reader.rec.empty()) << missing;

        // The rest comes in a record of its own
        flight.insert(flight.end(), {hello[0], hello[1], hello[2], 0, uint8_t(missing)});
        flight.insert(flight.end(), hello.end() - ptrdiff_t(missing), hello.end());
        tls_input(&reader, flight.data(), flight.size());
        EXPECT_EQ(TLS_RCLIENT_HELLO, tls_parse(&reader)) << missing;
        EXPECT_EQ(TLS_RCLIENT_HELLO_SNI, tls_parse(&reader)) << missing;
        EXPECT_EQ(std::string_view{NAME}, (std::string_view{reader.tls_hostname.data(), reader.tls_hostname.size()}));
    }
}

TEST(ClientHello, SplitOneIsForAWhile) {
    SteadyClock::time_point now = SteadyClock::now();
    ClientHelloForm form;
    EXPECT_FALSE(form.is_split(now));

    form.choose(true, now);
    EXPECT_TRUE(form.is_split(now));
    EXPECT_TRUE(form.is_split(now + ClientHelloForm::SPLIT_PERIOD - Secs{1}));
    EXPECT_FALSE(form.is_split(now + ClientHelloForm::SPLIT_PERIOD));

    form.choose(false, now);
    EXPECT_FALSE(form.is_split(now));
}

TEST(ClientHello, RefusedSplitOneIsNotChosen) {
    SteadyClock::time_point now = SteadyClock::now();
    ClientHelloForm form;
    form.choose(true, now);
    form.refuse_split(now);
    EXPECT_FALSE(form.is_split(now));
    form.choose(true, now + ClientHelloForm::REFUSED_PERIOD - Secs{1});
    EXPECT_FALSE(form.is_split(now + ClientHelloForm::REFUSED_PERIOD - Secs{1}));

    now += ClientHelloForm::REFUSED_PERIOD;
    form.choose(true, now);
    EXPECT_TRUE(form.is_split(now));
}
