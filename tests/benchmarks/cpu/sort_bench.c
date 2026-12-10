#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static inline int64_t lcg_next(int64_t seed) {
    return (seed * 1103515245LL + 12345LL) % 2147483647LL;
}

static void sift_down(int64_t* xs, int64_t start, int64_t end) {
    int64_t root = start;
    for (;;) {
        int64_t left = root * 2 + 1;
        if (left > end) {
            break;
        }
        int64_t swap_idx = root;
        if (xs[swap_idx] < xs[left]) {
            swap_idx = left;
        }
        int64_t right = left + 1;
        if (right <= end && xs[swap_idx] < xs[right]) {
            swap_idx = right;
        }
        if (swap_idx == root) {
            break;
        }
        int64_t tmp = xs[root];
        xs[root] = xs[swap_idx];
        xs[swap_idx] = tmp;
        root = swap_idx;
    }
}

static void heap_sort(int64_t* xs, int64_t n) {
    for (int64_t start = (n - 2) / 2; start >= 0; start--) {
        sift_down(xs, start, n - 1);
    }
    for (int64_t end = n - 1; end > 0; end--) {
        int64_t tmp = xs[end];
        xs[end] = xs[0];
        xs[0] = tmp;
        sift_down(xs, 0, end - 1);
    }
}

int main(int argc, char** argv) {
    (void)argv;
    int64_t n = 400000 + (int64_t)(argc - 1);
    int64_t* xs = (int64_t*)malloc((size_t)n * sizeof(int64_t));
    int64_t seed = 42;
    for (int64_t i = 0; i < n; i++) {
        seed = lcg_next(seed);
        xs[i] = seed;
    }
    heap_sort(xs, n);
    int64_t checksum = xs[0] + xs[n / 2] + xs[n - 1];
    printf("%lld\n", (long long)checksum);
    free(xs);
    return 0;
}
