// The audio path from the engine: the shared-memory block of cfvst.h and
// its two events (Windows: named events; elsewhere: named POSIX
// semaphores, for the Linux test harness).
#pragma once

#include <atomic>
#include <string>

#include "cfvst.h"

static_assert(sizeof(CfVstShm) == 64 + 2 * CFVST_MAX_FRAMES * CFVST_CHANNELS * sizeof(float),
              "CfVstShm layout");
static_assert(sizeof(std::atomic<uint32_t>) == sizeof(uint32_t) &&
                  std::atomic<uint32_t>::is_always_lock_free,
              "the sequence counters are accessed as std::atomic");

inline std::atomic<uint32_t>& atomicField(uint32_t& field) {
    return *reinterpret_cast<std::atomic<uint32_t>*>(&field);
}

class Transport {
public:
    Transport() = default;
    ~Transport();
    Transport(const Transport&) = delete;
    Transport& operator=(const Transport&) = delete;

    /// Attach to the block the engine created under `name`.
    bool open(const std::string& name, std::string& error);

    /// Wait for the next request; false on timeout.
    bool waitRequest(int timeoutMs);
    void signalDone();

    CfVstShm* shm() const { return shm_; }

    /// Engine side, for tests: create the block and events under `name`.
    bool create(const std::string& name, std::string& error);
    void signalRequest();
    bool waitDone(int timeoutMs);

private:
    CfVstShm* shm_ = nullptr;
#ifdef _WIN32
    void* mapping_ = nullptr;
    void* request_ = nullptr;
    void* done_ = nullptr;
#else
    std::string name_;
    bool owner_ = false;
    void* request_ = nullptr; // sem_t*
    void* done_ = nullptr;    // sem_t*
#endif
};
