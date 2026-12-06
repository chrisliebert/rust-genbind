// Copyright (C) 2017 Chris Liebert

#undef NDEBUG
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include "example.h"

static int subtract_ints(int a, int b) {
    return a - b;
}

int main(int argc, char** argv) {
    (void)argc;
    (void)argv;

    assert(add_ints(3, 7) == 10);
    assert(add_ints(-5, 4) == -1);
    assert(add_doubles(-10.0, 10.0) == 0.0);

    IntVector3 iv3a = { 5, 6, 7 };
    IntVector3 iv3b = { 8, 9, 10 };
    IntVector3 iv3sum = add_int_vector3s(&iv3a, &iv3b);
    assert(iv3sum.x == 13);
    assert(iv3sum.y == 15);
    assert(iv3sum.z == 17);

    IntVector3* heap_vec = new_int_vector3(10, 20, 30);
    assert(heap_vec != NULL);
    assert(heap_vec->x == 10 && heap_vec->y == 20 && heap_vec->z == 30);
    free_int_vector3(heap_vec);
    free_int_vector3(NULL);

    MyChoice choice = OPTION1;
    assert(!is_option2(&choice));
    choice = OPTION2;
    assert(is_option2(&choice));
    choice = OPTION3;
    assert(!is_option2(&choice));

    Counter* counter = counter_new(10);
    assert(counter != NULL);
    assert(counter_get(counter) == 10);
    counter_add(counter, 15);
    assert(counter_get(counter) == 25);
    counter_free(counter);
    counter_free(NULL);

    IntHistogram hist = { { 3, 5, 7, 9 } };
    assert(sum_histogram(&hist) == 24);

    NumberValue val = number_from_int(123456789LL);
    assert(val.as_int == 123456789LL);

    assert(apply_binary_op(20, 7, subtract_ints) == 13);
    assert(apply_binary_op(20, 7, NULL) == 0);

    puts("Success\n");
    return 0;
}
