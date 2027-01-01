#include <gtest/gtest.h>

#include "dns_proxy_watch.h"

using namespace ag;

struct DnsProxyWatchTest : testing::Test {
    DnsProxyWatch watch;
    SteadyClock::time_point now = SteadyClock::time_point{} + std::chrono::hours{1};

    // A query every second, none of them answered
    bool is_remade_within(Secs seconds) {
        for (Secs i{0}; i < seconds; ++i) {
            now += Secs{1};
            if (watch.on_query(now)) {
                watch.on_started();
                return true;
            }
        }
        return false;
    }
};

TEST_F(DnsProxyWatchTest, BurstAloneIsNoSilence) {
    for (int i = 0; i < 100; ++i) {
        EXPECT_FALSE(watch.on_query(now));
    }
    now += DnsProxyWatch::SILENT_PERIOD - Millis{1};
    EXPECT_FALSE(watch.on_query(now));
    now += Millis{1};
    EXPECT_TRUE(watch.on_query(now));
}

// A name that nobody answers for is asked a few times, and then there are no queries for a long time
TEST_F(DnsProxyWatchTest, FewQueriesAreNoSilence) {
    for (size_t i = 0; i < DnsProxyWatch::SILENT_QUERIES; ++i) {
        EXPECT_FALSE(watch.on_query(now));
        now += std::chrono::minutes{1};
    }
}

TEST_F(DnsProxyWatchTest, AnswerEndsSilence) {
    for (int i = 0; i < 100; ++i) {
        now += Secs{1};
        EXPECT_FALSE(watch.on_query(now)) << i;
        if (i % 5 == 0) {
            watch.on_answer();
        }
    }
}

TEST_F(DnsProxyWatchTest, PausesGrow) {
    ASSERT_TRUE(is_remade_within(Secs{15}));
    for (Secs pause : {Secs{30}, Secs{60}, Secs{120}, Secs{240}, Secs{480}, Secs{600}, Secs{600}}) {
        EXPECT_FALSE(is_remade_within(pause - Secs{1})) << pause.count();
        EXPECT_TRUE(is_remade_within(Secs{1})) << pause.count();
    }
}

// A server that answers some names and says nothing about the others
TEST_F(DnsProxyWatchTest, AnswerDoesNotShortenThePause) {
    ASSERT_TRUE(is_remade_within(Secs{15}));
    ASSERT_TRUE(is_remade_within(Secs{30}));
    watch.on_answer();
    EXPECT_FALSE(is_remade_within(Secs{59}));
    EXPECT_TRUE(is_remade_within(Secs{1}));
}

TEST_F(DnsProxyWatchTest, PauseStartsOverAfterLongTime) {
    ASSERT_TRUE(is_remade_within(Secs{15}));
    ASSERT_TRUE(is_remade_within(Secs{30}));
    ASSERT_TRUE(is_remade_within(Secs{60}));
    watch.on_answer();
    now += Secs{120} + DnsProxyWatch::MAX_PAUSE;
    ASSERT_TRUE(is_remade_within(Secs{15}));
    EXPECT_TRUE(is_remade_within(Secs{30}));
}

TEST_F(DnsProxyWatchTest, RetriesAfterFailedStart) {
    EXPECT_EQ(watch.on_start_failed(), Secs{2});
    EXPECT_EQ(watch.on_start_failed(), Secs{4});
    for (int i = 0; i < 10; ++i) {
        watch.on_start_failed();
    }
    EXPECT_EQ(watch.on_start_failed(), DnsProxyWatch::MAX_RETRY_PAUSE);
    watch.on_started();
    EXPECT_EQ(watch.on_start_failed(), Secs{2});
}
