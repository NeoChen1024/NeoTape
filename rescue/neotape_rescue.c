/*
 * neotape_rescue.c - Minimal standalone C99 disaster-recovery extractor for
 * NeoTape header_version = 1 archives.
 *
 * Reads ordered --tape and/or --spool volumes, enforces full v1 framing,
 * header, padding, single-pass BLAKE3 frame_hash, archive identity, replay
 * suppression, non-interleaved channel ordering, and archive_end chain
 * verification, and writes verified ch_content bytes to stdout (or -o FILE).
 *
 * Dependencies: standard C99 + POSIX headers (+ <sys/mtio.h> on Linux) and the
 * portable BLAKE3 C implementation (blake3.c, blake3_dispatch.c,
 * blake3_portable.c).
 */

#define _POSIX_C_SOURCE 200809L
#ifdef __linux__
#define _DEFAULT_SOURCE
#endif

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#ifdef __linux__
#include <sys/ioctl.h>
#include <sys/mtio.h>
#endif

#include "blake3.h"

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
      fprintf(stderr, "neotape_rescue: write output failed: %s\n",
              strerror(errno));
      return false;
    }
    if (n == 0) {
      fprintf(stderr, "neotape_rescue: write output returned 0 bytes\n");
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
    fprintf(stderr,
            "neotape_rescue: record shorter than 512-byte header (%zu bytes)\n",
            rec_len);
    return DECODE_ERR;
  }
  if (memcmp(rec, NT_MAGIC, sizeof(NT_MAGIC)) != 0) {
    fprintf(stderr, "neotape_rescue: invalid NeoTape magic\n");
    return DECODE_ERR;
  }
  if (rec[8] != NT_HEADER_VERSION) {
    fprintf(stderr, "neotape_rescue: unsupported header_version %u\n",
            (unsigned)rec[8]);
    return DECODE_ERR;
  }
  uint8_t payload_kind = rec[9];
  if (payload_kind != NT_PAYLOAD_RAW && payload_kind != NT_PAYLOAD_PAX) {
    fprintf(stderr, "neotape_rescue: invalid payload_kind %u\n",
            (unsigned)payload_kind);
    return DECODE_ERR;
  }
  uint16_t block_kib = read_le16(rec + 10);
  if (block_kib < NT_MIN_BLOCK_KIB || block_kib > NT_MAX_BLOCK_KIB) {
    fprintf(stderr, "neotape_rescue: volume_block_size_kib %u out of range\n",
            (unsigned)block_kib);
    return DECODE_ERR;
  }
  size_t expected_size = (size_t)block_kib * 1024U;
  if (rec_len != expected_size) {
    fprintf(stderr,
            "neotape_rescue: record size mismatch (got %zu, expected %zu)\n",
            rec_len, expected_size);
    return DECODE_ERR;
  }
  if (!is_all_zero(rec + 12, 4)) {
    fprintf(stderr, "neotape_rescue: non-zero _archive_reserved0\n");
    return DECODE_ERR;
  }

  /* Validate archive_name (offset 16..80): NUL-terminated, zero-padded, UTF-8. */
  const uint8_t *name_raw = rec + 16;
  const uint8_t *nul = memchr(name_raw, '\0', NT_NAME_SIZE);
  if (nul == NULL) {
    fprintf(stderr, "neotape_rescue: archive_name missing NUL terminator\n");
    return DECODE_ERR;
  }
  size_t name_len = (size_t)(nul - name_raw);
  if (!is_all_zero(name_raw + name_len, NT_NAME_SIZE - name_len)) {
    fprintf(stderr, "neotape_rescue: non-zero bytes after archive_name NUL\n");
    return DECODE_ERR;
  }
  if (!is_valid_utf8(name_raw, name_len)) {
    fprintf(stderr, "neotape_rescue: archive_name is not valid UTF-8\n");
    return DECODE_ERR;
  }

  const uint8_t *archive_uid = rec + 80;
  const uint8_t *base_uid = rec + 112;
  if (is_all_zero(archive_uid, NT_UID_SIZE)) {
    fprintf(stderr, "neotape_rescue: archive_uid must not be all zero\n");
    return DECODE_ERR;
  }
  if (memcmp(archive_uid, base_uid, NT_UID_SIZE) == 0) {
    fprintf(stderr, "neotape_rescue: base_archive_uid equals archive_uid\n");
    return DECODE_ERR;
  }
  if (!is_all_zero(rec + 152, 8)) {
    fprintf(stderr, "neotape_rescue: non-zero _archive_reserved1\n");
    return DECODE_ERR;
  }

  uint64_t volume_seq = read_le64(rec + 160);
  uint64_t slice_seq = read_le64(rec + 168);
  uint8_t ch_type = rec[176];
  if (!is_all_zero(rec + 177, 3)) {
    fprintf(stderr, "neotape_rescue: non-zero _frame_reserved0\n");
    return DECODE_ERR;
  }
  uint32_t payload_size = read_le32(rec + 180);
  uint64_t flags = read_le64(rec + 184);
  uint64_t global_seq = read_le64(rec + 192);
  uint64_t channel_seq = read_le64(rec + 200);

  if ((flags & ~NT_FLAG_VALID_MASK) != 0) {
    fprintf(stderr, "neotape_rescue: reserved flags bits are non-zero\n");
    return DECODE_ERR;
  }
  if (global_seq == 0) {
    fprintf(stderr, "neotape_rescue: global_frame_seq_num must be >= 1\n");
    return DECODE_ERR;
  }
  if (!is_all_zero(rec + 208, 72)) {
    fprintf(stderr, "neotape_rescue: non-zero _reserved field\n");
    return DECODE_ERR;
  }

  size_t max_payload = expected_size - NT_HEADER_SIZE;
  if ((size_t)payload_size > max_payload) {
    fprintf(stderr,
            "neotape_rescue: frame_payload_size %" PRIu32
            " exceeds capacity %zu\n",
            payload_size, max_payload);
    return DECODE_ERR;
  }

  bool is_end = (flags & NT_FLAG_END) != 0;
  bool is_signed = (flags & NT_FLAG_SIGNED) != 0;
  bool has_sideband = (flags & NT_FLAG_SIDEBAND) != 0;

  if (ch_type == NT_CH_CONTENT) {
    if (slice_seq == 0) {
      fprintf(stderr, "neotape_rescue: ch_content slice_seq_num must be >= 1\n");
      return DECODE_ERR;
    }
    if (channel_seq == 0) {
      fprintf(stderr,
              "neotape_rescue: ch_content channel_frame_seq_num must be >= 1\n");
      return DECODE_ERR;
    }
    if (has_sideband || !is_all_zero(rec + 280, NT_SIDEBAND_SIZE)) {
      fprintf(stderr,
              "neotape_rescue: ch_content must have SIDEBAND=0 and zero sideband\n");
      return DECODE_ERR;
    }
    if (!is_end && (size_t)payload_size != max_payload) {
      fprintf(stderr,
              "neotape_rescue: non-END ch_content frame is not full capacity\n");
      return DECODE_ERR;
    }
  } else if (ch_type == NT_CH_CATALOG) {
    if (slice_seq != 0) {
      fprintf(stderr, "neotape_rescue: ch_catalog slice_seq_num must be 0\n");
      return DECODE_ERR;
    }
    if (channel_seq == 0) {
      fprintf(stderr,
              "neotape_rescue: ch_catalog channel_frame_seq_num must be >= 1\n");
      return DECODE_ERR;
    }
    if (has_sideband || !is_all_zero(rec + 280, NT_SIDEBAND_SIZE)) {
      fprintf(stderr,
              "neotape_rescue: ch_catalog must have SIDEBAND=0 and zero sideband\n");
      return DECODE_ERR;
    }
    if (!is_end && (size_t)payload_size != max_payload) {
      fprintf(stderr,
              "neotape_rescue: non-END ch_catalog frame is not full capacity\n");
      return DECODE_ERR;
    }
  } else if (ch_type == NT_CH_ARCHIVE_END) {
    if (slice_seq != 0 || channel_seq != 0 || payload_size != 0) {
      fprintf(stderr,
              "neotape_rescue: archive_end requires slice=0, ch_seq=0, payload=0\n");
      return DECODE_ERR;
    }
    if (!is_end || !has_sideband) {
      fprintf(stderr,
              "neotape_rescue: archive_end requires END=1 and SIDEBAND=1\n");
      return DECODE_ERR;
    }
    if (!is_all_zero(rec + 328, 80)) {
      fprintf(stderr,
              "neotape_rescue: archive_end _sideband_reserved is non-zero\n");
      return DECODE_ERR;
    }
  } else {
    fprintf(stderr, "neotape_rescue: unknown channel_type %u\n",
            (unsigned)ch_type);
    return DECODE_ERR;
  }

  /* Signature field structural check (integrity-only mode). */
  if (!is_signed) {
    if (!is_all_zero(rec + 408, NT_SIGNATURE_SIZE)) {
      fprintf(stderr,
              "neotape_rescue: non-zero signature bytes when SIGNED=0\n");
      return DECODE_ERR;
    }
  } else {
    if (is_all_zero(rec + 408, NT_SIGNATURE_SIZE)) {
      fprintf(stderr, "neotape_rescue: all-zero signature when SIGNED=1\n");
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
    fprintf(stderr,
            "neotape_rescue: notice: archive frames are signed; this minimal "
            "rescue tool verifies BLAKE3 integrity only and does not verify "
            "Ed25519 signatures\n");
  }

  if (!st->has_identity) {
    st->has_identity = true;
    memcpy(st->prefix, rec, NT_PREFIX_SIZE);
    st->archive_record_size = hdr->record_size;

    char uid_hex[NT_UID_SIZE * 2 + 1];
    format_hex(hdr->archive_uid, NT_UID_SIZE, uid_hex);
    fprintf(stderr,
            "neotape_rescue: archive \"%s\" uid=%s payload=%s block=%uKiB\n",
            hdr->archive_name, uid_hex,
            hdr->payload_kind == NT_PAYLOAD_PAX ? "pax" : "raw",
            (unsigned)hdr->volume_block_size_kib);

    if (!is_all_zero(hdr->base_archive_uid, NT_UID_SIZE)) {
      char base_hex[NT_UID_SIZE * 2 + 1];
      format_hex(hdr->base_archive_uid, NT_UID_SIZE, base_hex);
      fprintf(stderr,
              "neotape_rescue: WARNING: archive depends on parent "
              "base_archive_uid=%s; emitting only this archive's ch_content "
              "stream without applying parent deltas\n",
              base_hex);
    }
    return true;
  }

  if (memcmp(st->prefix, rec, NT_PREFIX_SIZE) != 0) {
    fprintf(stderr,
            "neotape_rescue: archive-constant prefix mismatch at "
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
                                   size_t rec_len) {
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
      fprintf(stderr, "neotape_rescue: %s at global_seq=%" PRIu64 "\n",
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
    fprintf(stderr,
            "neotape_rescue: WARNING: downgraded advisory ch_catalog integrity "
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
      fprintf(stderr,
              "neotape_rescue: non-contiguous replay (got global_seq=%" PRIu64
              ", expected %" PRIu64 ")\n",
              hdr.global_frame_seq_num, st->active_replay_next);
      return false;
    }
    const ReplayEntry *entry =
        lookup_replay_entry(st, hdr.global_frame_seq_num);
    if (entry == NULL) {
      fprintf(stderr,
              "neotape_rescue: replay verification failed: global_seq=%" PRIu64
              " is outside the 1024-frame replay window\n",
              hdr.global_frame_seq_num);
      return false;
    }
    if (!entry->advisory_dropped &&
        memcmp(entry->logical_hash, logical_hash, NT_HASH_SIZE) != 0) {
      fprintf(stderr,
              "neotape_rescue: conflicting replay at global_seq=%" PRIu64 "\n",
              hdr.global_frame_seq_num);
      return false;
    }
    st->suppressed_replays++;
    fprintf(stderr, "neotape_rescue: suppressed replay global_seq=%" PRIu64 "\n",
            hdr.global_frame_seq_num);
    if (hdr.global_frame_seq_num + 1 < st->next_global_seq) {
      st->active_replay_next = hdr.global_frame_seq_num + 1;
    } else {
      st->active_replay_next = 0;
    }
    return true;
  }

  if (st->active_replay_next != 0) {
    fprintf(stderr,
            "neotape_rescue: replay suffix ended before reaching "
            "global_seq=%" PRIu64 "\n",
            st->next_global_seq - 1);
    return false;
  }
  if (st->phase == PHASE_CLOSED) {
    fprintf(stderr,
            "neotape_rescue: unexpected new frame after archive_end at "
            "global_seq=%" PRIu64 "\n",
            hdr.global_frame_seq_num);
    return false;
  }
  if (hdr.global_frame_seq_num != st->next_global_seq) {
    fprintf(stderr,
            "neotape_rescue: sequence gap (got global_seq=%" PRIu64
            ", expected %" PRIu64 ")\n",
            hdr.global_frame_seq_num, st->next_global_seq);
    return false;
  }

  bool is_end = (hdr.flags & NT_FLAG_END) != 0;

  if (hdr.channel_type == NT_CH_CATALOG) {
    if (st->phase == PHASE_START) {
      if (hdr.channel_frame_seq_num != 1) {
        fprintf(stderr,
                "neotape_rescue: ch_catalog must start at channel_seq=1\n");
        return false;
      }
      st->phase = is_end ? PHASE_AFTER_CATALOG : PHASE_IN_CATALOG;
      st->next_ch_seq = 2;
    } else if (st->phase == PHASE_IN_CATALOG) {
      if (hdr.channel_frame_seq_num != st->next_ch_seq) {
        fprintf(stderr,
                "neotape_rescue: ch_catalog sequence mismatch (got %" PRIu64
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
      fprintf(stderr,
              "neotape_rescue: ch_catalog is only permitted before slice 1\n");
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
        fprintf(stderr,
                "neotape_rescue: first ch_content frame must have slice=1, "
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
        fprintf(stderr,
                "neotape_rescue: ch_content ordering mismatch (got "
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
        fprintf(stderr,
                "neotape_rescue: new ch_content slice mismatch (got "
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
      fprintf(stderr,
              "neotape_rescue: ch_content arrived before prior ch_catalog "
              "reached END\n");
      return false;
    }

    if (UINT64_MAX - st->total_content_bytes < hdr.frame_payload_size) {
      fprintf(stderr, "neotape_rescue: total_content_bytes overflow\n");
      return false;
    }
    if (hdr.frame_payload_size > 0 &&
        !write_all(st->out_fd, rec + NT_HEADER_SIZE, hdr.frame_payload_size)) {
      return false;
    }
    st->total_content_bytes += hdr.frame_payload_size;
    st->content_frames++;
    chain_archive_digest(st->digest_chain, logical_hash);
    record_replay_entry(st, hdr.global_frame_seq_num, logical_hash, false);
    st->next_global_seq++;
    return true;
  }

  /* NT_CH_ARCHIVE_END */
  if (st->phase == PHASE_IN_CATALOG || st->phase == PHASE_IN_CONTENT) {
    fprintf(stderr,
            "neotape_rescue: archive_end arrived while active stream had not "
            "reached END\n");
    return false;
  }
  uint64_t expected_slices =
      (st->phase == PHASE_AFTER_CONTENT) ? st->last_slice : 0;
  if (hdr.total_slices != expected_slices) {
    fprintf(stderr,
            "neotape_rescue: archive_end total_slices mismatch (header=%" PRIu64
            ", actual=%" PRIu64 ")\n",
            hdr.total_slices, expected_slices);
    return false;
  }
  if (hdr.total_content_bytes != st->total_content_bytes) {
    fprintf(stderr,
            "neotape_rescue: archive_end total_content_bytes mismatch "
            "(header=%" PRIu64 ", actual=%" PRIu64 ")\n",
            hdr.total_content_bytes, st->total_content_bytes);
    return false;
  }
  if (memcmp(hdr.archive_digest, st->digest_chain, NT_HASH_SIZE) != 0) {
    if (st->had_advisory_catalog_failure) {
      fprintf(stderr,
              "neotape_rescue: WARNING: archive_end archive_digest mismatch "
              "downgraded due to earlier advisory ch_catalog failure\n");
    } else {
      fprintf(stderr, "neotape_rescue: archive_end archive_digest mismatch\n");
      return false;
    }
  }

  record_replay_entry(st, hdr.global_frame_seq_num, logical_hash, false);
  st->next_global_seq++;
  st->phase = PHASE_CLOSED;
  return true;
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
      fprintf(stderr, "neotape_rescue: read %s failed: %s\n", label,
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

static bool read_spool_volume(RescueState *st, const char *dir_path,
                              uint8_t *buf) {
  DIR *dp = opendir(dir_path);
  if (dp == NULL) {
    fprintf(stderr, "neotape_rescue: open spool directory %s failed: %s\n",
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
      fprintf(stderr, "neotape_rescue: out of memory\n");
      ok = false;
      break;
    }
    memcpy(full, dir_path, dir_len);
    full[dir_len] = '/';
    memcpy(full + dir_len + 1, ent->d_name, name_len + 1);
    memcpy(name_copy, ent->d_name, name_len + 1);

    struct stat sb;
    if (stat(full, &sb) != 0) {
      fprintf(stderr, "neotape_rescue: stat %s failed: %s\n", full,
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
        fprintf(stderr, "neotape_rescue: out of memory\n");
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
    fprintf(stderr, "neotape_rescue: readdir %s failed: %s\n", dir_path,
            strerror(errno));
    ok = false;
  }
  closedir(dp);

  if (ok && count > 1) {
    qsort(files, count, sizeof(SpoolFile), cmp_spool_file);
    for (size_t i = 1; i < count; i++) {
      if (files[i].num == files[i - 1].num) {
        fprintf(stderr,
                "neotape_rescue: duplicate spool file number %" PRIu64
                " (%s and %s)\n",
                files[i].num, files[i - 1].name, files[i].name);
        ok = false;
        break;
      }
      if (files[i].num - files[i - 1].num > 1) {
        fprintf(stderr,
                "neotape_rescue: warning: missing spool file numbers between "
                "%" PRIu64 " and %" PRIu64 "\n",
                files[i - 1].num, files[i].num);
      }
    }
  }

  bool saw_neotape_on_vol = false;
  size_t vol_block_size = 0;
  uint64_t skipped_prefix_files = 0;

  for (size_t i = 0; ok && i < count && st->phase != PHASE_CLOSED; i++) {
    int fd = open(files[i].path, O_RDONLY);
    if (fd < 0) {
      fprintf(stderr, "neotape_rescue: open %s failed: %s\n", files[i].path,
              strerror(errno));
      ok = false;
      break;
    }

    while (ok && st->phase != PHASE_CLOSED) {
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
          fprintf(stderr,
                  "neotape_rescue: truncated NeoTape header in %s (%zu bytes)\n",
                  files[i].name, got);
          ok = false;
          break;
        }
        uint16_t kib = read_le16(buf + 10);
        if (kib < NT_MIN_BLOCK_KIB || kib > NT_MAX_BLOCK_KIB) {
          fprintf(stderr,
                  "neotape_rescue: invalid volume_block_size_kib %u in %s\n",
                  (unsigned)kib, files[i].name);
          ok = false;
          break;
        }
        vol_block_size = (size_t)kib * 1024U;
        saw_neotape_on_vol = true;
        if (skipped_prefix_files > 0) {
          fprintf(stderr,
                  "neotape_rescue: skipped %" PRIu64
                  " non-NeoTape BOT prefix files in %s\n",
                  skipped_prefix_files, dir_path);
        }
      } else if (got < NT_HEADER_SIZE) {
        fprintf(stderr,
                "neotape_rescue: warning: ignoring partial record at the end "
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
        fprintf(stderr,
                "neotape_rescue: warning: ignoring partial record at the end "
                "of %s\n",
                files[i].name);
        break;
      }

      if (!process_neotape_record(st, buf, vol_block_size)) {
        ok = false;
        break;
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

static bool read_tape_volume(RescueState *st, const char *dev_path,
                             uint8_t *buf) {
  int fd = open(dev_path, O_RDONLY | O_NONBLOCK);
  if (fd < 0) {
    fprintf(stderr, "neotape_rescue: open tape %s failed: %s\n", dev_path,
            strerror(errno));
    return false;
  }

  struct stat sb;
  if (fstat(fd, &sb) != 0 || !S_ISCHR(sb.st_mode)) {
    fprintf(stderr, "neotape_rescue: %s is not a character tape device\n",
            dev_path);
    close(fd);
    return false;
  }

  int flags = fcntl(fd, F_GETFL);
  if (flags < 0 || fcntl(fd, F_SETFL, flags & ~O_NONBLOCK) < 0) {
    fprintf(stderr, "neotape_rescue: clear O_NONBLOCK on %s failed: %s\n",
            dev_path, strerror(errno));
    close(fd);
    return false;
  }

#ifdef __linux__
  struct mtop op;
  op.mt_op = MTSETBLK;
  op.mt_count = 0;
  if (ioctl(fd, MTIOCTOP, &op) != 0) {
    fprintf(stderr,
            "neotape_rescue: warning: variable block mode unavailable on %s: "
            "%s\n",
            dev_path, strerror(errno));
  }
#endif

  bool ok = true;
  bool saw_neotape_on_vol = false;
  uint64_t skipped_prefix_records = 0;
  unsigned consecutive_eof = 0;

  while (ok && st->phase != PHASE_CLOSED) {
    size_t read_len =
        (saw_neotape_on_vol && st->archive_record_size > 0)
            ? st->archive_record_size
            : NT_MAX_RECORD_SIZE;
    ssize_t n = read(fd, buf, read_len);
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
#ifdef __linux__
      if ((errno == EIO || errno == ENOSPC) && tape_is_at_eod(fd)) {
        break;
      }
#endif
      fprintf(stderr, "neotape_rescue: read tape %s failed: %s\n", dev_path,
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
          memcmp(buf, NT_MAGIC, sizeof(NT_MAGIC)) != 0) {
        skipped_prefix_records++;
        continue;
      }
      saw_neotape_on_vol = true;
      if (skipped_prefix_records > 0) {
        fprintf(stderr,
                "neotape_rescue: skipped %" PRIu64
                " non-NeoTape BOT records on %s\n",
                skipped_prefix_records, dev_path);
      }
    }

    if (!process_neotape_record(st, buf, rec_len)) {
      ok = false;
      break;
    }
  }

  close(fd);
  return ok;
}

static bool prompt_next_cartridge(const char *dev_path) {
  FILE *tty = fopen("/dev/tty", "r+");
  if (tty == NULL) {
    fprintf(stderr,
            "neotape_rescue: --prompt-next requires an interactive /dev/tty\n");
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
      "  --tape DEV       Read one volume from a tape device (repeatable, "
      "in volume order)\n"
      "  --spool DIR      Read one volume from a spool directory (repeatable, "
      "in volume order)\n"
      "  --prompt-next    Prompt on /dev/tty to load the next cartridge into "
      "the last --tape\n"
      "                   device if the archive has not reached archive_end\n"
      "  --strict         Reject damaged ch_catalog frames instead of "
      "downgrading them\n"
      "  -o, --output F   Write verified ch_content to F instead of stdout "
      "('-' = stdout)\n"
      "  -h, --help       Show this help text and exit 0\n");
}

int main(int argc, char **argv) {
  VolumeSpec *volumes = NULL;
  size_t vol_count = 0;
  size_t vol_cap = 0;
  const char *output_path = NULL;
  bool prompt_next = false;
  bool strict = false;

  for (int i = 1; i < argc; i++) {
    const char *arg = argv[i];
    if (strcmp(arg, "-h") == 0 || strcmp(arg, "--help") == 0) {
      print_usage(stdout);
      free(volumes);
      return 0;
    } else if (strcmp(arg, "--tape") == 0 || strcmp(arg, "--spool") == 0) {
      if (i + 1 >= argc) {
        fprintf(stderr, "neotape_rescue: %s requires a value\n", arg);
        free(volumes);
        return 2;
      }
      if (vol_count == vol_cap) {
        size_t new_cap = (vol_cap == 0) ? 8 : vol_cap * 2;
        VolumeSpec *grown = realloc(volumes, new_cap * sizeof(VolumeSpec));
        if (grown == NULL) {
          fprintf(stderr, "neotape_rescue: out of memory\n");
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
    } else if (strcmp(arg, "-o") == 0 || strcmp(arg, "--output") == 0) {
      if (i + 1 >= argc) {
        fprintf(stderr, "neotape_rescue: %s requires a value\n", arg);
        free(volumes);
        return 2;
      }
      output_path = argv[++i];
    } else {
      fprintf(stderr, "neotape_rescue: unknown argument: %s\n", arg);
      print_usage(stderr);
      free(volumes);
      return 2;
    }
  }

  if (vol_count == 0) {
    fprintf(stderr,
            "neotape_rescue: at least one --tape or --spool input is "
            "required\n");
    print_usage(stderr);
    free(volumes);
    return 2;
  }
  if (prompt_next && volumes[vol_count - 1].kind != VOL_TAPE) {
    fprintf(stderr,
            "neotape_rescue: --prompt-next requires the final input to be "
            "--tape\n");
    free(volumes);
    return 2;
  }

  int out_fd = STDOUT_FILENO;
  bool close_out = false;
  if (output_path != NULL && strcmp(output_path, "-") != 0) {
    out_fd = open(output_path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (out_fd < 0) {
      fprintf(stderr, "neotape_rescue: open output %s failed: %s\n",
              output_path, strerror(errno));
      free(volumes);
      return 1;
    }
    close_out = true;
  }

  uint8_t *buf = malloc(NT_MAX_RECORD_SIZE);
  if (buf == NULL) {
    fprintf(stderr, "neotape_rescue: failed to allocate 8 MiB record buffer\n");
    if (close_out) {
      close(out_fd);
    }
    free(volumes);
    return 1;
  }

  RescueState st;
  rescue_state_init(&st, out_fd, strict);

  bool ok = true;
  for (size_t i = 0; ok && i < vol_count && st.phase != PHASE_CLOSED; i++) {
    if (volumes[i].kind == VOL_TAPE) {
      ok = read_tape_volume(&st, volumes[i].path, buf);
    } else {
      ok = read_spool_volume(&st, volumes[i].path, buf);
    }
  }

  while (ok && prompt_next && st.phase != PHASE_CLOSED) {
    const char *dev = volumes[vol_count - 1].path;
    if (!prompt_next_cartridge(dev)) {
      fprintf(stderr, "neotape_rescue: aborted before archive_end\n");
      ok = false;
      break;
    }
    ok = read_tape_volume(&st, dev, buf);
  }

  if (ok && st.phase != PHASE_CLOSED) {
    fprintf(stderr,
            "neotape_rescue: input ended before archive_end "
            "(last_global_seq=%" PRIu64 ")\n",
            st.next_global_seq - 1);
    ok = false;
  }

  if (close_out && close(out_fd) != 0) {
    fprintf(stderr, "neotape_rescue: close output %s failed: %s\n", output_path,
            strerror(errno));
    ok = false;
  }

  free(buf);
  free(volumes);

  if (!ok) {
    return 1;
  }

  fprintf(stderr,
          "neotape_rescue: archive verified: slices=%" PRIu64
          " content_bytes=%" PRIu64 " content_frames=%" PRIu64
          " catalog_frames=%" PRIu64 " dropped_catalog_frames=%" PRIu64
          " suppressed_replays=%" PRIu64 "\n",
          st.last_slice, st.total_content_bytes, st.content_frames,
          st.catalog_frames, st.dropped_catalog_frames,
          st.suppressed_replays);
  return 0;
}
