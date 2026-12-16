// SPDX-License-Identifier: Apache-2.0
//
// Fault-injection tests for MCUBOOT_SWAP_STATUS_COMPACT (ping-pong
// append-only swap status log for large write-block-size flash devices).

#![cfg(all(feature = "swap-status-compact", feature = "max-align-128"))]

use bootsim::{DeviceName, ImagesBuilder, NO_DEPS, testlog};
use mcuboot_sys::c;

#[test]
fn compact_trailer_size_is_constant_for_large_align() {
    testlog::setup();
    // With BANK_SIZE=4096, status is fixed at 2 * 4096 = 8192 B regardless of
    // write alignment (vs 128 * 3 * 128 = 49152 B in legacy linear layout).
    assert_eq!(c::boot_status_sz(16), 8192);
    assert_eq!(c::boot_status_sz(32), 8192);
    assert_eq!(c::boot_status_sz(64), 8192);
    assert_eq!(c::boot_status_sz(128), 8192);
    assert_eq!(c::boot_trailer_sz(128), 12288);
}

#[test]
fn compact_basic_upgrade_and_revert_large_align() {
    testlog::setup();
    for &align in &[32, 64, 128] {
        for &erased_val in &[0xffu8, 0x00u8] {
            let builder = ImagesBuilder::new(DeviceName::Nrf52840, align, erased_val)
                .expect("Nrf52840 builder should succeed");
            let img = builder.make_image(&NO_DEPS, false);
            assert!(
                !img.run_basic_revert(),
                "basic_revert failed at align={} erased_val=0x{:02x}",
                align,
                erased_val
            );
        }
    }
}

#[test]
fn compact_revert_with_power_loss_and_torn_writes_align_32_64_128() {
    testlog::setup();
    for &align in &[32, 64, 128] {
        for &erased_val in &[0xffu8, 0x00u8] {
            let builder = ImagesBuilder::new(DeviceName::Nrf52840, align, erased_val)
                .expect("Nrf52840 builder should succeed");
            let img = builder.make_image(&NO_DEPS, false);
            assert!(
                !img.run_revert_with_fails(),
                "revert_with_fails failed at align={} erased_val=0x{:02x}",
                align,
                erased_val
            );
            assert!(
                !img.run_revert_with_torn_writes(),
                "revert_with_torn_writes failed at align={} erased_val=0x{:02x}",
                align,
                erased_val
            );
        }
    }
}

#[test]
fn compact_double_power_loss_and_double_torn_writes_align_64_128() {
    testlog::setup();
    for &align in &[64, 128] {
        let builder = ImagesBuilder::new(DeviceName::Nrf52840, align, 0xff)
            .expect("Nrf52840 builder should succeed");
        let img = builder.make_image(&NO_DEPS, false);
        assert!(
            !img.run_revert_with_double_fails(false),
            "revert_with_double_fails(false) failed at align={}",
            align
        );
        assert!(
            !img.run_revert_with_double_fails(true),
            "revert_with_double_fails(true) failed at align={}",
            align
        );
    }
}

#[test]
fn compact_perm_upgrade_with_power_loss_align_64_128() {
    testlog::setup();
    for &align in &[64, 128] {
        let builder = ImagesBuilder::new(DeviceName::Nrf52840, align, 0xff)
            .expect("Nrf52840 builder should succeed");
        let img = builder.make_image(&NO_DEPS, true);
        assert!(
            !img.run_perm_with_fails(),
            "perm_with_fails failed at align={}",
            align
        );
    }
}

#[test]
fn compact_multiple_devices_and_fault_modes_align_128() {
    testlog::setup();
    for &dev in &[
        DeviceName::Nrf52840,
        DeviceName::K64f,
        DeviceName::K64fMulti,
        DeviceName::Nrf52840UnequalSlots,
    ] {
        let builder = ImagesBuilder::new(dev, 128, 0xff)
            .expect("device builder should succeed");
        let img = builder.make_image(&NO_DEPS, false);
        assert!(
            !img.run_revert_with_fails(),
            "revert_with_fails failed on {} at align=128",
            dev
        );
        assert!(
            !img.run_revert_with_torn_writes(),
            "revert_with_torn_writes failed on {} at align=128",
            dev
        );
        assert!(
            !img.run_upgrade_over_stale_status(),
            "upgrade_over_stale_status failed on {} at align=128",
            dev
        );
        assert!(
            !img.run_with_status_fails_complete(),
            "with_status_fails_complete failed on {} at align=128",
            dev
        );
        assert!(
            !img.run_with_status_fails_with_reset(),
            "with_status_fails_with_reset failed on {} at align=128",
            dev
        );
    }
}
