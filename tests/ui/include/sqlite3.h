/*
 * Minimal sqlite3.h API surface used by the Week 41 FFI UI tests (RFC-0004).
 * Only prototypes are needed: `use c` projects signatures, it does not link sqlite.
 */
#ifndef AVOCET_TEST_SQLITE3_H
#define AVOCET_TEST_SQLITE3_H

#ifdef __cplusplus
extern "C" {
#endif

#define SQLITE_API

typedef struct sqlite3 sqlite3;

SQLITE_API const char *sqlite3_libversion(void);
SQLITE_API const char *sqlite3_errmsg(sqlite3 *db);
SQLITE_API int sqlite3_open(const char *filename, sqlite3 **ppDb);
SQLITE_API int sqlite3_close(sqlite3 *db);

#ifdef __cplusplus
}
#endif

#endif
