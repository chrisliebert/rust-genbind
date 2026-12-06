# Copyright (C) 2017 Chris Liebert

cmake_minimum_required(VERSION 3.16)
project(c_example C)

set(EXAMPLE_INCLUDE_DIR "${CMAKE_CURRENT_SOURCE_DIR}" CACHE PATH "Directory containing example.h")
set(EXAMPLE_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}" CACHE PATH "Directory containing compiled examplelib")
set(RUST_NATIVE_LIBS "" CACHE STRING "Native system libraries required by Rust staticlib")

add_executable(c_example example.c "${EXAMPLE_INCLUDE_DIR}/example.h")
add_executable(c_test test.c "${EXAMPLE_INCLUDE_DIR}/example.h")

# Keep assert() enabled for c_test in every configuration, including Release
# (CMake Release defines NDEBUG, which would otherwise strip every assertion
# when running `cargo test --release`).
if(MSVC)
    target_compile_options(c_test PRIVATE /UNDEBUG)
else()
    target_compile_options(c_test PRIVATE -UNDEBUG)
endif()

target_include_directories(c_example PRIVATE "${EXAMPLE_INCLUDE_DIR}")
target_include_directories(c_test PRIVATE "${EXAMPLE_INCLUDE_DIR}")

target_link_directories(c_example PRIVATE "${EXAMPLE_LIB_DIR}")
target_link_directories(c_test PRIVATE "${EXAMPLE_LIB_DIR}")

set(EXAMPLE_LIBRARIES examplelib)

if(RUST_NATIVE_LIBS)
    list(APPEND EXAMPLE_LIBRARIES ${RUST_NATIVE_LIBS})
elseif(MSVC)
    # Fallback list when invoking CMake directly without Cargo's build script.
    list(APPEND EXAMPLE_LIBRARIES
        kernel32
        ntdll
        userenv
        ws2_32
        dbghelp
        synchronization
        advapi32
        shell32
        bcrypt
    )
elseif(UNIX AND NOT APPLE)
    find_package(Threads REQUIRED)
    list(APPEND EXAMPLE_LIBRARIES ${CMAKE_THREAD_LIBS_INIT} ${CMAKE_DL_LIBS} m)
endif()

target_link_libraries(c_example PRIVATE ${EXAMPLE_LIBRARIES})
target_link_libraries(c_test PRIVATE ${EXAMPLE_LIBRARIES})

install(TARGETS c_example c_test RUNTIME DESTINATION bin)
