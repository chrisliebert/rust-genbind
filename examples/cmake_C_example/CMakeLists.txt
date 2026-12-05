# Copyright (C) 2017 Chris Liebert

cmake_minimum_required(VERSION 3.16)
project(c_example C)

set(EXAMPLE_INCLUDE_DIR "${CMAKE_CURRENT_SOURCE_DIR}" CACHE PATH "Directory containing example.h")
set(EXAMPLE_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}" CACHE PATH "Directory containing compiled examplelib")

add_executable(c_example example.c "${EXAMPLE_INCLUDE_DIR}/example.h")
add_executable(c_test test.c "${EXAMPLE_INCLUDE_DIR}/example.h")

target_include_directories(c_example PRIVATE "${EXAMPLE_INCLUDE_DIR}")
target_include_directories(c_test PRIVATE "${EXAMPLE_INCLUDE_DIR}")

target_link_directories(c_example PRIVATE "${EXAMPLE_LIB_DIR}")
target_link_directories(c_test PRIVATE "${EXAMPLE_LIB_DIR}")

set(EXAMPLE_LIBRARIES examplelib)

if(MSVC)
    # System libraries required when linking a Rust std staticlib on MSVC.
    set(EXAMPLE_LIBRARIES
        examplelib
        kernel32
        ntdll
        userenv
        ws2_32
        dbghelp
        advapi32
        shell32
        bcrypt
    )
elseif(UNIX AND NOT APPLE)
    find_package(Threads REQUIRED)
    set(EXAMPLE_LIBRARIES examplelib ${CMAKE_THREAD_LIBS_INIT} ${CMAKE_DL_LIBS} m)
endif()

target_link_libraries(c_example PRIVATE ${EXAMPLE_LIBRARIES})
target_link_libraries(c_test PRIVATE ${EXAMPLE_LIBRARIES})

install(TARGETS c_example c_test RUNTIME DESTINATION bin)
