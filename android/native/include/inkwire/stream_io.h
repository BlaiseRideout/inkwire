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
    explicit FdReader(int fd, size_t chunk = 256 * 1024);
    // Fills dst with exactly n bytes. Returns false on EOF/error.
    bool read_exact(void *dst, size_t n);
    bool skip(size_t n);
    uint64_t bytes_read() const { return total_; }

private:
    bool refill();
    int fd_;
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

private:
    bool write_all(const void *p, size_t n);
    int fd_;
    std::mutex mu_;
    std::vector<uint8_t> scratch_;
};

}  // namespace inkwire
