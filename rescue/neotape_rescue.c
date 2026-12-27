/*
 * neotape_rescue.c - Minimal standalone C99 disaster-recovery extractor for
 * NeoTape header_version = 1 archives.
 *
 * Reads ordered --tape and/or --spool volumes, enforces full v1 framing,
 * header, padding, single-pass BLAKE3 frame_hash, archive identity, replay
 * suppression, non-interleaved channel ordering, and archive_end chain
 * verification, and writes verified ch_content bytes to stdout (or -o FILE).
 *
 * Dependencies: standard C99 + POSIX headers (+ <sys/mtio.h> on Linux,
 * optional POSIX <pthread.h> unless -DNEOTAPE_RESCUE_NO_THREADS is set) and
 * the BLAKE3 C implementation (blake3.c, blake3_dispatch.c, blake3_portable.c,
 * plus optional C SIMD intrinsics files).
 */

#define _POSIX_C_SOURCE 200809L
#ifdef __linux__
#define _DEFAULT_SOURCE
#endif
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

#ifndef NEOTAPE_RESCUE_NO_THREADS
#include <pthread.h>
#endif

#if defined(__unix__) || defined(__APPLE__)
#include <sys/ioctl.h>
#endif

#ifdef __linux__
#include <sys/mtio.h>
#endif

#include "blake3.h"

#ifndef NEOTAPE_RESCUE_NO_THREADS
static pthread_mutex_t g_stderr_mu = PTHREAD_MUTEX_INITIALIZER;
#endif
static bool g_progress_visible = false;

#if defined(__GNUC__) || defined(__clang__)
__attribute__((format(printf, 1, 2)))
#endif
static void rescue_diagf(const char *fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
#ifndef NEOTAPE_RESCUE_NO_THREADS
  pthread_mutex_lock(&g_stderr_mu);
#endif
  if (g_progress_visible) {
    fputc('\n', stderr);
    g_progress_visible = false;
  }
  vfprintf(stderr, fmt, ap);
  fflush(stderr);
#ifndef NEOTAPE_RESCUE_NO_THREADS
  pthread_mutex_unlock(&g_stderr_mu);
#endif
  va_end(ap);
}

static void stderr_finish_progress_line(void) {
#ifndef NEOTAPE_RESCUE_NO_THREADS
  pthread_mutex_lock(&g_stderr_mu);
#endif
  if (g_progress_visible) {
    fputc('\n', stderr);
    fflush(stderr);
    g_progress_visible = false;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  pthread_mutex_unlock(&g_stderr_mu);
#endif
}

#define NT_HEADER_SIZE 512U
#define NT_PREFIX_SIZE 160U
#define NT_UID_SIZE 32U
#define NT_HASH_SIZE 32U
#define NT_NAME_SIZE 64U
#define NT_SIDEBAND_SIZE 128U
#define NT_SIGNATURE_SIZE 72U

#define NT_MIN_BLOCK_KIB 4U
#define NT_MAX_BLOCK_KIB 8192U
#define NT_MAX_RECORD_SIZE (NT_MAX_BLOCK_KIB * 1024U)
#define NT_MAX_REPLAY_WINDOW 1024U

#define NT_DEFAULT_BUFFER_SIZE (64U * 1024U * 1024U)
#define NT_MIN_BUFFER_SIZE (2U * 1024U * 1024U)
#define NT_MAX_BUFFER_SIZE (UINT64_C(2) * 1024U * 1024U * 1024U)

#define NT_HEADER_VERSION 1U

#define NT_PAYLOAD_RAW 1U
#define NT_PAYLOAD_PAX 2U

#define NT_CH_CONTENT 1U
#define NT_CH_CATALOG 2U
#define NT_CH_ARCHIVE_END 255U

#define NT_FLAG_END UINT64_C(0x1)
#define NT_FLAG_SIGNED UINT64_C(0x2)
#define NT_FLAG_SIDEBAND UINT64_C(0x4)
#define NT_FLAG_VALID_MASK (NT_FLAG_END | NT_FLAG_SIGNED | NT_FLAG_SIDEBAND)

static const uint8_t NT_MAGIC[8] = {'N', 'e', 'o', 'T', 'a', 'p', 'e', '\0'};

/* ---- Little-endian decoders and low-level helpers ---- */

static uint16_t read_le16(const uint8_t *p) {
  return (uint16_t)((uint16_t)p[0] | ((uint16_t)p[1] << 8));
}

static uint32_t read_le32(const uint8_t *p) {
  return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) |
         ((uint32_t)p[3] << 24);
}

static uint64_t read_le64(const uint8_t *p) {
  return (uint64_t)p[0] | ((uint64_t)p[1] << 8) | ((uint64_t)p[2] << 16) |
         ((uint64_t)p[3] << 24) | ((uint64_t)p[4] << 32) |
         ((uint64_t)p[5] << 40) | ((uint64_t)p[6] << 48) |
         ((uint64_t)p[7] << 56);
}

static void write_le64(uint8_t *p, uint64_t v) {
  for (size_t i = 0; i < 8; i++) {
    p[i] = (uint8_t)((v >> (i * 8)) & 0xFFU);
  }
}

static bool is_all_zero(const uint8_t *buf, size_t len) {
  for (size_t i = 0; i < len; i++) {
    if (buf[i] != 0) {
      return false;
    }
  }
  return true;
}

static void format_hex(const uint8_t *src, size_t len, char *dst) {
  static const char digits[] = "0123456789abcdef";
  for (size_t i = 0; i < len; i++) {
    dst[i * 2] = digits[(src[i] >> 4) & 0x0FU];
    dst[i * 2 + 1] = digits[src[i] & 0x0FU];
  }
  dst[len * 2] = '\0';
}

/* Strict RFC 3629 UTF-8 validation (rejects overlongs, surrogates, > U+10FFFF). */
static bool is_valid_utf8(const uint8_t *s, size_t len) {
  size_t i = 0;
  while (i < len) {
    uint8_t c0 = s[i];
    if (c0 <= 0x7FU) {
      i += 1;
    } else if (c0 >= 0xC2U && c0 <= 0xDFU) {
      if (i + 1 >= len) {
        return false;
      }
      uint8_t c1 = s[i + 1];
      if ((c1 & 0xC0U) != 0x80U) {
        return false;
      }
      i += 2;
    } else if (c0 >= 0xE0U && c0 <= 0xEFU) {
      if (i + 2 >= len) {
        return false;
      }
      uint8_t c1 = s[i + 1];
      uint8_t c2 = s[i + 2];
      if ((c2 & 0xC0U) != 0x80U) {
        return false;
      }
      if (c0 == 0xE0U) {
        if (c1 < 0xA0U || c1 > 0xBFU) {
          return false;
        }
      } else if (c0 == 0xEDU) {
        if (c1 < 0x80U || c1 > 0x9FU) {
          return false;
        }
      } else {
        if ((c1 & 0xC0U) != 0x80U) {
          return false;
        }
      }
      i += 3;
    } else if (c0 >= 0xF0U && c0 <= 0xF4U) {
      if (i + 3 >= len) {
        return false;
      }
      uint8_t c1 = s[i + 1];
      uint8_t c2 = s[i + 2];
      uint8_t c3 = s[i + 3];
      if ((c2 & 0xC0U) != 0x80U || (c3 & 0xC0U) != 0x80U) {
        return false;
      }
      if (c0 == 0xF0U) {
        if (c1 < 0x90U || c1 > 0xBFU) {
          return false;
        }
      } else if (c0 == 0xF4U) {
        if (c1 < 0x80U || c1 > 0x8FU) {
          return false;
        }
      } else {
        if ((c1 & 0xC0U) != 0x80U) {
          return false;
        }
      }
      i += 4;
    } else {
      return false;
    }
  }
  return true;
}

static bool write_all(int fd, const uint8_t *buf, size_t len) {
  size_t off = 0;
  while (off < len) {
    ssize_t n = write(fd, buf + off, len - off);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
      rescue_diagf("neotape_rescue: write output failed: %s\n",
              strerror(errno));
      return false;
    }
    if (n == 0) {
      rescue_diagf("neotape_rescue: write output returned 0 bytes\n");
      return false;
    }
    off += (size_t)n;
  }
  return true;
}

/* ---- Decoded header and BLAKE3 integrity ---- */

typedef struct {
  uint8_t payload_kind;
  uint16_t volume_block_size_kib;
  size_t record_size;
  char archive_name[NT_NAME_SIZE];
  uint8_t archive_uid[NT_UID_SIZE];
  uint8_t base_archive_uid[NT_UID_SIZE];
  uint64_t volume_seq_num;
  uint64_t slice_seq_num;
  uint8_t channel_type;
  uint32_t frame_payload_size;
  uint64_t flags;
  uint64_t global_frame_seq_num;
  uint64_t channel_frame_seq_num;
  uint64_t total_slices;
  uint64_t total_content_bytes;
  uint8_t archive_digest[NT_HASH_SIZE];
  uint8_t frame_hash[NT_HASH_SIZE];
} FrameHeader;

typedef enum {
  DECODE_OK = 0,
  DECODE_ERR = 1,
  DECODE_INTEGRITY_MISMATCH = 2
} DecodeStatus;

static DecodeStatus decode_and_verify_record(
    const uint8_t *rec, size_t rec_len, FrameHeader *out,
    uint8_t logical_hash_out[NT_HASH_SIZE], const char **integrity_err_out) {
  *integrity_err_out = NULL;
  if (rec_len < NT_HEADER_SIZE) {
    rescue_diagf("neotape_rescue: record shorter than 512-byte header (%zu bytes)\n",
            rec_len);
    return DECODE_ERR;
  }
  if (memcmp(rec, NT_MAGIC, sizeof(NT_MAGIC)) != 0) {
    rescue_diagf("neotape_rescue: invalid NeoTape magic\n");
    return DECODE_ERR;
  }
  if (rec[8] != NT_HEADER_VERSION) {
    rescue_diagf("neotape_rescue: unsupported header_version %u\n",
            (unsigned)rec[8]);
    return DECODE_ERR;
  }
  uint8_t payload_kind = rec[9];
  if (payload_kind != NT_PAYLOAD_RAW && payload_kind != NT_PAYLOAD_PAX) {
    rescue_diagf("neotape_rescue: invalid payload_kind %u\n",
            (unsigned)payload_kind);
    return DECODE_ERR;
  }
  uint16_t block_kib = read_le16(rec + 10);
  if (block_kib < NT_MIN_BLOCK_KIB || block_kib > NT_MAX_BLOCK_KIB) {
    rescue_diagf("neotape_rescue: volume_block_size_kib %u out of range\n",
            (unsigned)block_kib);
    return DECODE_ERR;
  }
  size_t expected_size = (size_t)block_kib * 1024U;
  if (rec_len != expected_size) {
    rescue_diagf("neotape_rescue: record size mismatch (got %zu, expected %zu)\n",
            rec_len, expected_size);
    return DECODE_ERR;
  }
  if (!is_all_zero(rec + 12, 4)) {
    rescue_diagf("neotape_rescue: non-zero _archive_reserved0\n");
    return DECODE_ERR;
  }

  /* Validate archive_name (offset 16..80): NUL-terminated, zero-padded, UTF-8. */
  const uint8_t *name_raw = rec + 16;
  const uint8_t *nul = memchr(name_raw, '\0', NT_NAME_SIZE);
  if (nul == NULL) {
    rescue_diagf("neotape_rescue: archive_name missing NUL terminator\n");
    return DECODE_ERR;
  }
  size_t name_len = (size_t)(nul - name_raw);
  if (!is_all_zero(name_raw + name_len, NT_NAME_SIZE - name_len)) {
    rescue_diagf("neotape_rescue: non-zero bytes after archive_name NUL\n");
    return DECODE_ERR;
  }
  if (!is_valid_utf8(name_raw, name_len)) {
    rescue_diagf("neotape_rescue: archive_name is not valid UTF-8\n");
    return DECODE_ERR;
  }

  const uint8_t *archive_uid = rec + 80;
  const uint8_t *base_uid = rec + 112;
  if (is_all_zero(archive_uid, NT_UID_SIZE)) {
    rescue_diagf("neotape_rescue: archive_uid must not be all zero\n");
    return DECODE_ERR;
  }
  if (memcmp(archive_uid, base_uid, NT_UID_SIZE) == 0) {
    rescue_diagf("neotape_rescue: base_archive_uid equals archive_uid\n");
    return DECODE_ERR;
  }
  if (!is_all_zero(rec + 152, 8)) {
    rescue_diagf("neotape_rescue: non-zero _archive_reserved1\n");
    return DECODE_ERR;
  }

  uint64_t volume_seq = read_le64(rec + 160);
  uint64_t slice_seq = read_le64(rec + 168);
  uint8_t ch_type = rec[176];
  if (!is_all_zero(rec + 177, 3)) {
    rescue_diagf("neotape_rescue: non-zero _frame_reserved0\n");
    return DECODE_ERR;
  }
  uint32_t payload_size = read_le32(rec + 180);
  uint64_t flags = read_le64(rec + 184);
  uint64_t global_seq = read_le64(rec + 192);
  uint64_t channel_seq = read_le64(rec + 200);

  if ((flags & ~NT_FLAG_VALID_MASK) != 0) {
    rescue_diagf("neotape_rescue: reserved flags bits are non-zero\n");
    return DECODE_ERR;
  }
  if (global_seq == 0) {
    rescue_diagf("neotape_rescue: global_frame_seq_num must be >= 1\n");
    return DECODE_ERR;
  }
  if (!is_all_zero(rec + 208, 72)) {
    rescue_diagf("neotape_rescue: non-zero _reserved field\n");
    return DECODE_ERR;
  }

  size_t max_payload = expected_size - NT_HEADER_SIZE;
  if ((size_t)payload_size > max_payload) {
    rescue_diagf("neotape_rescue: frame_payload_size %" PRIu32
            " exceeds capacity %zu\n",
            payload_size, max_payload);
    return DECODE_ERR;
  }

  bool is_end = (flags & NT_FLAG_END) != 0;
  bool is_signed = (flags & NT_FLAG_SIGNED) != 0;
  bool has_sideband = (flags & NT_FLAG_SIDEBAND) != 0;

  if (ch_type == NT_CH_CONTENT) {
    if (slice_seq == 0) {
      rescue_diagf("neotape_rescue: ch_content slice_seq_num must be >= 1\n");
      return DECODE_ERR;
    }
    if (channel_seq == 0) {
      rescue_diagf("neotape_rescue: ch_content channel_frame_seq_num must be >= 1\n");
      return DECODE_ERR;
    }
    if (has_sideband || !is_all_zero(rec + 280, NT_SIDEBAND_SIZE)) {
      rescue_diagf("neotape_rescue: ch_content must have SIDEBAND=0 and zero sideband\n");
      return DECODE_ERR;
    }
    if (!is_end && (size_t)payload_size != max_payload) {
      rescue_diagf("neotape_rescue: non-END ch_content frame is not full capacity\n");
      return DECODE_ERR;
    }
  } else if (ch_type == NT_CH_CATALOG) {
    if (slice_seq != 0) {
      rescue_diagf("neotape_rescue: ch_catalog slice_seq_num must be 0\n");
      return DECODE_ERR;
    }
    if (channel_seq == 0) {
      rescue_diagf("neotape_rescue: ch_catalog channel_frame_seq_num must be >= 1\n");
      return DECODE_ERR;
    }
    if (has_sideband || !is_all_zero(rec + 280, NT_SIDEBAND_SIZE)) {
      rescue_diagf("neotape_rescue: ch_catalog must have SIDEBAND=0 and zero sideband\n");
      return DECODE_ERR;
    }
    if (!is_end && (size_t)payload_size != max_payload) {
      rescue_diagf("neotape_rescue: non-END ch_catalog frame is not full capacity\n");
      return DECODE_ERR;
    }
  } else if (ch_type == NT_CH_ARCHIVE_END) {
    if (slice_seq != 0 || channel_seq != 0 || payload_size != 0) {
      rescue_diagf("neotape_rescue: archive_end requires slice=0, ch_seq=0, payload=0\n");
      return DECODE_ERR;
    }
    if (!is_end || !has_sideband) {
      rescue_diagf("neotape_rescue: archive_end requires END=1 and SIDEBAND=1\n");
      return DECODE_ERR;
    }
    if (!is_all_zero(rec + 328, 80)) {
      rescue_diagf("neotape_rescue: archive_end _sideband_reserved is non-zero\n");
      return DECODE_ERR;
    }
  } else {
    rescue_diagf("neotape_rescue: unknown channel_type %u\n",
            (unsigned)ch_type);
    return DECODE_ERR;
  }

  /* Signature field structural check (integrity-only mode). */
  if (!is_signed) {
    if (!is_all_zero(rec + 408, NT_SIGNATURE_SIZE)) {
      rescue_diagf("neotape_rescue: non-zero signature bytes when SIGNED=0\n");
      return DECODE_ERR;
    }
  } else {
    if (is_all_zero(rec + 408, NT_SIGNATURE_SIZE)) {
      rescue_diagf("neotape_rescue: all-zero signature when SIGNED=1\n");
      return DECODE_ERR;
    }
  }

  memset(out, 0, sizeof(*out));
  out->payload_kind = payload_kind;
  out->volume_block_size_kib = block_kib;
  out->record_size = expected_size;
  memcpy(out->archive_name, name_raw, name_len + 1);
  memcpy(out->archive_uid, archive_uid, NT_UID_SIZE);
  memcpy(out->base_archive_uid, base_uid, NT_UID_SIZE);
  out->volume_seq_num = volume_seq;
  out->slice_seq_num = slice_seq;
  out->channel_type = ch_type;
  out->frame_payload_size = payload_size;
  out->flags = flags;
  out->global_frame_seq_num = global_seq;
  out->channel_frame_seq_num = channel_seq;
  memcpy(out->frame_hash, rec + 480, NT_HASH_SIZE);
  if (ch_type == NT_CH_ARCHIVE_END) {
    out->total_slices = read_le64(rec + 280);
    out->total_content_bytes = read_le64(rec + 288);
    memcpy(out->archive_digest, rec + 296, NT_HASH_SIZE);
  }

  /* Payload trailing padding check. */
  size_t payload_end = NT_HEADER_SIZE + (size_t)payload_size;
  bool padding_ok = is_all_zero(rec + payload_end, expected_size - payload_end);

  /* Single-pass BLAKE3 logical_frame_hash over logical_canonical_image:
   *   [0..160]   verbatim
   *   [160..168] 8 zero bytes (volume_seq_num)
   *   [168..408] verbatim
   *   [408..512] 104 zero bytes (signature + frame_hash)
   *   [512..N]   verbatim payload + zero padding
   */
  static const uint8_t zeros104[104] = {0};
  blake3_hasher hasher;
  blake3_hasher_init(&hasher);
  blake3_hasher_update(&hasher, rec, 160);
  blake3_hasher_update(&hasher, zeros104, 8);
  blake3_hasher_update(&hasher, rec + 168, 240);
  blake3_hasher_update(&hasher, zeros104, 104);
  blake3_hasher_update(&hasher, rec + NT_HEADER_SIZE,
                       expected_size - NT_HEADER_SIZE);
  blake3_hasher_finalize(&hasher, logical_hash_out, NT_HASH_SIZE);

  /* Derive frame_hash = BLAKE3("NeoTape-vol\0" || volume_seq_le8 || logical_hash). */
  uint8_t vol_le[8];
  write_le64(vol_le, volume_seq);
  uint8_t computed_frame_hash[NT_HASH_SIZE];
  blake3_hasher_init(&hasher);
  blake3_hasher_update(&hasher, "NeoTape-vol\0", 12);
  blake3_hasher_update(&hasher, vol_le, 8);
  blake3_hasher_update(&hasher, logical_hash_out, NT_HASH_SIZE);
  blake3_hasher_finalize(&hasher, computed_frame_hash, NT_HASH_SIZE);

  if (!padding_ok) {
    *integrity_err_out = "non-zero payload padding";
    return DECODE_INTEGRITY_MISMATCH;
  }
  if (memcmp(computed_frame_hash, rec + 480, NT_HASH_SIZE) != 0) {
    *integrity_err_out = "frame_hash mismatch";
    return DECODE_INTEGRITY_MISMATCH;
  }
  return DECODE_OK;
}

/* ---- Archive stream state machine ---- */

typedef enum {
  PHASE_START = 0,
  PHASE_IN_CATALOG,
  PHASE_AFTER_CATALOG,
  PHASE_IN_CONTENT,
  PHASE_AFTER_CONTENT,
  PHASE_CLOSED
} ArchivePhase;

typedef struct {
  uint64_t global_seq;
  bool advisory_dropped;
  uint8_t logical_hash[NT_HASH_SIZE];
} ReplayEntry;

typedef struct {
  bool strict;
  bool has_identity;
  uint8_t prefix[NT_PREFIX_SIZE];
  size_t archive_record_size;
  bool warned_signed_unverified;
  bool had_advisory_catalog_failure;

  uint64_t next_global_seq;
  ArchivePhase phase;
  uint64_t cur_slice;
  uint64_t next_ch_seq;
  uint64_t last_slice;
  uint64_t last_vol_seq;
  uint64_t last_slice_seq;
  uint64_t last_global_seq;

  uint64_t total_content_bytes;
  uint8_t digest_chain[NT_HASH_SIZE];
  uint64_t content_frames;
  uint64_t catalog_frames;
  uint64_t dropped_catalog_frames;
  uint64_t suppressed_replays;

  ReplayEntry replay_ring[NT_MAX_REPLAY_WINDOW];
  size_t replay_head;
  size_t replay_count;
  uint64_t active_replay_next;

  int out_fd;
} RescueState;

static void rescue_state_init(RescueState *st, int out_fd, bool strict) {
  memset(st, 0, sizeof(*st));
  st->strict = strict;
  st->next_global_seq = 1;
  st->phase = PHASE_START;
  st->out_fd = out_fd;
}

static void record_replay_entry(RescueState *st, uint64_t global_seq,
                                const uint8_t logical_hash[NT_HASH_SIZE],
                                bool advisory_dropped) {
  size_t slot;
  if (st->replay_count < NT_MAX_REPLAY_WINDOW) {
    slot = (st->replay_head + st->replay_count) % NT_MAX_REPLAY_WINDOW;
    st->replay_count++;
  } else {
    slot = st->replay_head;
    st->replay_head = (st->replay_head + 1) % NT_MAX_REPLAY_WINDOW;
  }
  st->replay_ring[slot].global_seq = global_seq;
  st->replay_ring[slot].advisory_dropped = advisory_dropped;
  memcpy(st->replay_ring[slot].logical_hash, logical_hash, NT_HASH_SIZE);
}

static const ReplayEntry *lookup_replay_entry(const RescueState *st,
                                              uint64_t global_seq) {
  for (size_t i = 0; i < st->replay_count; i++) {
    size_t idx = (st->replay_head + i) % NT_MAX_REPLAY_WINDOW;
    if (st->replay_ring[idx].global_seq == global_seq) {
      return &st->replay_ring[idx];
    }
  }
  return NULL;
}

static void chain_archive_digest(uint8_t chain[NT_HASH_SIZE],
                                 const uint8_t logical_hash[NT_HASH_SIZE]) {
  blake3_hasher hasher;
  blake3_hasher_init(&hasher);
  blake3_hasher_update(&hasher, "NeoTape-chain\0", 14);
  blake3_hasher_update(&hasher, chain, NT_HASH_SIZE);
  blake3_hasher_update(&hasher, logical_hash, NT_HASH_SIZE);
  blake3_hasher_finalize(&hasher, chain, NT_HASH_SIZE);
}

static bool init_or_check_identity(RescueState *st, const FrameHeader *hdr,
                                   const uint8_t *rec) {
  if ((hdr->flags & NT_FLAG_SIGNED) != 0 && !st->warned_signed_unverified) {
    st->warned_signed_unverified = true;
    rescue_diagf("neotape_rescue: notice: archive frames are signed; this minimal "
            "rescue tool verifies BLAKE3 integrity only and does not verify "
            "Ed25519 signatures\n");
  }

  if (!st->has_identity) {
    st->has_identity = true;
    memcpy(st->prefix, rec, NT_PREFIX_SIZE);
    st->archive_record_size = hdr->record_size;

    char uid_hex[NT_UID_SIZE * 2 + 1];
    format_hex(hdr->archive_uid, NT_UID_SIZE, uid_hex);
    rescue_diagf("neotape_rescue: archive \"%s\" uid=%s payload=%s block=%uKiB\n",
            hdr->archive_name, uid_hex,
            hdr->payload_kind == NT_PAYLOAD_PAX ? "pax" : "raw",
            (unsigned)hdr->volume_block_size_kib);

    if (!is_all_zero(hdr->base_archive_uid, NT_UID_SIZE)) {
      char base_hex[NT_UID_SIZE * 2 + 1];
      format_hex(hdr->base_archive_uid, NT_UID_SIZE, base_hex);
      rescue_diagf("neotape_rescue: WARNING: archive depends on parent "
              "base_archive_uid=%s; emitting only this archive's ch_content "
              "stream without applying parent deltas\n",
              base_hex);
    }
    return true;
  }

  if (memcmp(st->prefix, rec, NT_PREFIX_SIZE) != 0) {
    rescue_diagf("neotape_rescue: archive-constant prefix mismatch at "
            "global_seq=%" PRIu64 "\n",
            hdr->global_frame_seq_num);
    return false;
  }
  return true;
}

static bool can_accept_advisory_catalog_drop(const RescueState *st,
                                             const FrameHeader *hdr,
                                             const uint8_t *rec) {
  if (st->strict || hdr->channel_type != NT_CH_CATALOG ||
      st->phase == PHASE_CLOSED || st->active_replay_next != 0) {
    return false;
  }
  if (st->has_identity) {
    if (memcmp(st->prefix, rec, NT_PREFIX_SIZE) != 0 ||
        hdr->global_frame_seq_num != st->next_global_seq) {
      return false;
    }
    return st->phase == PHASE_IN_CATALOG &&
           hdr->channel_frame_seq_num == st->next_ch_seq;
  }
  return hdr->global_frame_seq_num == 1 && hdr->channel_frame_seq_num == 1;
}

static bool process_neotape_record(RescueState *st, const uint8_t *rec,
                                   size_t rec_len, size_t *content_len_out) {
  *content_len_out = 0;
  FrameHeader hdr;
  uint8_t logical_hash[NT_HASH_SIZE];
  const char *integrity_err = NULL;
  DecodeStatus ds =
      decode_and_verify_record(rec, rec_len, &hdr, logical_hash, &integrity_err);
  if (ds == DECODE_ERR) {
    return false;
  }
  if (ds == DECODE_INTEGRITY_MISMATCH) {
    if (!can_accept_advisory_catalog_drop(st, &hdr, rec)) {
      rescue_diagf("neotape_rescue: %s at global_seq=%" PRIu64 "\n",
              integrity_err, hdr.global_frame_seq_num);
      return false;
    }
    if (!init_or_check_identity(st, &hdr, rec)) {
      return false;
    }
    bool is_end = (hdr.flags & NT_FLAG_END) != 0;
    if (st->phase == PHASE_START) {
      st->phase = is_end ? PHASE_AFTER_CATALOG : PHASE_IN_CATALOG;
      st->next_ch_seq = 2;
    } else {
      if (is_end) {
        st->phase = PHASE_AFTER_CATALOG;
      } else {
        st->next_ch_seq++;
      }
    }
    st->had_advisory_catalog_failure = true;
    st->dropped_catalog_frames++;
    chain_archive_digest(st->digest_chain, logical_hash);
    record_replay_entry(st, hdr.global_frame_seq_num, logical_hash, true);
    st->next_global_seq++;
    rescue_diagf("neotape_rescue: WARNING: downgraded advisory ch_catalog integrity "
            "failure (%s) at global_seq=%" PRIu64 " and dropped payload\n",
            integrity_err, hdr.global_frame_seq_num);
    return true;
  }

  if (!init_or_check_identity(st, &hdr, rec)) {
    return false;
  }

  /* Replay detection and suppression (04-validation.md#replayed-records). */
  if (hdr.global_frame_seq_num < st->next_global_seq) {
    if (st->active_replay_next != 0 &&
        hdr.global_frame_seq_num != st->active_replay_next) {
      rescue_diagf("neotape_rescue: non-contiguous replay (got global_seq=%" PRIu64
              ", expected %" PRIu64 ")\n",
              hdr.global_frame_seq_num, st->active_replay_next);
      return false;
    }
    const ReplayEntry *entry =
        lookup_replay_entry(st, hdr.global_frame_seq_num);
    if (entry == NULL) {
      rescue_diagf("neotape_rescue: replay verification failed: global_seq=%" PRIu64
              " is outside the 1024-frame replay window\n",
              hdr.global_frame_seq_num);
      return false;
    }
    if (!entry->advisory_dropped &&
        memcmp(entry->logical_hash, logical_hash, NT_HASH_SIZE) != 0) {
      rescue_diagf("neotape_rescue: conflicting replay at global_seq=%" PRIu64 "\n",
              hdr.global_frame_seq_num);
      return false;
    }
    st->suppressed_replays++;
    rescue_diagf("neotape_rescue: suppressed replay global_seq=%" PRIu64 "\n",
            hdr.global_frame_seq_num);
    if (hdr.global_frame_seq_num + 1 < st->next_global_seq) {
      st->active_replay_next = hdr.global_frame_seq_num + 1;
    } else {
      st->active_replay_next = 0;
    }
    return true;
  }

  if (st->active_replay_next != 0) {
    rescue_diagf("neotape_rescue: replay suffix ended before reaching "
            "global_seq=%" PRIu64 "\n",
            st->next_global_seq - 1);
    return false;
  }
  if (st->phase == PHASE_CLOSED) {
    rescue_diagf("neotape_rescue: unexpected new frame after archive_end at "
            "global_seq=%" PRIu64 "\n",
            hdr.global_frame_seq_num);
    return false;
  }
  if (hdr.global_frame_seq_num != st->next_global_seq) {
    rescue_diagf("neotape_rescue: sequence gap (got global_seq=%" PRIu64
            ", expected %" PRIu64 ")\n",
            hdr.global_frame_seq_num, st->next_global_seq);
    return false;
  }

  bool is_end = (hdr.flags & NT_FLAG_END) != 0;

  if (hdr.channel_type == NT_CH_CATALOG) {
    if (st->phase == PHASE_START) {
      if (hdr.channel_frame_seq_num != 1) {
        rescue_diagf("neotape_rescue: ch_catalog must start at channel_seq=1\n");
        return false;
      }
      st->phase = is_end ? PHASE_AFTER_CATALOG : PHASE_IN_CATALOG;
      st->next_ch_seq = 2;
    } else if (st->phase == PHASE_IN_CATALOG) {
      if (hdr.channel_frame_seq_num != st->next_ch_seq) {
        rescue_diagf("neotape_rescue: ch_catalog sequence mismatch (got %" PRIu64
                ", expected %" PRIu64 ")\n",
                hdr.channel_frame_seq_num, st->next_ch_seq);
        return false;
      }
      if (is_end) {
        st->phase = PHASE_AFTER_CATALOG;
      } else {
        st->next_ch_seq++;
      }
    } else {
      rescue_diagf("neotape_rescue: ch_catalog is only permitted before slice 1\n");
      return false;
    }
    st->catalog_frames++;
    chain_archive_digest(st->digest_chain, logical_hash);
    record_replay_entry(st, hdr.global_frame_seq_num, logical_hash, false);
    st->next_global_seq++;
    return true;
  }

  if (hdr.channel_type == NT_CH_CONTENT) {
    if (st->phase == PHASE_START || st->phase == PHASE_AFTER_CATALOG) {
      if (hdr.slice_seq_num != 1 || hdr.channel_frame_seq_num != 1) {
        rescue_diagf("neotape_rescue: first ch_content frame must have slice=1, "
                "channel_seq=1\n");
        return false;
      }
      st->cur_slice = 1;
      st->last_slice = 1;
      st->next_ch_seq = 2;
      st->phase = is_end ? PHASE_AFTER_CONTENT : PHASE_IN_CONTENT;
    } else if (st->phase == PHASE_IN_CONTENT) {
      if (hdr.slice_seq_num != st->cur_slice ||
          hdr.channel_frame_seq_num != st->next_ch_seq) {
        rescue_diagf("neotape_rescue: ch_content ordering mismatch (got "
                "slice=%" PRIu64 " ch_seq=%" PRIu64 ", expected slice=%" PRIu64
                " ch_seq=%" PRIu64 ")\n",
                hdr.slice_seq_num, hdr.channel_frame_seq_num, st->cur_slice,
                st->next_ch_seq);
        return false;
      }
      if (is_end) {
        st->last_slice = st->cur_slice;
        st->phase = PHASE_AFTER_CONTENT;
      } else {
        st->next_ch_seq++;
      }
    } else if (st->phase == PHASE_AFTER_CONTENT) {
      if (hdr.slice_seq_num != st->last_slice + 1 ||
          hdr.channel_frame_seq_num != 1) {
        rescue_diagf("neotape_rescue: new ch_content slice mismatch (got "
                "slice=%" PRIu64 " ch_seq=%" PRIu64 ", expected slice=%" PRIu64
                " ch_seq=1)\n",
                hdr.slice_seq_num, hdr.channel_frame_seq_num,
                st->last_slice + 1);
        return false;
      }
      st->cur_slice = hdr.slice_seq_num;
      st->last_slice = hdr.slice_seq_num;
      st->next_ch_seq = 2;
      st->phase = is_end ? PHASE_AFTER_CONTENT : PHASE_IN_CONTENT;
    } else {
      rescue_diagf("neotape_rescue: ch_content arrived before prior ch_catalog "
              "reached END\n");
      return false;
    }

    if (UINT64_MAX - st->total_content_bytes < hdr.frame_payload_size) {
      rescue_diagf("neotape_rescue: total_content_bytes overflow\n");
      return false;
    }
    *content_len_out = (size_t)hdr.frame_payload_size;
    st->total_content_bytes += hdr.frame_payload_size;
    st->content_frames++;
    st->last_vol_seq = hdr.volume_seq_num;
    st->last_slice_seq = hdr.slice_seq_num;
    st->last_global_seq = hdr.global_frame_seq_num;
    chain_archive_digest(st->digest_chain, logical_hash);
    record_replay_entry(st, hdr.global_frame_seq_num, logical_hash, false);
    st->next_global_seq++;
    return true;
  }

  /* NT_CH_ARCHIVE_END */
  if (st->phase == PHASE_IN_CATALOG || st->phase == PHASE_IN_CONTENT) {
    rescue_diagf("neotape_rescue: archive_end arrived while active stream had not "
            "reached END\n");
    return false;
  }
  uint64_t expected_slices =
      (st->phase == PHASE_AFTER_CONTENT) ? st->last_slice : 0;
  if (hdr.total_slices != expected_slices) {
    rescue_diagf("neotape_rescue: archive_end total_slices mismatch (header=%" PRIu64
            ", actual=%" PRIu64 ")\n",
            hdr.total_slices, expected_slices);
    return false;
  }
  if (hdr.total_content_bytes != st->total_content_bytes) {
    rescue_diagf("neotape_rescue: archive_end total_content_bytes mismatch "
            "(header=%" PRIu64 ", actual=%" PRIu64 ")\n",
            hdr.total_content_bytes, st->total_content_bytes);
    return false;
  }
  if (memcmp(hdr.archive_digest, st->digest_chain, NT_HASH_SIZE) != 0) {
    if (st->had_advisory_catalog_failure) {
      rescue_diagf("neotape_rescue: WARNING: archive_end archive_digest mismatch "
              "downgraded due to earlier advisory ch_catalog failure\n");
    } else {
      rescue_diagf("neotape_rescue: archive_end archive_digest mismatch\n");
      return false;
    }
  }

  record_replay_entry(st, hdr.global_frame_seq_num, logical_hash, false);
  st->last_vol_seq = hdr.volume_seq_num;
  st->last_slice_seq = hdr.slice_seq_num;
  st->last_global_seq = hdr.global_frame_seq_num;
  st->next_global_seq++;
  st->phase = PHASE_CLOSED;
  return true;
}

/* ---- Zero-copy 3-stage POSIX pthread pipeline (Reader -> Verifier -> Writer) ---- */

typedef struct Chunk {
  struct Chunk *next;
  uint8_t *buf;
  size_t alloc_size;
  size_t off;
  size_t len;
  bool is_barrier;
} Chunk;

#ifndef NEOTAPE_RESCUE_NO_THREADS

typedef struct {
  pthread_mutex_t mu;
  Chunk *free_head;
  size_t cached_bytes;
  size_t max_bytes;
} BufferPool;

static void buffer_pool_init(BufferPool *pool, size_t max_bytes) {
  pthread_mutex_init(&pool->mu, NULL);
  pool->free_head = NULL;
  pool->cached_bytes = 0;
  pool->max_bytes = max_bytes;
}

static void buffer_pool_destroy(BufferPool *pool) {
  Chunk *cur = pool->free_head;
  while (cur != NULL) {
    Chunk *next = cur->next;
    free(cur->buf);
    free(cur);
    cur = next;
  }
  pool->free_head = NULL;
  pool->cached_bytes = 0;
  pthread_mutex_destroy(&pool->mu);
}

static Chunk *buffer_pool_acquire(BufferPool *pool, size_t wanted_size) {
  Chunk *reused = NULL;
  Chunk *discard = NULL;

  pthread_mutex_lock(&pool->mu);
  while (pool->free_head != NULL) {
    Chunk *c = pool->free_head;
    pool->free_head = c->next;
    pool->cached_bytes -= c->alloc_size;
    c->next = NULL;
    if (c->alloc_size == wanted_size) {
      reused = c;
      break;
    }
    c->next = discard;
    discard = c;
  }
  pthread_mutex_unlock(&pool->mu);

  while (discard != NULL) {
    Chunk *next = discard->next;
    free(discard->buf);
    free(discard);
    discard = next;
  }

  if (reused != NULL) {
    reused->off = 0;
    reused->len = 0;
    reused->is_barrier = false;
    return reused;
  }

  Chunk *c = malloc(sizeof(*c));
  if (c == NULL) {
    return NULL;
  }
  c->buf = malloc(wanted_size);
  if (c->buf == NULL) {
    free(c);
    return NULL;
  }
  c->next = NULL;
  c->alloc_size = wanted_size;
  c->off = 0;
  c->len = 0;
  c->is_barrier = false;
  return c;
}

static void buffer_pool_release(BufferPool *pool, Chunk *c) {
  if (c == NULL) {
    return;
  }
  if (c->is_barrier || c->buf == NULL) {
    free(c->buf);
    free(c);
    return;
  }
  pthread_mutex_lock(&pool->mu);
  if (pool->cached_bytes + c->alloc_size <= pool->max_bytes) {
    c->next = pool->free_head;
    pool->free_head = c;
    pool->cached_bytes += c->alloc_size;
    pthread_mutex_unlock(&pool->mu);
    return;
  }
  pthread_mutex_unlock(&pool->mu);
  free(c->buf);
  free(c);
}

typedef struct {
  pthread_mutex_t mu;
  pthread_cond_t not_empty;
  pthread_cond_t not_full;
  pthread_cond_t barrier_done;
  Chunk *head;
  Chunk *tail;
  size_t queued_bytes;
  size_t cap_bytes;
  bool closed;
  bool aborted;
  bool barrier_pending;
  bool closed_archive;
  BufferPool *pool;
} ByteQueue;

static void byte_queue_init(ByteQueue *q, size_t cap_bytes, BufferPool *pool) {
  memset(q, 0, sizeof(*q));
  pthread_mutex_init(&q->mu, NULL);
  pthread_cond_init(&q->not_empty, NULL);
  pthread_cond_init(&q->not_full, NULL);
  pthread_cond_init(&q->barrier_done, NULL);
  q->cap_bytes = cap_bytes;
  q->pool = pool;
}

static void byte_queue_release_list(BufferPool *pool, Chunk *list) {
  while (list != NULL) {
    Chunk *next = list->next;
    list->next = NULL;
    buffer_pool_release(pool, list);
    list = next;
  }
}

static void byte_queue_destroy(ByteQueue *q) {
  byte_queue_release_list(q->pool, q->head);
  q->head = NULL;
  q->tail = NULL;
  pthread_cond_destroy(&q->barrier_done);
  pthread_cond_destroy(&q->not_full);
  pthread_cond_destroy(&q->not_empty);
  pthread_mutex_destroy(&q->mu);
}

static bool byte_queue_push(ByteQueue *q, Chunk *c) {
  c->next = NULL;
  pthread_mutex_lock(&q->mu);
  /* Account by full allocation size so short frames inside large blocks respect -B.
   * Always allow at least 1 chunk when empty so a large record cannot deadlock a small cap. */
  while (!q->closed && !q->aborted && q->head != NULL &&
         q->queued_bytes + c->alloc_size > q->cap_bytes) {
    pthread_cond_wait(&q->not_full, &q->mu);
  }
  if (q->closed || q->aborted) {
    pthread_mutex_unlock(&q->mu);
    buffer_pool_release(q->pool, c);
    return false;
  }
  if (q->tail != NULL) {
    q->tail->next = c;
  } else {
    q->head = c;
  }
  q->tail = c;
  q->queued_bytes += c->alloc_size;
  pthread_cond_signal(&q->not_empty);
  pthread_mutex_unlock(&q->mu);
  return true;
}

static Chunk *byte_queue_pop(ByteQueue *q) {
  pthread_mutex_lock(&q->mu);
  while (q->head == NULL && !q->closed && !q->aborted) {
    pthread_cond_wait(&q->not_empty, &q->mu);
  }
  if (q->aborted || (q->head == NULL && q->closed)) {
    pthread_mutex_unlock(&q->mu);
    return NULL;
  }
  Chunk *c = q->head;
  q->head = c->next;
  if (q->head == NULL) {
    q->tail = NULL;
  }
  c->next = NULL;
  q->queued_bytes -= c->alloc_size;
  pthread_cond_signal(&q->not_full);
  pthread_mutex_unlock(&q->mu);
  return c;
}

static void byte_queue_abort(ByteQueue *q) {
  pthread_mutex_lock(&q->mu);
  q->aborted = true;
  Chunk *dropped = q->head;
  q->head = NULL;
  q->tail = NULL;
  q->queued_bytes = 0;
  q->barrier_pending = false;
  pthread_cond_broadcast(&q->not_empty);
  pthread_cond_broadcast(&q->not_full);
  pthread_cond_broadcast(&q->barrier_done);
  pthread_mutex_unlock(&q->mu);
  /* Release outside q->mu so pool->mu is never nested under q->mu. */
  byte_queue_release_list(q->pool, dropped);
}

static void byte_queue_close(ByteQueue *q) {
  pthread_mutex_lock(&q->mu);
  q->closed = true;
  pthread_cond_broadcast(&q->not_empty);
  pthread_cond_broadcast(&q->not_full);
  pthread_cond_broadcast(&q->barrier_done);
  pthread_mutex_unlock(&q->mu);
}

static void byte_queue_mark_archive_closed(ByteQueue *q) {
  pthread_mutex_lock(&q->mu);
  q->closed_archive = true;
  q->closed = true;
  q->barrier_pending = false;
  Chunk *dropped = q->head;
  q->head = NULL;
  q->tail = NULL;
  q->queued_bytes = 0;
  pthread_cond_broadcast(&q->not_empty);
  pthread_cond_broadcast(&q->not_full);
  pthread_cond_broadcast(&q->barrier_done);
  pthread_mutex_unlock(&q->mu);
  byte_queue_release_list(q->pool, dropped);
}

static void byte_queue_finish_barrier(ByteQueue *q, bool archive_closed) {
  pthread_mutex_lock(&q->mu);
  q->closed_archive = archive_closed;
  q->barrier_pending = false;
  pthread_cond_broadcast(&q->barrier_done);
  pthread_mutex_unlock(&q->mu);
}

static bool byte_queue_barrier(ByteQueue *q, bool *archive_closed_out) {
  Chunk *b = calloc(1, sizeof(*b));
  if (b == NULL) {
    rescue_diagf("neotape_rescue: out of memory\n");
    byte_queue_close(q);
    return false;
  }
  b->is_barrier = true;

  pthread_mutex_lock(&q->mu);
  if (q->aborted) {
    pthread_mutex_unlock(&q->mu);
    free(b);
    return false;
  }
  if (q->closed) {
    *archive_closed_out = q->closed_archive;
    pthread_mutex_unlock(&q->mu);
    free(b);
    return true;
  }
  q->barrier_pending = true;
  if (q->tail != NULL) {
    q->tail->next = b;
  } else {
    q->head = b;
  }
  q->tail = b;
  pthread_cond_signal(&q->not_empty);
  while (q->barrier_pending && !q->aborted && !q->closed) {
    pthread_cond_wait(&q->barrier_done, &q->mu);
  }
  *archive_closed_out = q->closed_archive;
  bool ok = !q->aborted;
  pthread_mutex_unlock(&q->mu);
  return ok;
}

static bool byte_queue_should_stop(ByteQueue *q, bool *aborted_out) {
  pthread_mutex_lock(&q->mu);
  bool stop = q->closed || q->aborted;
  if (aborted_out != NULL) {
    *aborted_out = q->aborted;
  }
  pthread_mutex_unlock(&q->mu);
  return stop;
}

static size_t byte_queue_queued_bytes(ByteQueue *q) {
  pthread_mutex_lock(&q->mu);
  size_t bytes = q->queued_bytes;
  pthread_mutex_unlock(&q->mu);
  return bytes;
}

#endif /* !NEOTAPE_RESCUE_NO_THREADS */

/* ---- Periodic 1-second mbuffer-style progress reporting ---- */

typedef enum {
  PROG_MODE_AUTO = 0,
  PROG_MODE_ALWAYS = 1,
  PROG_MODE_NEVER = 2
} ProgressMode;

typedef enum {
  PROG_RENDER_DISABLED = 0,
  PROG_RENDER_INLINE_TTY = 1,
  PROG_RENDER_LINE_PER_TICK = 2
} ProgressRenderMode;

static bool parse_progress_mode(const char *s, ProgressMode *out) {
  if (strcmp(s, "auto") == 0) {
    *out = PROG_MODE_AUTO;
    return true;
  }
  if (strcmp(s, "always") == 0) {
    *out = PROG_MODE_ALWAYS;
    return true;
  }
  if (strcmp(s, "never") == 0) {
    *out = PROG_MODE_NEVER;
    return true;
  }
  return false;
}

static ProgressRenderMode resolve_progress_mode(ProgressMode mode,
                                                bool stdout_is_output) {
  bool stderr_tty = isatty(STDERR_FILENO) != 0;
  if (mode == PROG_MODE_NEVER) {
    return PROG_RENDER_DISABLED;
  }
  if (mode == PROG_MODE_AUTO) {
    if (stderr_tty && !(stdout_is_output && isatty(STDOUT_FILENO) != 0)) {
      return PROG_RENDER_INLINE_TTY;
    }
    return PROG_RENDER_DISABLED;
  }
  return stderr_tty ? PROG_RENDER_INLINE_TTY : PROG_RENDER_LINE_PER_TICK;
}

static double monotonic_seconds(void) {
  struct timespec ts;
  if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
    return 0.0;
  }
  return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

static void humanize_bytes_c(uint64_t bytes, char *out, size_t cap) {
  static const char *const units[5] = {"B", "K", "M", "G", "T"};
  double val = (double)bytes;
  size_t idx = 0;
  while (val >= 1024.0 && idx + 1 < 5) {
    val /= 1024.0;
    idx++;
  }
  if (idx == 0) {
    snprintf(out, cap, "%" PRIu64 "%s", bytes, units[idx]);
  } else if (val >= 100.0) {
    snprintf(out, cap, "%.0f%s", val, units[idx]);
  } else {
    snprintf(out, cap, "%.1f%s", val, units[idx]);
  }
}

static void count_rate_c(uint64_t n, char *out, size_t cap) {
  if (n < 1000U) {
    snprintf(out, cap, "%" PRIu64, n);
  } else if (n < 1000000U) {
    snprintf(out, cap, "%.1fk", (double)n / 1000.0);
  } else {
    snprintf(out, cap, "%.1fM", (double)n / 1000000.0);
  }
}

static void format_duration_c(uint64_t secs, char *out, size_t cap) {
  uint64_t hours = secs / 3600U;
  uint64_t mins = (secs % 3600U) / 60U;
  uint64_t rem = secs % 60U;
  if (hours > 0) {
    snprintf(out, cap, "%" PRIu64 ":%02" PRIu64 ":%02" PRIu64, hours, mins, rem);
  } else {
    snprintf(out, cap, "%02" PRIu64 ":%02" PRIu64, mins, rem);
  }
}

static void format_total_and_timing_c(uint64_t done_bytes, uint64_t total_bytes,
                                      double elapsed_secs, char *out,
                                      size_t cap) {
  uint64_t elapsed_u = (elapsed_secs > 0.0) ? (uint64_t)elapsed_secs : 0U;
  char elapsed_buf[32];
  format_duration_c(elapsed_u, elapsed_buf, sizeof(elapsed_buf));
  char done_buf[24];
  humanize_bytes_c(done_bytes, done_buf, sizeof(done_buf));

  if (total_bytes == 0) {
    snprintf(out, cap, "%s %s", done_buf, elapsed_buf);
    return;
  }

  uint64_t clamped = (done_bytes < total_bytes) ? done_bytes : total_bytes;
  double pct = ((double)clamped * 100.0) / (double)total_bytes;
  if (pct < 0.0) {
    pct = 0.0;
  } else if (pct > 100.0) {
    pct = 100.0;
  }
  unsigned pct_tenths = (unsigned)(pct * 10.0 + 0.5);
  if (pct_tenths > 1000U) {
    pct_tenths = 1000U;
  }
  char total_buf[24];
  humanize_bytes_c(total_bytes, total_buf, sizeof(total_buf));
  char eta_buf[32];
  if (done_bytes >= total_bytes) {
    snprintf(eta_buf, sizeof(eta_buf), "00:00");
  } else if (done_bytes > 0 && elapsed_secs >= 0.5) {
    double avg_bps = (double)done_bytes / elapsed_secs;
    double rem = (double)(total_bytes - done_bytes) / avg_bps;
    if (rem >= 0.0 && rem < 360000.0) {
      format_duration_c((uint64_t)(rem + 0.5), eta_buf, sizeof(eta_buf));
    } else {
      snprintf(eta_buf, sizeof(eta_buf), "--:--");
    }
  } else {
    snprintf(eta_buf, sizeof(eta_buf), "--:--");
  }
  snprintf(out, cap, "%s/%s (%2u.%u%%) %s eta %s", done_buf, total_buf,
           pct_tenths / 10U, pct_tenths % 10U, elapsed_buf, eta_buf);
}

static void format_seq_or_dash(uint64_t val, char *out, size_t cap) {
  if (val > 0) {
    snprintf(out, cap, "%" PRIu64, val);
  } else {
    snprintf(out, cap, "-");
  }
}

static size_t stderr_max_inline_cols_c(void) {
  unsigned long cols = 0;
#ifdef TIOCGWINSZ
  struct winsize ws;
  memset(&ws, 0, sizeof(ws));
  if (ioctl(STDERR_FILENO, TIOCGWINSZ, &ws) == 0 && ws.ws_col > 0) {
    cols = (unsigned long)ws.ws_col;
  }
#endif
  if (cols == 0) {
    const char *env_cols = getenv("COLUMNS");
    if (env_cols != NULL && env_cols[0] != '\0') {
      char *end = NULL;
      unsigned long parsed = strtoul(env_cols, &end, 10);
      if (end != env_cols && *end == '\0' && parsed > 0 && parsed <= 10000UL) {
        cols = parsed;
      }
    }
  }
  if (cols == 0) {
    cols = 80UL;
  }
  return (cols > 1UL) ? (size_t)(cols - 1UL) : 0U;
}

typedef struct {
  ProgressRenderMode render_mode;
  uint64_t total_expected_bytes;
  size_t buffer_cap;
  double start_sec;
  double prev_sec;
  uint64_t prev_in;
  uint64_t prev_out;
  uint64_t prev_frames;

  uint64_t input_bytes;
  uint64_t output_bytes;
  uint64_t frames;
  uint64_t last_vol;
  uint64_t last_slice;
  uint64_t last_gseq;
  bool paused;
#ifndef NEOTAPE_RESCUE_NO_THREADS
  pthread_mutex_t mu;
  pthread_cond_t cv;
  bool use_monotonic_cond;
  bool stop;
  bool thread_started;
  pthread_t tid;
#endif
} RescueProgress;

typedef struct {
  ProgressRenderMode render_mode;
  uint64_t total_expected_bytes;
  size_t buffer_cap;
  size_t buf_used;
  double elapsed_sec;
  uint64_t in_bps;
  uint64_t out_bps;
  uint64_t fps;
  uint64_t input_bytes;
  uint64_t output_bytes;
  uint64_t last_vol;
  uint64_t last_slice;
  uint64_t last_gseq;
} ProgressSnapshot;

typedef struct RescuePipeline {
  RescueState *st;
  bool threaded;
  RescueProgress prog;
#ifndef NEOTAPE_RESCUE_NO_THREADS
  BufferPool pool;
  ByteQueue raw_q;
  ByteQueue out_q;
  pthread_t verifier_tid;
  pthread_t writer_tid;
  bool started;
  bool verifier_failed;
  bool writer_failed;
#endif
} RescuePipeline;

static void progress_take_snapshot_locked(RescueProgress *p, size_t buf_used,
                                          double now, ProgressSnapshot *snap) {
  double dt = now - p->prev_sec;
  uint64_t in_bps = 0;
  uint64_t out_bps = 0;
  uint64_t fps = 0;
  if (dt > 0.0) {
    if (p->input_bytes >= p->prev_in) {
      in_bps = (uint64_t)((double)(p->input_bytes - p->prev_in) / dt);
    }
    if (p->output_bytes >= p->prev_out) {
      out_bps = (uint64_t)((double)(p->output_bytes - p->prev_out) / dt);
    }
    if (p->frames >= p->prev_frames) {
      fps = (uint64_t)((double)(p->frames - p->prev_frames) / dt);
    }
  }
  p->prev_sec = now;
  p->prev_in = p->input_bytes;
  p->prev_out = p->output_bytes;
  p->prev_frames = p->frames;

  snap->render_mode = p->render_mode;
  snap->total_expected_bytes = p->total_expected_bytes;
  snap->buffer_cap = p->buffer_cap;
  snap->buf_used = buf_used;
  snap->elapsed_sec = now - p->start_sec;
  snap->in_bps = in_bps;
  snap->out_bps = out_bps;
  snap->fps = fps;
  snap->input_bytes = p->input_bytes;
  snap->output_bytes = p->output_bytes;
  snap->last_vol = p->last_vol;
  snap->last_slice = p->last_slice;
  snap->last_gseq = p->last_gseq;
}

/* Format and write a progress snapshot without holding p->mu across stderr I/O.
 * Lock order (when threaded) is strictly g_stderr_mu -> p->mu. */
static void progress_emit_snapshot(RescueProgress *p,
                                   const ProgressSnapshot *snap) {
  char in_s[24], out_s[24], fps_s[24], vol_s[24], slice_s[24], frame_s[24];
  char timing_s[160];
  humanize_bytes_c(snap->in_bps, in_s, sizeof(in_s));
  humanize_bytes_c(snap->out_bps, out_s, sizeof(out_s));
  count_rate_c(snap->fps, fps_s, sizeof(fps_s));
  format_seq_or_dash(snap->last_vol, vol_s, sizeof(vol_s));
  format_seq_or_dash(snap->last_slice, slice_s, sizeof(slice_s));
  format_seq_or_dash(snap->last_gseq, frame_s, sizeof(frame_s));
  uint64_t done_bytes =
      (snap->total_expected_bytes > 0) ? snap->input_bytes : snap->output_bytes;
  format_total_and_timing_c(done_bytes, snap->total_expected_bytes,
                            snap->elapsed_sec, timing_s, sizeof(timing_s));

  char line[512];
  if (snap->buffer_cap > 0) {
    unsigned pct = 0;
    if (snap->buf_used >= snap->buffer_cap) {
      pct = 100U;
    } else {
      pct =
          (unsigned)(((double)snap->buf_used * 100.0) / (double)snap->buffer_cap);
    }
    snprintf(line, sizeof(line),
             "in %5s/s out %5s/s | %s | buf %3u%% | v%s s%s f%s %s/s", in_s,
             out_s, timing_s, pct, vol_s, slice_s, frame_s, fps_s);
  } else {
    snprintf(line, sizeof(line),
             "in %5s/s out %5s/s | %s | v%s s%s f%s %s/s", in_s, out_s,
             timing_s, vol_s, slice_s, frame_s, fps_s);
  }

  if (snap->render_mode == PROG_RENDER_INLINE_TTY) {
    size_t max_cols = stderr_max_inline_cols_c();
    if (strlen(line) > max_cols) {
      line[max_cols] = '\0';
    }
  }

#ifndef NEOTAPE_RESCUE_NO_THREADS
  pthread_mutex_lock(&g_stderr_mu);
  bool suppress = false;
  if (p->thread_started) {
    pthread_mutex_lock(&p->mu);
    suppress = p->stop || p->paused;
    pthread_mutex_unlock(&p->mu);
  } else {
    suppress = p->paused;
  }
  if (!suppress) {
    if (snap->render_mode == PROG_RENDER_INLINE_TTY) {
      fprintf(stderr, "\r%s\x1b[K", line);
      fflush(stderr);
      g_progress_visible = true;
    } else if (snap->render_mode == PROG_RENDER_LINE_PER_TICK) {
      if (g_progress_visible) {
        fputc('\n', stderr);
        g_progress_visible = false;
      }
      fprintf(stderr, "%s\n", line);
      fflush(stderr);
    }
  }
  pthread_mutex_unlock(&g_stderr_mu);
#else
  if (!p->paused) {
    if (snap->render_mode == PROG_RENDER_INLINE_TTY) {
      fprintf(stderr, "\r%s\x1b[K", line);
      fflush(stderr);
      g_progress_visible = true;
    } else if (snap->render_mode == PROG_RENDER_LINE_PER_TICK) {
      if (g_progress_visible) {
        fputc('\n', stderr);
        g_progress_visible = false;
      }
      fprintf(stderr, "%s\n", line);
      fflush(stderr);
    }
  }
#endif
}

#ifndef NEOTAPE_RESCUE_NO_THREADS
static void *progress_thread_main(void *arg) {
  RescuePipeline *pipe = (RescuePipeline *)arg;
  RescueProgress *p = &pipe->prog;
  for (;;) {
    struct timespec ts;
#ifdef CLOCK_MONOTONIC
    clockid_t clk = p->use_monotonic_cond ? CLOCK_MONOTONIC : CLOCK_REALTIME;
#else
    clockid_t clk = CLOCK_REALTIME;
#endif
    if (clock_gettime(clk, &ts) != 0) {
      break;
    }
    ts.tv_sec += 1;

    pthread_mutex_lock(&p->mu);
    while (!p->stop) {
      int rc = pthread_cond_timedwait(&p->cv, &p->mu, &ts);
      if (rc == ETIMEDOUT) {
        break;
      }
    }
    bool stopping = p->stop;
    bool paused = p->paused;
    pthread_mutex_unlock(&p->mu);

    if (stopping) {
      break;
    }
    if (paused) {
      continue;
    }

    size_t buf_used = 0;
    if (pipe->threaded) {
      buf_used = byte_queue_queued_bytes(&pipe->raw_q) +
                 byte_queue_queued_bytes(&pipe->out_q);
    }

    double now = monotonic_seconds();
    ProgressSnapshot snap;
    bool should_emit = false;
    pthread_mutex_lock(&p->mu);
    if (!p->stop && !p->paused) {
      progress_take_snapshot_locked(p, buf_used, now, &snap);
      should_emit = true;
    }
    pthread_mutex_unlock(&p->mu);

    if (should_emit) {
      progress_emit_snapshot(p, &snap);
    }
  }
  return NULL;
}
#endif

static void progress_init(RescuePipeline *pipe, ProgressRenderMode render_mode,
                          uint64_t total_expected_bytes, size_t buffer_cap) {
  RescueProgress *p = &pipe->prog;
  memset(p, 0, sizeof(*p));
  p->render_mode = render_mode;
  p->total_expected_bytes = total_expected_bytes;
  p->buffer_cap = buffer_cap;
  p->start_sec = monotonic_seconds();
  p->prev_sec = p->start_sec;
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (render_mode != PROG_RENDER_DISABLED) {
    pthread_mutex_init(&p->mu, NULL);
    pthread_condattr_t attr;
    pthread_condattr_init(&attr);
#if defined(_POSIX_CLOCK_SELECTION) && (_POSIX_CLOCK_SELECTION > 0) && \
    defined(CLOCK_MONOTONIC)
    if (pthread_condattr_setclock(&attr, CLOCK_MONOTONIC) == 0) {
      p->use_monotonic_cond = true;
    }
#endif
    pthread_cond_init(&p->cv, &attr);
    pthread_condattr_destroy(&attr);
    if (pipe->threaded) {
      /* Set before pthread_create so the progress thread observes true via
       * pthread_create happens-before without racing on a post-create write. */
      p->thread_started = true;
      if (pthread_create(&p->tid, NULL, progress_thread_main, pipe) != 0) {
        p->thread_started = false;
      }
    }
  }
#endif
}

static void progress_add_input(RescuePipeline *pipe, size_t bytes) {
  RescueProgress *p = &pipe->prog;
  if (p->render_mode == PROG_RENDER_DISABLED) {
    return;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (p->thread_started) {
    pthread_mutex_lock(&p->mu);
    p->input_bytes += (uint64_t)bytes;
    pthread_mutex_unlock(&p->mu);
    return;
  }
#endif
  p->input_bytes += (uint64_t)bytes;
}

static void progress_record_frame(RescuePipeline *pipe, uint64_t vol,
                                  uint64_t slice, uint64_t gseq) {
  RescueProgress *p = &pipe->prog;
  if (p->render_mode == PROG_RENDER_DISABLED) {
    return;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (p->thread_started) {
    pthread_mutex_lock(&p->mu);
    p->frames += 1;
    p->last_vol = vol;
    p->last_slice = slice;
    p->last_gseq = gseq;
    pthread_mutex_unlock(&p->mu);
    return;
  }
#endif
  p->frames += 1;
  p->last_vol = vol;
  p->last_slice = slice;
  p->last_gseq = gseq;
}

static void progress_add_output(RescuePipeline *pipe, size_t bytes) {
  RescueProgress *p = &pipe->prog;
  if (p->render_mode == PROG_RENDER_DISABLED) {
    return;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (p->thread_started) {
    pthread_mutex_lock(&p->mu);
    p->output_bytes += (uint64_t)bytes;
    pthread_mutex_unlock(&p->mu);
    return;
  }
#endif
  p->output_bytes += (uint64_t)bytes;
}

static void progress_maybe_tick_sync(RescuePipeline *pipe) {
  RescueProgress *p = &pipe->prog;
  if (p->render_mode == PROG_RENDER_DISABLED || p->paused) {
    return;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (p->thread_started) {
    return;
  }
#endif
  double now = monotonic_seconds();
  if (now - p->prev_sec >= 1.0) {
    ProgressSnapshot snap;
    progress_take_snapshot_locked(p, 0, now, &snap);
    progress_emit_snapshot(p, &snap);
  }
}

static void progress_set_paused(RescuePipeline *pipe, bool paused) {
  RescueProgress *p = &pipe->prog;
  if (p->render_mode == PROG_RENDER_DISABLED) {
    return;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (p->thread_started) {
    pthread_mutex_lock(&p->mu);
    p->paused = paused;
    if (!paused) {
      p->prev_sec = monotonic_seconds();
      p->prev_in = p->input_bytes;
      p->prev_out = p->output_bytes;
      p->prev_frames = p->frames;
    }
    pthread_mutex_unlock(&p->mu);
    if (paused) {
      stderr_finish_progress_line();
    }
    return;
  }
#endif
  p->paused = paused;
  if (!paused) {
    p->prev_sec = monotonic_seconds();
    p->prev_in = p->input_bytes;
    p->prev_out = p->output_bytes;
    p->prev_frames = p->frames;
  } else {
    stderr_finish_progress_line();
  }
}

static void progress_stop(RescuePipeline *pipe) {
  RescueProgress *p = &pipe->prog;
  if (p->render_mode == PROG_RENDER_DISABLED) {
    return;
  }
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (p->thread_started) {
    pthread_mutex_lock(&p->mu);
    p->stop = true;
    pthread_cond_broadcast(&p->cv);
    pthread_mutex_unlock(&p->mu);
    pthread_join(p->tid, NULL);
    p->thread_started = false;
  }
  stderr_finish_progress_line();
  pthread_cond_destroy(&p->cv);
  pthread_mutex_destroy(&p->mu);
#else
  stderr_finish_progress_line();
#endif
  p->render_mode = PROG_RENDER_DISABLED;
}

#ifndef NEOTAPE_RESCUE_NO_THREADS

static void *writer_thread_main(void *arg) {
  RescuePipeline *pipe = (RescuePipeline *)arg;
  for (;;) {
    Chunk *c = byte_queue_pop(&pipe->out_q);
    if (c == NULL) {
      break;
    }
    size_t write_len = c->len;
    bool ok = write_all(pipe->st->out_fd, c->buf + c->off, write_len);
    buffer_pool_release(&pipe->pool, c);
    if (!ok) {
      pipe->writer_failed = true;
      byte_queue_abort(&pipe->out_q);
      byte_queue_abort(&pipe->raw_q);
      return NULL;
    }
    progress_add_output(pipe, write_len);
  }
  return NULL;
}

static void *verifier_thread_main(void *arg) {
  RescuePipeline *pipe = (RescuePipeline *)arg;
  for (;;) {
    Chunk *c = byte_queue_pop(&pipe->raw_q);
    if (c == NULL) {
      break;
    }
    if (c->is_barrier) {
      free(c);
      byte_queue_finish_barrier(&pipe->raw_q, pipe->st->phase == PHASE_CLOSED);
      continue;
    }
    size_t content_len = 0;
    if (!process_neotape_record(pipe->st, c->buf, c->len, &content_len)) {
      buffer_pool_release(&pipe->pool, c);
      pipe->verifier_failed = true;
      byte_queue_abort(&pipe->raw_q);
      /* Close (never abort) out_q so already-verified chunks flush to output before exit 1. */
      byte_queue_close(&pipe->out_q);
      return NULL;
    }
    progress_record_frame(pipe, pipe->st->last_vol_seq,
                          pipe->st->last_slice_seq, pipe->st->last_global_seq);
    if (content_len > 0) {
      c->off = NT_HEADER_SIZE;
      c->len = content_len;
      if (!byte_queue_push(&pipe->out_q, c)) {
        /* out_q was aborted by writer failure. */
        pipe->verifier_failed = true;
        byte_queue_abort(&pipe->raw_q);
        return NULL;
      }
    } else {
      buffer_pool_release(&pipe->pool, c);
    }
    if (pipe->st->phase == PHASE_CLOSED) {
      byte_queue_mark_archive_closed(&pipe->raw_q);
      break;
    }
  }
  byte_queue_close(&pipe->out_q);
  return NULL;
}

#endif /* !NEOTAPE_RESCUE_NO_THREADS */

static bool pipeline_init(RescuePipeline *pipe, RescueState *st,
                          size_t buffer_bytes, ProgressRenderMode render_mode,
                          uint64_t total_expected_bytes) {
  memset(pipe, 0, sizeof(*pipe));
  pipe->st = st;
#ifdef NEOTAPE_RESCUE_NO_THREADS
  (void)buffer_bytes;
  pipe->threaded = false;
  progress_init(pipe, render_mode, total_expected_bytes, 0);
  return true;
#else
  if (buffer_bytes == 0) {
    pipe->threaded = false;
    progress_init(pipe, render_mode, total_expected_bytes, 0);
    return true;
  }
  size_t half = buffer_bytes / 2U;
  if (half < 1024U * 1024U) {
    half = 1024U * 1024U;
  }
  buffer_pool_init(&pipe->pool, buffer_bytes);
  byte_queue_init(&pipe->raw_q, half, &pipe->pool);
  byte_queue_init(&pipe->out_q, half, &pipe->pool);

  pipe->threaded = true;
  progress_init(pipe, render_mode, total_expected_bytes, half * 2U);

  if (pthread_create(&pipe->writer_tid, NULL, writer_thread_main, pipe) != 0) {
    rescue_diagf("neotape_rescue: failed to start writer thread\n");
    progress_stop(pipe);
    byte_queue_destroy(&pipe->out_q);
    byte_queue_destroy(&pipe->raw_q);
    buffer_pool_destroy(&pipe->pool);
    return false;
  }
  if (pthread_create(&pipe->verifier_tid, NULL, verifier_thread_main, pipe) !=
      0) {
    rescue_diagf("neotape_rescue: failed to start verifier thread\n");
    byte_queue_abort(&pipe->out_q);
    pthread_join(pipe->writer_tid, NULL);
    progress_stop(pipe);
    byte_queue_destroy(&pipe->out_q);
    byte_queue_destroy(&pipe->raw_q);
    buffer_pool_destroy(&pipe->pool);
    return false;
  }
  pipe->started = true;
  return true;
#endif
}

static bool pipeline_should_stop(RescuePipeline *pipe, bool *aborted_out) {
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (pipe->threaded) {
    return byte_queue_should_stop(&pipe->raw_q, aborted_out);
  }
#endif
  if (aborted_out != NULL) {
    *aborted_out = false;
  }
  return pipe->st->phase == PHASE_CLOSED;
}

#ifndef NEOTAPE_RESCUE_NO_THREADS
static Chunk *pipeline_acquire_chunk(RescuePipeline *pipe, size_t alloc_size) {
  return buffer_pool_acquire(&pipe->pool, alloc_size);
}

static void pipeline_release_chunk(RescuePipeline *pipe, Chunk *c) {
  buffer_pool_release(&pipe->pool, c);
}

static bool pipeline_submit_chunk(RescuePipeline *pipe, Chunk *c) {
  progress_add_input(pipe, c->len);
  if (!byte_queue_push(&pipe->raw_q, c)) {
    bool aborted = false;
    (void)byte_queue_should_stop(&pipe->raw_q, &aborted);
    return !aborted;
  }
  return true;
}
#endif

static bool pipeline_submit_copy(RescuePipeline *pipe, const uint8_t *data,
                                 size_t len) {
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (pipe->threaded) {
    Chunk *c = buffer_pool_acquire(&pipe->pool, len);
    if (c == NULL) {
      rescue_diagf("neotape_rescue: out of memory\n");
      return false;
    }
    memcpy(c->buf, data, len);
    c->len = len;
    return pipeline_submit_chunk(pipe, c);
  }
#endif
  progress_add_input(pipe, len);
  size_t content_len = 0;
  if (!process_neotape_record(pipe->st, data, len, &content_len)) {
    return false;
  }
  progress_record_frame(pipe, pipe->st->last_vol_seq, pipe->st->last_slice_seq,
                        pipe->st->last_global_seq);
  if (content_len > 0) {
    if (!write_all(pipe->st->out_fd, data + NT_HEADER_SIZE, content_len)) {
      return false;
    }
    progress_add_output(pipe, content_len);
  }
  progress_maybe_tick_sync(pipe);
  return true;
}

static bool pipeline_volume_barrier(RescuePipeline *pipe,
                                    bool *archive_closed_out) {
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (pipe->threaded) {
    bool ok = byte_queue_barrier(&pipe->raw_q, archive_closed_out);
    if (ok && !*archive_closed_out) {
      progress_set_paused(pipe, true);
      progress_set_paused(pipe, false);
    }
    return ok;
  }
#endif
  *archive_closed_out = (pipe->st->phase == PHASE_CLOSED);
  return true;
}

static bool pipeline_finish(RescuePipeline *pipe, bool reader_ok) {
#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (!pipe->started) {
    progress_stop(pipe);
    return reader_ok;
  }
  /* Close (never abort) raw_q so any already-read valid records are verified and flushed
   * to output even when the reader stops on a media/volume error. */
  byte_queue_close(&pipe->raw_q);
  pthread_join(pipe->verifier_tid, NULL);
  pthread_join(pipe->writer_tid, NULL);
  progress_stop(pipe);
  bool ok = reader_ok && !pipe->verifier_failed && !pipe->writer_failed;
  byte_queue_destroy(&pipe->out_q);
  byte_queue_destroy(&pipe->raw_q);
  buffer_pool_destroy(&pipe->pool);
  pipe->started = false;
  return ok;
#else
  progress_stop(pipe);
  return reader_ok;
#endif
}

/* ---- Spool directory backend (06-spool-dir.md) ---- */

typedef struct {
  uint64_t num;
  char *name;
  char *path;
} SpoolFile;

static int cmp_spool_file(const void *a, const void *b) {
  const SpoolFile *sa = (const SpoolFile *)a;
  const SpoolFile *sb = (const SpoolFile *)b;
  if (sa->num < sb->num) {
    return -1;
  }
  if (sa->num > sb->num) {
    return 1;
  }
  return strcmp(sa->name, sb->name);
}

static char ascii_upper(char c) {
  if (c >= 'a' && c <= 'z') {
    return (char)(c - ('a' - 'A'));
  }
  return c;
}

static bool parse_spool_filename(const char *name, uint64_t *out_num) {
  size_t len = strlen(name);
  if (len < 7 || len > 12) {
    return false;
  }
  if (ascii_upper(name[0]) != 'N' || ascii_upper(name[1]) != 'T') {
    return false;
  }
  if (name[len - 4] != '.' || ascii_upper(name[len - 3]) != 'N' ||
      ascii_upper(name[len - 2]) != 'T' || ascii_upper(name[len - 1]) != 'S') {
    return false;
  }
  uint64_t val = 0;
  for (size_t i = 2; i < len - 4; i++) {
    if (name[i] < '0' || name[i] > '9') {
      return false;
    }
    val = val * 10U + (uint64_t)(name[i] - '0');
  }
  *out_num = val;
  return true;
}

static bool read_full_or_eof(int fd, uint8_t *buf, size_t want,
                             size_t *out_got, const char *label) {
  size_t done = 0;
  while (done < want) {
    ssize_t n = read(fd, buf + done, want - done);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
      rescue_diagf("neotape_rescue: read %s failed: %s\n", label,
              strerror(errno));
      return false;
    }
    if (n == 0) {
      break;
    }
    done += (size_t)n;
  }
  *out_got = done;
  return true;
}

static bool is_archive_end_candidate(const uint8_t *rec, size_t len) {
  return len >= NT_HEADER_SIZE &&
         memcmp(rec, NT_MAGIC, sizeof(NT_MAGIC)) == 0 &&
         rec[176] == NT_CH_ARCHIVE_END;
}

static bool read_spool_volume(RescuePipeline *pipe, const char *dir_path,
                              uint8_t *buf) {
  DIR *dp = opendir(dir_path);
  if (dp == NULL) {
    rescue_diagf("neotape_rescue: open spool directory %s failed: %s\n",
            dir_path, strerror(errno));
    return false;
  }

  SpoolFile *files = NULL;
  size_t count = 0;
  size_t cap = 0;
  bool ok = true;

  errno = 0;
  struct dirent *ent;
  while ((ent = readdir(dp)) != NULL) {
    uint64_t num = 0;
    if (!parse_spool_filename(ent->d_name, &num)) {
      errno = 0;
      continue;
    }
    size_t dir_len = strlen(dir_path);
    size_t name_len = strlen(ent->d_name);
    char *full = malloc(dir_len + 1 + name_len + 1);
    char *name_copy = malloc(name_len + 1);
    if (full == NULL || name_copy == NULL) {
      free(full);
      free(name_copy);
      rescue_diagf("neotape_rescue: out of memory\n");
      ok = false;
      break;
    }
    memcpy(full, dir_path, dir_len);
    full[dir_len] = '/';
    memcpy(full + dir_len + 1, ent->d_name, name_len + 1);
    memcpy(name_copy, ent->d_name, name_len + 1);

    struct stat sb;
    if (stat(full, &sb) != 0) {
      rescue_diagf("neotape_rescue: stat %s failed: %s\n", full,
              strerror(errno));
      free(full);
      free(name_copy);
      ok = false;
      break;
    }
    if (!S_ISREG(sb.st_mode)) {
      free(full);
      free(name_copy);
      errno = 0;
      continue;
    }

    if (count == cap) {
      size_t new_cap = (cap == 0) ? 16 : cap * 2;
      SpoolFile *grown = realloc(files, new_cap * sizeof(SpoolFile));
      if (grown == NULL) {
        free(full);
        free(name_copy);
        rescue_diagf("neotape_rescue: out of memory\n");
        ok = false;
        break;
      }
      files = grown;
      cap = new_cap;
    }
    files[count].num = num;
    files[count].name = name_copy;
    files[count].path = full;
    count++;
    errno = 0;
  }
  if (ok && errno != 0) {
    rescue_diagf("neotape_rescue: readdir %s failed: %s\n", dir_path,
            strerror(errno));
    ok = false;
  }
  closedir(dp);

  if (ok && count > 1) {
    qsort(files, count, sizeof(SpoolFile), cmp_spool_file);
    for (size_t i = 1; i < count; i++) {
      if (files[i].num == files[i - 1].num) {
        rescue_diagf("neotape_rescue: duplicate spool file number %" PRIu64
                " (%s and %s)\n",
                files[i].num, files[i - 1].name, files[i].name);
        ok = false;
        break;
      }
      if (files[i].num - files[i - 1].num > 1) {
        rescue_diagf("neotape_rescue: warning: missing spool file numbers between "
                "%" PRIu64 " and %" PRIu64 "\n",
                files[i - 1].num, files[i].num);
      }
    }
  }

  bool saw_neotape_on_vol = false;
  size_t vol_block_size = 0;
  uint64_t skipped_prefix_files = 0;

  for (size_t i = 0; ok && i < count; i++) {
    bool aborted = false;
    if (pipeline_should_stop(pipe, &aborted)) {
      if (aborted) {
        ok = false;
      }
      break;
    }

    int fd = open(files[i].path, O_RDONLY);
    if (fd < 0) {
      rescue_diagf("neotape_rescue: open %s failed: %s\n", files[i].path,
              strerror(errno));
      ok = false;
      break;
    }

    while (ok) {
      if (pipeline_should_stop(pipe, &aborted)) {
        if (aborted) {
          ok = false;
        }
        break;
      }

#ifndef NEOTAPE_RESCUE_NO_THREADS
      if (saw_neotape_on_vol && pipe->threaded) {
        Chunk *c = pipeline_acquire_chunk(pipe, vol_block_size);
        if (c == NULL) {
          rescue_diagf("neotape_rescue: out of memory\n");
          ok = false;
          break;
        }
        size_t got = 0;
        if (!read_full_or_eof(fd, c->buf, vol_block_size, &got,
                              files[i].path)) {
          pipeline_release_chunk(pipe, c);
          ok = false;
          break;
        }
        if (got == 0) {
          pipeline_release_chunk(pipe, c);
          break;
        }
        if (got < vol_block_size) {
          rescue_diagf("neotape_rescue: warning: ignoring partial record at the end "
                  "of %s\n",
                  files[i].name);
          pipeline_release_chunk(pipe, c);
          break;
        }
        bool maybe_end = is_archive_end_candidate(c->buf, vol_block_size);
        c->len = vol_block_size;
        if (!pipeline_submit_chunk(pipe, c)) {
          ok = false;
          break;
        }
        if (maybe_end) {
          bool closed_now = false;
          if (!pipeline_volume_barrier(pipe, &closed_now)) {
            ok = false;
            break;
          }
          if (closed_now) {
            break;
          }
        }
        continue;
      }
#endif

      size_t got = 0;
      if (!read_full_or_eof(fd, buf, NT_HEADER_SIZE, &got, files[i].path)) {
        ok = false;
        break;
      }
      if (got == 0) {
        break;
      }

      if (!saw_neotape_on_vol) {
        if (got < sizeof(NT_MAGIC) ||
            memcmp(buf, NT_MAGIC, sizeof(NT_MAGIC)) != 0) {
          skipped_prefix_files++;
          break;
        }
        if (got < NT_HEADER_SIZE) {
          rescue_diagf("neotape_rescue: truncated NeoTape header in %s (%zu bytes)\n",
                  files[i].name, got);
          ok = false;
          break;
        }
        uint16_t kib = read_le16(buf + 10);
        if (kib < NT_MIN_BLOCK_KIB || kib > NT_MAX_BLOCK_KIB) {
          rescue_diagf("neotape_rescue: invalid volume_block_size_kib %u in %s\n",
                  (unsigned)kib, files[i].name);
          ok = false;
          break;
        }
        vol_block_size = (size_t)kib * 1024U;
        saw_neotape_on_vol = true;
        if (skipped_prefix_files > 0) {
          rescue_diagf("neotape_rescue: skipped %" PRIu64
                  " non-NeoTape BOT prefix files in %s\n",
                  skipped_prefix_files, dir_path);
        }
      } else if (got < NT_HEADER_SIZE) {
        rescue_diagf("neotape_rescue: warning: ignoring partial record at the end "
                "of %s\n",
                files[i].name);
        break;
      }

      size_t tail_want = vol_block_size - NT_HEADER_SIZE;
      size_t tail_got = 0;
      if (!read_full_or_eof(fd, buf + NT_HEADER_SIZE, tail_want, &tail_got,
                            files[i].path)) {
        ok = false;
        break;
      }
      if (tail_got < tail_want) {
        rescue_diagf("neotape_rescue: warning: ignoring partial record at the end "
                "of %s\n",
                files[i].name);
        break;
      }

      bool maybe_end = is_archive_end_candidate(buf, vol_block_size);
      if (!pipeline_submit_copy(pipe, buf, vol_block_size)) {
        ok = false;
        break;
      }
      if (maybe_end) {
        bool closed_now = false;
        if (!pipeline_volume_barrier(pipe, &closed_now)) {
          ok = false;
          break;
        }
        if (closed_now) {
          break;
        }
      }
    }

    close(fd);
  }

  for (size_t i = 0; i < count; i++) {
    free(files[i].name);
    free(files[i].path);
  }
  free(files);
  return ok;
}

/* ---- Linux st tape device backend ---- */

#ifdef __linux__
static bool tape_is_at_eod(int fd) {
  struct mtget status;
  memset(&status, 0, sizeof(status));
  if (ioctl(fd, MTIOCGET, &status) == 0) {
    return GMT_EOD(status.mt_gstat) != 0;
  }
  return false;
}
#endif

static bool read_tape_volume(RescuePipeline *pipe, const char *dev_path,
                             uint8_t *buf) {
  int fd = open(dev_path, O_RDONLY | O_NONBLOCK);
  if (fd < 0) {
    rescue_diagf("neotape_rescue: open tape %s failed: %s\n", dev_path,
            strerror(errno));
    return false;
  }

  struct stat sb;
  if (fstat(fd, &sb) != 0 || !S_ISCHR(sb.st_mode)) {
    rescue_diagf("neotape_rescue: %s is not a character tape device\n",
            dev_path);
    close(fd);
    return false;
  }

  int flags = fcntl(fd, F_GETFL);
  if (flags < 0 || fcntl(fd, F_SETFL, flags & ~O_NONBLOCK) < 0) {
    rescue_diagf("neotape_rescue: clear O_NONBLOCK on %s failed: %s\n",
            dev_path, strerror(errno));
    close(fd);
    return false;
  }

#ifdef __linux__
  struct mtop op;
  op.mt_op = MTSETBLK;
  op.mt_count = 0;
  if (ioctl(fd, MTIOCTOP, &op) != 0) {
    rescue_diagf("neotape_rescue: warning: variable block mode unavailable on %s: "
            "%s\n",
            dev_path, strerror(errno));
  }
#endif

  bool ok = true;
  bool saw_neotape_on_vol = false;
  size_t vol_block_size = 0;
  uint64_t skipped_prefix_records = 0;
  unsigned consecutive_eof = 0;
#ifndef NEOTAPE_RESCUE_NO_THREADS
  Chunk *reuse_chunk = NULL;
#endif

  while (ok) {
    bool aborted = false;
    if (pipeline_should_stop(pipe, &aborted)) {
      if (aborted) {
        ok = false;
      }
      break;
    }

    uint8_t *dst = buf;
    size_t read_len =
        (vol_block_size > 0) ? vol_block_size : NT_MAX_RECORD_SIZE;
#ifndef NEOTAPE_RESCUE_NO_THREADS
    if (vol_block_size > 0 && pipe->threaded) {
      if (reuse_chunk == NULL) {
        reuse_chunk = pipeline_acquire_chunk(pipe, vol_block_size);
        if (reuse_chunk == NULL) {
          rescue_diagf("neotape_rescue: out of memory\n");
          ok = false;
          break;
        }
      }
      dst = reuse_chunk->buf;
      read_len = vol_block_size;
    }
#endif

    ssize_t n = read(fd, dst, read_len);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
#ifdef __linux__
      if ((errno == EIO || errno == ENOSPC) && tape_is_at_eod(fd)) {
        break;
      }
#endif
      rescue_diagf("neotape_rescue: read tape %s failed: %s\n", dev_path,
              strerror(errno));
      ok = false;
      break;
    }
    if (n == 0) {
      consecutive_eof++;
#ifdef __linux__
      if (tape_is_at_eod(fd)) {
        break;
      }
#endif
      if (consecutive_eof >= 2) {
        break;
      }
      continue;
    }
    consecutive_eof = 0;

    size_t rec_len = (size_t)n;
    if (!saw_neotape_on_vol) {
      if (rec_len < sizeof(NT_MAGIC) ||
          memcmp(dst, NT_MAGIC, sizeof(NT_MAGIC)) != 0) {
        skipped_prefix_records++;
        continue;
      }
      saw_neotape_on_vol = true;
      if (rec_len >= NT_HEADER_SIZE) {
        uint16_t kib = read_le16(dst + 10);
        if (kib >= NT_MIN_BLOCK_KIB && kib <= NT_MAX_BLOCK_KIB &&
            rec_len == (size_t)kib * 1024U) {
          vol_block_size = rec_len;
        }
      }
      if (skipped_prefix_records > 0) {
        rescue_diagf("neotape_rescue: skipped %" PRIu64
                " non-NeoTape BOT records on %s\n",
                skipped_prefix_records, dev_path);
      }
    }

    bool maybe_end = is_archive_end_candidate(dst, rec_len);
#ifndef NEOTAPE_RESCUE_NO_THREADS
    if (reuse_chunk != NULL) {
      Chunk *c = reuse_chunk;
      reuse_chunk = NULL;
      c->len = rec_len;
      if (!pipeline_submit_chunk(pipe, c)) {
        ok = false;
        break;
      }
      if (maybe_end) {
        bool closed_now = false;
        if (!pipeline_volume_barrier(pipe, &closed_now)) {
          ok = false;
          break;
        }
        if (closed_now) {
          break;
        }
      }
      continue;
    }
#endif

    if (!pipeline_submit_copy(pipe, dst, rec_len)) {
      ok = false;
      break;
    }
    if (maybe_end) {
      bool closed_now = false;
      if (!pipeline_volume_barrier(pipe, &closed_now)) {
        ok = false;
        break;
      }
      if (closed_now) {
        break;
      }
    }
  }

#ifndef NEOTAPE_RESCUE_NO_THREADS
  if (reuse_chunk != NULL) {
    pipeline_release_chunk(pipe, reuse_chunk);
  }
#endif
  close(fd);
  return ok;
}

static bool parse_buffer_size(const char *s, size_t *out) {
  if (s == NULL || s[0] == '\0') {
    return false;
  }
  uint64_t val = 0;
  size_t i = 0;
  while (s[i] >= '0' && s[i] <= '9') {
    uint64_t digit = (uint64_t)(s[i] - '0');
    if (val > (UINT64_MAX - digit) / 10U) {
      return false;
    }
    val = val * 10U + digit;
    i++;
  }
  if (i == 0) {
    return false;
  }
  uint64_t mult = 1U;
  if (s[i] != '\0') {
    if (s[i + 1] != '\0') {
      return false;
    }
    char u = ascii_upper(s[i]);
    if (u == 'K') {
      mult = 1024U;
    } else if (u == 'M') {
      mult = 1024U * 1024U;
    } else if (u == 'G') {
      mult = 1024U * 1024U * 1024U;
    } else {
      return false;
    }
  }
  if (val > UINT64_MAX / mult) {
    return false;
  }
  uint64_t total = val * mult;
  if (total > SIZE_MAX ||
      (total != 0 &&
       (total < NT_MIN_BUFFER_SIZE || total > NT_MAX_BUFFER_SIZE))) {
    return false;
  }
  *out = (size_t)total;
  return true;
}

static bool prompt_next_cartridge(const char *dev_path) {
  FILE *tty = fopen("/dev/tty", "r+");
  if (tty == NULL) {
    rescue_diagf("neotape_rescue: --prompt-next requires an interactive /dev/tty\n");
    return false;
  }
  fprintf(tty,
          "neotape_rescue: volume ended before archive_end; load the next "
          "cartridge into %s and press Enter (or type 'q' to abort): ",
          dev_path);
  fflush(tty);

  char line[64];
  bool cont = false;
  if (fgets(line, sizeof(line), tty) != NULL) {
    if (line[0] != 'q' && line[0] != 'Q') {
      cont = true;
    }
  }
  fclose(tty);
  return cont;
}

/* ---- CLI entry point ---- */

typedef enum {
  VOL_TAPE = 1,
  VOL_SPOOL = 2
} VolumeKind;

typedef struct {
  VolumeKind kind;
  const char *path;
} VolumeSpec;

static uint64_t compute_spools_total_bytes(const VolumeSpec *volumes,
                                           size_t vol_count, bool prompt_next) {
  if (prompt_next || vol_count == 0) {
    return 0;
  }
  uint64_t total = 0;
  for (size_t v = 0; v < vol_count; v++) {
    if (volumes[v].kind != VOL_SPOOL) {
      return 0;
    }
    DIR *dp = opendir(volumes[v].path);
    if (dp == NULL) {
      return 0;
    }
    size_t dir_len = strlen(volumes[v].path);
    struct dirent *ent;
    while ((ent = readdir(dp)) != NULL) {
      uint64_t num = 0;
      if (!parse_spool_filename(ent->d_name, &num)) {
        continue;
      }
      size_t name_len = strlen(ent->d_name);
      char *full = malloc(dir_len + 1 + name_len + 1);
      if (full == NULL) {
        continue;
      }
      memcpy(full, volumes[v].path, dir_len);
      full[dir_len] = '/';
      memcpy(full + dir_len + 1, ent->d_name, name_len + 1);
      struct stat sb;
      if (stat(full, &sb) == 0 && S_ISREG(sb.st_mode) && sb.st_size > 0) {
        total += (uint64_t)sb.st_size;
      }
      free(full);
    }
    closedir(dp);
  }
  return total;
}

static void print_usage(FILE *out) {
  fprintf(
      out,
      "Usage: neotape_rescue [OPTIONS] (--tape DEV | --spool DIR)...\n"
      "\n"
      "Standalone C99 disaster-recovery extractor for NeoTape v1 archives.\n"
      "Emits verified ch_content bytes to stdout (or -o FILE) and diagnostics "
      "to stderr.\n"
      "\n"
      "Options:\n"
      "  --tape DEV           Read one volume from a tape device (repeatable, "
      "in volume order)\n"
      "  --spool DIR          Read one volume from a spool directory "
      "(repeatable, in volume order)\n"
      "  --prompt-next        Prompt on /dev/tty to load the next cartridge "
      "into the last --tape\n"
      "                       device if the archive has not reached "
      "archive_end\n"
      "  --strict             Reject damaged ch_catalog frames instead of "
      "downgrading them\n"
      "  -B, --buffer-size S  Total pipeline buffer size (`2M`..`2G`, default "
      "`64M`, `0` = single-threaded)\n"
      "  --progress MODE      1-second progress display (`auto`, `always`, or "
      "`never`, default `auto`)\n"
      "  -o, --output F       Write verified ch_content to F instead of "
      "stdout ('-' = stdout)\n"
      "  -h, --help           Show this help text and exit 0\n");
}

int main(int argc, char **argv) {
  VolumeSpec *volumes = NULL;
  size_t vol_count = 0;
  size_t vol_cap = 0;
  const char *output_path = NULL;
  bool prompt_next = false;
  bool strict = false;
  size_t buffer_bytes = NT_DEFAULT_BUFFER_SIZE;
  ProgressMode progress_mode = PROG_MODE_AUTO;

  for (int i = 1; i < argc; i++) {
    const char *arg = argv[i];
    if (strcmp(arg, "-h") == 0 || strcmp(arg, "--help") == 0) {
      print_usage(stdout);
      free(volumes);
      return 0;
    } else if (strcmp(arg, "--tape") == 0 || strcmp(arg, "--spool") == 0) {
      if (i + 1 >= argc) {
        rescue_diagf("neotape_rescue: %s requires a value\n", arg);
        free(volumes);
        return 2;
      }
      if (vol_count == vol_cap) {
        size_t new_cap = (vol_cap == 0) ? 8 : vol_cap * 2;
        VolumeSpec *grown = realloc(volumes, new_cap * sizeof(VolumeSpec));
        if (grown == NULL) {
          rescue_diagf("neotape_rescue: out of memory\n");
          free(volumes);
          return 1;
        }
        volumes = grown;
        vol_cap = new_cap;
      }
      volumes[vol_count].kind =
          (strcmp(arg, "--tape") == 0) ? VOL_TAPE : VOL_SPOOL;
      volumes[vol_count].path = argv[++i];
      vol_count++;
    } else if (strcmp(arg, "--prompt-next") == 0) {
      prompt_next = true;
    } else if (strcmp(arg, "--strict") == 0) {
      strict = true;
    } else if (strcmp(arg, "--progress") == 0 ||
               strncmp(arg, "--progress=", 11) == 0) {
      const char *val = NULL;
      if (arg[10] == '=') {
        val = arg + 11;
      } else {
        if (i + 1 >= argc) {
          rescue_diagf("neotape_rescue: --progress requires a value\n");
          free(volumes);
          return 2;
        }
        val = argv[++i];
      }
      if (!parse_progress_mode(val, &progress_mode)) {
        rescue_diagf("neotape_rescue: invalid --progress value (expected auto, "
                "always, or never)\n");
        free(volumes);
        return 2;
      }
    } else if (strcmp(arg, "-B") == 0 || strcmp(arg, "--buffer-size") == 0) {
      if (i + 1 >= argc) {
        rescue_diagf("neotape_rescue: %s requires a value\n", arg);
        free(volumes);
        return 2;
      }
      if (!parse_buffer_size(argv[++i], &buffer_bytes)) {
        rescue_diagf("neotape_rescue: invalid --buffer-size (expected 0 or 2M..2G)\n");
        free(volumes);
        return 2;
      }
    } else if (strcmp(arg, "-o") == 0 || strcmp(arg, "--output") == 0) {
      if (i + 1 >= argc) {
        rescue_diagf("neotape_rescue: %s requires a value\n", arg);
        free(volumes);
        return 2;
      }
      output_path = argv[++i];
    } else {
      rescue_diagf("neotape_rescue: unknown argument: %s\n", arg);
      print_usage(stderr);
      free(volumes);
      return 2;
    }
  }

  if (vol_count == 0) {
    rescue_diagf("neotape_rescue: at least one --tape or --spool input is "
            "required\n");
    print_usage(stderr);
    free(volumes);
    return 2;
  }
  if (prompt_next && volumes[vol_count - 1].kind != VOL_TAPE) {
    rescue_diagf("neotape_rescue: --prompt-next requires the final input to be "
            "--tape\n");
    free(volumes);
    return 2;
  }

  signal(SIGPIPE, SIG_IGN);

  int out_fd = STDOUT_FILENO;
  bool close_out = false;
  if (output_path != NULL && strcmp(output_path, "-") != 0) {
    out_fd = open(output_path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (out_fd < 0) {
      rescue_diagf("neotape_rescue: open output %s failed: %s\n",
              output_path, strerror(errno));
      free(volumes);
      return 1;
    }
    close_out = true;
  }

  uint8_t *buf = malloc(NT_MAX_RECORD_SIZE);
  if (buf == NULL) {
    rescue_diagf("neotape_rescue: failed to allocate 8 MiB record buffer\n");
    if (close_out) {
      close(out_fd);
    }
    free(volumes);
    return 1;
  }

  RescueState st;
  rescue_state_init(&st, out_fd, strict);

  ProgressRenderMode render_mode =
      resolve_progress_mode(progress_mode, !close_out);
  uint64_t total_expected =
      (render_mode != PROG_RENDER_DISABLED)
          ? compute_spools_total_bytes(volumes, vol_count, prompt_next)
          : 0;

  RescuePipeline pipe;
  if (!pipeline_init(&pipe, &st, buffer_bytes, render_mode, total_expected)) {
    if (close_out) {
      close(out_fd);
    }
    free(buf);
    free(volumes);
    return 1;
  }

  bool ok = true;
  bool archive_closed = false;
  for (size_t i = 0; ok && i < vol_count && !archive_closed; i++) {
    if (volumes[i].kind == VOL_TAPE) {
      ok = read_tape_volume(&pipe, volumes[i].path, buf);
    } else {
      ok = read_spool_volume(&pipe, volumes[i].path, buf);
    }
    if (ok) {
      ok = pipeline_volume_barrier(&pipe, &archive_closed);
    }
  }

  while (ok && prompt_next && !archive_closed) {
    const char *dev = volumes[vol_count - 1].path;
    progress_set_paused(&pipe, true);
    bool cont = prompt_next_cartridge(dev);
    progress_set_paused(&pipe, false);
    if (!cont) {
      rescue_diagf("neotape_rescue: aborted before archive_end\n");
      ok = false;
      break;
    }
    ok = read_tape_volume(&pipe, dev, buf);
    if (ok) {
      ok = pipeline_volume_barrier(&pipe, &archive_closed);
    }
  }

  ok = pipeline_finish(&pipe, ok);

  if (ok && st.phase != PHASE_CLOSED) {
    rescue_diagf("neotape_rescue: input ended before archive_end "
            "(last_global_seq=%" PRIu64 ")\n",
            st.next_global_seq - 1);
    ok = false;
  }

  if (close_out && close(out_fd) != 0) {
    rescue_diagf("neotape_rescue: close output %s failed: %s\n", output_path,
            strerror(errno));
    ok = false;
  }

  free(buf);
  free(volumes);

  if (!ok) {
    return 1;
  }

  rescue_diagf("neotape_rescue: archive verified: slices=%" PRIu64
          " content_bytes=%" PRIu64 " content_frames=%" PRIu64
          " catalog_frames=%" PRIu64 " dropped_catalog_frames=%" PRIu64
          " suppressed_replays=%" PRIu64 "\n",
          st.last_slice, st.total_content_bytes, st.content_frames,
          st.catalog_frames, st.dropped_catalog_frames,
          st.suppressed_replays);
  return 0;
}
