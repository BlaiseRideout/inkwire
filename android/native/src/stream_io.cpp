#include "inkwire/stream_io.h"

#include <cerrno>
#include <cstring>
#include <unistd.h>

#include "inkwire/log.h"

namespace inkwire {

FdReader::FdReader(int fd, size_t chunk) : fd_(fd), buf_(chunk) {}

bool FdReader::refill() {
    for (;;) {
        ssize_t r = ::read(fd_, buf_.data(), buf_.size());
        if (r > 0) {
            pos_ = 0;
            end_ = size_t(r);
            total_ += uint64_t(r);
            return true;
        }
        if (r == 0) return false;
        if (errno == EINTR) continue;
        MV_LOGW("read failed: %s", std::strerror(errno));
        return false;
    }
}

bool FdReader::read_exact(void *dst, size_t n) {
    auto *out = static_cast<uint8_t *>(dst);
    while (n) {
        if (pos_ == end_ && !refill()) return false;
        size_t take = end_ - pos_ < n ? end_ - pos_ : n;
        std::memcpy(out, buf_.data() + pos_, take);
        pos_ += take;
        out += take;
        n -= take;
    }
    return true;
}

bool FdReader::skip(size_t n) {
    while (n) {
        if (pos_ == end_ && !refill()) return false;
        size_t take = end_ - pos_ < n ? end_ - pos_ : n;
        pos_ += take;
        n -= take;
    }
    return true;
}

bool FdWriter::write_all(const void *p, size_t n) {
    auto *b = static_cast<const uint8_t *>(p);
    while (n) {
        ssize_t w = ::write(fd_, b, n);
        if (w < 0) {
            if (errno == EINTR) continue;
            MV_LOGW("write failed: %s", std::strerror(errno));
            return false;
        }
        b += w;
        n -= size_t(w);
    }
    return true;
}

bool FdWriter::send(uint16_t type, const void *payload, uint32_t len) {
    return send2(type, payload, len, nullptr, 0);
}

bool FdWriter::send2(uint16_t type, const void *a, uint32_t alen, const void *b, uint32_t blen) {
    std::lock_guard<std::mutex> lock(mu_);
    inkw_header h{type, 0, alen + blen};
    scratch_.resize(sizeof(h) + alen + blen);
    std::memcpy(scratch_.data(), &h, sizeof(h));
    if (alen) std::memcpy(scratch_.data() + sizeof(h), a, alen);
    if (blen) std::memcpy(scratch_.data() + sizeof(h) + alen, b, blen);
    return write_all(scratch_.data(), scratch_.size());
}

}  // namespace inkwire
