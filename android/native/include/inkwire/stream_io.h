#pragma once
#include <cstddef>
#include <cstdint>
#include <mutex>
#include <vector>

#include "inkwire_proto.h"

namespace inkwire {

// Buffered blocking reader over a file descriptor (AOA accessory fd or TCP
// socket). AOA bulk reads must be large (the kernel returns at most one USB
// request per read and rejects tiny buffers), so we always read in big chunks
// and serve exact-size reads out of the buffer.
class FdReader {
public:
    // timeout_ms: give up if no byte arrives for this long (0 = wait forever).
    // wake_fd: an eventfd/pipe; when it becomes readable, reads fail at once.
    // AOA accessory fds can't be shut down like sockets, so this is how a
    // session blocked in read() is stopped.
    explicit FdReader(int fd, size_t chunk = 256 * 1024, int timeout_ms = 0, int wake_fd = -1);
    // Fills dst with exactly n bytes. Returns false on EOF/error.
    bool read_exact(void *dst, size_t n);
    bool skip(size_t n);
    uint64_t bytes_read() const { return total_; }
    // Bytes already read from the fd but not yet consumed.
    size_t buffered() const { return end_ - pos_; }
    bool timed_out() const { return timed_out_; }
    // Changes the idle timeout for later reads (0 = wait forever).
    void set_timeout(int timeout_ms) { timeout_ms_ = timeout_ms; }

private:
    bool refill();
    int fd_;
    int timeout_ms_;
    int wake_fd_;
    bool timed_out_ = false;
    std::vector<uint8_t> buf_;
    size_t pos_ = 0, end_ = 0;
    uint64_t total_ = 0;
};

// Thread-safe message writer. Input comes from the UI thread while acks and
// pongs come from the receive thread, so each message is written under a lock
// in one write() call to keep messages contiguous.
class FdWriter {
public:
    explicit FdWriter(int fd) : fd_(fd) {}
    bool send(uint16_t type, const void *payload, uint32_t len);
    bool send2(uint16_t type, const void *a, uint32_t alen, const void *b, uint32_t blen);
    // Same, with the header's flags (input sequence numbers, PROTOCOL.md §7).
    bool send_flags(uint16_t type, uint16_t flags, const void *payload, uint32_t len);
    // Never blocks: writes the whole message at once or nothing useful. False
    // means the message did not go out whole (buffer full or error); the
    // stream may then hold a partial message and must be closed. Sockets only.
    bool try_send(uint16_t type, uint16_t flags, const void *payload, uint32_t len);

private:
    bool write_all(const void *p, size_t n);
    int fd_;
    bool is_socket_ = true;
    std::mutex mu_;
    std::vector<uint8_t> scratch_;
};

}  // namespace inkwire
