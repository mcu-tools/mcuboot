/*
 * SPDX-FileCopyrightText: 2026 Espressif Systems (Shanghai) CO LTD
 *
 * SPDX-License-Identifier: Apache-2.0
 */

#pragma once

#include <stdint.h>

/* Stop the LP-CPU before its RAM is overwritten. */
void lp_cpu_stop(void);

/* Wake the LP-CPU at entry_addr. On ESP32-C5 and ESP32-C6 the hardware
 * starts at LP RAM base and entry_addr is recorded only. On ESP32-P4 it is
 * written to the LP boot-address registers.
 */
void lp_cpu_start(uint32_t entry_addr);
