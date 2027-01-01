// What an observer of a tunnel sees of its HTTP/2 session are the sizes of the pieces it writes: each is one TLS record.

#include "vpn/platform.h"

#include <set>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <nghttp2/nghttp2.h>

#include "http2_data_padding.h"
#include "net/http_session.h"

namespace ag {

using Headers = std::vector<std::pair<std::string, std::string>>;

class Http2SessionTest : public ::testing::Test {
public:
    static constexpr int32_t FIRST_STREAM = 1;
    static constexpr int32_t ENDPOINT_WINDOW = 8 * 1024 * 1024;

    std::vector<std::string> written;
    HttpSession *client = nullptr;
    nghttp2_session *server = nullptr;
    std::vector<std::pair<int32_t, uint32_t>> settings;
    Headers headers;
    std::string received;

    void SetUp() override {
        HttpSessionParams params = {0, {on_event, this}, 1024 * 1024, HTTP_VER_2_0};
        client = http_session_open(&params);
        ASSERT_NE(nullptr, client);

        nghttp2_session_callbacks *callbacks = nullptr;
        ASSERT_EQ(0, nghttp2_session_callbacks_new(&callbacks));
        nghttp2_session_callbacks_set_on_frame_recv_callback(callbacks, on_frame);
        nghttp2_session_callbacks_set_on_header_callback(callbacks, on_header);
        nghttp2_session_callbacks_set_on_data_chunk_recv_callback(callbacks, on_data);
        ASSERT_EQ(0, nghttp2_session_server_new(&server, callbacks, this));
        nghttp2_session_callbacks_del(callbacks);
        ASSERT_EQ(0, nghttp2_submit_settings(server, NGHTTP2_FLAG_NONE, nullptr, 0));
        ASSERT_EQ(0, nghttp2_session_set_local_window_size(server, NGHTTP2_FLAG_NONE, 0, ENDPOINT_WINDOW));

        ASSERT_EQ(0, http_session_send_settings(client));
    }

    void TearDown() override {
        http_session_close(client);
        nghttp2_session_del(server);
    }

    static void on_event(void *arg, HttpEventId id, void *data) {
        if (id == HTTP_EVENT_OUTPUT) {
            const auto *event = (HttpOutputEvent *) data;
            ((Http2SessionTest *) arg)->written.emplace_back((const char *) event->data, event->length);
        }
    }

    static int on_frame(nghttp2_session *, const nghttp2_frame *frame, void *arg) {
        if (frame->hd.type == NGHTTP2_SETTINGS && (frame->hd.flags & NGHTTP2_FLAG_ACK) == 0) {
            for (size_t i = 0; i < frame->settings.niv; ++i) {
                ((Http2SessionTest *) arg)
                        ->settings.emplace_back(frame->settings.iv[i].settings_id, frame->settings.iv[i].value);
            }
        }
        return 0;
    }

    static int on_header(nghttp2_session *, const nghttp2_frame *, const uint8_t *name, size_t name_length,
            const uint8_t *value, size_t value_length, uint8_t, void *arg) {
        ((Http2SessionTest *) arg)
                ->headers.emplace_back(std::string((const char *) name, name_length),
                        std::string((const char *) value, value_length));
        return 0;
    }

    static int on_data(nghttp2_session *, uint8_t, int32_t, const uint8_t *data, size_t length, void *arg) {
        ((Http2SessionTest *) arg)->received.append((const char *) data, length);
        return 0;
    }

    /** What the server has to say, such as that the window is free again, reaches the client */
    void answer() {
        const uint8_t *data = nullptr;
        for (ssize_t n; 0 < (n = nghttp2_session_mem_send(server, &data));) {
            ASSERT_EQ(n, http_session_input(client, data, n));
        }
        deliver();
    }

    /** Returns the size of the piece without what every one of them has */
    size_t send_data(int32_t stream_id, const std::string &data) {
        EXPECT_EQ(0, http_session_send_data(client, stream_id, (const uint8_t *) data.data(), data.size(), false));
        received.clear();
        std::vector<size_t> sizes = deliver();
        EXPECT_EQ(1u, sizes.size());
        EXPECT_EQ(data, received);
        return sizes.empty() ? 0 : sizes[0] - 9;
    }

    /** The server reads everything the client has written since the last time. Returns the sizes of the pieces */
    std::vector<size_t> deliver() {
        std::vector<size_t> sizes;
        for (const std::string &piece : std::exchange(written, {})) {
            sizes.push_back(piece.size());
            EXPECT_EQ((ssize_t) piece.size(),
                    nghttp2_session_mem_recv(server, (const uint8_t *) piece.data(), piece.size()));
        }
        return sizes;
    }

    size_t send_request(int32_t stream_id) {
        HttpHeaders request{.version = HTTP_VER_2_0};
        request.method = "CONNECT";
        request.authority = "example.org:443";
        request.put_field("user-agent", "Windows browser");
        EXPECT_EQ(0, http_session_send_headers(client, stream_id, &request, false));
        headers.clear();
        std::vector<size_t> sizes = deliver();
        EXPECT_EQ(1u, sizes.size());
        Headers expected = {{":method", "CONNECT"}, {":authority", "example.org:443"}, {"user-agent", "Windows browser"}};
        EXPECT_EQ(expected, headers);
        return sizes.empty() ? 0 : sizes[0];
    }
};

/** The endpoint gives a stream much and the session little, and gives nothing back by itself */
class Http2SendWindowTest : public Http2SessionTest {
public:
    static constexpr int32_t SECOND_STREAM = 3;
    std::set<int32_t> woken;

    void SetUp() override {
        auto *self = static_cast<Http2SessionTest *>(this);
        HttpSessionParams params = {0, {on_event_or_wake, self}, 1024 * 1024, HTTP_VER_2_0};
        client = http_session_open(&params);
        ASSERT_NE(nullptr, client);

        nghttp2_session_callbacks *callbacks = nullptr;
        ASSERT_EQ(0, nghttp2_session_callbacks_new(&callbacks));
        nghttp2_session_callbacks_set_on_frame_recv_callback(callbacks, on_frame);
        nghttp2_session_callbacks_set_on_header_callback(callbacks, on_header);
        nghttp2_session_callbacks_set_on_data_chunk_recv_callback(callbacks, on_data);
        nghttp2_option *option = nullptr;
        ASSERT_EQ(0, nghttp2_option_new(&option));
        nghttp2_option_set_no_auto_window_update(option, 1);
        ASSERT_EQ(0, nghttp2_session_server_new2(&server, callbacks, self, option));
        nghttp2_option_del(option);
        nghttp2_session_callbacks_del(callbacks);
        nghttp2_settings_entry window = {NGHTTP2_SETTINGS_INITIAL_WINDOW_SIZE, 1024 * 1024};
        ASSERT_EQ(0, nghttp2_submit_settings(server, NGHTTP2_FLAG_NONE, &window, 1));
        ASSERT_EQ(0, http_session_send_settings(client));
        deliver();
        answer();
        send_request(FIRST_STREAM);
        send_request(SECOND_STREAM);
        received.clear();
    }

    static void on_event_or_wake(void *arg, HttpEventId id, void *data) {
        on_event(arg, id, data);
        if (id == HTTP_EVENT_DATA_SENT && ((HttpDataSentEvent *) data)->length == 0) {
            static_cast<Http2SendWindowTest *>((Http2SessionTest *) arg)
                    ->woken.insert(((HttpDataSentEvent *) data)->stream_id);
        }
    }

    void upload(int32_t stream_id, size_t size) {
        std::string data(size, 'x');
        ASSERT_EQ(0, http_session_send_data(client, stream_id, (const uint8_t *) data.data(), data.size(), false));
        deliver();
    }
};

} // namespace ag

using ag::Http2SendWindowTest;
using ag::Http2SessionTest;

TEST_F(Http2SendWindowTest, StreamsShareTheWindowOfTheSession) {
    upload(FIRST_STREAM, 60000);
    EXPECT_GT(ag::http_session_available_to_write(client, SECOND_STREAM), 0u);
    EXPECT_LE(ag::http_session_available_to_write(client, SECOND_STREAM), 65535u - 60000u);
    upload(SECOND_STREAM, 20000);
    EXPECT_EQ(0u, ag::http_session_available_to_write(client, FIRST_STREAM));
    EXPECT_EQ(0u, ag::http_session_available_to_write(client, SECOND_STREAM));
}

// An upload that waits for the session hears that it may go on, and what was queued arrives
TEST_F(Http2SendWindowTest, SessionWindowUpdateWakesTheWaiting) {
    upload(FIRST_STREAM, 60000);
    upload(SECOND_STREAM, 20000);
    ASSERT_LT(received.size(), 80000u);
    woken.clear();
    ASSERT_EQ(0, nghttp2_session_set_local_window_size(server, NGHTTP2_FLAG_NONE, 0, 65535 + 100000));
    answer();
    EXPECT_EQ(1u, woken.count(0));
    EXPECT_EQ(80000u, received.size());
    EXPECT_GT(ag::http_session_available_to_write(client, FIRST_STREAM), 0u);
    EXPECT_GT(ag::http_session_available_to_write(client, SECOND_STREAM), 0u);
}

TEST_F(Http2SessionTest, OpensLikeChrome) {
    ASSERT_EQ(1u, written.size());
    // The preface, four settings and the window of the session
    EXPECT_EQ(24u + 33u + 13u, written[0].size());
    deliver();
    std::vector<std::pair<int32_t, uint32_t>> expected = {
            {NGHTTP2_SETTINGS_HEADER_TABLE_SIZE, 65536},
            {NGHTTP2_SETTINGS_ENABLE_PUSH, 0},
            {NGHTTP2_SETTINGS_INITIAL_WINDOW_SIZE, 1024 * 1024},
            {NGHTTP2_SETTINGS_MAX_HEADER_LIST_SIZE, 262144},
    };
    EXPECT_EQ(expected, settings);
    EXPECT_EQ(8 * 1024 * 1024, nghttp2_session_get_remote_window_size(server));
}

TEST_F(Http2SessionTest, FirstRequestIsAsLargeAsOneOfABrowser) {
    deliver();
    EXPECT_GT(send_request(FIRST_STREAM), 230u);
}

TEST_F(Http2SessionTest, RequestsDoNotShowTheirSize) {
    deliver();
    std::set<size_t> sizes;
    for (int32_t stream_id = FIRST_STREAM + 2; stream_id < 200; stream_id += 2) {
        sizes.insert(send_request(stream_id));
    }
    EXPECT_GT(sizes.size(), 30u);
    EXPECT_LT(*sizes.rbegin() - *sizes.begin(), 256u);
}

// The end of the client's part of a TLS handshake has 64 or 80 bytes in every connection
TEST_F(Http2SessionTest, FirstDataDoesNotShowItsSize) {
    deliver();
    answer();
    std::string finished(64, 'x');
    std::set<size_t> sizes;
    int32_t stream_id = FIRST_STREAM;
    for (size_t i = 0; i < 100; ++i, stream_id += 2) {
        send_request(stream_id);
        sizes.insert(send_data(stream_id, finished));
    }
    EXPECT_GT(sizes.size(), 50u);
    EXPECT_GE(*sizes.begin(), finished.size());
    EXPECT_LE(*sizes.rbegin(), finished.size() + 255);
}

TEST_F(Http2SessionTest, LaterDataIsNotPadded) {
    deliver();
    answer();
    send_request(FIRST_STREAM);
    for (size_t i = 0; i < ag::DataPadding::FRAMES_NUM; ++i) {
        send_data(FIRST_STREAM, "data");
    }
    for (size_t i = 0; i < 20; ++i) {
        EXPECT_EQ(4u, send_data(FIRST_STREAM, "data"));
    }
}

// Check that it goes on as long as the session does: thousands of connections share one for hours
TEST_F(Http2SessionTest, PaddingDoesNotEnd) {
    deliver();
    answer();
    std::string data(300, 'x');
    size_t padding = 0;
    int32_t stream_id = FIRST_STREAM;
    for (size_t i = 0; i < 5000; ++i, stream_id += 2) {
        send_request(stream_id);
        for (size_t j = 0; j < ag::DataPadding::FRAMES_NUM; ++j) {
            padding += send_data(stream_id, data) - data.size();
        }
        ASSERT_EQ(0, http_session_reset_stream(client, stream_id, 0));
        answer();
    }
    EXPECT_GT(padding, (size_t) ENDPOINT_WINDOW / 2);
}

// Check that an endpoint which never gives back the padding loses only a part of its window, whatever the pace
TEST(DataPaddingTest, IsLostOnlyInPart) {
    static constexpr int64_t FIRST_WINDOW = 65535;
    static constexpr int64_t WINDOW = 8 * 1024 * 1024;
    for (bool is_given_back : {false, true}) {
        for (size_t length : {50, 500, 1500}) {
            ag::DataPadding padding{};
            int64_t window = FIRST_WINDOW;
            int64_t to_give_back = 0;
            int64_t lost = 0;
            for (uint32_t i = 0; i < 200000; ++i) {
                if (i == 20) {
                    window += WINDOW - FIRST_WINDOW; // the endpoint's opening has come
                }
                size_t added = padding.pad(i % 10, length, length + 256, window, (uint8_t) (i * 37)) - length;
                ASSERT_LE(added, 255);
                window -= (int64_t) (length + added);
                to_give_back += (int64_t) (length + (is_given_back ? added : 0));
                lost += (int64_t) (is_given_back ? 0 : added);
                if (to_give_back >= WINDOW / 2) {
                    window += std::exchange(to_give_back, 0);
                }
            }
            EXPECT_EQ(is_given_back, padding.is_given_back) << length;
            if (is_given_back) {
                EXPECT_GT(padding.total, WINDOW) << length;
            } else {
                EXPECT_LE(lost, WINDOW / 4 + 255) << length;
            }
        }
    }
}

// Check that padding stays within the frame, and that a frame without data is left alone
TEST(DataPaddingTest, Limits) {
    ag::DataPadding padding{};
    EXPECT_EQ(16384u, padding.pad(0, 16384, 16384, 1024 * 1024, 255));
    EXPECT_EQ(16384u, padding.pad(0, 16300, 16384, 1024 * 1024, 255));
    EXPECT_EQ(0u, padding.pad(0, 0, 256, 1024 * 1024, 255));
    EXPECT_EQ(355u, padding.pad(0, 100, 356, 1024 * 1024, 255));
    EXPECT_EQ(100u, padding.pad(ag::DataPadding::FRAMES_NUM, 100, 356, 1024 * 1024, 255));
}
