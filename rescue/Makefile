CC ?= cc
BLAKE3_DIR ?= $(if $(wildcard blake3/blake3.c),blake3,../3rdparty/BLAKE3/c)
UNAME_M := $(shell uname -m)

# Set PORTABLE=1 to force scalar C99 BLAKE3 with zero SIMD intrinsics.
# Set THREADS=0 to build single-threaded with zero pthread dependency.
PORTABLE ?= 0
THREADS ?= 1

CFLAGS ?= -O2
WARN_FLAGS := -Wall -Wextra

ifeq ($(THREADS),0)
THREAD_CFLAGS := -DNEOTAPE_RESCUE_NO_THREADS
THREAD_LDFLAGS :=
else
THREAD_CFLAGS := -pthread
THREAD_LDFLAGS := -pthread
endif

SIMD_OBJS :=
SIMD_DEFS :=

ifeq ($(PORTABLE),1)
SIMD_DEFS := \
	-DBLAKE3_NO_SSE2 \
	-DBLAKE3_NO_SSE41 \
	-DBLAKE3_NO_AVX2 \
	-DBLAKE3_NO_AVX512 \
	-DBLAKE3_USE_NEON=0
else ifneq ($(filter x86_64 amd64,$(UNAME_M)),)
SIMD_DEFS := -DBLAKE3_USE_NEON=0
SIMD_OBJS := blake3_sse2.o blake3_sse41.o blake3_avx2.o blake3_avx512.o
else ifneq ($(filter aarch64 arm64,$(UNAME_M)),)
SIMD_DEFS := \
	-DBLAKE3_NO_SSE2 \
	-DBLAKE3_NO_SSE41 \
	-DBLAKE3_NO_AVX2 \
	-DBLAKE3_NO_AVX512 \
	-DBLAKE3_USE_NEON=1
SIMD_OBJS := blake3_neon.o
else
SIMD_DEFS := \
	-DBLAKE3_NO_SSE2 \
	-DBLAKE3_NO_SSE41 \
	-DBLAKE3_NO_AVX2 \
	-DBLAKE3_NO_AVX512 \
	-DBLAKE3_USE_NEON=0
endif

COMMON_FLAGS := -std=c99 $(CFLAGS) $(WARN_FLAGS) -I$(BLAKE3_DIR) $(SIMD_DEFS) $(THREAD_CFLAGS)
BASE_OBJS := neotape_rescue.o blake3.o blake3_dispatch.o blake3_portable.o
ALL_OBJS := $(BASE_OBJS) $(SIMD_OBJS)
BLAKE3_HDRS := $(BLAKE3_DIR)/blake3.h $(BLAKE3_DIR)/blake3_impl.h

# Invalidate stale objects whenever CC, CFLAGS, PORTABLE, or THREADS changes
# (even across rapid rebuilds within the same filesystem timestamp tick).
BUILD_FLAGS_FILE := .build-flags
BUILD_FLAGS_SIG := $(CC)|$(COMMON_FLAGS)|$(THREAD_LDFLAGS)
ifeq ($(filter clean,$(MAKECMDGOALS)),)
_SYNC_FLAGS := $(shell printf '%s\n' '$(BUILD_FLAGS_SIG)' | cmp -s - $(BUILD_FLAGS_FILE) 2>/dev/null || { rm -f neotape_rescue *.o; printf '%s\n' '$(BUILD_FLAGS_SIG)' > $(BUILD_FLAGS_FILE); })
endif

.PHONY: all clean

all: neotape_rescue

$(BUILD_FLAGS_FILE):
	printf '%s\n' '$(BUILD_FLAGS_SIG)' > $@

neotape_rescue: $(ALL_OBJS)
	$(CC) $(COMMON_FLAGS) $(ALL_OBJS) -o $@ $(THREAD_LDFLAGS)

neotape_rescue.o: neotape_rescue.c $(BLAKE3_DIR)/blake3.h $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -c $< -o $@

blake3.o: $(BLAKE3_DIR)/blake3.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -c $< -o $@

blake3_dispatch.o: $(BLAKE3_DIR)/blake3_dispatch.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -c $< -o $@

blake3_portable.o: $(BLAKE3_DIR)/blake3_portable.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -c $< -o $@

blake3_sse2.o: $(BLAKE3_DIR)/blake3_sse2.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -msse2 -c $< -o $@

blake3_sse41.o: $(BLAKE3_DIR)/blake3_sse41.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -msse4.1 -c $< -o $@

blake3_avx2.o: $(BLAKE3_DIR)/blake3_avx2.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -mavx2 -c $< -o $@

blake3_avx512.o: $(BLAKE3_DIR)/blake3_avx512.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -mavx512f -mavx512vl -c $< -o $@

blake3_neon.o: $(BLAKE3_DIR)/blake3_neon.c $(BLAKE3_HDRS) $(BUILD_FLAGS_FILE)
	$(CC) $(COMMON_FLAGS) -c $< -o $@

clean:
	rm -f neotape_rescue *.o $(BUILD_FLAGS_FILE)
