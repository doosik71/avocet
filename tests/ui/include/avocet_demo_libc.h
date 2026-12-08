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

#endif
