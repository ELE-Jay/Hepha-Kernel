#ifndef MELDRT_WAMR_PLATFORM_INTERNAL_H
#define MELDRT_WAMR_PLATFORM_INTERNAL_H

#include <assert.h>
#include <ctype.h>
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>

typedef uintptr_t korp_tid;
typedef unsigned int korp_mutex;
/* Declaration-only types for WAMR extensions disabled by this port. */
typedef unsigned int korp_cond;
typedef unsigned int korp_rwlock;
typedef unsigned int korp_sem;
typedef int os_file_handle;
typedef int os_raw_file_handle;
typedef void *os_dir_stream;

int os_getpagesize(void);
static inline os_file_handle os_get_invalid_handle(void) { return -1; }

#endif
