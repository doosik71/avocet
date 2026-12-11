// C runtime declarations used by the FFI repair tasks.
typedef unsigned long size_t;
size_t strlen(const char *s);
int strcmp(const char *left, const char *right);
int strncmp(const char *left, const char *right, size_t count);
int abs(int value);
long labs(long value);
int atoi(const char *s);
long atol(const char *s);
const char *getenv(const char *name);
void *malloc(size_t size);
void free(void *ptr);
