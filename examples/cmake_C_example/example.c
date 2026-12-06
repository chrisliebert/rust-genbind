// Copyright (C) 2017 Chris Liebert

#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include "example.h"

static int multiply_ints(int a, int b) {
    return a * b;
}

int main(int argc, char** argv) {
    (void)argc;
    (void)argv;

    print_hello();
    print_cstr("This is a c string");
    print_int(add_ints(5, 6));
    print_double(add_doubles(22.5, 3.34));

    IntVector3 iv3a;
    iv3a.x = 234;
    iv3a.y = 43;
    iv3a.z = 65;
    IntVector3 iv3b;
    iv3b.x = 743;
    iv3b.y = 34;
    iv3b.z = 64;
    IntVector3 iv3sum = add_int_vector3s(&iv3a, &iv3b);
    print_int(iv3sum.x);
    print_int(iv3sum.y);
    print_int(iv3sum.z);

    MyChoice choice = OPTION3;
    print_my_choice(&choice);

    IntVector3* heap_vec = new_int_vector3(1, 2, 3);
    print_int(heap_vec->x + heap_vec->y + heap_vec->z);
    free_int_vector3(heap_vec);

    Counter* counter = counter_new(10);
    counter_add(counter, 32);
    print_int(counter_get(counter));
    counter_free(counter);

    IntHistogram hist = { { 2, 4, 6, 8 } };
    print_int(sum_histogram(&hist));
    print_int(apply_binary_op(6, 7, multiply_ints));

    return 0;
}
