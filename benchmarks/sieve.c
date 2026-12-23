#include <stdio.h>
#include <stdlib.h>

int main(void) {
    const long limit = 20000000;
    long *composite = calloc(limit + 1, sizeof(long));
    long count = 0;
    for (long i = 2; i <= limit; i++) {
        if (composite[i]) {
            continue;
        }
        count += 1;
        for (long multiple = i * i; multiple <= limit; multiple += i) {
            composite[multiple] = 1;
        }
    }
    printf("%ld\n", count);
}
