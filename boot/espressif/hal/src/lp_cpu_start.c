/*
 * SPDX-FileCopyrightText: 2026 Espressif Systems (Shanghai) CO LTD
 *
 * SPDX-License-Identifier: Apache-2.0
 */

#include "lp_cpu_start.h"

#include "esp_log.h"
#include "rom/uart.h"
#include "soc/lpperi_struct.h"
#include "soc/pmu_struct.h"
#include "soc/soc.h"

#if CONFIG_IDF_TARGET_ESP32C5 || CONFIG_IDF_TARGET_ESP32C6
#include "soc/lp_aon_struct.h"
#include "soc/lp_apm_struct.h"
#include "soc/lp_apm0_reg.h"
#elif CONFIG_IDF_TARGET_ESP32P4
#include "soc/lp_system_struct.h"
#endif

static const char *TAG = "lp_cpu_start";

#if CONFIG_IDF_TARGET_ESP32C5 || CONFIG_IDF_TARGET_ESP32C6
#define LP_CPU_WAKEUP_HP    BIT(0)
#elif CONFIG_IDF_TARGET_ESP32P4
#define LP_CPU_WAKEUP_HP    BIT(22)
#endif

static void lp_cpu_set_wakeup(uint32_t flags)
{
#if CONFIG_IDF_TARGET_ESP32P4
    PMU.lp_ext.pwr2.wakeup_en = flags;
#else
    PMU.lp_ext.pwr1.wakeup_en = flags;
#endif
}

static void lp_cpu_reset_and_enable_clock(void)
{
#if CONFIG_IDF_TARGET_ESP32C5
    LPPERI.reset_en.lp_cpu_reset_en = 1;
    LPPERI.reset_en.lp_cpu_reset_en = 0;
    LPPERI.clk_en.lp_cpu_ck_en = 1;
#elif CONFIG_IDF_TARGET_ESP32C6
    /* Reset value of this gate is 0, and the C6 HAL helper is empty. */
    LPPERI.clk_en.lp_cpu_ck_en = 1;
#elif CONFIG_IDF_TARGET_ESP32P4
    LPPERI.reset_en.rst_en_lp_core = 1;
    LPPERI.reset_en.rst_en_lp_core = 0;
    LPPERI.clk_en.ck_en_lp_core = 1;
#endif
}

static void lp_cpu_enable_debug(void)
{
#if CONFIG_IDF_TARGET_ESP32P4
    LPPERI.cpu.lpcore_dbgm_unavailable = 0;
#else
    LPPERI.cpu.lpcore_dbgm_unavaliable = 0;
#endif
}

void lp_cpu_stop(void)
{
    lp_cpu_set_wakeup(0);
    PMU.lp_ext.pwr1.sleep_req = 1;
}

void lp_cpu_start(uint32_t entry_addr)
{
    ESP_LOGI(TAG, "Starting LP-CPU at 0x%x", entry_addr);
#if CONFIG_IDF_TARGET_ESP32C5 || CONFIG_IDF_TARGET_ESP32C6
    /* LP masters come out of reset in REE mode, and the APM region that
     * covers the whole address space grants them nothing. The IDF app opens
     * these filters in bootloader_init_mem(), which does not run in the
     * bootloader, so the LP-CPU faults on its first fetch unless we do it.
     */
    LP_APM.func_ctrl.val = 0;
    *(volatile uint32_t *)LP_APM0_FUNC_CTRL_REG = 0;
#endif

#if CONFIG_IDF_TARGET_ESP32P4
    /* Skip the LP ROM. Its UART setup waits on an XTAL clock that is not
     * running the way the ROM expects, and that path can hang.
     */
    LP_SYS.lp_core_boot_addr.lp_cpu_boot_addr = entry_addr;
    LP_SYS.boot_addr_hp_lp_reg.boot_addr_hp_lp = entry_addr;
#endif

    lp_cpu_reset_and_enable_clock();

#if CONFIG_IDF_TARGET_ESP32C5 || CONFIG_IDF_TARGET_ESP32C6
    /* Fast LP memory access blocks the LP-CPU from that RAM in sleep. */
    LP_AON.lpbus.fast_mem_mux_sel = 0;
    LP_AON.lpbus.fast_mem_mux_sel_update = 1;
#endif

    PMU.lp_ext.pwr0.slp_stall_en = 1;
    PMU.lp_ext.pwr0.slp_reset_en = 1;
    lp_cpu_enable_debug();
    lp_cpu_set_wakeup(LP_CPU_WAKEUP_HP);
    PMU.hp_lp_cpu_comm.hp_trigger_lp = 1;

    uart_tx_wait_idle(0);
    ESP_LOGI(TAG, "LP-CPU start sequence complete");
}
