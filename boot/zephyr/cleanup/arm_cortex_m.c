/*
 * Copyright (c) 2020 Nordic Semiconductor ASA
 *
 * SPDX-License-Identifier: Apache-2.0
 */

#include <zephyr/toolchain.h>

#include <cmsis_core.h>
#if CONFIG_CPU_HAS_NXP_SYSMPU
#include <fsl_sysmpu.h>
#endif


void cleanup_arm_interrupts(void)
{
	/* Allow any pending interrupts to be recognized */
	__ISB();
	__disable_irq();

	/* Disable NVIC interrupts */
	for (uint8_t i = 0; i < ARRAY_SIZE(NVIC->ICER); i++) {
		NVIC->ICER[i] = 0xFFFFFFFF;
	}
	/* Clear pending NVIC interrupts */
	for (uint8_t i = 0; i < ARRAY_SIZE(NVIC->ICPR); i++) {
		NVIC->ICPR[i] = 0xFFFFFFFF;
	}
}

#if CONFIG_BOOT_DISABLE_BRANCH_PREDICTION
void cleanup_arm_branch_predictor(void)
{
	/* CCR.BP and BPIALL don't exist on all cores, e.g. Cortex-M4 */
#if defined(SCB_CCR_BP_Msk)
	SCB->CCR &= ~SCB_CCR_BP_Msk;
	__DSB();
	__ISB();

	/* Don't pass MCUboot's branch history on to the application */
	SCB->BPIALL = 0;
	__DSB();
	__ISB();
#endif
}
#endif

#if CONFIG_CPU_HAS_ARM_MPU
__weak void z_arm_clear_arm_mpu_config(void)
{
	uint32_t i;

	uint32_t num_regions =
		((MPU->TYPE & MPU_TYPE_DREGION_Msk) >> MPU_TYPE_DREGION_Pos);

	ARM_MPU_Disable();

	for (i = 0; i < num_regions; i++) {
		ARM_MPU_ClrRegion(i);
	}
}
#elif CONFIG_CPU_HAS_NXP_SYSMPU
__weak void z_arm_clear_arm_mpu_config(void)
{
	int i;

	int num_regions = FSL_FEATURE_SYSMPU_DESCRIPTOR_COUNT;

	SYSMPU_Enable(SYSMPU, false);

	/* NXP MPU region 0 is reserved for the debugger */
	for (i = 1; i < num_regions; i++) {
		SYSMPU_RegionEnable(SYSMPU, i, false);
	}
}
#endif
