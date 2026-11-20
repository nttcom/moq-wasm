cmake_minimum_required(VERSION 3.10.0)
set(CMAKE_SYSTEM_NAME Generic)
project(htj2k_bench LANGUAGES CXX)
set(OJPH_BUILD_EXECUTABLES OFF CACHE BOOL "" FORCE)
add_subdirectory("${OJPH_SRC}" openjph EXCLUDE_FROM_ALL)
add_executable(decoder decoder.cpp)
if (NOT OJPH_DISABLE_SIMD)
  target_compile_options(decoder PRIVATE -DOJPH_ENABLE_WASM_SIMD -msimd128)
endif()
set_target_properties(decoder PROPERTIES SUFFIX ".mjs")
target_link_options(decoder PRIVATE -fexceptions -sWASM=1 -sEXPORT_ES6=1 -sMODULARIZE=1
  -sENVIRONMENT=web,worker -sEXPORTED_FUNCTIONS=[_free,_malloc,_decode_frame]
  -sEXPORTED_RUNTIME_METHODS=[HEAPU8,HEAP32] -sALLOW_MEMORY_GROWTH=1 -sINITIAL_MEMORY=67108864)
target_link_libraries(decoder PRIVATE openjph)
