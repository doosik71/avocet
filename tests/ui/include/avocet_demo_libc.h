/* libc-style subset used by the Week 41 FFI UI tests (RFC-0004 pinning and W6030). */
#ifndef AVOCET_DEMO_LIBC_H
#define AVOCET_DEMO_LIBC_H

#include <stddef.h>
#include <stdint.h>

void *malloc(size_t size);
void free(void *ptr);
const char *getenv(const char *name);
size_t strlen(const char *s);

/* Reads `len` bytes from `src`, writes at most `len` bytes into `dst`, returns bytes written. */
int64_t compress_into(unsigned char *dst, const unsigned char *src, size_t len);

/* Registers `buf` for asynchronous I/O; the pointer stays in use until `io_complete`. */
int io_submit_read(unsigned char *buf, size_t len);

/* Week 42: integer constants and a `c_layout` struct read through `ffi.Ptr<T>`. Only the leading
   (portable) fields of `struct lconv` are declared; their offsets match every C runtime. */
#define AVOCET_DEMO_ANSWER (40 + 2)
#define AVOCET_DEMO_FLAGS  (1 << 4 | 0x3)
struct lconv {
    char *decimal_point;
    char *thousands_sep;
    char *grouping;
};
struct lconv *localeconv(void);
int abs(int x);

#endif
