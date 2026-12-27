CC ?= cc
BLAKE3_DIR ?= $(if $(wildcard blake3/blake3.c),blake3,../3rdparty/BLAKE3/c)

PORTABLE_DEFS := \
	-DBLAKE3_NO_SSE2 \
	-DBLAKE3_NO_SSE41 \
	-DBLAKE3_NO_AVX2 \
	-DBLAKE3_NO_AVX512 \
	-DBLAKE3_USE_NEON=0

CFLAGS ?= -O2
WARN_FLAGS := -Wall -Wextra -Werror
BLAKE3_SRCS := \
	$(BLAKE3_DIR)/blake3.c \
	$(BLAKE3_DIR)/blake3_dispatch.c \
	$(BLAKE3_DIR)/blake3_portable.c

.PHONY: all clean

all: neotape_rescue

neotape_rescue: neotape_rescue.c $(BLAKE3_SRCS) $(BLAKE3_DIR)/blake3.h $(BLAKE3_DIR)/blake3_impl.h
	$(CC) -std=c99 $(CFLAGS) $(WARN_FLAGS) -I$(BLAKE3_DIR) $(PORTABLE_DEFS) \
		neotape_rescue.c $(BLAKE3_SRCS) -o $@

clean:
	rm -f neotape_rescue
