# SPDX-FileCopyrightText: 2026 Espressif Systems (Shanghai) CO LTD
#
# SPDX-License-Identifier: Apache-2.0

list(APPEND include_dirs
    ${esp_hal_dir}/components/esp_hw_support/port/${MCUBOOT_TARGET}/private_include
    ${esp_hal_dir}/components/soc/${MCUBOOT_TARGET}/register/hw_ver3
)

# Rev 3.0 and later use the v3.0 table. The common list compiles the pre-v3 table.
list(REMOVE_ITEM hal_srcs
    ${esp_hal_dir}/components/efuse/${MCUBOOT_TARGET}/esp_efuse_table.c
)

list(APPEND hal_srcs
    ${esp_hal_dir}/components/esp_hal_cache/cache_hal.c
    ${esp_hal_dir}/components/efuse/${MCUBOOT_TARGET}/esp_efuse_table_v3.0.c
    ${esp_hal_dir}/components/efuse/src/efuse_controller/keys/with_key_purposes/esp_efuse_api_key.c
    ${esp_hal_dir}/components/esp_hal_regi2c/${MCUBOOT_TARGET}/regi2c_impl.c
    ${esp_hal_dir}/components/esp_rom/patches/esp_rom_ecdsa.c
    ${esp_hal_dir}/components/esp_hw_support/port/${MCUBOOT_TARGET}/pmu_param.c
)

if (DEFINED CONFIG_ESP_LP_CORE_BOOT)
    list(APPEND hal_srcs
        ${src_dir}/lp_cpu_start.c
        )
endif()

if (DEFINED CONFIG_ESP_CONSOLE_UART_CUSTOM)
    list(APPEND hal_srcs
        ${src_dir}/${MCUBOOT_TARGET}/console_uart_custom.c
        )
endif()

list(APPEND LINKER_SCRIPTS
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.libgcc.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.libc.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.newlib.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.version.ld
)

set_source_files_properties(
    ${esp_hal_dir}/components/esp_image_verify/src/esp_image_format.c
    ${esp_hal_dir}/components/bootloader_support/bootloader_flash/src/bootloader_flash.c
    ${esp_hal_dir}/components/bootloader_support/bootloader_flash/src/bootloader_flash_config_${MCUBOOT_TARGET}.c
    ${esp_hal_dir}/components/esp_hal_cache/mmu_hal.c
    ${esp_hal_dir}/components/esp_hal_cache/cache_hal.c
    PROPERTIES COMPILE_FLAGS
    "-Wno-logical-op")
