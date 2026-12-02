/*
 * SPDX-FileCopyrightText: 2026 Altera Corporation
 *
 * SPDX-License-Identifier: Apache-2.0
 */

#include <zephyr/kernel.h>
#include <zephyr/cache.h>
#include <zephyr/devicetree.h>
#include <zephyr/init.h>
#include <zephyr/linker/linker-defs.h>
#include <zephyr/arch/arm64/arm_mem.h>
#include <zephyr/arch/arm64/cpu.h>
#include <zephyr/arch/arm64/lib_helpers.h>
#include <zephyr/sys/barrier.h>
#include <zephyr/sys/device_mmio.h>

#include "bootutil/bootutil_log.h"
#include "bootutil/fault_injection_hardening.h"
#include "flash_map_backend/flash_map_backend.h"
#include "do_boot.h"

BOOT_LOG_MODULE_DECLARE(mcuboot);

#if defined(CONFIG_MMU) && \
	!(defined(CONFIG_DCACHE) && defined(CONFIG_ARM64_DCACHE_ALL_OPS))
#error "MCUboot on ARM64 needs CONFIG_DCACHE and CONFIG_ARM64_DCACHE_ALL_OPS to clean the data cache before jumping"
#endif

#if defined(MCUBOOT_RAM_LOAD) && defined(CONFIG_MMU)
#if !DT_HAS_CHOSEN(mcuboot_image_ram)
#error "MCUboot on ARM64 needs an mcuboot,image-ram chosen node for RAM load"
#endif

/* Map the executable RAM 1:1 and non-cacheable, unless MCUboot's own image
 * already covers it.
 */
static int arm64_map_exec_ram(void)
{
	uintptr_t start = DT_REG_ADDR(DT_CHOSEN(mcuboot_image_ram));
	size_t size = DT_REG_SIZE(DT_CHOSEN(mcuboot_image_ram));
	mm_reg_t virt;

	if (start < (uintptr_t)z_mapped_end && (uintptr_t)z_mapped_start < (start + size)) {
		return 0;
	}

	device_map(&virt, start, size, K_MEM_DIRECT_MAP | K_MEM_ARM_NORMAL_NC);
	if (virt != start) {
		BOOT_LOG_ERR("Cannot map executable RAM at 0x%lx", (unsigned long)start);
		return -EFAULT;
	}

	return 0;
}

SYS_INIT(arm64_map_exec_ram, APPLICATION, 0);
#endif /* MCUBOOT_RAM_LOAD && CONFIG_MMU */

/* Enter the image with MMU and D-cache off and exceptions masked, using only
 * registers so no stale stack line is read.
 */
static FUNC_NORETURN void arm64_jump_mmu_off(uintptr_t entry)
{
	__asm__ volatile("msr daifset, #0xf\n\t"
			 "mrs x9, sctlr_el1\n\t"
			 "bic x9, x9, %[mask]\n\t"
			 "msr sctlr_el1, x9\n\t"
			 "isb\n\t"
			 "ic iallu\n\t"
			 "tlbi vmalle1\n\t"
			 "dsb sy\n\t"
			 "isb\n\t"
			 "br %[entry]\n\t"
			 :
			 : [mask] "r"((uint64_t)(SCTLR_M_BIT | SCTLR_C_BIT)), [entry] "r"(entry)
			 : "x9", "memory");

	CODE_UNREACHABLE;
}

void do_boot(const struct boot_rsp *rsp)
{
	uintptr_t entry;

#if defined(MCUBOOT_RAM_LOAD)
	entry = rsp->br_hdr->ih_load_addr + rsp->br_hdr->ih_hdr_size;
#else
	uintptr_t flash_base;

	if (flash_device_base(rsp->br_flash_dev_id, &flash_base) != 0) {
		BOOT_LOG_ERR("Cannot get the flash device base");
		FIH_PANIC;
	}

	entry = flash_base + rsp->br_image_off + rsp->br_hdr->ih_hdr_size;
#endif

	(void)irq_lock();

	/* Stop the virtual timer. The physical one may trap to EL2. */
	write_cntv_ctl_el0(0);
	barrier_isync_fence_full();

	/* Image runs with D-cache off: push all dirty lines to memory. */
	(void)sys_cache_data_flush_and_invd_all();
	(void)sys_cache_instr_invd_all();

	arm64_jump_mmu_off(entry);
}
