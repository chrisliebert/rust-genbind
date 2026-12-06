// Copyright (C) 2017 Chris Liebert

use std::ffi::CStr;
use std::marker::PhantomData;

#[unsafe(no_mangle)]
pub extern "C" fn print_hello() {
    println!("hello");
}

/// # Safety
/// `c_str` must point to a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn print_cstr(c_str: *const libc::c_char) {
    let rust_string = unsafe { CStr::from_ptr(c_str).to_string_lossy().into_owned() };
    println!("{rust_string}");
}

#[unsafe(no_mangle)]
pub extern "C" fn print_int(i: libc::c_int) {
    let rust_int: i32 = i;
    println!("{rust_int:?}");
}

#[unsafe(no_mangle)]
pub extern "C" fn print_double(d: libc::c_double) {
    let rust_double: f64 = d;
    println!("{rust_double:?}");
}

#[unsafe(no_mangle)]
pub extern "C" fn add_doubles(a: libc::c_double, b: libc::c_double) -> libc::c_double {
    a + b
}

#[unsafe(no_mangle)]
pub extern "C" fn add_ints(a: libc::c_int, b: libc::c_int) -> libc::c_int {
    a + b
}

#[repr(C)]
pub struct IntVector3 {
    pub x: libc::c_int,
    pub y: libc::c_int,
    pub z: libc::c_int,
}

/// # Safety
/// `a` and `b` must be non-null, aligned pointers to `IntVector3`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn add_int_vector3s(
    a: *const IntVector3,
    b: *const IntVector3,
) -> IntVector3 {
    unsafe {
        IntVector3 {
            x: (*a).x + (*b).x,
            y: (*a).y + (*b).y,
            z: (*a).z + (*b).z,
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn new_int_vector3(x: i32, y: i32, z: i32) -> Box<IntVector3> {
    Box::new(IntVector3 { x, y, z })
}

#[unsafe(no_mangle)]
pub extern "C" fn free_int_vector3(ptr: Option<Box<IntVector3>>) {
    drop(ptr);
}

#[repr(C)]
pub enum MyChoice {
    OPTION1,
    OPTION2,
    OPTION3,
}

/// # Safety
/// `choice` must be a non-null, aligned pointer to `MyChoice`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn is_option2(choice: *const MyChoice) -> bool {
    unsafe { matches!(*choice, MyChoice::OPTION2) }
}

/// # Safety
/// `choice` must be a non-null, aligned pointer to `MyChoice`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn print_my_choice(choice: *const MyChoice) {
    unsafe {
        match *choice {
            MyChoice::OPTION1 => println!("You picked Option 1"),
            MyChoice::OPTION2 => println!("You picked Option 2"),
            MyChoice::OPTION3 => println!("You picked Option 3"),
        }
    }
}

#[repr(C)]
pub struct Counter {
    value: i32,
    _marker: PhantomData<*mut u8>,
}

#[unsafe(no_mangle)]
pub extern "C" fn counter_new(initial: i32) -> Box<Counter> {
    Box::new(Counter {
        value: initial,
        _marker: PhantomData,
    })
}

/// # Safety
/// `counter` must be a valid pointer returned by `counter_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn counter_add(counter: *mut Counter, delta: i32) {
    if let Some(c) = unsafe { counter.as_mut() } {
        c.value += delta;
    }
}

/// # Safety
/// `counter` must be a valid pointer returned by `counter_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn counter_get(counter: *const Counter) -> i32 {
    unsafe { counter.as_ref() }.map_or(0, |c| c.value)
}

#[unsafe(no_mangle)]
pub extern "C" fn counter_free(counter: Option<Box<Counter>>) {
    drop(counter);
}

#[repr(C)]
pub struct IntHistogram {
    pub counts: [i32; 4],
}

/// # Safety
/// `hist` must be a non-null, aligned pointer to `IntHistogram`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sum_histogram(hist: *const IntHistogram) -> i32 {
    unsafe { (*hist).counts.iter().sum() }
}

#[repr(C)]
pub union NumberValue {
    pub as_int: i64,
    pub as_float: f64,
}

#[unsafe(no_mangle)]
pub extern "C" fn number_from_int(v: i64) -> NumberValue {
    NumberValue { as_int: v }
}

#[unsafe(no_mangle)]
pub extern "C" fn apply_binary_op(
    a: i32,
    b: i32,
    op: Option<extern "C" fn(i32, i32) -> i32>,
) -> i32 {
    match op {
        Some(func) => func(a, b),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn mul_op(a: i32, b: i32) -> i32 {
        a * b
    }

    #[test]
    fn arithmetic_and_vectors() {
        assert_eq!(add_ints(-3, 8), 5);
        assert!((add_doubles(1.5, 2.25) - 3.75).abs() < 1e-12);

        let v = new_int_vector3(10, 20, 30);
        assert_eq!((v.x, v.y, v.z), (10, 20, 30));
        free_int_vector3(Some(v));
        free_int_vector3(None);
    }

    #[test]
    fn counter_and_histogram_and_callbacks() {
        let mut c = counter_new(5);
        unsafe {
            counter_add(&mut *c, 7);
            assert_eq!(counter_get(&*c), 12);
        }
        counter_free(Some(c));

        let hist = IntHistogram {
            counts: [1, 2, 3, 4],
        };
        assert_eq!(unsafe { sum_histogram(&hist) }, 10);

        let num = number_from_int(99);
        assert_eq!(unsafe { num.as_int }, 99);

        assert_eq!(apply_binary_op(6, 7, Some(mul_op)), 42);
        assert_eq!(apply_binary_op(6, 7, None), 0);
    }
}
