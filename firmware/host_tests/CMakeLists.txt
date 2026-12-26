cmake_minimum_required(VERSION 3.16)
project(openplaten_host_tests LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

add_subdirectory("${CMAKE_CURRENT_SOURCE_DIR}/../components/openplaten_protocol" openplaten_protocol_build)

add_executable(openplaten_protocol_tests test_main.cpp)
target_include_directories(openplaten_protocol_tests PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/../boards")
target_link_libraries(openplaten_protocol_tests PRIVATE openplaten_protocol)

add_executable(openplaten_improv_asset_tests
    "${CMAKE_CURRENT_SOURCE_DIR}/../components/openplaten_protocol/tests/test_improv_and_assets.cpp"
)
target_link_libraries(openplaten_improv_asset_tests PRIVATE openplaten_protocol)

if(MSVC)
    target_compile_definitions(openplaten_protocol_tests PRIVATE _HAS_EXCEPTIONS=0)
    target_compile_options(openplaten_protocol_tests PRIVATE
        /EHs-c-
        /GR-
        /W4
        /permissive-
    )
    target_compile_definitions(openplaten_improv_asset_tests PRIVATE _HAS_EXCEPTIONS=0)
    target_compile_options(openplaten_improv_asset_tests PRIVATE
        /EHs-c-
        /GR-
        /W4
        /permissive-
    )
else()
    target_compile_options(openplaten_protocol_tests PRIVATE
        -fno-exceptions
        -fno-rtti
        -Wall
        -Wextra
        -Wpedantic
    )
    target_compile_options(openplaten_improv_asset_tests PRIVATE
        -fno-exceptions
        -fno-rtti
        -Wall
        -Wextra
        -Wpedantic
    )
endif()

enable_testing()
add_test(NAME openplaten_protocol_tests COMMAND openplaten_protocol_tests)
add_test(NAME openplaten_improv_asset_tests COMMAND openplaten_improv_asset_tests)
