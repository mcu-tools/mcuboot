# SPDX-FileCopyrightText: 2026 Espressif Systems (Shanghai) CO LTD
#
# SPDX-License-Identifier: Apache-2.0

set(CMAKE_SYSTEM_NAME Generic)

set(CMAKE_C_COMPILER riscv32-esp-elf-gcc)
set(CMAKE_CXX_COMPILER riscv32-esp-elf-g++)
set(CMAKE_ASM_COMPILER riscv32-esp-elf-gcc)

# ESP-IDF 6.2 groups H4 with P4 and S31 at rv32imafcb, then adds
# zicsr/zifencei and the DSP extension. Zcmp stays off: SOC_CPU_ZCMP_WORKAROUND
# is enabled, so the Zc extensions and -mno-cm-popret are not applied.
set(_march "rv32imafcb_zicsr_zifencei_xespdsp")
set(_mflags "-march=${_march} -mabi=ilp32f")

set(CMAKE_C_FLAGS "${_mflags}" CACHE STRING "C Compiler Base Flags")
set(CMAKE_CXX_FLAGS "${_mflags}" CACHE STRING "C++ Compiler Base Flags")
set(CMAKE_EXE_LINKER_FLAGS "-nostartfiles ${_mflags} --specs=nosys.specs" CACHE STRING "Linker Base Flags")
