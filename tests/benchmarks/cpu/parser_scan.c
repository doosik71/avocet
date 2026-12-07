#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static inline bool is_digit(int64_t ch) {
    return ch >= 48 && ch <= 57;
}

static int64_t parse_stream(const int64_t* buf, int64_t n) {
    int64_t pos = 0;
    int64_t total = 0;
    while (pos < n) {
        int64_t acc = 0;
        int64_t add_op = 1;
        bool in_expr = true;
        while (in_expr && pos < n) {
            int64_t term = 1;
            bool in_term = true;
            while (in_term && pos < n) {
                int64_t num = 0;
                while (pos < n) {
                    int64_t ch = buf[pos];
                    if (is_digit(ch)) {
                        num = num * 10 + (ch - 48);
                        pos += 1;
                    } else {
                        break;
                    }
                }
                term = term * num;
                if (pos < n && buf[pos] == 42) {
                    pos += 1;
                } else {
                    in_term = false;
                }
            }
            if (add_op == 1) {
                acc += term;
            } else {
                acc -= term;
            }
            if (pos < n) {
                int64_t op = buf[pos];
                if (op == 43) {
                    add_op = 1;
                    pos += 1;
                } else if (op == 45) {
                    add_op = 0;
                    pos += 1;
                } else {
                    if (op == 59) {
                        pos += 1;
                    }
                    in_expr = false;
                }
            } else {
                in_expr = false;
            }
        }
        total += acc;
    }
    return total;
}

int main(int argc, char** argv) {
    (void)argv;
    int64_t reps = 15384;
    int64_t n = reps * 13;
    int64_t* buf = (int64_t*)malloc((size_t)n * sizeof(int64_t));
    static const int64_t pat[13] = {49, 50, 51, 43, 52, 53, 42, 54, 55, 45, 56, 57, 59};
    for (int64_t r = 0; r < reps; r++) {
        for (int64_t k = 0; k < 13; k++) {
            buf[r * 13 + k] = pat[k];
        }
    }
    int64_t passes = 80 + (int64_t)(argc - 1);
    int64_t grand_total = 0;
    for (int64_t p = 0; p < passes; p++) {
        grand_total += parse_stream(buf, n);
    }
    printf("%lld\n", (long long)grand_total);
    free(buf);
    return 0;
}
