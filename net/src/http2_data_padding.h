#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>

namespace ag {

/**
 * Decides how much padding a DATA frame gets.
 *
 * An observer sees the size of every TLS record. A connection inside the tunnel usually starts with a TLS handshake of its
 * own, whose pieces have the same few sizes every time, so the first frames of each stream get a random length. Later
 * ones do not: there it would only cost bandwidth.
 *
 * Padding takes up the window of the session, and endpoints older than 1.1.0 never give it back. So there is little of it
 * until the endpoint has shown that it does.
 *
 * All zeroes is the initial state.
 */
struct DataPadding {
    // How many first frames of a stream are padded
    static constexpr uint32_t FRAMES_NUM = 8;
    // The largest window is known after this much padding, and is taken for exceeded when it is by as much
    static constexpr int64_t LEARNING = 64 * 1024;
    // This part of the window may be lost for good
    static constexpr int64_t MAX_LOSS_DENOMINATOR = 4;

    int64_t total;      // Of all padding on this session
    int64_t max_window; // As if the padding was never given back
    bool is_given_back;

    /**
     * @param frame_num how many frames of the stream went before this one
     * @param length length of the data in the frame
     * @param max_length how long the frame may become
     * @param window how much the endpoint lets send on the session, before this frame
     * @param random the wanted length of the padding
     * @return the length of the frame with its padding
     */
    size_t pad(uint32_t frame_num, size_t length, size_t max_length, int64_t window, uint8_t random) {
        // If the padding is lost, this sum never grows above the window the endpoint started with
        int64_t reach = window + total;
        if (total < LEARNING) {
            max_window = std::max(max_window, reach);
        } else if (reach > max_window + LEARNING) {
            is_given_back = true;
        }

        if (frame_num >= FRAMES_NUM || length == 0 || !(is_given_back || total < max_window / MAX_LOSS_DENOMINATOR)) {
            return length;
        }

        size_t padded_length = std::max(length, std::min(length + random, max_length));
        total += (int64_t) (padded_length - length);
        return padded_length;
    }
};

} // namespace ag
