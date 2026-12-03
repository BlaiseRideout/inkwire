#include "inkwire/stream_io.h"

#include <cerrno>
#include <cstring>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

#include "inkwire/log.h"

namespace inkwire {

FdReader::FdReader(int fd, size_t chunk, int timeout_ms, int wake_fd)
    : fd_(fd), timeout_ms_(timeout_ms), wake_fd_(wake_fd), buf_(chunk) {}

bool FdReader::refill() {
    for (;;) {
        if (timeout_ms_ > 0 || wake_fd_ >= 0) {
            pollfd p[2] = {{fd_, POLLIN, 0}, {wake_fd_, POLLIN, 0}};
            int n = ::poll(p, wake_fd_ >= 0 ? 2 : 1, timeout_ms_ > 0 ? timeout_ms_ : -1);
            if (n < 0) {
                if (errno == EINTR) continue;
                return false;
            }
            if (n == 0) {
                timed_out_ = true;
                return false;
            }
            if (wake_fd_ >= 0 && (p[1].revents & POLLIN)) return false;
            if (!(p[0].revents & (POLLIN | POLLHUP | POLLERR))) continue;
        }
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
        // send(MSG_NOSIGNAL) so a closed peer gives EPIPE instead of killing the
        // process with SIGPIPE; AOA fds are not sockets, so fall back to write().
        ssize_t w = is_socket_ ? ::send(fd_, b, n, MSG_NOSIGNAL) : ::write(fd_, b, n);
        if (w < 0 && is_socket_ && errno == ENOTSOCK) {
            is_socket_ = false;
            continue;
        }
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

bool FdWriter::send_flags(uint16_t type, uint16_t flags, const void *payload, uint32_t len) {
    std::lock_guard<std::mutex> lock(mu_);
    inkw_header h{type, flags, len};
    scratch_.resize(sizeof(h) + len);
    std::memcpy(scratch_.data(), &h, sizeof(h));
    if (len) std::memcpy(scratch_.data() + sizeof(h), payload, len);
    return write_all(scratch_.data(), scratch_.size());
}

bool FdWriter::try_send(uint16_t type, uint16_t flags, const void *payload, uint32_t len) {
    std::lock_guard<std::mutex> lock(mu_);
    inkw_header h{type, flags, len};
    scratch_.resize(sizeof(h) + len);
    std::memcpy(scratch_.data(), &h, sizeof(h));
    if (len) std::memcpy(scratch_.data() + sizeof(h), payload, len);
    for (;;) {
        ssize_t w = ::send(fd_, scratch_.data(), scratch_.size(), MSG_NOSIGNAL | MSG_DONTWAIT);
        if (w < 0 && errno == EINTR) continue;
        return w == ssize_t(scratch_.size());
    }
}

}  // namespace inkwire
