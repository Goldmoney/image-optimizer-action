# libaom has no FreeBSD arm64 CPU detector. Without runtime dispatch,
# only compile baseline NEON so the binary works on older CPUs too.
if(CMAKE_PROJECT_NAME STREQUAL "AOM")
  # FreeBSD ships Clang's integrated assembler instead of a standalone as.
  set(CMAKE_ASM_COMPILER /usr/bin/cc CACHE FILEPATH "")
  set(CONFIG_RUNTIME_CPU_DETECT 0 CACHE STRING "")
  foreach(feature ARM_CRC32 NEON_DOTPROD NEON_I8MM SVE SVE2)
    set(ENABLE_${feature} OFF CACHE BOOL "")
  endforeach()
endif()
