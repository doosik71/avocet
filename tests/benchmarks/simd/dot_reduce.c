/* Week 37 SIMD Benchmark 2 (Reference): Manual C AVX2+FMA fused dot product */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#if defined(__AVX2__) && defined(__FMA__)
#include <immintrin.h>
#endif

static double dot_f64_simd(const double *restrict a, const double *restrict b, size_t n) {
    size_t i = 0;
    double total = 0.0;
#if defined(__AVX2__) && defined(__FMA__)
    __m256d acc0 = _mm256_setzero_pd();
    __m256d acc1 = _mm256_setzero_pd();
    __m256d acc2 = _mm256_setzero_pd();
    __m256d acc3 = _mm256_setzero_pd();
    for (; i + 16 <= n; i += 16) {
        acc0 = _mm256_fmadd_pd(_mm256_loadu_pd(a + i), _mm256_loadu_pd(b + i), acc0);
        acc1 = _mm256_fmadd_pd(_mm256_loadu_pd(a + i + 4), _mm256_loadu_pd(b + i + 4), acc1);
        acc2 = _mm256_fmadd_pd(_mm256_loadu_pd(a + i + 8), _mm256_loadu_pd(b + i + 8), acc2);
        acc3 = _mm256_fmadd_pd(_mm256_loadu_pd(a + i + 12), _mm256_loadu_pd(b + i + 12), acc3);
    }
    __m256d acc = _mm256_add_pd(_mm256_add_pd(acc0, acc1), _mm256_add_pd(acc2, acc3));
    for (; i + 4 <= n; i += 4) {
        acc = _mm256_fmadd_pd(_mm256_loadu_pd(a + i), _mm256_loadu_pd(b + i), acc);
    }
    __m128d lo = _mm256_castpd256_pd128(acc);
    __m128d hi = _mm256_extractf128_pd(acc, 1);
    __m128d s2 = _mm_add_pd(lo, hi);
    total = _mm_cvtsd_f64(_mm_hadd_pd(s2, s2));
#endif
    for (; i < n; ++i) {
        total += a[i] * b[i];
    }
    return total;
}

int main(void) {
    const size_t n = 2000000;
    double *a = (double *)malloc(n * sizeof(double));
    double *b = (double *)malloc(n * sizeof(double));
    if (!a || !b) return 1;
    for (size_t i = 0; i < n; ++i) {
        a[i] = (double)(i % 256) * 0.01 + 0.5;
        b[i] = (double)((i * 3) % 256) * 0.01 + 0.25;
    }

    double total = 0.0;
    for (int iter = 0; iter < 150; ++iter) {
        total += dot_f64_simd(a, b, n);
    }
    printf("%lld\n", (long long)(total / 1000000.0));
    free(a);
    free(b);
    return 0;
}
