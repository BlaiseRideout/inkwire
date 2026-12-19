#!/bin/sh
# Regenerates the embedded SPIR-V headers. Requires glslangValidator
# (Debian/Ubuntu: glslang-tools; Android NDK ships glslc, which also works:
# glslc -mfmt=num). The generated headers are committed so builds do not need
# a shader compiler.
set -e
cd "$(dirname "$0")"
glslangValidator -V --target-env vulkan1.1 --vn ycbcr_to_rgb_spv ycbcr_to_rgb.comp -o ycbcr_to_rgb.spv.h
glslangValidator -V --target-env vulkan1.1 --vn unpack_rgb_spv unpack_rgb.comp -o unpack_rgb.spv.h
glslangValidator -V --target-env vulkan1.1 --vn upscale_half_spv upscale_half.comp -o upscale_half.spv.h
