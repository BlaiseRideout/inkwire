# PyroWave (MIT) GPU wavelet decoder, built from the vendored submodule.
set(PYROWAVE_DIR "${INKWIRE_THIRD_PARTY}/pyrowave")
add_subdirectory("${PYROWAVE_DIR}" "${CMAKE_BINARY_DIR}/pyrowave" EXCLUDE_FROM_ALL)
# The C API (pyrowave.h) lives outside the static lib in upstream's
# top-level-only target, so build it here, wrapped with Inkwire's entry points
# for recording decodes into our own command buffers (see the wrapper).
add_library(inkwire_pyrowave_c STATIC
  "${CMAKE_CURRENT_LIST_DIR}/../src/third_party/pyrowave_c_inkwire.cpp"
  "${GRANITE_DIR}/video/scaler.cpp")
target_include_directories(inkwire_pyrowave_c
  PUBLIC "${PYROWAVE_DIR}" "${GRANITE_DIR}/util"
  PRIVATE "${PYROWAVE_DIR}/shaders" "${GRANITE_DIR}/video")
target_link_libraries(inkwire_pyrowave_c PUBLIC pyrowave granite-vulkan granite-math)
set_target_properties(inkwire_pyrowave_c PROPERTIES POSITION_INDEPENDENT_CODE ON)

# Decode benchmark for a tablet's GPU (tools/pyrowave_bench.cpp), run over adb.
option(INKWIRE_BUILD_PYROWAVE_BENCH "Build the PyroWave decode benchmark" OFF)
if(INKWIRE_BUILD_PYROWAVE_BENCH)
  add_executable(inkwire_pyrowave_bench
    "${CMAKE_CURRENT_LIST_DIR}/../tools/pyrowave_bench.cpp"
    "${GRANITE_DIR}/video/scaler.cpp")
  target_include_directories(inkwire_pyrowave_bench
    PRIVATE "${PYROWAVE_DIR}" "${GRANITE_DIR}/util" "${PYROWAVE_DIR}/shaders" "${GRANITE_DIR}/video")
  target_link_libraries(inkwire_pyrowave_bench PRIVATE pyrowave granite-vulkan granite-math)
endif()
