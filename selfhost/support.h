/* Included at the top of the C code that the self-hosted compiler writes. */

#include <stdint.h>

typedef int64_t I;
typedef double F;

/* The n-th word of an object, as an int or a float. */
#define LI(object, n) (((I *)(object))[n])
#define LF(object, n) (((F *)(object))[n])

extern I zolt_alloc(I, I);
extern I zolt_array_new(I, I);
extern I zolt_map_new(I);
extern void zolt_map_set(I, I, I);
extern I zolt_map_find(I, I);
extern I zolt_map_next(I, I, I);
extern I zolt_map_order_at(I, I);
extern I zolt_map_key_at(I, I);
extern I zolt_map_value_at(I, I);
extern I zolt_equal(I, I, I);
extern I zolt_string_equal(I, I);
extern I zolt_string_compare(I, I);
extern I zolt_string_concat(I, I);
extern void zolt_build_string(I);
extern void zolt_build_value(I, I);
extern I zolt_build_finish(void);
extern void zolt_build_print(void);
extern void zolt_print_error(I);
extern void zolt_fail(I);
extern void zolt_panic(I, I);
extern void zolt_panic_index(I, I, I);
extern void zolt_main_failed(I);
extern F zolt_float_mod(F, F);
extern I zolt_channel_new(I);
extern void zolt_start(I, I, I);

/* Floats travel through generic code as plain words. */
static inline I to_word(F value) {
    I word;
    __builtin_memcpy(&word, &value, 8);
    return word;
}

static inline F to_float(I word) {
    F value;
    __builtin_memcpy(&value, &word, 8);
    return value;
}

static inline I float_to_int(F value) {
    if (value != value) {
        return 0;
    }
    if (value >= 9223372036854775807.0) {
        return INT64_MAX;
    }
    if (value <= -9223372036854775808.0) {
        return INT64_MIN;
    }
    return (I)value;
}

static struct { I length; char text[16]; } division_by_zero = {16, "division by zero"};

static inline I divide(I left, I right, I location) {
    if (right == 0) {
        zolt_panic((I)&division_by_zero, location);
    }
    return right == -1 ? (I)(0 - (uint64_t)left) : left / right;
}

static inline I remainder_of(I left, I right, I location) {
    if (right == 0) {
        zolt_panic((I)&division_by_zero, location);
    }
    return right == -1 ? 0 : left % right;
}

/* The address of an array item, after checking that it exists. */
static inline I *item(I array, I index, I location) {
    if ((uint64_t)index >= (uint64_t)LI(array, 0)) {
        zolt_panic_index(index, LI(array, 0), location);
    }
    return (I *)LI(array, 2) + index;
}

static I ok_nothing[2] = {0, 0};
