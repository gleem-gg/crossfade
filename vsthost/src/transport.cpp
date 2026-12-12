#include "transport.h"

#ifdef _WIN32

#define WIN32_LEAN_AND_MEAN
#include <windows.h>

#include "textconv.h"

Transport::~Transport() {
    if (shm_)
        UnmapViewOfFile(shm_);
    for (void* h : {mapping_, request_, done_})
        if (h)
            CloseHandle(h);
}

bool Transport::open(const std::string& name, std::string& error) {
    std::wstring wname = widen(name);
    mapping_ = OpenFileMappingW(FILE_MAP_ALL_ACCESS, FALSE, wname.c_str());
    request_ = OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, FALSE, (wname + L"-req").c_str());
    done_ = OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, FALSE, (wname + L"-done").c_str());
    if (!mapping_ || !request_ || !done_) {
        error = "cannot open the audio block " + name + " (error " +
                std::to_string(GetLastError()) + ")";
        return false;
    }
    shm_ = static_cast<CfVstShm*>(MapViewOfFile(mapping_, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(CfVstShm)));
    if (!shm_) {
        error = "cannot map the audio block (error " + std::to_string(GetLastError()) + ")";
        return false;
    }
    if (shm_->magic != CFVST_MAGIC || shm_->version != CFVST_VERSION) {
        error = "the audio block has an unknown layout";
        return false;
    }
    return true;
}

bool Transport::create(const std::string& name, std::string& error) {
    std::wstring wname = widen(name);
    mapping_ = CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE, 0,
                                  sizeof(CfVstShm), wname.c_str());
    request_ = CreateEventW(nullptr, FALSE, FALSE, (wname + L"-req").c_str());
    done_ = CreateEventW(nullptr, FALSE, FALSE, (wname + L"-done").c_str());
    if (!mapping_ || !request_ || !done_) {
        error = "cannot create the audio block";
        return false;
    }
    shm_ = static_cast<CfVstShm*>(MapViewOfFile(mapping_, FILE_MAP_ALL_ACCESS, 0, 0, sizeof(CfVstShm)));
    if (!shm_) {
        error = "cannot map the audio block";
        return false;
    }
    *shm_ = CfVstShm{};
    shm_->magic = CFVST_MAGIC;
    shm_->version = CFVST_VERSION;
    shm_->max_frames = CFVST_MAX_FRAMES;
    shm_->rate = 48000;
    return true;
}

bool Transport::waitRequest(int timeoutMs) {
    return WaitForSingleObject(request_, static_cast<DWORD>(timeoutMs)) == WAIT_OBJECT_0;
}

void Transport::signalDone() {
    SetEvent(done_);
}

void Transport::signalRequest() {
    SetEvent(request_);
}

bool Transport::waitDone(int timeoutMs) {
    return WaitForSingleObject(done_, static_cast<DWORD>(timeoutMs)) == WAIT_OBJECT_0;
}

#else // POSIX: the Linux test harness

#include <cerrno>
#include <ctime>
#include <fcntl.h>
#include <semaphore.h>
#include <sys/mman.h>
#include <unistd.h>

namespace {

std::string posixName(const std::string& name) {
    return name.empty() || name[0] == '/' ? name : "/" + name;
}

bool timedWait(void* sem, int timeoutMs) {
    timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    ts.tv_sec += timeoutMs / 1000;
    ts.tv_nsec += static_cast<long>(timeoutMs % 1000) * 1000000L;
    if (ts.tv_nsec >= 1000000000L) {
        ts.tv_sec++;
        ts.tv_nsec -= 1000000000L;
    }
    while (sem_timedwait(static_cast<sem_t*>(sem), &ts) != 0) {
        if (errno != EINTR)
            return false;
    }
    return true;
}

} // namespace

Transport::~Transport() {
    if (shm_)
        munmap(shm_, sizeof(CfVstShm));
    if (request_)
        sem_close(static_cast<sem_t*>(request_));
    if (done_)
        sem_close(static_cast<sem_t*>(done_));
    if (owner_) {
        shm_unlink(name_.c_str());
        sem_unlink((name_ + "-req").c_str());
        sem_unlink((name_ + "-done").c_str());
    }
}

bool Transport::open(const std::string& name, std::string& error) {
    name_ = posixName(name);
    int fd = shm_open(name_.c_str(), O_RDWR, 0);
    if (fd < 0) {
        error = "cannot open the audio block " + name;
        return false;
    }
    void* p = mmap(nullptr, sizeof(CfVstShm), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (p == MAP_FAILED) {
        error = "cannot map the audio block";
        return false;
    }
    shm_ = static_cast<CfVstShm*>(p);
    sem_t* req = sem_open((name_ + "-req").c_str(), 0);
    sem_t* done = sem_open((name_ + "-done").c_str(), 0);
    request_ = req == SEM_FAILED ? nullptr : req;
    done_ = done == SEM_FAILED ? nullptr : done;
    if (!request_ || !done_) {
        error = "cannot open the audio block's semaphores";
        return false;
    }
    if (shm_->magic != CFVST_MAGIC || shm_->version != CFVST_VERSION) {
        error = "the audio block has an unknown layout";
        return false;
    }
    return true;
}

bool Transport::create(const std::string& name, std::string& error) {
    name_ = posixName(name);
    owner_ = true;
    int fd = shm_open(name_.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0 || ftruncate(fd, sizeof(CfVstShm)) != 0) {
        if (fd >= 0)
            close(fd);
        error = "cannot create the audio block";
        return false;
    }
    void* p = mmap(nullptr, sizeof(CfVstShm), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (p == MAP_FAILED) {
        error = "cannot map the audio block";
        return false;
    }
    shm_ = static_cast<CfVstShm*>(p);
    *shm_ = CfVstShm{};
    shm_->magic = CFVST_MAGIC;
    shm_->version = CFVST_VERSION;
    shm_->max_frames = CFVST_MAX_FRAMES;
    shm_->rate = 48000;
    sem_unlink((name_ + "-req").c_str());
    sem_unlink((name_ + "-done").c_str());
    sem_t* req = sem_open((name_ + "-req").c_str(), O_CREAT, 0600, 0);
    sem_t* done = sem_open((name_ + "-done").c_str(), O_CREAT, 0600, 0);
    request_ = req == SEM_FAILED ? nullptr : req;
    done_ = done == SEM_FAILED ? nullptr : done;
    if (!request_ || !done_) {
        error = "cannot create the audio block's semaphores";
        return false;
    }
    return true;
}

bool Transport::waitRequest(int timeoutMs) {
    return timedWait(request_, timeoutMs);
}

void Transport::signalDone() {
    sem_post(static_cast<sem_t*>(done_));
}

void Transport::signalRequest() {
    sem_post(static_cast<sem_t*>(request_));
}

bool Transport::waitDone(int timeoutMs) {
    return timedWait(done_, timeoutMs);
}

#endif
