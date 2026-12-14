#pragma once

#include <condition_variable>
#include <cstddef>
#include <deque>
#include <mutex>
#include <vector>

namespace neotape {

// A queue of byte chunks with a limit on the bytes that it holds. push()
// blocks while the held bytes are at or above the limit. The allocation of a
// held chunk is at most twice its size.
class BoundedBuffer {
  public:
    explicit BoundedBuffer(size_t capacity_bytes);
    ~BoundedBuffer();

    BoundedBuffer(const BoundedBuffer &) = delete;
    BoundedBuffer &operator=(const BoundedBuffer &) = delete;

    bool push(std::vector<std::byte> item);
    std::vector<std::byte> pop();
    std::vector<std::byte> pop_after_fill(size_t min_bytes);
    void close();
    size_t size_bytes() const;
    size_t capacity_bytes() const;

  private:
    mutable std::mutex mtx_;
    std::condition_variable not_full_;
    std::condition_variable not_empty_;
    std::deque<std::vector<std::byte>> buf_;
    size_t total_bytes_ = 0;
    size_t capacity_;
    bool closed_ = false;
};

} // namespace neotape
