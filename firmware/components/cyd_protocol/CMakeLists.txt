if(DEFINED ESP_PLATFORM)
    idf_component_register(
        SRCS
            "src/crc16.cpp"
            "src/cobs.cpp"
            "src/cbor_codec.cpp"
            "src/state_machines.cpp"
            "src/auth.cpp"
            "src/scene_store.cpp"
            "src/asset_cache.cpp"
            "src/improv.cpp"
        INCLUDE_DIRS
            "include"
    )
    target_compile_features(${COMPONENT_LIB} PUBLIC cxx_std_20)
    target_compile_options(${COMPONENT_LIB} PRIVATE
        -fno-exceptions
        -fno-rtti
        -Wall
        -Wextra
    )
else()
    cmake_minimum_required(VERSION 3.16)
    project(cyd_protocol LANGUAGES CXX)

    add_library(cyd_protocol STATIC
        src/crc16.cpp
        src/cobs.cpp
        src/cbor_codec.cpp
        src/state_machines.cpp
        src/auth.cpp
        src/scene_store.cpp
        src/asset_cache.cpp
        src/improv.cpp
    )

    target_include_directories(cyd_protocol PUBLIC
        "${CMAKE_CURRENT_SOURCE_DIR}/include"
    )

    target_compile_features(cyd_protocol PUBLIC cxx_std_20)

    if(MSVC)
        target_compile_definitions(cyd_protocol PUBLIC _HAS_EXCEPTIONS=0)
        target_compile_options(cyd_protocol PRIVATE
            /EHs-c-
            /GR-
            /W4
            /permissive-
        )
    else()
        target_compile_options(cyd_protocol PRIVATE
            -fno-exceptions
            -fno-rtti
            -Wall
            -Wextra
            -Wpedantic
        )
    endif()
endif()
