/* Manual C AVX2 scale-add and sum with separately rounded multiplication and addition. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#if defined(__AVX2__)
#include <immintrin.h>
#endif

static double *scale_add_simd(const double *restrict a, const double *restrict b,
                              size_t n, double alpha) {
    double *out = (double *)malloc(n * sizeof(double));
    if (!out) exit(1);
    size_t i = 0;
#if defined(__AVX2__)
    __m256d va = _mm256_set1_pd(alpha);
    for (; i + 16 <= n; i += 16) {
        __m256d a0 = _mm256_loadu_pd(a + i);
        __m256d b0 = _mm256_loadu_pd(b + i);
        __m256d a1 = _mm256_loadu_pd(a + i + 4);
        __m256d b1 = _mm256_loadu_pd(b + i + 4);
        __m256d a2 = _mm256_loadu_pd(a + i + 8);
        __m256d b2 = _mm256_loadu_pd(b + i + 8);
        __m256d a3 = _mm256_loadu_pd(a + i + 12);
        __m256d b3 = _mm256_loadu_pd(b + i + 12);
        _mm256_storeu_pd(out + i, _mm256_add_pd(_mm256_mul_pd(va, a0), b0));
        _mm256_storeu_pd(out + i + 4, _mm256_add_pd(_mm256_mul_pd(va, a1), b1));
        _mm256_storeu_pd(out + i + 8, _mm256_add_pd(_mm256_mul_pd(va, a2), b2));
        _mm256_storeu_pd(out + i + 12, _mm256_add_pd(_mm256_mul_pd(va, a3), b3));
    }
    for (; i + 4 <= n; i += 4) {
        __m256d x = _mm256_loadu_pd(a + i);
        __m256d y = _mm256_loadu_pd(b + i);
        _mm256_storeu_pd(out + i, _mm256_add_pd(_mm256_mul_pd(va, x), y));
    }
#endif
    for (; i < n; ++i) {
        out[i] = alpha * a[i] + b[i];
    }
    return out;
}

static double sum_all_simd(const double *restrict xs, size_t n) {
    size_t i = 0;
    double total = 0.0;
#if defined(__AVX2__)
    __m256d acc0 = _mm256_setzero_pd();
    __m256d acc1 = _mm256_setzero_pd();
    __m256d acc2 = _mm256_setzero_pd();
    __m256d acc3 = _mm256_setzero_pd();
    for (; i + 16 <= n; i += 16) {
        acc0 = _mm256_add_pd(acc0, _mm256_loadu_pd(xs + i));
        acc1 = _mm256_add_pd(acc1, _mm256_loadu_pd(xs + i + 4));
        acc2 = _mm256_add_pd(acc2, _mm256_loadu_pd(xs + i + 8));
        acc3 = _mm256_add_pd(acc3, _mm256_loadu_pd(xs + i + 12));
    }
    __m256d acc = _mm256_add_pd(_mm256_add_pd(acc0, acc1), _mm256_add_pd(acc2, acc3));
    for (; i + 4 <= n; i += 4) {
        acc = _mm256_add_pd(acc, _mm256_loadu_pd(xs + i));
    }
    __m128d lo = _mm256_castpd256_pd128(acc);
    __m128d hi = _mm256_extractf128_pd(acc, 1);
    __m128d s2 = _mm_add_pd(lo, hi);
    total = _mm_cvtsd_f64(_mm_hadd_pd(s2, s2));
#endif
    for (; i < n; ++i) {
        total += xs[i];
    }
    return total;
}

int main(void) {
    const size_t n = 1000000;
    double *a = (double *)malloc(n * sizeof(double));
    double *b = (double *)malloc(n * sizeof(double));
    if (!a || !b) return 1;
    for (size_t i = 0; i < n; ++i) {
        a[i] = (double)(i % 1024) * 0.25 + 1.0;
        b[i] = (double)((i * 7) % 1024) * 0.125 - 0.5;
    }

    double total = 0.0;
    for (int iter = 0; iter < 25; ++iter) {
        double alpha = 1.5 + (double)iter * 0.01;
        double *c = scale_add_simd(a, b, n, alpha);
        total += sum_all_simd(c, n);
        free(c);
    }
    printf("%lld\n", (long long)(total / 1000000.0));
    free(a);
    free(b);
    return 0;
}
