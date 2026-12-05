// Copyright (C) 2017 Chris Liebert

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::path::PathBuf;
    use std::process::Command;

    extern "C" fn add_op(a: i32, b: i32) -> i32 {
        a + b
    }

    #[test]
    fn print_functions() {
        use examplelib::{
            MyChoice, print_cstr, print_double, print_hello, print_int, print_my_choice,
        };
        let cstring = CString::new("This is a test C string").unwrap();
        let cstr: *const libc::c_char = cstring.as_ptr();
        unsafe {
            print_cstr(cstr);
        }
        print_double(12.54);
        print_int(64);
        print_hello();
        let choice = MyChoice::OPTION3;
        unsafe {
            print_my_choice(&choice);
        }
    }

    #[test]
    fn add_ints() {
        use examplelib::add_ints;
        let expected: libc::c_int = 7;
        let result: libc::c_int = add_ints(3, 4);
        assert_eq!(result, expected);
    }

    #[test]
    fn add_int_vectors_and_heap_alloc() {
        use examplelib::{IntVector3, add_int_vector3s, free_int_vector3, new_int_vector3};
        let a = IntVector3 { x: 1, y: 2, z: 3 };
        let b = IntVector3 { x: 4, y: 5, z: 6 };
        let result = unsafe { add_int_vector3s(&a, &b) };
        assert_eq!((result.x, result.y, result.z), (5, 7, 9));

        let heap_vec = new_int_vector3(7, 8, 9);
        assert_eq!((heap_vec.x, heap_vec.y, heap_vec.z), (7, 8, 9));
        free_int_vector3(Some(heap_vec));
    }

    #[test]
    fn add_doubles() {
        use examplelib::add_doubles;
        let expected: libc::c_double = 10.3;
        let result: libc::c_double = add_doubles(2.8, 7.5);
        assert!((result - expected).abs() < 1e-12);
    }

    #[test]
    fn read_enum() {
        use examplelib::{MyChoice, is_option2};
        let choice = MyChoice::OPTION1;
        assert!(unsafe { !is_option2(&choice) });
        let choice = MyChoice::OPTION2;
        assert!(unsafe { is_option2(&choice) });
        let choice = MyChoice::OPTION3;
        assert!(unsafe { !is_option2(&choice) });
    }

    #[test]
    fn opaque_counter_histogram_union_and_callbacks() {
        use examplelib::{
            IntHistogram, apply_binary_op, counter_add, counter_free, counter_get, counter_new,
            number_from_int, sum_histogram,
        };
        let mut counter = counter_new(4);
        unsafe {
            counter_add(&mut *counter, 11);
            assert_eq!(counter_get(&*counter), 15);
        }
        counter_free(Some(counter));

        let hist = IntHistogram {
            counts: [2, 4, 6, 8],
        };
        assert_eq!(unsafe { sum_histogram(&hist) }, 20);

        let val = number_from_int(-42);
        assert_eq!(unsafe { val.as_int }, -42);

        assert_eq!(apply_binary_op(9, 5, Some(add_op)), 14);
        assert_eq!(apply_binary_op(9, 5, None), 0);
    }

    fn compiled_binary(name: &str) -> PathBuf {
        let out_dir = PathBuf::from(env!("OUT_DIR"));
        let bin_name = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        };
        let bin = out_dir.join("bin").join(bin_name);
        assert!(
            bin.exists(),
            "Expected compiled C binary at {}",
            bin.display()
        );
        bin
    }

    #[test]
    fn run_compiled_c_binaries() {
        let c_test = compiled_binary("c_test");
        let test_output = Command::new(&c_test)
            .output()
            .expect("Failed to run compiled c_test binary");
        assert!(
            test_output.status.success(),
            "c_test failed: {}",
            String::from_utf8_lossy(&test_output.stderr)
        );
        let test_stdout = String::from_utf8_lossy(&test_output.stdout);
        assert!(
            test_stdout.contains("Success"),
            "Unexpected c_test output: {test_stdout}"
        );

        let c_example = compiled_binary("c_example");
        let example_output = Command::new(&c_example)
            .output()
            .expect("Failed to run compiled c_example binary");
        assert!(
            example_output.status.success(),
            "c_example failed: {}",
            String::from_utf8_lossy(&example_output.stderr)
        );
        let example_stdout = String::from_utf8_lossy(&example_output.stdout);
        assert!(example_stdout.contains("You picked Option 3"));
        assert!(example_stdout.contains("42"));
    }
}
