# SPDX-FileCopyrightText: 2022 Espressif Systems (Shanghai) CO LTD
#
# SPDX-License-Identifier: Apache-2.0

list(APPEND hal_srcs
    ${esp_hal_dir}/components/esp_hw_support/port/${MCUBOOT_TARGET}/rtc_init.c
    ${esp_hal_dir}/components/efuse/src/efuse_controller/keys/without_key_purposes/three_key_blocks/esp_efuse_api_key.c
    )

if (DEFINED CONFIG_ESP_MULTI_PROCESSOR_BOOT)
    list(APPEND hal_srcs
        ${src_dir}/${MCUBOOT_TARGET}/app_cpu_start.c
        ${esp_hal_dir}/components/esp_hw_support/cpu.c
        )
endif()

if (DEFINED CONFIG_ESP_CONSOLE_UART_CUSTOM)
    list(APPEND hal_srcs
        ${src_dir}/${MCUBOOT_TARGET}/console_uart_custom.c
        )
endif()

# ESP32 keeps its own secure-feature sources. The other targets use the
# shared files added by hal/CMakeLists.txt.
if(DEFINED CONFIG_SECURE_BOOT_V2_ENABLED)
    list(REMOVE_ITEM hal_srcs
        ${esp_hal_dir}/components/bootloader_support/src/secure_boot/secure_boot_secure_features.c)
    list(APPEND hal_srcs
        ${esp_hal_dir}/components/bootloader_support/src/${MCUBOOT_TARGET}/secure_boot_secure_features.c)
endif()

if(DEFINED CONFIG_SECURE_FLASH_ENC_ENABLED)
    list(REMOVE_ITEM hal_srcs
        ${esp_hal_dir}/components/bootloader_support/src/flash_encryption/flash_encryption_secure_features.c)
    list(APPEND hal_srcs
        ${esp_hal_dir}/components/bootloader_support/src/${MCUBOOT_TARGET}/flash_encryption_secure_features.c)
endif()

list(APPEND LINKER_SCRIPTS
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.libgcc.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.libc-funcs.ld
    -T${esp_hal_dir}/components/esp_rom/${MCUBOOT_TARGET}/ld/${MCUBOOT_TARGET}.rom.eco3.ld
    -T${esp_hal_dir}/components/esp_hal_regi2c/${MCUBOOT_TARGET}/rom.regi2c.ld
    )

set_source_files_properties(
    ${esp_hal_dir}/components/bootloader_support/src/esp32/bootloader_esp32.c
    ${esp_hal_dir}/components/bootloader_support/bootloader_flash/src/bootloader_flash.c
    PROPERTIES COMPILE_FLAGS
    "-Wno-unused-variable -Wno-unused-but-set-variable")
