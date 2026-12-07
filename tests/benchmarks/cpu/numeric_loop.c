#include <stdint.h>
#include <stdio.h>

static inline int64_t mix_step(int64_t acc, int64_t i) {
    int64_t v = (i * 31 + 17) % 97;
    return acc + v;
}

static int64_t numeric_kernel(int64_t n) {
    int64_t acc = 0;
    for (int64_t i = 0; i < n; i++) {
        acc = mix_step(acc, i);
    }
    return acc;
}

int main(int argc, char** argv) {
    (void)argv;
    int64_t n = 50000000 + (int64_t)(argc - 1);
    int64_t ans = numeric_kernel(n);
    printf("%lld\n", (long long)ans);
    return 0;
}
