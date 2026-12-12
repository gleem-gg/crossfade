// Contract between the Crossfade engine (src/audio/wasapi/fxhost.rs) and
// crossfade-vsthost: the shared-memory block one channel's audio passes
// through, once per engine tick.
//
// The engine creates the mapping and two auto-reset events, named
//   <name>, <name>-req, <name>-done
// and passes <name> to the host (`--shm <name>`). Per block:
//
//   engine: write `frames` and `input`, store request_seq + 1 (release),
//           signal <name>-req
//   host:   wait on <name>-req, load request_seq (acquire), process,
//           write `output`, store done_seq = request_seq (release),
//           signal <name>-done
//   engine: wait on <name>-done until done_seq == request_seq or its
//           deadline passes (then the block is lost, and the next request
//           waits until the host has caught up)
//
// Audio is interleaved stereo float32 at `rate`. Keep in step with
// `ShmBlock` in fxhost.rs.
#pragma once

#include <stdint.h>

#define CFVST_MAGIC 0x53564643u /* "CFVS" */
#define CFVST_VERSION 1u
#define CFVST_MAX_FRAMES 4800u
#define CFVST_CHANNELS 2u

typedef struct CfVstShm {
    uint32_t magic;
    uint32_t version;
    uint32_t max_frames;
    uint32_t rate;
    uint32_t request_seq; /* atomic, written by the engine */
    uint32_t done_seq;    /* atomic, written by the host */
    uint32_t frames;      /* frames in the current request */
    uint32_t reserved[9]; /* header is 64 bytes */
    float input[CFVST_MAX_FRAMES * CFVST_CHANNELS];
    float output[CFVST_MAX_FRAMES * CFVST_CHANNELS];
} CfVstShm;
