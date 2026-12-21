// Copyright (c) 2019-2021 Linaro LTD
// Copyright (c) 2019-2020 JUUL Labs
// Copyright (c) 2019-2023 Arm Limited
//
// SPDX-License-Identifier: Apache-2.0

use byteorder::{
    LittleEndian, WriteBytesExt,
};
use log::{
    Level::Info,
    error,
    info,
    log_enabled,
    warn,
};
use rand::{
    Rng, RngCore, SeedableRng,
    rngs::SmallRng,
};
use std::{
    collections::{BTreeMap, HashSet}, io::{Cursor, Write}, mem, rc::Rc, slice
};
use aes::{
    Aes128,
    Aes128Ctr,
    Aes256,
    Aes256Ctr,
    NewBlockCipher,
};
use cipher::{
    BlockEncrypt,
    FromBlockCipher,
    generic_array::GenericArray,
    StreamCipher,
    };

use ring::digest as ring_digest;
use simflash::{Flash, SimFlash, SimMultiFlash};
use mcuboot_sys::{c, AreaDesc, FlashId, RamBlock};
use crate::{
    ALL_DEVICES,
    DeviceName,
};
use crate::caps::Caps;
use crate::depends::{
    BoringDep,
    Depender,
    DepTest,
    DepType,
    NO_DEPS,
    PairDep,
    UpgradeInfo,
};
use crate::tlv::{ManifestGen, SigningKey, TlvGen, TlvFlags, TlvKinds};
use crate::utils::align_up;
use typenum::{U32, U16};

/// For testing, use a non-zero offset for the ram-load, to make sure the offset is getting used
/// properly, but the value is not really that important.
const RAM_LOAD_ADDR: u32 = 1024;

/// A builder for Images.  This describes a single run of the simulator,
/// capturing the configuration of a particular set of devices, including
/// the flash simulator(s) and the information about the slots.
#[derive(Clone)]
pub struct ImagesBuilder {
    flash: SimMultiFlash,
    areadesc: Rc<AreaDesc>,
    slots: Vec<[SlotInfo; 2]>,
    ram: RamData,
}

/// Images represents the state of a simulation for a given set of images.
/// The flash holds the state of the simulated flash, whereas primaries
/// and upgrades hold the expected contents of these images.
pub struct Images {
    flash: SimMultiFlash,
    areadesc: Rc<AreaDesc>,
    images: Vec<OneImage>,
    total_count: Option<i32>,
    ram: RamData,
}

/// When doing multi-image, there is an instance of this information for
/// each of the images.  Single image there will be one of these.
struct OneImage {
    slots: [SlotInfo; 2],
    primaries: ImageData,
    upgrades: ImageData,
}

/// The Rust-side representation of an image.  For unencrypted images, this
/// is just the unencrypted payload.  For encrypted images, we store both
/// the encrypted and the plaintext.
struct ImageData {
    size: usize,
    plain: Vec<u8>,
    cipher: Option<Vec<u8>>,
}

/// For the RamLoad test cases, we need a contiguous area of RAM to load these images into.  For
/// multi-image builds, these may not correspond with the offsets.  This has to be computed early,
/// before images are built, because each image contains the offset where the image is to be loaded
/// in the header, which is contained within the signature.
#[derive(Clone, Debug)]
struct RamData {
    places: BTreeMap<SlotKey, SlotPlace>,
    total: u32,
}

/// Every slot is indexed by this key.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SlotKey {
    dev_id: u8,
    base_off: usize,
}

#[derive(Clone, Debug)]
struct SlotPlace {
    offset: u32,
    size: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ImageManipulation {
    None,
    BadSignature,
    WrongOffset,
    IgnoreRamLoadFlag,
    /// True to use same address,
    /// false to overlap by 1 byte
    OverlapImages(bool),
    CorruptHigherVersionImage,
    /// XIP encryption only: flip a ciphertext byte *after* the SHA-256 is
    /// computed, so the hash stored in the TLV no longer matches what is in
    /// flash. boot_image_check_hook recomputes the hash over the tampered
    /// ciphertext and must reject the image.
    CorruptXipPayload,
    /// XIP encryption only: tamper the ECIES key-wrap envelope (its HMAC-SHA256
    /// tag). The xip_enc_ecies_unwrap step of boot_image_check_hook fails the
    /// constant-time tag comparison and must reject the image.
    CorruptXipEcies,
}


impl ImagesBuilder {
    /// Construct a new image builder for the given device.  Returns
    /// Some(builder) if is possible to test this configuration, or None if
    /// not possible (for example, if there aren't enough image slots).
    pub fn new(device: DeviceName, align: usize, erased_val: u8) -> Result<Self, String> {
        let (flash, areadesc, unsupported_caps) = Self::make_device(device, align, erased_val);

        // Swap-move and swap-offset require uniformly sized erase units, which
        // is why devices with varying page sizes list them as unsupported.
        // Logical sectors give the bootloader exactly that, so on a device
        // whose physical pages are *not* already the logical sector size, the
        // restriction no longer applies.  Devices whose pages natively match
        // keep their exclusions: theirs have some other cause (K64fBig's
        // single slot-sized sector, Nrf52840UnequalSlots' slot sizes).
        let logical = c::logical_sector_size();
        let scratch = Caps::SwapUsingScratch.present();
        let logical_makes_uniform = logical != 0
            && areadesc.supports_logical_sector_size(logical, scratch)
            && !areadesc.uses_native_sector_size(logical, scratch);

        for cap in unsupported_caps {
            if !cap.present() {
                continue;
            }
            let relaxed = logical_makes_uniform
                && matches!(cap, Caps::SwapUsingMove | Caps::SwapUsingOffset);
            if !relaxed {
                return Err(format!("unsupported {:?}", cap));
            }
        }

        // Those algorithms spend one logical sector on the trailer and one on
        // the swap padding, so a slot of two sectors or fewer has no room left
        // for an image.
        if logical != 0 && (Caps::SwapUsingMove.present() || Caps::SwapUsingOffset.present()) {
            let slot = if Caps::SwapUsingOffset.present() {
                FlashId::Image1
            } else {
                FlashId::Image0
            };
            if areadesc.find(slot).map(|(_, len, _)| len).unwrap_or(0) <= 2 * logical {
                return Err("slot too small for logical-sector swap padding and trailer"
                           .to_string());
            }
        }

        let num_images = Caps::get_num_images();

        let mut slots = Vec::with_capacity(num_images);
        for image in 0..num_images {
            // This mapping must match that defined in
            // `boot/zephyr/include/sysflash/sysflash.h`.
            let id0 = match image {
                0 => FlashId::Image0,
                1 => FlashId::Image2,
                _ => panic!("More than 2 images not supported"),
            };
            let (primary_base, primary_len, primary_dev_id) = match areadesc.find(id0) {
                Some(info) => info,
                None => return Err("insufficient partitions".to_string()),
            };
            let id1 = match image {
                0 => FlashId::Image1,
                1 => FlashId::Image3,
                _ => panic!("More than 2 images not supported"),
            };
            let (secondary_base, secondary_len, secondary_dev_id) = match areadesc.find(id1) {
                Some(info) => info,
                None => return Err("insufficient partitions".to_string()),
            };

            let offset_from_end = c::boot_magic_sz() + c::boot_max_align() * 4;

            // Construct a primary image.
            let primary = SlotInfo {
                base_off: primary_base as usize,
                trailer_off: primary_base + primary_len - offset_from_end,
                len: primary_len as usize,
                dev_id: primary_dev_id,
                index: 0,
            };

            // And an upgrade image.
            let secondary = SlotInfo {
                base_off: secondary_base as usize,
                trailer_off: secondary_base + secondary_len - offset_from_end,
                len: secondary_len as usize,
                dev_id: secondary_dev_id,
                index: 1,
            };

            slots.push([primary, secondary]);
        }

        let ram = RamData::new(&slots);

        Ok(ImagesBuilder {
            flash,
            areadesc,
            slots,
            ram,
        })
    }

    /// Whether the sector layout this device reports to the bootloader is
    /// compatible with the logical sector size the simulator was built with.
    /// Every logical sector boundary must fall on a reported erase page
    /// boundary; the answer is derived from the area description rather than
    /// a list of device names, so it stays correct as devices are added.
    /// The scratch area only counts when the build actually uses it, matching
    /// what `boot_read_sectors()` verifies.  Always true when logical sectors
    /// are disabled.
    pub fn device_supports_logical_sectors(device: DeviceName, align: usize,
                                           erased_val: u8) -> bool {
        let size = c::logical_sector_size();
        if size == 0 {
            return true;
        }
        let (_, areadesc, _) = Self::make_device(device, align, erased_val);
        areadesc.supports_logical_sector_size(size, Caps::SwapUsingScratch.present())
    }

    fn device_usable(dev: DeviceName, align: usize, erased_val: u8) -> Result<(), String> {
        if c::logical_sector_size() != 0 {
            if !Self::device_supports_logical_sectors(dev, align, erased_val) {
                return Err("sector layout incompatible with logical sectors".to_string());
            }
        } else if matches!(dev, DeviceName::SmallPages) {
            return Err("slots have more pages than BOOT_MAX_IMG_SECTORS; \
                        requires logical sectors".to_string());
        }
        Ok(())
    }

    pub fn each_device<F>(f: F)
        where F: Fn(Self)
    {
        for &dev in ALL_DEVICES {
            for &align in test_alignments() {
                for &erased_val in &[0, 0xff] {
                    match Self::device_usable(dev, align, erased_val)
                            .and_then(|()| Self::new(dev, align, erased_val)) {
                        Ok(run) => f(run),
                        Err(msg) => warn!("Skipping {}: {}", dev, msg),
                    }
                }
            }
        }
    }

    /// Iterate the devices excluded from `each_device` by the configured
    /// logical sector size.  These layouts must be *rejected* by
    /// the bootloader's logical sector verification, which the negative
    /// tests exercise.  Devices unbuildable for other reasons (e.g. an
    /// unsupported swap algorithm) are still skipped.
    pub fn each_logical_sector_incompatible_device<F>(f: F)
        where F: Fn(Self)
    {
        for &dev in ALL_DEVICES {
            for &align in test_alignments() {
                for &erased_val in &[0, 0xff] {
                    if Self::device_supports_logical_sectors(dev, align, erased_val) {
                        continue;
                    }
                    match Self::new(dev, align, erased_val) {
                        Ok(run) => f(run),
                        Err(msg) => warn!("Skipping {}: {}", dev, msg),
                    }
                }
            }
        }
    }

    /// Construct an `Images` that doesn't expect an upgrade to happen.
    pub fn make_no_upgrade_image(self, deps: &DepTest, img_manipulation: ImageManipulation) -> Images {
        self.make_no_upgrade_image_with_key(deps, img_manipulation, SigningKey::Primary)
    }

    /// Like `make_no_upgrade_image`, but signs every installed image with the
    /// given signing key. Used by the multi-key test matrix.
    pub fn make_no_upgrade_image_with_key(
        self,
        deps: &DepTest,
        img_manipulation: ImageManipulation,
        signing_key: SigningKey,
    ) -> Images {
        let num_images = self.num_images();
        let mut flash = self.flash;
        let ram = self.ram.clone();  // TODO: Avoid this clone.
        let mut higher_version_corrupted = false;
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep: Box<dyn Depender> = if num_images > 1 {
                Box::new(PairDep::new(num_images, image_num, deps))
            } else {
                Box::new(BoringDep::new(image_num, deps))
            };

            let (primaries,upgrades) =  if img_manipulation == ImageManipulation::CorruptHigherVersionImage && !higher_version_corrupted {
                higher_version_corrupted = true;
                let prim =  install_image_with_key(&mut flash, &self.areadesc, &slots, 0,
                    maximal(42784), &ram, &*dep, ImageManipulation::None, Some(0), signing_key);
                let upgr   = match deps.depends[image_num] {
                    DepType::NoUpgrade => install_no_image(),
                    _ => install_image_with_key(&mut flash, &self.areadesc, &slots, 1,
                        maximal(46928), &ram, &*dep, ImageManipulation::BadSignature, Some(1), signing_key)
                };
                (prim, upgr)
            } else {
                let prim = install_image_with_key(&mut flash, &self.areadesc, &slots, 0,
                    maximal(42784), &ram, &*dep, img_manipulation, Some(0), signing_key);
                let upgr = match deps.depends[image_num] {
                        DepType::NoUpgrade => install_no_image(),
                        _ => install_image_with_key(&mut flash, &self.areadesc, &slots, 1,
                            maximal(46928), &ram, &*dep, img_manipulation, Some(1), signing_key)
                    };
                (prim, upgr)
            };
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        install_ptable(&mut flash, &self.areadesc);
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    pub fn make_image(self, deps: &DepTest, permanent: bool) -> Images {
        let mut images = self.make_no_upgrade_image(deps, ImageManipulation::None);
        for image in &images.images {
            mark_upgrade(&mut images.flash, &image.slots[1]);
        }

        // The count is meaningless if no flash operations are performed.
        if !Caps::modifies_flash() {
            return images;
        }

        // upgrades without fails, counts number of flash operations
        let total_count = match images.run_basic_upgrade(permanent) {
            Some(v)  => v,
            None =>
                if deps.upgrades.iter().any(|u| *u == UpgradeInfo::Held) {
                    0
                } else {
                    panic!("Unable to perform basic upgrade");
                }
        };

        // As a side effect, the upgrade performed above has updated the security counters. Reset
        // them to their original value.
        c::reset_security_counters();

        images.total_count = Some(total_count);
        images
    }

    pub fn make_bad_secondary_slot_image(self, img_manipulation : ImageManipulation) -> Images {
        let mut bad_flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_image(&mut bad_flash, &self.areadesc, &slots, 0,
                maximal(32784), &ram, &dep, ImageManipulation::None, Some(0));
            let upgrades = install_image(&mut bad_flash, &self.areadesc, &slots, 1,
                maximal(41928), &ram, &dep, img_manipulation, Some(0));
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash: bad_flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    /// Install a valid primary-key-signed image in slot 0 and a secondary
    /// image signed with `secondary_key` in slot 1. Paired with
    /// `run_signfail_upgrade` to assert that a build unaware of the secondary
    /// key correctly refuses to upgrade to it.
    pub fn make_secondary_slot_image_with_key(self, secondary_key: SigningKey) -> Images {
        let mut flash = self.flash;
        let ram = self.ram.clone();
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_image_with_key(
                &mut flash,
                &self.areadesc,
                &slots,
                0,
                maximal(32_784),
                &ram,
                &dep,
                ImageManipulation::None,
                Some(0),
                SigningKey::Primary,
            );
            let upgrades = install_image_with_key(
                &mut flash,
                &self.areadesc,
                &slots,
                1,
                maximal(41_928),
                &ram,
                &dep,
                ImageManipulation::None,
                Some(1),
                secondary_key,
            );
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    pub fn make_oversized_secondary_slot_image(self) -> Images {
        let mut bad_flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_image(&mut bad_flash, &self.areadesc, &slots, 0,
                maximal(32784), &ram, &dep, ImageManipulation::None, Some(0));
            let upgrades = install_image(&mut bad_flash, &self.areadesc, &slots, 1,
                ImageSize::Oversized, &ram, &dep, ImageManipulation::None, Some(0));
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash: bad_flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    pub fn make_erased_secondary_image(self) -> Images {
        let mut flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_image(&mut flash, &self.areadesc, &slots, 0,
                maximal(32784), &ram, &dep,ImageManipulation::None, Some(0));
            let upgrades = install_no_image();
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    pub fn make_bootstrap_image(self) -> Images {
        let mut flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_no_image();
            let upgrades = install_image(&mut flash, &self.areadesc, &slots, 1,
                maximal(32784), &ram, &dep, ImageManipulation::None, Some(0));
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    pub fn make_oversized_bootstrap_image(self) -> Images {
        let mut flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_no_image();
            let upgrades = install_image(&mut flash, &self.areadesc, &slots, 1,
                ImageSize::Oversized, &ram, &dep, ImageManipulation::None, Some(0));
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    /// Bootstrap from a secondary image that ends exactly on a sector boundary, over an
    /// invalid primary image that extends into the following sector.
    pub fn make_sector_aligned_bootstrap_image(self) -> Images {
        let mut flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_image(&mut flash, &self.areadesc, &slots, 0,
                ImageSize::Largest, &ram, &dep, ImageManipulation::BadSignature, Some(0));
            let upgrades = install_image(&mut flash, &self.areadesc, &slots, 1,
                ImageSize::SectorAligned, &ram, &dep, ImageManipulation::None, Some(0));
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    /// If security_cnt is None then do not add a security counter TLV, otherwise add the specified value.
    pub fn make_image_with_security_counter(self, security_cnt: Option<u32>) -> Images {
        let mut flash = self.flash;
        let ram = self.ram.clone(); // TODO: Avoid this clone.
        let images = self.slots.into_iter().enumerate().map(|(image_num, slots)| {
            let dep = BoringDep::new(image_num, &NO_DEPS);
            let primaries = install_image(&mut flash, &self.areadesc, &slots, 0,
                maximal(32784), &ram, &dep,  ImageManipulation::None, security_cnt);
            let upgrades = install_image(&mut flash, &self.areadesc, &slots, 1,
                maximal(41928), &ram, &dep, ImageManipulation::None, security_cnt.map(|v| v + 1));
            OneImage {
                slots,
                primaries,
                upgrades,
            }}).collect();
        Images {
            flash,
            areadesc: self.areadesc,
            images,
            total_count: None,
            ram: self.ram,
        }
    }

    /// Build the Flash and area descriptor for a given device.
    pub fn make_device(device: DeviceName, align: usize, erased_val: u8) -> (SimMultiFlash, Rc<AreaDesc>, &'static [Caps]) {
        let (mut flash, areadesc, unsupported_caps) = Self::make_device_flash(device, align, erased_val);

        if cfg!(feature = "no-erase") {
            for dev in flash.values_mut() {
                dev.set_erase_required(false);
            }
        }

        (flash, areadesc, unsupported_caps)
    }

    fn make_device_flash(device: DeviceName, align: usize, erased_val: u8) -> (SimMultiFlash, Rc<AreaDesc>, &'static [Caps]) {
        match device {
            DeviceName::Stm32f4 => {
                // STM style flash.  Large sectors, with a large scratch area.
                // The flash layout as described is not present in any real STM32F4 device, but it
                // serves to exercise support for sectors of varying sizes inside a single slot,
                // as long as they are compatible in both slots and all fit in the scratch.
                let dev = SimFlash::new(vec![16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024, 64 * 1024,
                                        32 * 1024, 32 * 1024, 64 * 1024,
                                        32 * 1024, 32 * 1024, 64 * 1024,
                                        128 * 1024],
                                        align as usize, erased_val);
                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x020000, 0x020000, FlashId::Image0, dev_id);
                areadesc.add_image(0x040000, 0x020000, FlashId::Image1, dev_id);
                areadesc.add_image(0x060000, 0x020000, FlashId::ImageScratch, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingMove, Caps::SwapUsingOffset])
            }
            DeviceName::Stm32f4SpiFlash => {
                // STM style internal flash and external SPI flash.
                let dev0 = SimFlash::new(vec![
                                        16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024, 64 * 1024,
                                        32 * 1024, 32 * 1024, 64 * 1024,
                                        32 * 1024, 32 * 1024, 64 * 1024,
                                        128 * 1024],
                                        align as usize, erased_val);

                let dev1: SimFlash = SimFlash::new(vec![8192; 64], align as usize, erased_val);

                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(0, &dev0);
                areadesc.add_flash_sectors(1, &dev1);
                areadesc.add_image(0x020000, 0x020000, FlashId::Image0, 0);
                areadesc.add_image(0x000000, 0x020000, FlashId::Image1, 1);
                areadesc.add_image(0x020000, 0x020000, FlashId::ImageScratch, 1);

                let mut flash = SimMultiFlash::new();
                flash.insert(0, dev0);
                flash.insert(1, dev1);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingMove, Caps::SwapUsingOffset])
            }
            DeviceName::Stm32f769 => {
                // Faithful 2 MiB STM32F769 in dual-bank mode.  The erase pages
                // within a slot vary in size (16K, 64K, 128K), which the swap
                // algorithms that assume uniform sectors cannot handle; a 128K
                // logical sector tiles the layout exactly and makes them work.
                let dev = SimFlash::new(vec![
                                        // Bank 1: 0x000000..0x100000
                                        16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024, 64 * 1024,
                                        128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024,
                                        128 * 1024, 128 * 1024, 128 * 1024,
                                        // Bank 2: 0x100000..0x200000
                                        16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024, 64 * 1024,
                                        128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024,
                                        128 * 1024, 128 * 1024, 128 * 1024],
                                        align as usize, erased_val);
                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                // Each slot is 4 logical sectors: 16K*4 + 64K makes the first,
                // then three 128K pages.  Swap-move and swap-offset need one
                // sector for the trailer and one for padding, so a slot must
                // hold more than two.
                areadesc.add_image(0x000000, 0x080000, FlashId::Image0, dev_id);       // primary,   bank 1
                areadesc.add_image(0x100000, 0x080000, FlashId::Image1, dev_id);       // secondary, bank 2
                areadesc.add_image(0x080000, 0x020000, FlashId::ImageScratch, dev_id); // scratch,   bank 1

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingMove, Caps::SwapUsingOffset])
            }
            DeviceName::K64f => {
                // NXP style flash.  Small sectors, one small sector for scratch.
                let dev = SimFlash::new(vec![4096; 128], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x020000, 0x020000, FlashId::Image0, dev_id);
                areadesc.add_image(0x040000, 0x020000, FlashId::Image1, dev_id);
                areadesc.add_image(0x060000, 0x001000, FlashId::ImageScratch, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[])
            }
            DeviceName::K64fBig => {
                // Simulating an STM style flash on top of an NXP style flash.  Underlying flash device
                // uses small sectors, but we tell the bootloader they are large.
                let dev = SimFlash::new(vec![4096; 128], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_simple_image(0x020000, 0x020000, FlashId::Image0, dev_id);
                areadesc.add_simple_image(0x040000, 0x020000, FlashId::Image1, dev_id);
                areadesc.add_simple_image(0x060000, 0x020000, FlashId::ImageScratch, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingMove, Caps::SwapUsingOffset])
            }
            DeviceName::Nrf52840 => {
                // Simulating the flash on the nrf52840 with partitions set up so that the scratch size
                // does not divide into the image size.
                let dev = SimFlash::new(vec![4096; 128], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x008000, 0x034000, FlashId::Image0, dev_id);
                areadesc.add_image(0x03c000, 0x034000, FlashId::Image1, dev_id);
                areadesc.add_image(0x070000, 0x00d000, FlashId::ImageScratch, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[])
            }
            DeviceName::Nrf52840UnequalSlots => {
                let dev = SimFlash::new(vec![4096; 128], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x008000, 0x03c000, FlashId::Image0, dev_id);
                areadesc.add_image(0x044000, 0x03b000, FlashId::Image1, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingScratch, Caps::OverwriteUpgrade, Caps::SwapUsingOffset])
            }
            DeviceName::Nrf52840UnequalSlotsLargerSlot1 => {
                let dev = SimFlash::new(vec![4096; 128], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x008000, 0x03b000, FlashId::Image0, dev_id);
                areadesc.add_image(0x043000, 0x03c000, FlashId::Image1, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingScratch, Caps::OverwriteUpgrade, Caps::SwapUsingMove, Caps::RamLoad, Caps::DirectXip])
            }
            DeviceName::Nrf52840SpiFlash => {
                // Simulate nrf52840 with external SPI flash. The external SPI flash
                // has a larger sector size so for now store scratch on that flash.
                let dev0 = SimFlash::new(vec![4096; 128], align as usize, erased_val);
                let dev1 = SimFlash::new(vec![8192; 64], align as usize, erased_val);

                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(0, &dev0);
                areadesc.add_flash_sectors(1, &dev1);

                areadesc.add_image(0x008000, 0x068000, FlashId::Image0, 0);
                areadesc.add_image(0x000000, 0x068000, FlashId::Image1, 1);
                areadesc.add_image(0x068000, 0x018000, FlashId::ImageScratch, 1);

                let mut flash = SimMultiFlash::new();
                flash.insert(0, dev0);
                flash.insert(1, dev1);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingMove, Caps::SwapUsingOffset])
            }
            DeviceName::K64fMulti => {
                // NXP style flash, but larger, to support multiple images.
                let dev = SimFlash::new(vec![4096; 256], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x020000, 0x020000, FlashId::Image0, dev_id);
                areadesc.add_image(0x040000, 0x020000, FlashId::Image1, dev_id);
                areadesc.add_image(0x060000, 0x001000, FlashId::ImageScratch, dev_id);
                areadesc.add_image(0x080000, 0x020000, FlashId::Image2, dev_id);
                areadesc.add_image(0x0a0000, 0x020000, FlashId::Image3, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[])
            }
            DeviceName::SmallPages => {
                // A device with erase pages much smaller than the logical
                // sector size.  Each 128K slot spans 256 physical pages,
                // which exceeds BOOT_MAX_IMG_SECTORS (128), so this device
                // is only bootable when logical sectors group the pages
                // into fewer, larger units.  This is the configuration the
                // logical sector support exists for.
                let dev = SimFlash::new(vec![512; 1024], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x020000, 0x020000, FlashId::Image0, dev_id);
                areadesc.add_image(0x040000, 0x020000, FlashId::Image1, dev_id);
                areadesc.add_image(0x060000, 0x004000, FlashId::ImageScratch, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[])
            }
            DeviceName::PSOCEdgeE8x => {
                let dev = SimFlash::new(vec![4096; 96], align as usize, erased_val);

                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x020000, 0x010000, FlashId::Image0, dev_id);
                areadesc.add_image(0x030000, 0x010000, FlashId::Image1, dev_id);
                areadesc.add_image(0x040000, 0x002000, FlashId::ImageScratch, dev_id);

                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingScratch, Caps::OverwriteUpgrade, Caps::SwapUsingMove, Caps::RamLoad, Caps::DirectXip])
            }
            DeviceName::RA6M3 => {
                // Renesas Flash: 8 sectors of 8K, 30 sectors of 32K (1MB variant). 
                let dev = SimFlash::new(vec![
                                        //First 8 sectors of 8K (64K), these are usually used to store mcuboot
                                        8 * 1024, 8 * 1024, 8 * 1024, 8 * 1024, 8 * 1024, 8 * 1024, 8 * 1024, 8 * 1024,
                                        //Next 30 sectors of 32K (960K), these are usually used to store the images
                                        32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024,
                                        32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024,
                                        32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024, 32*1024 ],
                                        align as usize, erased_val);
                let dev_id = 0;
                let mut areadesc = AreaDesc::new();
                areadesc.add_flash_sectors(dev_id, &dev);
                areadesc.add_image(0x020000, 0x020000, FlashId::Image0, dev_id);
                areadesc.add_image(0x040000, 0x020000, FlashId::Image1, dev_id);
                areadesc.add_image(0x060000, 0x020000, FlashId::ImageScratch, dev_id);
                let mut flash = SimMultiFlash::new();
                flash.insert(dev_id, dev);
                (flash, Rc::new(areadesc), &[Caps::SwapUsingMove, Caps::SwapUsingOffset])
            }
        }
    }

    pub fn num_images(&self) -> usize {
        self.slots.len()
    }
}

impl Images {
    /// A simple upgrade without forced failures.
    ///
    /// Returns the number of flash operations which can later be used to
    /// inject failures at chosen steps.  Returns None if it was unable to
    /// count the operations in a basic upgrade.
    pub fn run_basic_upgrade(&self, permanent: bool) -> Option<i32> {
        let (flash, total_count) = self.try_upgrade(None, permanent);
        info!("Total flash operation count={}", total_count);

        if !self.verify_images(&flash, 0, 1) {
            warn!("Image mismatch after first boot");
            None
        } else {
            Some(total_count)
        }
    }

    pub fn run_bootstrap(&self) -> bool {
        let mut flash = self.flash.clone();
        let mut fails = 0;

        if Caps::Bootstrap.present() {
            info!("Try bootstraping image in the primary");

            if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
                warn!("Failed first boot");
                fails += 1;
            }

            if !self.verify_images(&flash, 0, 1) {
                warn!("Image in the first slot was not bootstrapped");
                fails += 1;
            }

            if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                     BOOT_FLAG_SET, BOOT_FLAG_SET) {
                warn!("Mismatched trailer for the primary slot");
                fails += 1;
            }
        }

        if fails > 0 {
            error!("Expected trailer on secondary slot to be erased");
        }

        fails > 0
    }

    /// Bootstrap interrupted at every flash operation, then booted again:
    /// the primary slot must end up with the image and either a complete
    /// trailer or none (no magic, the state of an image written directly).
    /// A valid trailer without image_ok and copy_done is an image that can
    /// neither be confirmed nor reverted.
    pub fn run_bootstrap_with_fails(&self) -> bool {
        if !Caps::Bootstrap.present() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut counter = 0;
        assert!(c::boot_go(&mut flash, &self.areadesc, Some(&mut counter),
                           None, false).success());
        let total_flash_ops = -counter;
        let mut fails = 0;

        // The trailer writes are the last operations of a bootstrap: the
        // fast run only interrupts those.
        let first = if skip_slow_test() {
            (total_flash_ops - 8).max(1)
        } else {
            1
        };

        for i in first .. total_flash_ops {
            let mut flash = self.flash.clone();
            let mut counter = i;
            assert!(c::boot_go(&mut flash, &self.areadesc, Some(&mut counter),
                               None, false).interrupted());
            assert!(c::boot_go(&mut flash, &self.areadesc, None, None,
                               false).success());

            if !self.verify_images(&flash, 0, 1) {
                warn!("Image not bootstrapped, step {} of {}", i, total_flash_ops);
                fails += 1;
            }
            // Without the magic MCUboot ignores the flags, so any value is
            // fine: an interruption after image_ok and copy_done but before
            // the magic leaves a valid image that is booted as it is.
            if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                     BOOT_FLAG_SET, BOOT_FLAG_SET) &&
               !self.verify_trailers(&flash, 0, BOOT_MAGIC_UNSET, None, None) {
                warn!("Mismatched trailer for the primary slot, step {} of {}",
                      i, total_flash_ops);
                fails += 1;
            }
        }

        if fails > 0 {
            error!("{} failures over {} interruption points", fails,
                   total_flash_ops);
        }

        fails > 0
    }

    pub fn run_oversized_bootstrap(&self) -> bool {
        let mut flash = self.flash.clone();
        let mut fails = 0;

        if Caps::Bootstrap.present() {
            info!("Try bootstraping image in the primary");

            let boot_result = c::boot_go(&mut flash, &self.areadesc, None, None, false).interrupted();

            if boot_result {
                warn!("Failed first boot");
                fails += 1;
            }

            if self.verify_images(&flash, 0, 1) {
                warn!("Image in the first slot was not bootstrapped");
                fails += 1;
            }

            if self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                     BOOT_FLAG_SET, BOOT_FLAG_SET) {
                warn!("Mismatched trailer for the primary slot");
                fails += 1;
            }
        }

        if fails > 0 {
            error!("Expected trailer on secondary slot to be erased");
        }

        fails > 0
    }


    /// Test a simple upgrade, with dependencies given, and verify that the
    /// image does as is described in the test.
    pub fn run_check_deps(&self, deps: &DepTest) -> bool {
        if !Caps::modifies_flash() {
            return false;
        }

        let (flash, _) = self.try_upgrade(None, true);

        self.verify_dep_images(&flash, deps)
    }

    fn is_swap_upgrade(&self) -> bool {
        Caps::SwapUsingScratch.present() || Caps::SwapUsingMove.present() || Caps::SwapUsingOffset.present()
    }

    pub fn run_basic_revert(&self) -> bool {
        if Caps::OverwriteUpgrade.present() || !Caps::modifies_flash() {
            return false;
        }

        let mut fails = 0;

        // FIXME: this test would also pass if no swap is ever performed???
        if self.is_swap_upgrade() {
            for count in 2 .. 5 {
                info!("Try revert: {}", count);
                let flash = self.try_revert(count);
                if !self.verify_images(&flash, 0, 0) {
                    error!("Revert failure on count {}", count);
                    fails += 1;
                }
            }
        }

        fails > 0
    }

    pub fn run_perm_with_fails(&self) -> bool {
        if !Caps::modifies_flash() {
            return false;
        }

        let mut fails = 0;
        let total_flash_ops = self.total_count.unwrap();

        if skip_slow_test() {
            return false;
        }

        // Let's try an image halfway through.
        for i in 1 .. total_flash_ops {
            info!("Try interruption at {}", i);
            let (flash, count) = self.try_upgrade(Some(i), true);
            info!("Second boot, count={}", count);
            if !self.verify_images(&flash, 0, 1) {
                warn!("FAIL at step {} of {}", i, total_flash_ops);
                fails += 1;
            }

            if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                     BOOT_FLAG_SET, BOOT_FLAG_SET) {
                warn!("Mismatched trailer for the primary slot");
                fails += 1;
            }

            if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                     BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
                warn!("Mismatched trailer for the secondary slot");
                fails += 1;
            }

            if self.is_swap_upgrade() && !self.verify_images(&flash, 1, 0) {
                warn!("Secondary slot FAIL at step {} of {}",
                    i, total_flash_ops);
                fails += 1;
            }
        }

        if fails > 0 {
            error!("{} out of {} failed {:.2}%", fails, total_flash_ops,
                   fails as f32 * 100.0 / total_flash_ops as f32);
        }

        fails > 0
    }

    pub fn run_perm_with_random_fails(&self, total_fails: usize) -> bool {
        if !Caps::modifies_flash() {
            return false;
        }

        let mut fails = 0;
        let total_flash_ops = self.total_count.unwrap();
        let (flash, total_counts) = self.try_random_fails(total_flash_ops, total_fails);
        info!("Random interruptions at reset points={:?}", total_counts);

        let primary_slot_ok = self.verify_images(&flash, 0, 1);
        let secondary_slot_ok = if self.is_swap_upgrade() {
            // TODO: This result is ignored.
            self.verify_images(&flash, 1, 0)
        } else {
            true
        };
        if !primary_slot_ok || !secondary_slot_ok {
            error!("Image mismatch after random interrupts: primary slot={} \
                    secondary slot={}",
                   if primary_slot_ok { "ok" } else { "fail" },
                   if secondary_slot_ok { "ok" } else { "fail" });
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_SET) {
            error!("Mismatched trailer for the primary slot");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            error!("Mismatched trailer for the secondary slot");
            fails += 1;
        }

        if fails > 0 {
            error!("Error testing perm upgrade with {} fails", total_fails);
        }

        fails > 0
    }

    pub fn run_revert_with_fails(&self) -> bool {
        if Caps::OverwriteUpgrade.present() || !Caps::modifies_flash() {
            return false;
        }

        let mut fails = 0;

        if skip_slow_test() {
            return false;
        }

        if self.is_swap_upgrade() {
            for i in 1 .. self.total_count.unwrap() {
                info!("Try interruption at {}", i);
                if self.try_revert_with_fail_at(i) {
                    error!("Revert failed at interruption {}", i);
                    fails += 1;
                }
            }
        }

        fails > 0
    }

    /// Sweep power loss over the revert path with the interrupted flash
    /// write torn: all but the last byte of its payload is programmed.
    /// This reaches states an interruption between whole operations cannot,
    /// such as a partially written trailer magic (`BOOT_MAGIC_BAD`) after
    /// power loss inside `boot_write_magic` during revert fixup, the
    /// failure reported in issue #1966.
    pub fn run_revert_with_torn_writes(&self) -> bool {
        if !Caps::SwapUsingMove.present() || !Caps::modifies_flash() {
            return false;
        }

        if skip_slow_test() {
            return false;
        }

        let mut fails = 0;

        // Perform a normal test upgrade; the unconfirmed image makes the
        // next boot start a revert.
        let mut upgraded = self.flash.clone();
        if !c::boot_go(&mut upgraded, &self.areadesc, None, None,
                       false).success() {
            error!("Failed upgrade before torn-write revert");
            return true;
        }
        if !self.verify_images(&upgraded, 0, 1) {
            error!("Image mismatch after upgrade before torn-write revert");
            return true;
        }

        // Count the flash operations of an uninterrupted revert.
        let mut clean = upgraded.clone();
        let mut counter = 0;
        if !c::boot_go(&mut clean, &self.areadesc, Some(&mut counter), None,
                       false).success() {
            error!("Failed uninterrupted revert");
            return true;
        }
        let total = -counter;

        for stop in 1 ..= total {
            info!("Try interruption {} with torn-write mode", stop);
            let mut flash = upgraded.clone();
            let mut counter = stop;
            if !c::boot_go_torn(&mut flash, &self.areadesc, Some(&mut counter),
                                None, false).interrupted() {
                warn!("Should have stopped revert at interruption point");
                fails += 1;
            }

            if !c::boot_go(&mut flash, &self.areadesc, None, None,
                           false).success() {
                warn!("Should have finished revert after torn write at {}",
                      stop);
                fails += 1;
            }

            if !self.verify_images(&flash, 0, 0) {
                warn!("Image in the primary slot after revert is invalid \
                       at torn write {}", stop);
                fails += 1;
            }
            if !self.verify_images(&flash, 1, 1) {
                warn!("Image in the secondary slot after revert is invalid \
                       at torn write {}", stop);
                fails += 1;
            }
            if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                     BOOT_FLAG_SET, BOOT_FLAG_SET) {
                warn!("Mismatched trailer for the primary slot after revert \
                       at torn write {}", stop);
                fails += 1;
            }
            if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                     BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
                warn!("Mismatched trailer for the secondary slot after \
                       revert at torn write {}", stop);
                fails += 1;
            }
        }

        if fails > 0 {
            error!("Error testing torn-write revert with {} fails", fails);
        }

        fails > 0
    }

    /// Interrupt a revert twice: once at each flash operation of the boot
    /// that starts the revert, and then again early in the boot that
    /// resumes it.  The revert must still complete on the following boot,
    /// leaving the original image in the primary slot.
    ///
    /// With `torn` set, each interrupted write is torn as in
    /// `run_revert_with_torn_writes`: all but the last byte of it reaches
    /// flash, as when power is lost while it is being programmed.
    pub fn run_revert_with_double_fails(&self, torn: bool) -> bool {
        // The second interruption is only tried within this many flash
        // operations of the resuming boot.  The windows this test targets
        // are all in the trailer setup at the start of that boot.
        const SECOND_FAIL_WINDOW: i32 = 16;

        if Caps::OverwriteUpgrade.present() || !Caps::modifies_flash() ||
            !self.is_swap_upgrade() {
            return false;
        }

        if skip_very_slow_test() {
            return false;
        }

        // Boot with an interruption, catching asserts.
        let interrupted_boot = |flash: &mut SimMultiFlash, counter: &mut i32| {
            if torn {
                c::boot_go_torn(flash, &self.areadesc, Some(counter), None, true)
            } else {
                c::boot_go(flash, &self.areadesc, Some(counter), None, true)
            }
        };

        // Do the test upgrade, uninterrupted.
        let mut flash = self.flash.clone();
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success_no_asserts() {
            warn!("Failed the test upgrade");
            return true;
        }
        if !self.verify_images(&flash, 0, 1) {
            warn!("Image in the primary slot before revert is invalid");
            return true;
        }

        // Count the flash operations of an uninterrupted revert.
        let mut counter = 0;
        let mut tmp = flash.clone();
        if !c::boot_go(&mut tmp, &self.areadesc, Some(&mut counter), None,
                       false).success_no_asserts() {
            warn!("Failed the uninterrupted revert");
            return true;
        }
        let revert_count = -counter;
        info!("Revert flash operation count={}", revert_count);

        let mut fails = 0;
        for first in 1 ..= revert_count {
            let mut flash1 = flash.clone();
            let mut counter = first;
            if !interrupted_boot(&mut flash1, &mut counter).interrupted() {
                warn!("Revert should have stopped at {}", first);
                fails += 1;
                continue;
            }

            for second in 1 ..= SECOND_FAIL_WINDOW {
                // Any remaining plain assert() aborts the test process
                // rather than being caught, so log each case before it runs.
                info!("Try revert interruptions at first={} second={}", first, second);
                let mut flash2 = flash1.clone();
                let mut counter = second;
                let res = interrupted_boot(&mut flash2, &mut counter);
                let resumed_to_end = !res.interrupted();

                if resumed_to_end {
                    if !res.success_no_asserts() {
                        warn!("Resumed revert failed after first={} ({:?})",
                              first, res);
                        fails += 1;
                        break;
                    }
                } else {
                    let res = c::boot_go(&mut flash2, &self.areadesc, None, None,
                                         true);
                    if !res.success_no_asserts() {
                        warn!("Boot failed after first={} second={} ({:?})",
                              first, second, res);
                        fails += 1;
                        continue;
                    }
                }

                if !self.verify_images(&flash2, 0, 0) {
                    if resumed_to_end {
                        warn!("Revert lost after first={}", first);
                    } else {
                        warn!("Revert lost after first={} second={}", first, second);
                    }
                    fails += 1;
                }

                // A larger second stop point would not be reached either.
                if resumed_to_end {
                    break;
                }
            }
        }

        if fails > 0 {
            error!("{} revert double-interruption failures (torn={})", fails, torn);
        }
        fails > 0
    }

    pub fn run_norevert(&self) -> bool {
        if Caps::OverwriteUpgrade.present() || !Caps::modifies_flash() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try norevert");

        // First do a normal upgrade...
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot");
            fails += 1;
        }

        //FIXME: copy_done is written by boot_go, is it ok if no copy
        //       was ever done?

        if !self.verify_images(&flash, 0, 1) {
            warn!("Primary slot image verification FAIL");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the secondary slot");
            fails += 1;
        }

        // Marks image in the primary slot as permanent,
        // no revert should happen...
        self.mark_permanent_upgrades(&mut flash, 0);

        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed second boot");
            fails += 1;
        }

        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }
        if !self.verify_images(&flash, 0, 1) {
            warn!("Failed image verification");
            fails += 1;
        }

        if fails > 0 {
            error!("Error running upgrade without revert");
        }

        fails > 0
    }

    /// XIP swap validation: verify images remain encrypted after swap and
    /// the bootloader can still boot them.
    ///
    /// Checks:
    /// 1. After swap, primary slot contains the upgrade's CIPHERTEXT (not plaintext)
    /// 2. After swap, primary payload differs from plaintext (proving no decryption)
    /// 3. After swap, secondary slot contains the original primary's CIPHERTEXT
    /// 4. A second boot succeeds (proving the swapped image is valid)
    #[cfg(feature = "enc-xip-ec256")]
    pub fn run_xip_swap_not_decrypted(&self) -> bool {
        if !Caps::EncXipEc256.present() || !Caps::modifies_flash() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("XIP swap validation: checking images stay encrypted after swap");

        // First boot: triggers swap (upgrade from secondary to primary)
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot (swap)");
            fails += 1;
        }

        for image in &self.images {
            let primary = &image.slots[0];
            let secondary = &image.slots[1];

            // Read what's now in the primary slot after swap
            let primary_size = image.upgrades.plain.len();
            let mut primary_contents = vec![0u8; primary_size];
            let dev = flash.get(&primary.dev_id).unwrap();
            dev.read(primary.base_off, &mut primary_contents).unwrap();

            // The upgrade's ciphertext (what should be in primary after swap)
            let expected_cipher = image.upgrades.cipher.as_ref()
                .expect("XIP test requires encrypted images");

            // The upgrade's plaintext (what must NOT be in primary)
            let upgrade_plain = &image.upgrades.plain;

            // CHECK 1: Primary slot matches the upgrade's ciphertext
            if &primary_contents[..] != &expected_cipher[..] {
                warn!("FAIL: Primary slot after swap does not match upgrade ciphertext");
                fails += 1;
            } else {
                info!("OK: Primary slot contains upgrade ciphertext after swap");
            }

            // CHECK 2: Primary payload differs from plaintext
            // (Compare payload portion only -- header is the same in both)
            let hdr_size = 32usize; // HDR_SIZE
            if primary_size > hdr_size {
                let payload_cipher = &primary_contents[hdr_size..];
                let payload_plain = &upgrade_plain[hdr_size..];
                if payload_cipher == payload_plain {
                    warn!("FAIL: Primary payload matches plaintext -- image was decrypted during swap!");
                    fails += 1;
                } else {
                    info!("OK: Primary payload differs from plaintext (still encrypted)");
                }
            }

            // CHECK 3: Secondary slot contains the original primary's ciphertext
            if self.is_swap_upgrade() {
                let sec_size = image.primaries.plain.len();
                let mut secondary_contents = vec![0u8; sec_size];
                let sec_dev = flash.get(&secondary.dev_id).unwrap();
                sec_dev.read(secondary.base_off, &mut secondary_contents).unwrap();

                let original_primary_cipher = image.primaries.cipher.as_ref()
                    .expect("XIP test requires encrypted primary images");

                if &secondary_contents[..] != &original_primary_cipher[..] {
                    warn!("FAIL: Secondary slot after swap does not match original primary ciphertext");
                    fails += 1;
                } else {
                    info!("OK: Secondary slot contains original primary ciphertext after swap");
                }
            }
        }

        // CHECK 4: Mark permanent and do a second boot -- must succeed
        self.mark_permanent_upgrades(&mut flash, 0);

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("FAIL: Second boot failed -- swapped encrypted image is not valid");
            fails += 1;
        } else {
            info!("OK: Second boot succeeds with swapped encrypted image");
        }

        // CHECK 5: After second boot, primary still has ciphertext
        for image in &self.images {
            let primary = &image.slots[0];
            let primary_size = image.upgrades.plain.len();
            let mut primary_contents = vec![0u8; primary_size];
            let dev = flash.get(&primary.dev_id).unwrap();
            dev.read(primary.base_off, &mut primary_contents).unwrap();

            let expected_cipher = image.upgrades.cipher.as_ref().unwrap();
            if &primary_contents[..] != &expected_cipher[..] {
                warn!("FAIL: Primary slot changed after second boot (should remain encrypted)");
                fails += 1;
            } else {
                info!("OK: Primary slot still encrypted after second boot");
            }
        }

        if fails > 0 {
            error!("XIP swap validation: {} checks failed", fails);
        } else {
            info!("XIP swap validation: all checks passed");
        }

        fails > 0
    }

    /// XIP overwrite validation: verify images remain encrypted after
    /// overwrite-only upgrade and the bootloader can still boot them.
    ///
    /// Checks:
    /// 1. After overwrite, primary slot contains the upgrade's CIPHERTEXT
    /// 2. After overwrite, primary payload differs from plaintext (no decryption)
    /// 3. A second boot succeeds (proving the overwritten image is valid)
    /// 4. After second boot, primary still has ciphertext
    #[cfg(feature = "enc-xip-ec256")]
    pub fn run_xip_overwrite_not_decrypted(&self) -> bool {
        if !Caps::EncXipEc256.present() || !Caps::OverwriteUpgrade.present() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("XIP overwrite validation: checking images stay encrypted after overwrite");

        // First boot: triggers overwrite (copy secondary to primary)
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot (overwrite)");
            fails += 1;
        }

        for image in &self.images {
            let primary = &image.slots[0];

            // Read what's now in the primary slot after overwrite
            let primary_size = image.upgrades.plain.len();
            let mut primary_contents = vec![0u8; primary_size];
            let dev = flash.get(&primary.dev_id).unwrap();
            dev.read(primary.base_off, &mut primary_contents).unwrap();

            // The upgrade's ciphertext (what should be in primary after overwrite)
            let expected_cipher = image.upgrades.cipher.as_ref()
                .expect("XIP test requires encrypted images");

            // The upgrade's plaintext (what must NOT be in primary)
            let upgrade_plain = &image.upgrades.plain;

            // CHECK 1: Primary slot matches the upgrade's ciphertext
            if &primary_contents[..] != &expected_cipher[..] {
                warn!("FAIL: Primary slot after overwrite does not match upgrade ciphertext");
                fails += 1;
            } else {
                info!("OK: Primary slot contains upgrade ciphertext after overwrite");
            }

            // CHECK 2: Primary payload differs from plaintext
            // (Compare payload portion only -- header is the same in both)
            let hdr_size = 32usize; // HDR_SIZE
            if primary_size > hdr_size {
                let payload_cipher = &primary_contents[hdr_size..];
                let payload_plain = &upgrade_plain[hdr_size..];
                if payload_cipher == payload_plain {
                    warn!("FAIL: Primary payload matches plaintext -- image was decrypted during overwrite!");
                    fails += 1;
                } else {
                    info!("OK: Primary payload differs from plaintext (still encrypted)");
                }
            }
        }

        // CHECK 3: Second boot must succeed
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("FAIL: Second boot failed -- overwritten encrypted image is not valid");
            fails += 1;
        } else {
            info!("OK: Second boot succeeds with overwritten encrypted image");
        }

        // CHECK 4: After second boot, primary still has ciphertext
        for image in &self.images {
            let primary = &image.slots[0];
            let primary_size = image.upgrades.plain.len();
            let mut primary_contents = vec![0u8; primary_size];
            let dev = flash.get(&primary.dev_id).unwrap();
            dev.read(primary.base_off, &mut primary_contents).unwrap();

            let expected_cipher = image.upgrades.cipher.as_ref().unwrap();
            if &primary_contents[..] != &expected_cipher[..] {
                warn!("FAIL: Primary slot changed after second boot (should remain encrypted)");
                fails += 1;
            } else {
                info!("OK: Primary slot still encrypted after second boot");
            }
        }

        if fails > 0 {
            error!("XIP overwrite validation: {} checks failed", fails);
        } else {
            info!("XIP overwrite validation: all checks passed");
        }

        fails > 0
    }

    // Test expecting failed upgrade and primary slot left untouched
    pub fn run_fail_upgrade_primary_intact(&self) -> bool {
        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try upgrade image with to big size");

        // Only perform this test if an upgrade is expected to happen.
        if !Caps::modifies_flash() {
            info!("Skipping upgrade image with bad signature");
            return false;
        }

        self.mark_upgrades(&mut flash, 0);
        self.mark_permanent_upgrades(&mut flash, 0);
        self.mark_upgrades(&mut flash, 1);

        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_UNSET) {
            warn!("1. Mismatched trailer for the primary slot");
            fails += 1;
        }

        // Run the bootloader...
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot");
            fails += 1;
        }

        // State should not have changed
        if !self.verify_images(&flash, 0, 0) {
            warn!("Failed image verification");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_UNSET) {
            warn!("2. Mismatched trailer for the primary slot");
            fails += 1;
        }

        if fails > 0 {
            error!("Expected an upgrade failure and primary slot left untouched");
        }

        fails > 0
    }

    /// Boot with an upgrade staged while the key in the primary slot's
    /// encryption TLV can't be unwrapped. The swap needs that key to
    /// re-encrypt the primary image into the secondary slot, so it must
    /// not start: the primary is booted as it is and no slot is changed.
    pub fn run_primary_enc_key_fail(&self) -> bool {
        if !Caps::modifies_flash() || !self.is_swap_upgrade() || !enc_present() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try upgrade with a corrupt key in the primary slot");

        for image in &self.images {
            corrupt_enc_tlv(&mut flash, &image.slots[0]);
        }

        let snapshot: Vec<(u8, Vec<u8>)> = flash.iter().map(|(&dev_id, dev)| {
            let mut data = vec![0u8; dev.device_size()];
            dev.read(0, &mut data).unwrap();
            (dev_id, data)
        }).collect();

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success_no_asserts() {
            warn!("Failed to boot the primary slot");
            fails += 1;
        }

        for (dev_id, before) in &snapshot {
            let dev = flash.get(dev_id).unwrap();
            let mut after = vec![0u8; dev.device_size()];
            dev.read(0, &mut after).unwrap();
            if before != &after {
                warn!("Flash device {} was modified", dev_id);
                fails += 1;
            }
        }

        if fails > 0 {
            error!("Expected the upgrade to be skipped with the flash untouched");
        }

        fails > 0
    }

    /// Run a swap while writes to part of a flash area fail: with
    /// `in_scratch`, the scratch area, otherwise the primary slot, each
    /// up to its trailer.  The boot must fail without
    /// recording the failed step as done, so that once the fault is gone
    /// the next boot completes the swap.
    pub fn run_swap_write_fail(&self, in_scratch: bool) -> bool {
        if !Caps::modifies_flash() || !self.is_swap_upgrade() ||
            (in_scratch && !Caps::SwapUsingScratch.present()) {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        let (dev_id, off, len) = if in_scratch {
            let (base, len, dev_id) = self.areadesc.find(FlashId::ImageScratch).unwrap();
            let align = flash.get(&dev_id).unwrap().align();
            let trailer_sz = c::boot_scratch_trailer_sz(align as u32) as usize;
            (dev_id, base, (len - trailer_sz) & !(align - 1))
        } else {
            let slot = &self.images[0].slots[0];
            let align = flash.get(&slot.dev_id).unwrap().align();
            (slot.dev_id, slot.base_off, (slot.len - self.trailer_sz(align)) & !(align - 1))
        };

        info!("Try swap with writes failing at {:#x}-{:#x}", off, off + len);
        flash.get_mut(&dev_id).unwrap().add_bad_region(off, len, 1.0).unwrap();

        let result = c::boot_go(&mut flash, &self.areadesc, None, None, true);
        if result.interrupted() || result.success() || result.asserts() != 0 {
            warn!("Expected the first boot to fail cleanly: {:?}", result);
            fails += 1;
        }

        flash.get_mut(&dev_id).unwrap().reset_bad_regions();

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed second boot");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 1) {
            warn!("Primary slot doesn't hold the upgrade");
            fails += 1;
        }
        if !self.verify_images(&flash, 1, 0) {
            warn!("Secondary slot doesn't hold the original image");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }

        if fails > 0 {
            error!("Expected the swap to complete once the write fault is gone");
        }

        fails > 0
    }

    /// Run an overwrite-only upgrade while writes to the primary slot, up to
    /// its trailer, fail.  The boot must fail and leave the upgrade in the
    /// secondary slot, so that once the fault is gone the next boot
    /// completes it.
    pub fn run_overwrite_write_fail(&self) -> bool {
        if !Caps::OverwriteUpgrade.present() || !Caps::modifies_flash() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        let slot = &self.images[0].slots[0];
        let dev = flash.get_mut(&slot.dev_id).unwrap();
        let len = (slot.len - self.trailer_sz(dev.align())) & !(dev.align() - 1);
        info!("Try overwrite with writes failing at {:#x}-{:#x}",
              slot.base_off, slot.base_off + len);
        dev.add_bad_region(slot.base_off, len, 1.0).unwrap();

        let result = c::boot_go(&mut flash, &self.areadesc, None, None, true);
        if result.interrupted() || result.success() || result.asserts() != 0 {
            warn!("Expected the first boot to fail cleanly: {:?}", result);
            fails += 1;
        }

        if !self.verify_images(&flash, 1, 1) {
            warn!("Secondary slot no longer holds the upgrade");
            fails += 1;
        }

        flash.get_mut(&slot.dev_id).unwrap().reset_bad_regions();

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed second boot");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 1) {
            warn!("Primary slot doesn't hold the upgrade");
            fails += 1;
        }

        if fails > 0 {
            error!("Expected the upgrade to complete once the write fault is gone");
        }

        fails > 0
    }

    /// Interrupt a swap, then leave a gap in the swap status, as a failed
    /// status write followed by a later one would.  Without validation of
    /// the primary slot, the bootloader can't tell whether the primary is
    /// intact, so it must refuse to boot rather than resume from the
    /// wrong step.
    ///
    /// swap-move keeps its move entries and its swap entries in two
    /// regions of the status, each written in order from its start, so a
    /// gap is planted in each: once while sectors are being moved, once
    /// while they are being swapped.
    pub fn run_status_gap(&self) -> bool {
        if !Caps::modifies_flash() || Caps::ValidatePrimarySlot.present() {
            return false;
        }

        if Caps::SwapUsingMove.present() {
            let move_fails = self.try_status_gap(true);
            let swap_fails = self.try_status_gap(false);
            move_fails || swap_fails
        } else if Caps::SwapUsingScratch.present() || Caps::SwapUsingOffset.present() {
            self.try_status_gap(false)
        } else {
            false
        }
    }

    /// One case of run_status_gap.  With `move_phase`, the gap is planted
    /// among the move entries of swap-move, while no swap entry has been
    /// written yet.  Otherwise it is planted among the swap entries.
    /// Returns true on failure.
    fn try_status_gap(&self, move_phase: bool) -> bool {
        // Status entries per sector in swap-scratch, and so in the scratch
        // area's trailer.  swap-move has as many per sector: one move
        // entry, then two swap entries.
        const BOOT_STATUS_STATE_COUNT: usize = 3;

        let slot = &self.images[0].slots[0];
        let total = self.total_count.unwrap();

        // Sectors are moved at the start of a swap-move upgrade; past the
        // halfway point, sectors are being swapped.
        let stops = if move_phase { 1 .. total } else { total / 2 .. total };

        // Find a point in the swap where the status region being written
        // has at least one entry written, followed by two erased ones.
        for stop in stops {
            let mut flash = self.flash.clone();
            let mut counter = stop;
            if !c::boot_go(&mut flash, &self.areadesc, Some(&mut counter), None,
                           false).interrupted() {
                continue;
            }

            let (dev_id, status_off, write_sz, entries, region) =
                if Caps::SwapUsingScratch.present() {
                    let (scratch_base, scratch_len, scratch_dev) =
                        self.areadesc.find(FlashId::ImageScratch).unwrap();
                    let write_sz = flash.get(&slot.dev_id).unwrap().align()
                        .max(flash.get(&scratch_dev).unwrap().align());

                    // The status is in the scratch area while that has a
                    // valid trailer, and in the primary slot otherwise.
                    let mut scratch_magic = vec![0u8; MAGIC.len()];
                    flash.get(&scratch_dev).unwrap()
                        .read(scratch_base + scratch_len - MAGIC.len(), &mut scratch_magic)
                        .unwrap();
                    let (dev_id, status_off, entries) = if scratch_magic == MAGIC {
                        let trailer_sz = c::boot_scratch_trailer_sz(write_sz as u32) as usize;
                        (scratch_dev, scratch_base + scratch_len - trailer_sz,
                         BOOT_STATUS_STATE_COUNT)
                    } else {
                        (slot.dev_id, slot.base_off + slot.len - self.trailer_sz(write_sz),
                         self.status_sz(write_sz) / write_sz)
                    };
                    (dev_id, status_off, write_sz, entries, 0 .. entries)
                } else {
                    // swap-move and swap-offset keep the status in the
                    // primary slot's trailer.
                    let write_sz = flash.get(&slot.dev_id).unwrap().align();
                    let entries = self.status_sz(write_sz) / write_sz;
                    let region = if Caps::SwapUsingMove.present() {
                        let move_entries = entries / BOOT_STATUS_STATE_COUNT;
                        if move_phase { 0 .. move_entries } else { move_entries .. entries }
                    } else {
                        0 .. entries
                    };
                    (slot.dev_id, slot.base_off + slot.len - self.trailer_sz(write_sz),
                     write_sz, entries, region)
                };

            let dev = flash.get_mut(&dev_id).unwrap();
            let erased = dev.erased_val();

            let mut status = vec![0u8; entries * write_sz];
            dev.read(status_off, &mut status).unwrap();
            let is_erased = |i: usize| status[i * write_sz] == erased;

            // The region must be the one being written: nothing after it.
            if !(region.end .. entries).all(is_erased) {
                continue;
            }

            // Leading erased entries are not a gap; look for one after the
            // first written entry.
            let first_written = match region.clone().find(|&i| !is_erased(i)) {
                Some(i) => i,
                None => continue,
            };
            let first_erased = match (first_written .. region.end).find(|&i| is_erased(i)) {
                Some(i) if i + 1 < region.end => i,
                _ => continue,
            };

            info!("Stopped at {} of {} ({} phase); writing status entry {} after a gap",
                  stop, total, if move_phase { "move" } else { "swap" }, first_erased + 1);
            let entry = vec![0x01; write_sz];
            dev.write(status_off + (first_erased + 1) * write_sz, &entry).unwrap();

            let result = c::boot_go(&mut flash, &self.areadesc, None, None, true);
            if result.interrupted() || result.success() || result.asserts() != 0 {
                error!("Expected a clean boot failure with a gap in the status: {:?}",
                       result);
                return true;
            }
            return false;
        }

        error!("No interruption point left room for a gap in the status");
        true
    }

    /// Boot with a stale or corrupt scratch trailer that records a swap in
    /// progress although none was started, over a secondary image that
    /// doesn't verify.  The bootloader resumes the swap from the trailer,
    /// which installs the secondary image in the primary slot; it must then
    /// refuse to boot it, on that boot and every later one, whenever a
    /// reset interrupts the first.  With bootstrap, a later boot may
    /// restore and boot the original image instead.
    pub fn run_resume_invalid_image(&self) -> bool {
        if !Caps::modifies_flash() || !Caps::SwapUsingScratch.present() {
            return false;
        }

        let mut fails = 0;

        // Without the trailer, the valid primary image boots.
        let mut flash = self.flash.clone();
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success_no_asserts() {
            warn!("Failed to boot the primary slot");
            fails += 1;
        }

        let mut flash = self.flash.clone();
        let image = &self.images[0];
        let (base, len, dev_id) = self.areadesc.find(FlashId::ImageScratch).unwrap();
        let scratch = SlotInfo {
            base_off: base,
            trailer_off: base + len - c::boot_magic_sz() - c::boot_max_align() * 4,
            len,
            dev_id,
            index: 0,
        };

        let max_align = c::boot_max_align();
        let dev = flash.get_mut(&dev_id).unwrap();
        let align = dev.align();
        let erased = dev.erased_val();

        // First status entry: one step of the swap done.
        let status_off = base + len - c::boot_scratch_trailer_sz(align as u32) as usize;
        let mut entry = vec![erased; align];
        entry[0] = 0x01;
        dev.write(status_off, &entry).unwrap();

        // Swap size, then swap type for image 0.
        let swap_size = image.primaries.size.max(image.upgrades.size) as u32;
        let mut buf = vec![erased; max_align];
        buf[..4].copy_from_slice(&swap_size.to_le_bytes());
        dev.write(scratch.trailer_off, &buf).unwrap();

        let mut buf = vec![erased; max_align];
        buf[0] = 3; // BOOT_SWAP_TYPE_PERM
        dev.write(scratch.trailer_off + max_align, &buf).unwrap();

        mark_upgrade(&mut flash, &scratch);

        // The rejection must hold on every later boot, not only the first:
        // boot a few times and expect a clean failure each time.  With
        // bootstrap, the swap has left the original, valid image in the
        // secondary slot, and a later boot may copy it back to the primary
        // slot and boot it.  That is fine as long as what boots is the
        // original image, never the invalid one.
        const BOOTS: usize = 3;
        let rejected = |flash: &mut SimMultiFlash, what: &str| -> bool {
            for i in 0 .. BOOTS {
                let result = c::boot_go(flash, &self.areadesc, None, None, false);
                if result.interrupted() || result.asserts() != 0 {
                    warn!("Expected a clean boot on boot {} {}: {:?}",
                          i + 1, what, result);
                    return false;
                }
                if result.success() {
                    if !Caps::Bootstrap.present() {
                        warn!("Expected a boot failure on boot {} {}: {:?}",
                              i + 1, what, result);
                        return false;
                    }
                    if !self.verify_images(flash, 0, 0) {
                        warn!("Booted something other than the original image \
                               on boot {} {}", i + 1, what);
                        return false;
                    }
                }
            }
            true
        };

        // Count the flash operations of the first boot.
        let mut counted = flash.clone();
        let mut counter = 0;
        let _ = c::boot_go(&mut counted, &self.areadesc, Some(&mut counter), None, false);
        let total = -counter;

        if !rejected(&mut flash.clone(), "without a reset") {
            fails += 1;
        }

        // Reset at each flash operation of the first boot.  The last ones
        // end the swap, reject the image and finalize the swap, which is
        // where a reset matters most; only those run unless slow tests are
        // enabled.
        const TAIL: i32 = 16;
        let first = if skip_slow_test() { (total - TAIL).max(1) } else { 1 };
        for stop in first ..= total {
            let mut flash = flash.clone();
            let mut counter = stop;
            let _ = c::boot_go(&mut flash, &self.areadesc, Some(&mut counter), None, false);
            if !rejected(&mut flash, &format!("after a reset at operation {}", stop)) {
                fails += 1;
                break;
            }
        }

        if fails > 0 {
            error!("Expected the image left by a resumed swap to be rejected");
        }

        fails > 0
    }

    /// Boot with an upgrade staged on a device whose reported sector
    /// layout is incompatible with the configured logical sector size.
    /// The bootloader's logical sector verification must refuse to touch
    /// the flash: the boot fails outright (the primary slot's layout
    /// cannot be trusted), and both slots keep their original contents.
    pub fn run_incompatible_logical_sectors(&self) -> bool {
        if !Caps::modifies_flash() {
            // direct-xip and ram-load don't use sector layouts at all.
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try upgrade with an incompatible logical sector layout");

        self.mark_upgrades(&mut flash, 1);

        // Snapshot every flash device after staging the upgrade; the
        // rejected boot must leave all of it byte-identical, trailers
        // included.
        let snapshot: Vec<(u8, Vec<u8>)> = flash.iter().map(|(&dev_id, dev)| {
            let mut data = vec![0u8; dev.device_size()];
            dev.read(0, &mut data).unwrap();
            (dev_id, data)
        }).collect();

        if c::boot_go(&mut flash, &self.areadesc, None, None, true).success() {
            warn!("Boot unexpectedly succeeded with an incompatible layout");
            fails += 1;
        }

        for (dev_id, before) in &snapshot {
            let dev = flash.get(dev_id).unwrap();
            let mut after = vec![0u8; dev.device_size()];
            dev.read(0, &mut after).unwrap();
            if before != &after {
                warn!("Flash device {} was modified by the rejected boot", dev_id);
                fails += 1;
            }
        }

        if fails > 0 {
            error!("Expected a rejected boot with the flash untouched");
        }

        fails > 0
    }

    // Test that an upgrade is rejected.  Assumes that the image was build
    // such that the upgrade is instead a downgrade.
    pub fn run_nodowngrade(&self) -> bool {
        if !Caps::DowngradePrevention.present() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try no downgrade");

        // First, do a normal upgrade.
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 0) {
            warn!("Failed verification after downgrade rejection");
            fails += 1;
        }

        if fails > 0 {
            error!("Error testing downgrade rejection");
        }

        fails > 0
    }

    // Tests a new image written to the primary slot that already has magic and
    // image_ok set while there is no image on the secondary slot, so no revert
    // should ever happen...
    pub fn run_norevert_newimage(&self) -> bool {
        if !Caps::modifies_flash() {
            info!("Skipping run_norevert_newimage, as configuration doesn't modify flash");
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try non-revert on imgtool generated image");

        self.mark_upgrades(&mut flash, 0);

        // This simulates writing an image created by imgtool to
        // the primary slot
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }

        // Run the bootloader...
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot");
            fails += 1;
        }

        // State should not have changed
        if !self.verify_images(&flash, 0, 0) {
            warn!("Failed image verification");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the secondary slot");
            fails += 1;
        }

        if fails > 0 {
            error!("Expected a non revert with new image");
        }

        fails > 0
    }

    /// Validate an imgtool-generated XIP-encrypted image against the C code.
    pub fn run_imgtool_xip_validation(&self) -> bool {
        use std::process::Command;

        if !Caps::EncXipEc256.present() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try imgtool XIP validation");

        let slot = &self.images[0].slots[0];
        let slot_size = slot.len;

        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let repo_root = std::path::Path::new(manifest_dir).parent().unwrap();
        let imgtool = repo_root.join("scripts").join("imgtool.py");
        let enc_pubkey = repo_root.join("enc-ec256-pub.pem");
        let sign_key = repo_root.join("root-ec-p256.pem");
        let scripts_dir = repo_root.join("scripts");

        if !imgtool.exists() || !enc_pubkey.exists() || !sign_key.exists() {
            warn!("Skipping imgtool validation: files not found");
            return false;
        }

        let input_path = scripts_dir.join("_xip_test_input.bin");
        let output_path = scripts_dir.join("_xip_test_output.bin");
        std::fs::write(&input_path, vec![0u8; 4096]).unwrap();

        fn to_win_path(p: &std::path::Path) -> String {
            let s = p.to_string_lossy();
            if s.starts_with("/mnt/") && s.len() > 6
                && s.as_bytes()[5].is_ascii_alphabetic()
            {
                let drive = s.as_bytes()[5].to_ascii_uppercase() as char;
                format!("{}:{}", drive, s[6..].replace('/', "\\"))
            } else {
                s.to_string()
            }
        }

        let dev_id = slot.dev_id;
        let offset = slot.base_off;

        let slot_size_str = format!("{:#x}", slot_size);
        let mut imgtool_ok = false;

        // XIP images must be signed (ciphertext signing): pass --key
        for python in &["python3", "python"] {
            if let Ok(s) = Command::new(python)
                .arg(&imgtool).arg("sign")
                .arg("--key").arg(&sign_key)
                .arg("--encrypt-xip").arg(&enc_pubkey)
                .arg("--xip-base-address").arg(&format!("{:#x}", offset))
                .arg("--pad-header")
                .arg("--header-size").arg("32")
                .arg("--slot-size").arg(&slot_size_str)
                .arg("--version").arg("1.0.0")
                .arg(&input_path).arg(&output_path)
                .status()
            {
                if s.success() { imgtool_ok = true; break; }
            }
        }
        if !imgtool_ok {
            if let Ok(s) = Command::new("python.exe")
                .arg(to_win_path(&imgtool)).arg("sign")
                .arg("--key").arg(to_win_path(&sign_key))
                .arg("--encrypt-xip").arg(to_win_path(&enc_pubkey))
                .arg("--xip-base-address").arg(&format!("{:#x}", offset))
                .arg("--pad-header")
                .arg("--header-size").arg("32")
                .arg("--slot-size").arg(&slot_size_str)
                .arg("--version").arg("1.0.0")
                .arg(to_win_path(&input_path))
                .arg(to_win_path(&output_path))
                .status()
            {
                if s.success() { imgtool_ok = true; }
            }
        }
        if !imgtool_ok {
            warn!("Skipping: imgtool not available");
            let _ = std::fs::remove_file(&input_path);
            return false;
        }

        let image_data = match std::fs::read(&output_path) {
            Ok(d) => d,
            Err(e) => {
                error!("Failed to read imgtool output: {}", e);
                let _ = std::fs::remove_file(&input_path);
                return true;
            }
        };

        {
            let dev = flash.get_mut(&dev_id).unwrap();
            dev.erase(offset, slot_size).unwrap();
            let mut padded = image_data.clone();
            padded.resize(slot_size, dev.erased_val());
            dev.write(offset, &padded).unwrap();
        }

        // Run boot_go -- C-side validates the image via boot_image_check_hook
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("boot_go() rejected imgtool XIP-encrypted image");
            fails += 1;
        }

        let _ = std::fs::remove_file(&input_path);
        let _ = std::fs::remove_file(&output_path);

        if fails > 0 {
            error!("imgtool XIP validation failed");
        }

        fails > 0
    }

    /// Verify that Rust-side AES-CTR encryption (edgeprotecttools format)
    /// round-trips correctly through C-side boot_decrypt_xip.
    #[cfg(feature = "enc-xip-ec256")]
    pub fn run_xip_ctr_format_test(&self) -> bool {
        if !Caps::EncXipEc256.present() {
            return false;
        }

        let mut fails = 0;
        info!("XIP AES-CTR counter format test");

        let slot = &self.images[0].slots[0];
        let base_off = slot.base_off as u32;

        // Known test vectors
        let key: [u8; 16] = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
            0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
        ];
        let iv: [u8; 16] = [
            0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x11, 0x22,
            0x33, 0x44, 0x55, 0x66, 0x00, 0x00, 0x00, 0x00,
        ];
        let plaintext: Vec<u8> = (0..64).map(|i| (i * 7 + 3) as u8).collect();

        // --- Rust-side encryption (edgeprotecttools format) ---
        let initial_counter = base_off + 32; // base_address + header_size
        let block_cipher = Aes128::new(GenericArray::from_slice(&key));
        let mut ciphertext = plaintext.clone();
        let mut counter: u32 = 0;
        let mut pos = 0usize;

        while pos < ciphertext.len() {
            // Build nonce: counter_LE32 || iv[0:12]
            let mut nonce_block = [0u8; 16];
            let ctr_val = initial_counter + counter;
            nonce_block[0] = (ctr_val & 0xff) as u8;
            nonce_block[1] = ((ctr_val >> 8) & 0xff) as u8;
            nonce_block[2] = ((ctr_val >> 16) & 0xff) as u8;
            nonce_block[3] = ((ctr_val >> 24) & 0xff) as u8;
            nonce_block[4..16].copy_from_slice(&iv[..12]);

            let mut cipher_block = GenericArray::clone_from_slice(&nonce_block);
            block_cipher.encrypt_block(&mut cipher_block);

            let bytes_in_block = std::cmp::min(16, ciphertext.len() - pos);
            for j in 0..bytes_in_block {
                ciphertext[pos + j] ^= cipher_block[j];
            }

            pos += 16;
            counter += 16;
        }

        // --- C-side decryption via FFI ---
        c::xip_store_key(0, &key, &iv);

        // Build a minimal flash_area struct matching C definition:
        //   struct flash_area { uint8_t fa_id; uint8_t fa_device_id;
        //                       uint16_t pad16; uint32_t fa_off; uint32_t fa_size; }
        let mut fap_bytes = [0u8; 12];
        // fa_id = 0 (byte 0), fa_device_id = 0 (byte 1), pad = 0 (bytes 2-3)
        // fa_off at bytes 4-7 (little-endian)
        fap_bytes[4] = (base_off & 0xff) as u8;
        fap_bytes[5] = ((base_off >> 8) & 0xff) as u8;
        fap_bytes[6] = ((base_off >> 16) & 0xff) as u8;
        fap_bytes[7] = ((base_off >> 24) & 0xff) as u8;
        // fa_size at bytes 8-11
        fap_bytes[8..12].copy_from_slice(&0x20000u32.to_le_bytes());

        let mut decrypted = ciphertext.clone();
        let rc = c::xip_decrypt(
            0,
            fap_bytes.as_ptr(),
            32,  // off = header_size (relative to flash area)
            &mut decrypted,
        );

        if rc != 0 {
            error!("boot_decrypt_xip returned error: {}", rc);
            fails += 1;
        } else if decrypted != plaintext {
            error!("AES-CTR counter format mismatch!");
            error!("  base_off: {:#x}, initial_counter: {:#x}", base_off, initial_counter);
            error!("  Expected (first 16): {:02x?}", &plaintext[..16]);
            error!("  Got      (first 16): {:02x?}", &decrypted[..16]);
            fails += 1;
        } else {
            info!("AES-CTR counter format matches edgeprotecttools (base_off={:#x})", base_off);
        }

        c::xip_clear_keys();

        fails > 0
    }

    /// Boot once and check that boot_rsp carries a working key/IV for every
    /// image: decrypting each primary slot payload with the key/IV reported
    /// for that image must give back the plaintext. Needs validate-primary-slot
    /// so every image is validated, and its key unwrapped, on a normal boot.
    #[cfg(feature = "enc-xip-ec256")]
    pub fn run_xip_rsp_keys(&self) -> bool {
        if !Caps::EncXipEc256.present() || !Caps::ValidatePrimarySlot.present() {
            return false;
        }

        const HDR_SIZE: usize = 32;
        let mut flash = self.flash.clone();
        let res = c::boot_go(&mut flash, &self.areadesc, None, None, false);
        let resp = match res.resp() {
            Some(resp) if res.success() => resp,
            _ => {
                error!("XIP rsp keys: boot failed");
                return true;
            }
        };

        let mut fails = 0;
        if resp.br_xip_valid >> self.images.len() != 0 {
            error!("XIP rsp keys: unexpected valid bits {:#x}", resp.br_xip_valid);
            fails += 1;
        }

        for (i, image) in self.images.iter().enumerate() {
            if resp.br_xip_valid & (1 << i) == 0 {
                error!("XIP rsp keys: no key for image {}", i);
                fails += 1;
                continue;
            }

            let key: Vec<u8> = resp.br_xip_key[i].iter().flat_map(|w| w.to_ne_bytes()).collect();
            let iv: Vec<u8> = resp.br_xip_iv[i].iter().flat_map(|w| w.to_ne_bytes()).collect();
            let plain = &image.primaries.plain;
            let cipher = image.primaries.cipher.as_ref()
                .expect("XIP test requires encrypted images");
            let img_size = u32::from_le_bytes([plain[12], plain[13], plain[14], plain[15]]) as usize;
            let payload = HDR_SIZE..HDR_SIZE + img_size;

            let block_cipher = Aes128::new(GenericArray::from_slice(&key));
            let mut ctr = image.slots[0].base_off as u32 + HDR_SIZE as u32;
            let mut decrypted = cipher[payload.clone()].to_vec();
            for chunk in decrypted.chunks_mut(16) {
                let mut block = GenericArray::clone_from_slice(&[0u8; 16]);
                block[..4].copy_from_slice(&ctr.to_le_bytes());
                block[4..].copy_from_slice(&iv[..12]);
                block_cipher.encrypt_block(&mut block);
                for (b, k) in chunk.iter_mut().zip(block.iter()) {
                    *b ^= k;
                }
                ctr += 16;
            }

            if decrypted[..] != plain[payload] {
                error!("XIP rsp keys: key/IV for image {} does not decrypt its slot", i);
                fails += 1;
            }
        }

        fails > 0
    }

    /// Verify that the SHA-256 hash stored in the image TLV is computed
    /// over ciphertext (header + encrypted payload + protected TLVs),
    /// NOT over plaintext.
    pub fn run_xip_ciphertext_hash_test(&self) -> bool {
        if !Caps::EncXipEc256.present() {
            return false;
        }

        let mut fails = 0;
        info!("XIP ciphertext hash verification test");

        for image in &self.images {
            let cipher_data = image.primaries.cipher.as_ref()
                .expect("XIP test requires encrypted images");
            let plain_data = &image.primaries.plain;

            // Parse image header to get hash scope
            // ih_hdr_size at offset 4 (LE16)
            let ih_hdr_size = u16::from_le_bytes([cipher_data[4], cipher_data[5]]) as usize;
            // ih_protect_tlv_size at offset 8 (LE16)
            let ih_protect_tlv_size = u16::from_le_bytes([cipher_data[8], cipher_data[9]]) as usize;
            // ih_img_size at offset 12 (LE32)
            let ih_img_size = u32::from_le_bytes([
                cipher_data[12], cipher_data[13], cipher_data[14], cipher_data[15]
            ]) as usize;

            let hash_scope = ih_hdr_size + ih_img_size + ih_protect_tlv_size;
            info!("  ih_hdr_size={}, ih_img_size={}, ih_protect_tlv_size={}, hash_scope={}",
                  ih_hdr_size, ih_img_size, ih_protect_tlv_size, hash_scope);

            if hash_scope > cipher_data.len() {
                error!("Hash scope {} exceeds image size {}", hash_scope, cipher_data.len());
                fails += 1;
                continue;
            }

            // Compute SHA-256 over ciphertext (what the hash SHOULD be)
            let cipher_hash = ring_digest::digest(
                &ring_digest::SHA256, &cipher_data[..hash_scope]);

            // Compute SHA-256 over plaintext (what the hash should NOT be)
            let plain_hash = ring_digest::digest(
                &ring_digest::SHA256, &plain_data[..hash_scope]);

            // Find SHA-256 TLV in the unprotected TLV area
            // Unprotected TLVs start after hash_scope
            let tlv_area_start = hash_scope;
            if tlv_area_start + 4 > cipher_data.len() {
                error!("No TLV area found");
                fails += 1;
                continue;
            }

            // TLV info header: magic (LE16) + total_size (LE16)
            let tlv_magic = u16::from_le_bytes([
                cipher_data[tlv_area_start], cipher_data[tlv_area_start + 1]]);
            if tlv_magic != 0x6907 {
                error!("Bad TLV magic: {:#06x} (expected 0x6907)", tlv_magic);
                fails += 1;
                continue;
            }

            // Walk TLVs to find SHA256 (type 0x10)
            let mut tlv_off = tlv_area_start + 4; // skip TLV info header
            let mut found_hash: Option<Vec<u8>> = None;

            while tlv_off + 4 <= cipher_data.len() {
                let tlv_type = u16::from_le_bytes([
                    cipher_data[tlv_off], cipher_data[tlv_off + 1]]);
                let tlv_len = u16::from_le_bytes([
                    cipher_data[tlv_off + 2], cipher_data[tlv_off + 3]]) as usize;
                tlv_off += 4;

                if tlv_off + tlv_len > cipher_data.len() {
                    break;
                }

                if tlv_type == 0x10 && tlv_len == 32 {
                    // IMAGE_TLV_SHA256
                    found_hash = Some(cipher_data[tlv_off..tlv_off + 32].to_vec());
                    break;
                }
                tlv_off += tlv_len;
            }

            let stored_hash = match found_hash {
                Some(h) => h,
                None => {
                    error!("SHA-256 TLV not found in image");
                    fails += 1;
                    continue;
                }
            };

            // CHECK 1: Stored hash matches ciphertext hash
            if stored_hash.as_slice() == cipher_hash.as_ref() {
                info!("OK: Stored SHA-256 matches hash of ciphertext");
            } else {
                error!("FAIL: Stored SHA-256 does NOT match hash of ciphertext");
                error!("  Stored:      {:02x?}", &stored_hash[..8]);
                error!("  Cipher hash: {:02x?}", &cipher_hash.as_ref()[..8]);
                fails += 1;
            }

            // CHECK 2: Stored hash does NOT match plaintext hash
            if stored_hash.as_slice() != plain_hash.as_ref() {
                info!("OK: Stored SHA-256 differs from hash of plaintext (not signing plaintext)");
            } else {
                error!("FAIL: Stored SHA-256 matches plaintext hash -- signature covers plaintext, not ciphertext!");
                fails += 1;
            }
        }

        fails > 0
    }

    // Tests a new image written to the primary slot that already has magic and
    // image_ok set while there is no image on the secondary slot, so no revert
    // should ever happen...
    pub fn run_signfail_upgrade(&self) -> bool {
        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try upgrade image with bad signature");

        // Only perform this test if an upgrade is expected to happen.
        if !Caps::modifies_flash() {
            info!("Skipping upgrade image with bad signature");
            return false;
        }

        self.mark_upgrades(&mut flash, 0);
        self.mark_permanent_upgrades(&mut flash, 0);
        self.mark_upgrades(&mut flash, 1);

        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }

        // Run the bootloader...
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot");
            fails += 1;
        }

        // State should not have changed
        if !self.verify_images(&flash, 0, 0) {
            warn!("Failed image verification");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }

        if fails > 0 {
            error!("Expected an upgrade failure when image has bad signature");
        }

        fails > 0
    }

    // Should detect there is a leftover trailer in an otherwise erased
    // secondary slot and erase its trailer.
    pub fn run_secondary_leftover_trailer(&self) -> bool {
        if !Caps::modifies_flash() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try with a leftover trailer in the secondary; must be erased");

        // Add a trailer on the secondary slot
        self.mark_permanent_upgrades(&mut flash, 1);
        self.mark_upgrades(&mut flash, 1);

        // Run the bootloader...
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed first boot");
            fails += 1;
        }

        // State should not have changed
        if !self.verify_images(&flash, 0, 0) {
            warn!("Failed image verification");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the secondary slot");
            fails += 1;
        }

        if fails > 0 {
            error!("Expected trailer on secondary slot to be erased");
        }

        fails > 0
    }

    /// Upgrade over the trailer left by an earlier, completed swap, with
    /// power lost at each flash operation of the new upgrade.  The first
    /// upgrade is a test swap, which is then confirmed.  Its status stays
    /// in the primary trailer, and must be cleared before the next swap
    /// records any progress of its own, or that swap can resume from the
    /// stale status and skip steps.  The original images are then written
    /// to the secondary slots again and staged as the next test upgrade,
    /// which is interrupted at each step.  Both slots must end up
    /// holding a complete image: the new one in the primary, and the
    /// revert copy in the secondary.
    ///
    /// On devices that need erase, the stale status is erased with the
    /// trailer's sector.  Without erase it has to be overwritten, which
    /// once missed the first block of the trailer (issue #3021).
    pub fn run_upgrade_over_stale_status(&self) -> bool {
        if !self.is_swap_upgrade() || !Caps::modifies_flash() {
            return false;
        }

        if skip_slow_test() {
            return false;
        }

        // First upgrade, to leave a completed swap's status behind.
        let mut base = self.flash.clone();
        if !c::boot_go(&mut base, &self.areadesc, None, None, false).success() {
            error!("Failed first upgrade");
            return true;
        }
        if !self.verify_images(&base, 0, 1) || !self.verify_images(&base, 1, 0) {
            error!("Unexpected images after first upgrade");
            return true;
        }

        // Confirm it, then stage the original images as a test upgrade.
        // They are written to the secondary slots afresh, as an update
        // would be, since the revert copies there are laid out for a
        // revert rather than an upgrade with swap-offset.
        self.mark_permanent_upgrades(&mut base, 0);
        self.install_primaries_in_secondary(&mut base);
        self.mark_upgrades(&mut base, 1);

        // Run the second upgrade once, to count its flash operations.
        let mut flash = base.clone();
        let mut counter = 0;
        if !c::boot_go(&mut flash, &self.areadesc, Some(&mut counter), None, false).success() {
            error!("Failed second upgrade");
            return true;
        }
        let total_flash_ops = -counter;
        if !self.verify_images(&flash, 0, 0) || !self.verify_images(&flash, 1, 1) {
            error!("Unexpected images after uninterrupted second upgrade");
            return true;
        }

        let mut fails = 0;
        for i in 1 .. total_flash_ops {
            info!("Try interruption at {}", i);
            let mut flash = base.clone();
            let mut counter = i;
            if !c::boot_go(&mut flash, &self.areadesc, Some(&mut counter), None,
                           false).interrupted() {
                warn!("Not interrupted at step {} of {}", i, total_flash_ops);
                fails += 1;
                continue;
            }

            if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
                warn!("Failed resumed boot at step {} of {}", i, total_flash_ops);
                fails += 1;
                continue;
            }

            if !self.verify_images(&flash, 0, 0) {
                warn!("Primary slot FAIL at step {} of {}", i, total_flash_ops);
                fails += 1;
            }

            if !self.verify_images(&flash, 1, 1) {
                warn!("Secondary slot FAIL at step {} of {}", i, total_flash_ops);
                fails += 1;
            }
        }

        if fails > 0 {
            error!("{} out of {} failed {:.2}%", fails, total_flash_ops,
                   fails as f32 * 100.0 / total_flash_ops as f32);
        }

        fails > 0
    }

    /// Erase the secondary slots and write the original images, the
    /// contents of `primaries`, to them, laid out for an upgrade.
    fn install_primaries_in_secondary(&self, flash: &mut SimMultiFlash) {
        for image in &self.images {
            let slot = &image.slots[1];
            let dev = flash.get_mut(&slot.dev_id).unwrap();
            let mut offset = slot.base_off;
            if Caps::SwapUsingOffset.present() {
                offset += boot_sector_size(&*dev);
            }
            dev.erase(slot.base_off, slot.len).unwrap();
            dev.write(offset, image.primaries.find(slot.index)).unwrap();
        }
    }

    fn trailer_sz(&self, align: usize) -> usize {
        c::boot_trailer_sz(align as u32) as usize
    }

    fn status_sz(&self, align: usize) -> usize {
        c::boot_status_sz(align as u32) as usize
    }

    /// This test runs a simple upgrade with no fails in the images, but
    /// allowing for fails in the status area. This should run to the end
    /// and warn that write fails were detected...
    pub fn run_with_status_fails_complete(&self) -> bool {
        if !Caps::ValidatePrimarySlot.present() || !Caps::modifies_flash() || status_fails_untestable() {
            return false;
        }

        let mut flash = self.flash.clone();
        let mut fails = 0;

        info!("Try swap with status fails");

        self.mark_permanent_upgrades(&mut flash, 1);
        self.mark_bad_status_with_rate(&mut flash, 0, 1.0);

        let result = c::boot_go(&mut flash, &self.areadesc, None, None, true);
        if !result.success() {
            warn!("Failed!");
            fails += 1;
        }

        // Failed writes to the marked "bad" region don't assert anymore.
        // Any detected assert() is happening in another part of the code.
        if result.asserts() != 0 {
            warn!("At least one assert() was called");
            fails += 1;
        }

        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 1) {
            warn!("Failed image verification");
            fails += 1;
        }

        info!("validate primary slot enabled; \
               re-run of boot_go should just work");
        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Failed!");
            fails += 1;
        }

        if fails > 0 {
            error!("Error running upgrade with status write fails");
        }

        fails > 0
    }

    /// This test runs a simple upgrade with no fails in the images, but
    /// allowing for fails in the status area. This should run to the end
    /// and warn that write fails were detected...
    pub fn run_with_status_fails_with_reset(&self) -> bool {
        if Caps::OverwriteUpgrade.present() || !Caps::modifies_flash() || status_fails_untestable() {
            false
        } else if Caps::ValidatePrimarySlot.present() {

            let mut flash = self.flash.clone();
            let mut fails = 0;
            let mut count = self.total_count.unwrap() / 2;

            //info!("count={}\n", count);

            info!("Try interrupted swap with status fails");

            self.mark_permanent_upgrades(&mut flash, 1);
            self.mark_bad_status_with_rate(&mut flash, 0, 0.5);

            // Should not fail, writing to bad regions does not assert
            let asserts = c::boot_go(&mut flash, &self.areadesc,
                                     Some(&mut count), None, true).asserts();
            if asserts != 0 {
                warn!("At least one assert() was called");
                fails += 1;
            }

            self.reset_bad_status(&mut flash, 0);

            info!("Resuming an interrupted swap operation");
            let asserts = c::boot_go(&mut flash, &self.areadesc, None, None,
                                     true).asserts();

            // This might throw no asserts, for large sector devices, where
            // a single failure writing is indistinguishable from no failure,
            // or throw a single assert for small sector devices that fail
            // multiple times...
            if asserts > 1 {
                warn!("Expected single assert validating the primary slot, \
                       more detected {}", asserts);
                fails += 1;
            }

            if fails > 0 {
                error!("Error running upgrade with status write fails");
            }

            fails > 0
        } else {
            let mut flash = self.flash.clone();
            let mut fails = 0;

            info!("Try interrupted swap with status fails");

            self.mark_permanent_upgrades(&mut flash, 1);
            self.mark_bad_status_with_rate(&mut flash, 0, 1.0);

            // This is expected to fail while writing to bad regions...
            let asserts = c::boot_go(&mut flash, &self.areadesc, None, None,
                                     true).asserts();
            if asserts == 0 {
                warn!("No assert() detected");
                fails += 1;
            }

            fails > 0
        }
    }

    /// Test the direct XIP configuration.  With this mode, flash images are never moved, and the
    /// bootloader merely selects which partition is the proper one to boot.
    pub fn run_direct_xip(&self) -> bool {
        if !Caps::DirectXip.present() {
            return false;
        }

        // Clone the flash so we can tell if unchanged.
        let mut flash = self.flash.clone();

        let result = c::boot_go(&mut flash, &self.areadesc, None, None, true);

        // Ensure the boot was successful.
        let resp = if let Some(resp) = result.resp() {
            resp
        } else {
            panic!("Boot didn't return a valid result");
        };

        // This configuration should always try booting from the first upgrade slot.
        if let Some((offset, _, dev_id)) = self.areadesc.find(FlashId::Image1) {
            assert_eq!(offset, resp.image_off as usize);
            assert_eq!(dev_id, resp.flash_dev_id);
        } else {
            panic!("Unable to find upgrade image");
        }
        false
    }

    /// Test the ram-loading.
    pub fn run_ram_load(&self) -> bool {
        if !Caps::RamLoad.present() {
            return false;
        }

        // Clone the flash so we can tell if unchanged.
        let mut flash = self.flash.clone();

        // Setup ram based on the ram configuration we determined earlier for the images.
        let ram = RamBlock::new(self.ram.total - RAM_LOAD_ADDR, RAM_LOAD_ADDR);

        // println!("Ram: {:#?}", self.ram);

        // Verify that the images area loaded into this.
        let result = ram.invoke(|| c::boot_go(&mut flash, &self.areadesc, None,
                                              None, true));
        if !result.success() {
            error!("Failed to execute ram-load");
            return true;
        }

        // Verify each image.
        for image in &self.images {
            let place = self.ram.lookup(&image.slots[0]);
            let ram_image = ram.borrow_part(place.offset as usize - RAM_LOAD_ADDR as usize,
                place.size as usize);
            let src_sz = image.upgrades.size();
            if src_sz > ram_image.len() {
                error!("Image ended up too large, nonsensical");
                return true;
            }
            let src_image = &image.upgrades.plain[0..src_sz];
            let ram_image = &ram_image[0..src_sz];
            if ram_image != src_image {
                error!("Image not loaded correctly");
                return true;
            }

        }

        return false;
    }

    /// Test the split ram-loading.
    pub fn run_split_ram_load(&self) -> bool {
        if !Caps::RamLoad.present() {
            return false;
        }

        // Clone the flash so we can tell if unchanged.
        let mut flash = self.flash.clone();

        // Setup ram based on the ram configuration we determined earlier for the images.
        let ram = RamBlock::new(self.ram.total - RAM_LOAD_ADDR, RAM_LOAD_ADDR);

        for (idx, _image) in (&self.images).iter().enumerate() {
            // Verify that the images area loaded into this.
            let result = ram.invoke(|| c::boot_go(&mut flash, &self.areadesc,
                                                  None, Some(idx as i32), true));
            if !result.success() {
                error!("Failed to execute ram-load");
                return true;
            }
        }

        // Verify each image.
        for image in &self.images {
            let place = self.ram.lookup(&image.slots[0]);
            let ram_image = ram.borrow_part(place.offset as usize - RAM_LOAD_ADDR as usize,
                place.size as usize);
            let src_sz = image.upgrades.size();
            if src_sz > ram_image.len() {
                error!("Image ended up too large, nonsensical");
                return true;
            }
            let src_image = &image.upgrades.plain[0..src_sz];
            let ram_image = &ram_image[0..src_sz];
            if ram_image != src_image {
                error!("Image not loaded correctly");
                return true;
            }

        }

        return false;
    }

    pub fn run_hw_rollback_prot(&self) -> bool {
        if !Caps::HwRollbackProtection.present() {
            return false;
        }

        let mut flash = self.flash.clone();

        // set the "stored" security counter to a fixed value.
        c::set_security_counter(0, 30);

        let result = c::boot_go(&mut flash, &self.areadesc, None, None, true);

        if result.success() {
            warn!("Successful boot when it did not suppose to happen!");
            return true;
        }
        let counter_val =  c::get_security_counter(0);
        if counter_val != 30 {
            warn!("Counter was changed when it did not suppose to!");
            return true;
        }

        false
    }

    pub fn run_ram_load_boot_with_result(&self, expected_result: bool) -> bool {
        if !Caps::RamLoad.present() {
            return false;
        }
        // Clone the flash so we can tell if unchanged.
        let mut flash = self.flash.clone();

        // Create RAM config.
        let ram = RamBlock::new(self.ram.total - RAM_LOAD_ADDR, RAM_LOAD_ADDR);

        // Run the bootloader, and verify that it couldn't run to completion.
        let result = ram.invoke(|| c::boot_go(&mut flash, &self.areadesc, None,
            None, true));

        if result.success() != expected_result {
            error!("RAM load boot result was not of the expected value! (was: {}, expected: {})", result.success(), expected_result);
            return true;
        }

        false
    }

    pub fn run_ram_load_from_flash(&self) -> bool {
        if !Caps::RamLoad.present() {
            return false;
        }

        // Clone the flash so we can tell if unchanged.
        let mut flash = self.flash.clone();

        // Create RAM config.
        let ram = RamBlock::new(self.ram.total - RAM_LOAD_ADDR, RAM_LOAD_ADDR);

        // Run boot_load_image_from_flash_to_sram directly
        let result = ram.invoke(|| c::boot_load_image_from_flash_to_sram(&mut flash, &self.areadesc));

        if !result {
            error!("RAM load from flash failed!");
            return true;
        }

        // Compare loaded image with the first image in the flash.
        let image = &self.images[0].primaries;
        let ram_image = ram.borrow();
        let src_sz = image.plain.len();
        let src_image = &image.plain[0..src_sz];
        let ram_image = &ram_image[0..src_sz];

        if ram_image != src_image {
            error!("Image not loaded correctly");
            return true;
        }

        false
    }

    /// Adds a new flash area that fails statistically
    fn mark_bad_status_with_rate(&self, flash: &mut SimMultiFlash, slot: usize,
                                 rate: f32) {
        if Caps::OverwriteUpgrade.present() {
            return;
        }

        // Set this for each image.
        for image in &self.images {
            let dev_id = &image.slots[slot].dev_id;
            let dev = flash.get_mut(&dev_id).unwrap();
            let align = dev.align();
            let off = &image.slots[slot].base_off;
            let len = &image.slots[slot].len;
            let status_off = off + len - self.trailer_sz(align);

            // Mark the status area as a bad area
            let _ = dev.add_bad_region(status_off, self.status_sz(align), rate);
        }
    }

    fn reset_bad_status(&self, flash: &mut SimMultiFlash, slot: usize) {
        if !Caps::ValidatePrimarySlot.present() {
            return;
        }

        for image in &self.images {
            let dev_id = &image.slots[slot].dev_id;
            let dev = flash.get_mut(&dev_id).unwrap();
            dev.reset_bad_regions();

            // Disabling write verification the only assert triggered by
            // boot_go should be checking for integrity of status bytes.
            dev.set_verify_writes(false);
        }
    }

    /// Test a boot, optionally stopping after 'n' flash options.  Returns a count
    /// of the number of flash operations done total.
    fn try_upgrade(&self, stop: Option<i32>, permanent: bool) -> (SimMultiFlash, i32) {
        // Clone the flash to have a new copy.
        let mut flash = self.flash.clone();

        if permanent {
            self.mark_permanent_upgrades(&mut flash, 1);
        }

        let mut counter = stop.unwrap_or(0);

        let (first_interrupted, count) = match c::boot_go(&mut flash,
                                                          &self.areadesc,
                                                          Some(&mut counter),
                                                          None, false) {
            x if x.interrupted() => (true, stop.unwrap()),
            x if x.success() => (false, -counter),
            x => panic!("Unknown return: {:?}", x),
        };

        counter = 0;
        if first_interrupted {
            // fl.dump();
            match c::boot_go(&mut flash, &self.areadesc, Some(&mut counter),
                             None, false) {
                x if x.interrupted() => panic!("Shouldn't stop again"),
                x if x.success() => (),
                x => panic!("Unknown return: {:?}", x),
            }
        }

        (flash, count - counter)
    }

    fn try_revert(&self, count: usize) -> SimMultiFlash {
        let mut flash = self.flash.clone();

        // fl.write_file("image0.bin").unwrap();
        for i in 0 .. count {
            info!("Running boot pass {}", i + 1);
            assert!(c::boot_go(&mut flash, &self.areadesc, None, None, false).success_no_asserts());
        }
        flash
    }

    fn try_revert_with_fail_at(&self, stop: i32) -> bool {
        let mut flash = self.flash.clone();
        let mut fails = 0;

        let mut counter = stop;
        if !c::boot_go(&mut flash, &self.areadesc, Some(&mut counter), None,
                       false).interrupted() {
            warn!("Should have stopped test at interruption point");
            fails += 1;
        }

        // In a multi-image setup, copy done might be set if any number of
        // images was already successfully swapped.
        if !self.verify_trailers_loose(&flash, 0, None, None, BOOT_FLAG_UNSET) {
            warn!("copy_done should be unset");
            fails += 1;
        }

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Should have finished test upgrade");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 1) {
            warn!("Image in the primary slot before revert is invalid at stop={}",
                  stop);
            fails += 1;
        }
        if !self.verify_images(&flash, 1, 0) {
            warn!("Image in the secondary slot before revert is invalid at stop={}",
                  stop);
            fails += 1;
        }
        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot before revert");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the secondary slot before revert");
            fails += 1;
        }

        // Do Revert
        let mut counter = stop;
        if !c::boot_go(&mut flash, &self.areadesc, Some(&mut counter), None,
                       false).interrupted() {
            warn!("Should have stopped revert at interruption point");
            fails += 1;
        }

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Should have finished revert upgrade");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 0) {
            warn!("Image in the primary slot after revert is invalid at stop={}",
                  stop);
            fails += 1;
        }
        if !self.verify_images(&flash, 1, 1) {
            warn!("Image in the secondary slot after revert is invalid at stop={}",
                  stop);
            fails += 1;
        }

        if !self.verify_trailers(&flash, 0, BOOT_MAGIC_GOOD,
                                 BOOT_FLAG_SET, BOOT_FLAG_SET) {
            warn!("Mismatched trailer for the primary slot after revert");
            fails += 1;
        }
        if !self.verify_trailers(&flash, 1, BOOT_MAGIC_UNSET,
                                 BOOT_FLAG_UNSET, BOOT_FLAG_UNSET) {
            warn!("Mismatched trailer for the secondary slot after revert");
            fails += 1;
        }

        if !c::boot_go(&mut flash, &self.areadesc, None, None, false).success() {
            warn!("Should have finished 3rd boot");
            fails += 1;
        }

        if !self.verify_images(&flash, 0, 0) {
            warn!("Image in the primary slot is invalid on 1st boot after revert");
            fails += 1;
        }
        if !self.verify_images(&flash, 1, 1) {
            warn!("Image in the secondary slot is invalid on 1st boot after revert");
            fails += 1;
        }

        fails > 0
    }


    fn try_random_fails(&self, total_ops: i32, count: usize) -> (SimMultiFlash, Vec<i32>) {
        let mut flash = self.flash.clone();

        self.mark_permanent_upgrades(&mut flash, 1);

        let mut rng = rand::rng();
        let mut resets = vec![0i32; count];
        let mut remaining_ops = total_ops;
        let mut used = 0;
        for reset in &mut resets {
            let reset_counter = rng.random_range(1 ..= remaining_ops / 2);
            let mut counter = reset_counter;
            match c::boot_go(&mut flash, &self.areadesc, Some(&mut counter),
                             None, false) {
                x if x.interrupted() => (),
                // An upgrade commits partway through the run: once the image
                // has been written and the source trailer invalidated, the
                // remaining operations only tidy up, and a boot from that
                // state does no flash work at all.  An earlier reset can land
                // past that point, and then no counter can interrupt this
                // boot.  Nothing is left to interrupt, so stop resetting.
                x if x.success() => break,
                x => panic!("Unknown return: {:?}", x),
            }
            remaining_ops -= reset_counter;
            *reset = reset_counter;
            used += 1;
        }
        resets.truncate(used);

        match c::boot_go(&mut flash, &self.areadesc, None, None, false) {
            x if x.interrupted() => panic!("Should not be have been interrupted!"),
            x if x.success() => (),
            x => panic!("Unknown return: {:?}", x),
        }

        (flash, resets)
    }

    /// Verify the image in the given flash device, the specified slot
    /// against the expected image.
    fn verify_images(&self, flash: &SimMultiFlash, slot: usize, against: usize) -> bool {
        self.images.iter().all(|image| {
            verify_image(flash, &image.slots[slot],
                         match against {
                             0 => &image.primaries,
                             1 => &image.upgrades,
                             _ => panic!("Invalid 'against'")
                             })
        })
    }

    /// Verify the images, according to the dependency test.
    fn verify_dep_images(&self, flash: &SimMultiFlash, deps: &DepTest) -> bool {
        for (image_num, (image, upgrade)) in self.images.iter().zip(deps.upgrades.iter()).enumerate() {
            info!("Upgrade: slot:{}, {:?}", image_num, upgrade);
            if !verify_image(flash, &image.slots[0],
                            match upgrade {
                                UpgradeInfo::Upgraded => &image.upgrades,
                                UpgradeInfo::Held => &image.primaries,
                            }) {
                error!("Failed to upgrade properly: image: {}, upgrade: {:?}", image_num, upgrade);
                return true;
            }
        }

        false
    }

    /// Verify that at least one of the trailers of the images have the
    /// specified values.
    fn verify_trailers_loose(&self, flash: &SimMultiFlash, slot: usize,
                             magic: Option<u8>, image_ok: Option<u8>,
                             copy_done: Option<u8>) -> bool {
        self.images.iter().any(|image| {
            verify_trailer(flash, &image.slots[slot],
                           magic, image_ok, copy_done)
        })
    }

    /// Verify that the trailers of the images have the specified
    /// values.
    fn verify_trailers(&self, flash: &SimMultiFlash, slot: usize,
                       magic: Option<u8>, image_ok: Option<u8>,
                       copy_done: Option<u8>) -> bool {
        self.images.iter().all(|image| {
            verify_trailer(flash, &image.slots[slot],
                           magic, image_ok, copy_done)
        })
    }

    /// Mark each of the images for permanent upgrade.
    fn mark_permanent_upgrades(&self, flash: &mut SimMultiFlash, slot: usize) {
        for image in &self.images {
            mark_permanent_upgrade(flash, &image.slots[slot]);
        }
    }

    /// Mark each of the images for permanent upgrade.
    fn mark_upgrades(&self, flash: &mut SimMultiFlash, slot: usize) {
        for image in &self.images {
            mark_upgrade(flash, &image.slots[slot]);
        }
    }

    /// Dump out the flash image(s) to one or more files for debugging
    /// purposes.  The names will be written as either "{prefix}.mcubin" or
    /// "{prefix}-001.mcubin" depending on how many images there are.
    pub fn debug_dump(&self, prefix: &str) {
        for (id, fdev) in &self.flash {
            let name = if self.flash.len() == 1 {
                format!("{}.mcubin", prefix)
            } else {
                format!("{}-{:>0}.mcubin", prefix, id)
            };
            fdev.write_file(&name).unwrap();
        }
    }
}

impl RamData {
    // TODO: This is not correct. The second slot of each image should be at the same address as
    // the primary.
    fn new(slots: &[[SlotInfo; 2]]) -> RamData {
        let mut addr = RAM_LOAD_ADDR;
        let mut places = BTreeMap::new();
        // println!("Setup:-------------");
        for imgs in slots {
            for si in imgs {
                // println!("Setup: si: {:?}", si);
                let offset = addr;
                let size = si.len as u32;
                places.insert(SlotKey {
                    dev_id: si.dev_id,
                    base_off: si.base_off,
                }, SlotPlace { offset, size });
                // println!("  load: offset: {}, size: {}", offset, size);
            }
            addr += imgs[0].len as u32;
        }
        RamData {
            places,
            total: addr,
        }
    }

    /// Lookup the ram data associated with a given flash partition.  We just panic if not present,
    /// because all slots used should be in the map.
    fn lookup(&self, slot: &SlotInfo) -> &SlotPlace {
        self.places.get(&SlotKey{dev_id: slot.dev_id, base_off: slot.base_off})
            .expect("RamData should contain all slots")
    }
}

/// Show the flash layout.
#[allow(dead_code)]
fn show_flash(flash: &dyn Flash) {
    println!("---- Flash configuration ----");
    for sector in flash.sector_iter() {
        println!("    {:3}: 0x{:08x}, 0x{:08x}",
                 sector.num, sector.base, sector.size);
    }
    println!();
}

#[derive(Debug)]
enum ImageSize {
    /// Make the image the specified given size.
    #[allow(dead_code)]
    Given(usize),
    /// Make the image as large as it can be for the partition/device.
    Largest,
    /// Make the image quite larger than it can be for the partition/device/
    Oversized,
    /// Make the image, including header and TLVs, end on the sector boundary
    /// before the end of the largest possible image.
    SectorAligned,
}

/// The sector size the bootloader operates on for `dev`: the logical
/// sector size when the simulator is built with logical sectors, the
/// device's physical sector size otherwise.  The physical case assumes
/// uniform sectors, as does every caller.
fn boot_sector_size(dev: &dyn Flash) -> usize {
    match c::logical_sector_size() {
        0 => dev.sector_iter().next().unwrap().size,
        size => size,
    }
}

/// The number of bytes of a `trailer_sz`-byte trailer that land in the first
/// (lowest-addressed) sector of `slot` that holds any trailer data.  Mirrors
/// `get_first_trailer_sector_end_off() - slot_trailer_off` in swap_scratch.c.
fn trailer_sz_in_first_trailer_sector(areadesc: &AreaDesc, slot: &SlotInfo,
                                      trailer_sz: usize) -> usize {
    let flash_id = match slot.index {
        0 => FlashId::Image0,
        1 => FlashId::Image1,
        _ => panic!("Invalid slot index"),
    };

    // Sector sizes as seen by the bootloader: uniform logical sectors
    // when they are enabled, the physical layout otherwise.
    let slot_sectors: Vec<usize> = match c::logical_sector_size() {
        0 => areadesc.get_area_sectors(flash_id).unwrap()
                 .iter().map(|sector| sector.size as usize).collect(),
        size => vec![size; slot.len / size],
    };

    // Walk back from the end of the slot, consuming whole sectors that are
    // entirely trailer.  The firmware stops as soon as the accumulated sectors
    // reach the trailer size, so an exact fit leaves a whole sector here, not
    // zero.
    let mut remaining = trailer_sz;
    for &sector_sz in slot_sectors.iter().rev() {
        if sector_sz >= remaining {
            return remaining;
        }

        remaining -= sector_sz;
    }

    panic!("Trailer does not fit in slot {}", slot.index);
}

/// Estimate the number of bytes in each slot that must be reserved for the trailer when
/// swap-scratch is used.  Mirrors `app_max_size_adjust_to_trailer()` in
/// boot/bootutil/src/swap_scratch.c.
fn estimate_swap_scratch_trailer_size(dev: &dyn Flash, areadesc: &AreaDesc,
                                      slots: &[SlotInfo]) -> usize {
    // Compute the minimal size that must be allocated to the trailer, without considering the
    // trailer in the sratch area.
    let mut trailer_sz = c::boot_trailer_sz(dev.align() as u32) as usize;

    debug_assert!(slots.iter().all(|s| s.len == slots[0].len),
                  "swap-scratch trailer estimate assumes equally-sized slots");

    // If the trailer is not a multiple of the sector size, the last sector that can hold firmware
    // data also contains the trailer or a part of it.  The swap logic copies on the *common* sector
    // boundary of the two slots, so the sector that matters is the larger one.  The firmware takes
    // the larger of the two slots' first-trailer-sector end offsets; with equally-sized slots the
    // trailer starts at the same offset in both, so that is the larger of the two remainders.
    let trailer_sz_in_fw_sector = slots.iter()
        .map(|slot| trailer_sz_in_first_trailer_sector(areadesc, slot, trailer_sz))
        .max()
        .expect("no slots");

    // When the last sector containing firmware data is copied to the scratch area, enough space
    // must be left to write the scratch trailer.
    let scratch_trailer_sz = c::boot_scratch_trailer_sz(dev.align() as u32) as usize;

    if scratch_trailer_sz > trailer_sz_in_fw_sector {
        trailer_sz += scratch_trailer_sz - trailer_sz_in_fw_sector;
    }

    trailer_sz
}

fn image_largest_trailer(dev: &dyn Flash, areadesc: &AreaDesc, slots: &[SlotInfo]) -> usize {
            // Using the header size we know, the trailer size, and the slot size, we can compute
            // the largest image possible.
            let trailer = if Caps::OverwriteUpgrade.present() {
                // magic + image-ok + copy-done + swap-info
                c::boot_magic_sz() + 3 * c::boot_max_align()
            } else if Caps::SwapUsingOffset.present() || Caps::SwapUsingMove.present() {
                let sector_size = boot_sector_size(dev) as u32;
                align_up(c::boot_trailer_sz(dev.align() as u32), sector_size) as usize
            } else if Caps::SwapUsingScratch.present() {
                estimate_swap_scratch_trailer_size(dev, areadesc, slots)
            } else {
                panic!("The maximum image size can't be calculated.")
            };

            trailer
}

// Computes the padding required in the primary or secondary slot to be able to perform an upgrade.
// This is needed only for the swap-move and swap-offset upgrade strategies.
fn required_slot_padding(dev: &dyn Flash) -> usize {
    let mut required_padding = 0;

    if Caps::SwapUsingMove.present() || Caps::SwapUsingOffset.present() {
        // Assumes equally-sized sectors
        required_padding = boot_sector_size(dev);
    };

    required_padding
}

// Computes the largest possible firmware image size, not including the header and TLV area.
fn compute_largest_image_size(dev: &dyn Flash, areadesc: &AreaDesc, slots: &[SlotInfo],
                              hdr_size: usize, tlv: &dyn ManifestGen) -> usize {
    let slot_len = if Caps::SwapUsingOffset.present() {
        slots[1].len
    } else {
        slots[0].len
    };

    // Note that the trailer reservation is a property of the image, not of the slot being
    // installed into: the firmware's app_max_size() considers both slots.
    let trailer = image_largest_trailer(dev, areadesc, slots);
    let padding = required_slot_padding(dev);
    let tlv_len = tlv.estimate_size();
    info!("slot: 0x{:x}, HDR: 0x{:x}, trailer: 0x{:x}, tlv_len: 0x{:x}, padding: 0x{:x}",
        slot_len, hdr_size, trailer, tlv_len, padding);

    slot_len - hdr_size - trailer - tlv_len - padding
}

/// Install a "program" into the given image.  This fakes the image header, or at least all of the
/// fields used by the given code.  Returns a copy of the image that was written.
fn install_image(flash: &mut SimMultiFlash, areadesc: &AreaDesc, slots: &[SlotInfo],
                 slot_ind: usize, len: ImageSize, ram: &RamData,
                 deps: &dyn Depender, img_manipulation: ImageManipulation, security_counter:Option<u32>) -> ImageData {
    install_image_with_key(
        flash,
        areadesc,
        slots,
        slot_ind,
        len,
        ram,
        deps,
        img_manipulation,
        security_counter,
        SigningKey::Primary,
    )
}

fn install_image_with_key(
    flash: &mut SimMultiFlash,
    areadesc: &AreaDesc,
    slots: &[SlotInfo],
    slot_ind: usize,
    len: ImageSize,
    ram: &RamData,
    deps: &dyn Depender,
    img_manipulation: ImageManipulation,
    security_counter: Option<u32>,
    signing_key: SigningKey,
) -> ImageData {
    let slot = &slots[slot_ind];
    let mut offset = slot.base_off;
    let dev_id = slot.dev_id;
    let dev = flash.get_mut(&dev_id).unwrap();

    let mut tlv: Box<dyn ManifestGen> = Box::new(make_tlv(signing_key));

    if Caps::SwapUsingOffset.present() && slot_ind == 1 {
        offset += boot_sector_size(dev);
    }

    if img_manipulation == ImageManipulation::IgnoreRamLoadFlag {
        tlv.set_ignore_ram_load_flag();
    }

    tlv.set_security_counter(security_counter);


    // Add the dependencies early to the tlv.
    for dep in deps.my_deps(offset, slot.index) {
        tlv.add_dependency(deps.other_id(), &dep);
    }

    const HDR_SIZE: usize = 32;
    let place = ram.lookup(&slot);
    let load_addr = if Caps::RamLoad.present() {
        match img_manipulation {
            ImageManipulation::WrongOffset => u32::MAX,
            ImageManipulation::OverlapImages(true) => RAM_LOAD_ADDR,
            ImageManipulation::OverlapImages(false) => place.offset - 1,
            _ => place.offset
        }
    } else {
        if cfg!(feature = "check-load-addr") {
            let wrong_off = match img_manipulation {
                ImageManipulation::WrongOffset => true,
                _ => false
            };
            if wrong_off {
                u32::MAX
            } else if cfg!(feature = "direct-xip") {
                slots[slot_ind].base_off  as u32
            } else {
                slots[0].base_off as u32
            }
        } else {
            0
        }
    };

    let len = match len {
        ImageSize::Given(size) => size,
        ImageSize::Largest => compute_largest_image_size(dev, areadesc, slots,
                                                         HDR_SIZE, tlv.as_ref()),
        ImageSize::Oversized => {
            let largest_img_sz = compute_largest_image_size(dev, areadesc, slots,
                                                            HDR_SIZE, tlv.as_ref());
            largest_img_sz + dev.align()
        }
        ImageSize::SectorAligned => {
            let largest_img_sz = compute_largest_image_size(dev, areadesc, slots,
                                                            HDR_SIZE, tlv.as_ref());
            let tlv_len = tlv.estimate_size();
            let sector_sz = boot_sector_size(dev);
            let total = HDR_SIZE + largest_img_sz + tlv_len - 1;
            // No sector aligned size fits when the sector is larger than the
            // image; use the largest image size.
            (total - total % sector_sz).checked_sub(HDR_SIZE + tlv_len)
                .unwrap_or(largest_img_sz)
        }
    };

    // Generate a boot header.  Note that the size doesn't include the header.
    let header = ImageHeader {
        magic: tlv.get_magic(),
        load_addr,
        hdr_size: HDR_SIZE as u16,
        protect_tlv_size: tlv.protect_size(),
        img_size: len as u32,
        flags: tlv.get_flags(),
        ver: deps.my_version(offset, slot.index),
        _pad2: 0,
    };

    let mut b_header = [0; HDR_SIZE];
    b_header[..32].clone_from_slice(header.as_raw());
    assert_eq!(b_header.len(), HDR_SIZE);

    // The core of the image itself is just pseudorandom data.
    let mut b_img = vec![0; len];
    splat(&mut b_img, offset);

    // Add some information at the start of the payload to make it easier
    // to see what it is.  This will fail if the image itself is too small.
    {
        let mut wr = Cursor::new(&mut b_img);
        writeln!(&mut wr, "offset: {:#x}, dev_id: {:#x}, slot_info: {:?}",
                 offset, dev_id, slot).unwrap();
        writeln!(&mut wr, "version: {:?}", deps.my_version(offset, slot.index)).unwrap();
    }

    // Generate encrypted images
    let flag = TlvFlags::ENCRYPTED_AES128 as u32 | TlvFlags::ENCRYPTED_AES256 as u32;
    let is_encrypted = (tlv.get_flags() & flag) != 0;
    let is_xip_encrypted = Caps::EncXipEc256.present() && is_encrypted;
    let mut b_encimg = vec![];

    if is_xip_encrypted {
        // XIP: encrypt FIRST, then hash/sign the ciphertext
        let flag = TlvFlags::ENCRYPTED_AES256 as u32;
        let _aes256 = (tlv.get_flags() & flag) == flag;
        tlv.set_base_address(offset as u32);
        tlv.generate_enc_key();
        if img_manipulation == ImageManipulation::CorruptXipEcies {
            // Tamper the pre-computed ECIES envelope (HMAC tag) before it is
            // emitted into the TLV; the hash/signature are unaffected, so the
            // image is rejected specifically at the ECIES unwrap step.
            tlv.corrupt_ecies();
        }
        let enc_key = tlv.get_enc_key();

        // --- XIP encryption (edgeprotecttools format) ---
        b_encimg = b_img.clone();
        let key: &GenericArray<u8, U16> = GenericArray::from_slice(enc_key.as_slice());
        let iv_vec = tlv.get_enc_iv();
        let iv_12: [u8; 12] = {
            let mut arr = [0u8; 12];
            if iv_vec.len() >= 12 {
                arr.copy_from_slice(&iv_vec[..12]);
            }
            arr
        };

        let block_cipher = Aes128::new(key);
        let payload_len = b_encimg.len();
        let mut counter: u32 = 0;
        let initial_counter = offset as u32 + HDR_SIZE as u32;
        let mut pos = 0usize;

        while pos < payload_len {
            // Build nonce: counter_LE32 || iv[0:12]
            let mut nonce_block = [0u8; 16];
            let ctr_val = initial_counter + counter;
            nonce_block[0] = (ctr_val & 0xff) as u8;
            nonce_block[1] = ((ctr_val >> 8) & 0xff) as u8;
            nonce_block[2] = ((ctr_val >> 16) & 0xff) as u8;
            nonce_block[3] = ((ctr_val >> 24) & 0xff) as u8;
            nonce_block[4..16].copy_from_slice(&iv_12);

            // AES-ECB encrypt the nonce block to get keystream
            let mut cipher_block = GenericArray::clone_from_slice(&nonce_block);
            block_cipher.encrypt_block(&mut cipher_block);

            // XOR with plaintext
            let bytes_in_block = std::cmp::min(16, payload_len - pos);
            for j in 0..bytes_in_block {
                b_encimg[pos + j] ^= cipher_block[j];
            }

            pos += bytes_in_block;
            counter += 16;
        }
        // --- End XIP encryption ---

        // Hash/sign covers CIPHERTEXT for XIP
        tlv.add_bytes(&b_header);
        tlv.add_bytes(&b_encimg);

        if img_manipulation == ImageManipulation::CorruptXipPayload {
            // Flip a ciphertext byte *after* the hash has been accumulated so
            // the stored SHA-256 no longer matches the bytes written to flash.
            if let Some(first) = b_encimg.first_mut() {
                *first ^= 0xff;
            }
        }
    } else {
        // Standard: hash/sign covers PLAINTEXT
        tlv.add_bytes(&b_header);
        tlv.add_bytes(&b_img);

        if is_encrypted {
            let flag = TlvFlags::ENCRYPTED_AES256 as u32;
            let aes256 = (tlv.get_flags() & flag) == flag;
            tlv.generate_enc_key();
            let enc_key = tlv.get_enc_key();

            // Standard encryption: AES-CTR with counter starting at 0
            let nonce = GenericArray::from_slice(&[0; 16]);
            b_encimg = b_img.clone();
            if aes256 {
                let key: &GenericArray<u8, U32> = GenericArray::from_slice(enc_key.as_slice());
                let block = Aes256::new(&key);
                let mut cipher = Aes256Ctr::from_block_cipher(block, &nonce);
                cipher.apply_keystream(&mut b_encimg);
            } else {
                let key: &GenericArray<u8, U16> = GenericArray::from_slice(enc_key.as_slice());
                let block = Aes128::new(&key);
                let mut cipher = Aes128Ctr::from_block_cipher(block, &nonce);
                cipher.apply_keystream(&mut b_encimg);
            }
        }
    }

    // Build the TLV itself.
    if img_manipulation == ImageManipulation::BadSignature  {
        tlv.corrupt_sig();
    }
    let mut b_tlv = tlv.make_tlv();

    let mut buf = vec![];
    buf.append(&mut b_header.to_vec());
    buf.append(&mut b_img);
    buf.append(&mut b_tlv.clone());

    // Pad the buffer to a multiple of the flash alignment.
    let align = dev.align();
    let image_sz = buf.len();
    while buf.len() % align != 0 {
        buf.push(dev.erased_val());
    }

    let mut encbuf = vec![];
    if is_encrypted {
        encbuf.append(&mut b_header.to_vec());
        encbuf.append(&mut b_encimg);
        encbuf.append(&mut b_tlv);

        while encbuf.len() % align != 0 {
            encbuf.push(dev.erased_val());
        }
    }

    // Since images are always non-encrypted in the primary slot, we first write
    // an encrypted image, re-read to use for verification, erase + flash
    // un-encrypted. In the secondary slot the image is written un-encrypted,
    // and if encryption is requested, it follows an erase + flash encrypted.
    //
    // In the case of ram-load when encryption is enabled both slots have to
    // be encrypted so in the event when the image is in the primary slot
    // the verification will fail as the image is not encrypted.
    //
    // For XIP encryption, both primary and secondary slots contain the
    // encrypted image (XIP executes directly from encrypted flash).
    if is_xip_encrypted {
        // XIP: write encrypted image to whichever slot we're installing into.
        // Both slots get the same encrypted content.
        dev.write(offset, &encbuf).unwrap();

        let mut enc = vec![0u8; encbuf.len()];
        dev.read(offset, &mut enc).unwrap();

        ImageData {
            size: image_sz,
            plain: buf,
            cipher: Some(enc),
        }
    } else if slot.index == 0 && !Caps::RamLoad.present() {
        let enc_copy: Option<Vec<u8>>;

        if is_encrypted {
            dev.write(offset, &encbuf).unwrap();

            let mut enc = vec![0u8; encbuf.len()];
            dev.read(offset, &mut enc).unwrap();

            enc_copy = Some(enc);

            dev.erase(offset, slot.len).unwrap();
        } else {
            enc_copy = None;
        }

        dev.write(offset, &buf).unwrap();

        let mut copy = vec![0u8; buf.len()];
        dev.read(offset, &mut copy).unwrap();

        ImageData {
            size: image_sz,
            plain: copy,
            cipher: enc_copy,
        }
    } else {

        dev.write(offset, &buf).unwrap();

        let mut copy = vec![0u8; buf.len()];
        dev.read(offset, &mut copy).unwrap();

        let enc_copy: Option<Vec<u8>>;

        if is_encrypted {
            dev.erase(offset, slot.len).unwrap();

            dev.write(offset, &encbuf).unwrap();

            let mut enc = vec![0u8; encbuf.len()];
            dev.read(offset, &mut enc).unwrap();

            enc_copy = Some(enc);
        } else {
            enc_copy = None;
        }

        ImageData {
            size: image_sz,
            plain: copy,
            cipher: enc_copy,
        }
    }
}

/// Install no image.  This is used when no upgrade happens.
fn install_no_image() -> ImageData {
    ImageData {
        size: 0,
        plain: vec![],
        cipher: None,
    }
}

/// Construct a TLV generator based on how MCUboot is currently configured.  The returned
/// ManifestGen will generate the appropriate entries based on this configuration.
fn make_tlv(signing_key: SigningKey) -> TlvGen {
    let aes_key_size = if Caps::Aes256.present() { 256 } else { 128 };

    let tlv = if Caps::EncKw.present() {
        if Caps::RSA2048.present() {
            TlvGen::new_rsa_kw(aes_key_size)
        } else if Caps::EcdsaP256.present() {
            TlvGen::new_ecdsa_kw(aes_key_size)
        } else {
            TlvGen::new_enc_kw(aes_key_size)
        }
    } else if Caps::EncRsa.present() {
        if Caps::RSA2048.present() {
            TlvGen::new_sig_enc_rsa(aes_key_size)
        } else {
            TlvGen::new_enc_rsa(aes_key_size)
        }
    } else if Caps::EncXipEc256.present() {
        TlvGen::new_xip_ecies_p256()
    } else if Caps::EncEc256.present() {
        if Caps::EcdsaP256.present() {
            TlvGen::new_ecdsa_ecies_p256(aes_key_size)
        } else {
            TlvGen::new_ecies_p256(aes_key_size)
        }
    } else if Caps::EncX25519.present() {
        if Caps::Ed25519.present() {
            TlvGen::new_ed25519_ecies_x25519(aes_key_size)
        } else {
            TlvGen::new_ecies_x25519(aes_key_size)
        }
    } else {
        // The non-encrypted configuration.
        if Caps::RSA2048.present() {
            TlvGen::new_rsa_pss()
        } else if Caps::RSA3072.present() {
            TlvGen::new_rsa3072_pss()
        } else if Caps::EcdsaP256.present() || Caps::EcdsaP384.present() {
            TlvGen::new_ecdsa()
        } else if Caps::Ed25519.present() {
            TlvGen::new_ed25519()
        } else if Caps::HwRollbackProtection.present() {
            TlvGen::new_sec_cnt()
        } else {
            TlvGen::new_hash_only()
        }
    };

    tlv.with_signing_key(signing_key)
}

/// Are images built encrypted?
fn enc_present() -> bool {
    Caps::EncRsa.present() || Caps::EncKw.present() ||
        Caps::EncEc256.present() || Caps::EncX25519.present()
}

/// Flip the last byte of the encryption TLV of the image in `slot`, so
/// that its key can no longer be unwrapped.  The TLV is not covered by the
/// signature, so the image itself still validates.
fn corrupt_enc_tlv(flash: &mut SimMultiFlash, slot: &SlotInfo) {
    const TLV_INFO_MAGIC: u16 = 0x6907;
    const TLV_PROT_INFO_MAGIC: u16 = 0x6908;
    let enc_kinds = [TlvKinds::ENCRSA2048 as u16, TlvKinds::ENCKW as u16,
                     TlvKinds::ENCEC256 as u16, TlvKinds::ENCX25519 as u16];

    let dev = flash.get_mut(&slot.dev_id).unwrap();
    let base = slot.base_off;
    let mut img = vec![0u8; slot.len];
    dev.read(base, &mut img).unwrap();

    let le16 = |b: &[u8], off: usize| u16::from_le_bytes([b[off], b[off + 1]]);
    let hdr_size = le16(&img, 8) as usize;
    let img_size = u32::from_le_bytes([img[12], img[13], img[14], img[15]]) as usize;

    let mut off = hdr_size + img_size;
    if le16(&img, off) == TLV_PROT_INFO_MAGIC {
        off += le16(&img, off + 2) as usize;
    }
    assert_eq!(le16(&img, off), TLV_INFO_MAGIC, "No TLV area found");
    let end = off + le16(&img, off + 2) as usize;
    off += 4;

    while off < end {
        let kind = le16(&img, off);
        let len = le16(&img, off + 2) as usize;
        if enc_kinds.contains(&kind) {
            let target = off + 4 + len - 1;
            let align = dev.align();
            let chunk = target & !(align - 1);
            img[target] ^= 0xff;

            // Rewrite the aligned chunk in place.
            dev.set_verify_writes(false);
            dev.write(base + chunk, &img[chunk .. chunk + align]).unwrap();
            dev.set_verify_writes(true);
            return;
        }
        off += 4 + len;
    }

    panic!("No encryption TLV found");
}

impl ImageData {
    /// Find the image contents for the given slot.  This assumes that slot 0
    /// is unencrypted, and slot 1 is encrypted.
    /// For XIP encryption, both slots contain encrypted data.
    fn find(&self, slot: usize) -> &Vec<u8> {
        if Caps::EncXipEc256.present() {
            // XIP: both slots have encrypted image. install_no_image() has
            // no ciphertext; its empty plain buffer matches anything.
            return self.cipher.as_ref().unwrap_or(&self.plain);
        }
        match (enc_present(), slot) {
            (false, _) => &self.plain,
            (true, 0) => &self.plain,
            (true, 1) => self.cipher.as_ref().expect("Invalid image"),
            _ => panic!("Invalid slot requested"),
        }
    }

    fn size(&self) -> usize {
        self.size
    }
}

/// Verify that given image is present in the flash at the given offset.
fn verify_image(flash: &SimMultiFlash, slot: &SlotInfo, images: &ImageData) -> bool {
    let image = images.find(slot.index);
    let buf = image.as_slice();
    let dev_id = slot.dev_id;

    let mut copy = vec![0u8; buf.len()];
    let offset = slot.base_off;
    let dev = flash.get(&dev_id).unwrap();
    dev.read(offset, &mut copy).unwrap();

    if Caps::SwapUsingOffset.present() && (slot.index % 2) == 1 {
        let sector_size = boot_sector_size(dev);
        let mut copy_offset = vec![0u8; buf.len()];
        let offset_offset = slot.base_off + sector_size;
        dev.read(offset_offset, &mut copy_offset).unwrap();

        if buf != &copy[..] && buf != &copy_offset[..] {
            for i in 0 .. buf.len() {
                if buf[i] != copy[i] && buf[i] != copy_offset[i] {
                    info!("First failure for slot{} at {:#x} ({:#x} within) {:#x}!=({:#x} or {:#x})",
                          slot.index, offset + i, i, buf[i], copy[i], copy_offset[i]);
                    break;
                }
            }
            false
        } else {
            true
        }
    } else {
        if buf != &copy[..] {
            for i in 0 .. buf.len() {
                if buf[i] != copy[i] {
                    info!("First failure for slot{} at {:#x} ({:#x} within) {:#x}!={:#x}",
                          slot.index, offset + i, i, buf[i], copy[i]);
                    break;
                }
            }
            false
        } else {
            true
        }
    }
}

fn verify_trailer(flash: &SimMultiFlash, slot: &SlotInfo,
                  magic: Option<u8>, image_ok: Option<u8>,
                  copy_done: Option<u8>) -> bool {
    if Caps::OverwriteUpgrade.present() {
        return true;
    }

    let offset = slot.trailer_off + c::boot_max_align();
    let dev_id = slot.dev_id;
    let mut copy = vec![0u8; c::boot_magic_sz() + c::boot_max_align() * 3];
    let mut failed = false;

    let dev = flash.get(&dev_id).unwrap();
    let erased_val = dev.erased_val();
    dev.read(offset, &mut copy).unwrap();

    failed |= match magic {
        Some(v) => {
            let magic_off = (c::boot_max_align() * 3) + (c::boot_magic_sz() - MAGIC.len());
            if v == 1 && &copy[magic_off..] != MAGIC {
                warn!("\"magic\" mismatch at {:#x}", offset);
                true
            } else if v == 3 {
                let expected = [erased_val; 16];
                if copy[magic_off..] != expected {
                    warn!("\"magic\" mismatch at {:#x}", offset);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        },
        None => false,
    };

    failed |= match image_ok {
        Some(v) => {
            let image_ok_off = c::boot_max_align() * 2;
            if (v == 1 && copy[image_ok_off] != v) || (v == 3 && copy[image_ok_off] != erased_val) {
                warn!("\"image_ok\" mismatch at {:#x} v={} val={:#x}", offset, v, copy[image_ok_off]);
                true
            } else {
                false
            }
        },
        None => false,
    };

    failed |= match copy_done {
        Some(v) => {
            let copy_done_off = c::boot_max_align();
            if (v == 1 && copy[copy_done_off] != v) || (v == 3 && copy[copy_done_off] != erased_val) {
                warn!("\"copy_done\" mismatch at {:#x} v={} val={:#x}", offset, v, copy[copy_done_off]);
                true
            } else {
                false
            }
        },
        None => false,
    };

    !failed
}

/// Install a partition table.  This is a simplified partition table that
/// we write at the beginning of flash so make it easier for external tools
/// to analyze these images.
fn install_ptable(flash: &mut SimMultiFlash, areadesc: &AreaDesc) {
    let ids: HashSet<u8> = areadesc.iter_areas().map(|area| area.device_id).collect();
    for &id in &ids {
        // If there are any partitions in this device that start at 0, and
        // aren't marked as the BootLoader partition, avoid adding the
        // partition table.  This makes it harder to view the image, but
        // avoids messing up images already written.
        let skip_ptable = areadesc
            .iter_areas()
            .any(|area| {
                area.device_id == id &&
                    area.off == 0 &&
                    area.flash_id != FlashId::BootLoader
            });
        if skip_ptable {
            if log_enabled!(Info) {
                let special: Vec<FlashId> = areadesc.iter_areas()
                    .filter(|area| area.device_id == id && area.off == 0)
                    .map(|area| area.flash_id)
                    .collect();
                info!("Skipping partition table: {:?}", special);
            }
            break;
        }

        let mut buf: Vec<u8> = vec![];
        write!(&mut buf, "mcuboot\0").unwrap();

        // Iterate through all of the partitions in that device, and encode
        // into the table.
        let count = areadesc.iter_areas().filter(|area| area.device_id == id).count();
        buf.write_u32::<LittleEndian>(count as u32).unwrap();

        for area in areadesc.iter_areas().filter(|area| area.device_id == id) {
            buf.write_u32::<LittleEndian>(area.flash_id as u32).unwrap();
            buf.write_u32::<LittleEndian>(area.off).unwrap();
            buf.write_u32::<LittleEndian>(area.size).unwrap();
            buf.write_u32::<LittleEndian>(0).unwrap();
        }

        let dev = flash.get_mut(&id).unwrap();

        // Pad to alignment.
        while buf.len() % dev.align() != 0 {
            buf.push(0);
        }

        dev.write(0, &buf).unwrap();
    }
}

/// The image header
#[repr(C)]
#[derive(Debug)]
pub struct ImageHeader {
    magic: u32,
    load_addr: u32,
    hdr_size: u16,
    protect_tlv_size: u16,
    img_size: u32,
    flags: u32,
    ver: ImageVersion,
    _pad2: u32,
}

impl AsRaw for ImageHeader {}

#[repr(C)]
#[derive(Clone, Debug)]
pub struct ImageVersion {
    pub major: u8,
    pub minor: u8,
    pub revision: u16,
    pub build_num: u32,
}

#[derive(Clone, Debug)]
pub struct SlotInfo {
    pub base_off: usize,
    pub trailer_off: usize,
    pub len: usize,
    // Which slot within this device.
    pub index: usize,
    pub dev_id: u8,
}

#[cfg(all(not(feature = "max-align-16"), not(feature = "max-align-32"), not(feature = "max-align-64"), not(feature = "max-align-128")))]
const MAGIC: &[u8] = &[0x77, 0xc2, 0x95, 0xf3,
                       0x60, 0xd2, 0xef, 0x7f,
                       0x35, 0x52, 0x50, 0x0f,
                       0x2c, 0xb6, 0x79, 0x80];

#[cfg(feature = "max-align-16")]
const MAGIC: &[u8] = &[0x10, 0x00, 0x2d, 0xe1,
                       0x5d, 0x29, 0x41, 0x0b,
                       0x8d, 0x77, 0x67, 0x9c,
                       0x11, 0x0f, 0x1f, 0x8a];

#[cfg(feature = "max-align-32")]
const MAGIC: &[u8] = &[0x20, 0x00, 0x2d, 0xe1,
                       0x5d, 0x29, 0x41, 0x0b,
                       0x8d, 0x77, 0x67, 0x9c,
                       0x11, 0x0f, 0x1f, 0x8a];

#[cfg(feature = "max-align-64")]
const MAGIC: &[u8] = &[0x40, 0x00, 0x2d, 0xe1,
                       0x5d, 0x29, 0x41, 0x0b,
                       0x8d, 0x77, 0x67, 0x9c,
                       0x11, 0x0f, 0x1f, 0x8a];

#[cfg(feature = "max-align-128")]
const MAGIC: &[u8] = &[0x80, 0x00, 0x2d, 0xe1,
                       0x5d, 0x29, 0x41, 0x0b,
                       0x8d, 0x77, 0x67, 0x9c,
                       0x11, 0x0f, 0x1f, 0x8a];

// Replicates defines found in bootutil.h
const BOOT_MAGIC_GOOD: Option<u8> = Some(1);
const BOOT_MAGIC_UNSET: Option<u8> = Some(3);

const BOOT_FLAG_SET: Option<u8> = Some(1);
const BOOT_FLAG_UNSET: Option<u8> = Some(3);

/// Write out the magic so that the loader tries doing an upgrade.
pub fn mark_upgrade(flash: &mut SimMultiFlash, slot: &SlotInfo) {
    let dev = flash.get_mut(&slot.dev_id).unwrap();
    let align = dev.align();
    let offset = slot.trailer_off + c::boot_max_align() * 4;
    if offset % align != 0 || MAGIC.len() % align != 0 {
        // The write size is larger than the magic value.  Fill a buffer
        // with the erased value, put the MAGIC in it, and write it in its
        // entirety.
        let mut buf = vec![dev.erased_val(); c::boot_max_align()];
        let magic_off = (offset % align) + (c::boot_magic_sz() - MAGIC.len());
        buf[magic_off..].copy_from_slice(MAGIC);
        dev.write(offset - (offset % align), &buf).unwrap();
    } else {
        dev.write(offset, MAGIC).unwrap();
    }
}

/// Writes the image_ok flag which, guess what, tells the bootloader
/// the this image is ok (not a test, and no revert is to be performed).
fn mark_permanent_upgrade(flash: &mut SimMultiFlash, slot: &SlotInfo) {
    // Overwrite mode always is permanent, and only the magic is used in
    // the trailer.  To avoid problems with large write sizes, don't try to
    // set anything in this case.
    if Caps::OverwriteUpgrade.present() {
        return;
    }

    let dev = flash.get_mut(&slot.dev_id).unwrap();
    let align = dev.align();
    let mut ok = vec![dev.erased_val(); align];
    ok[0] = 1u8;
    let off = slot.trailer_off + c::boot_max_align() * 3;
    dev.write(off, &ok).unwrap();
}

// Drop some pseudo-random gibberish onto the data.
fn splat(data: &mut [u8], seed: usize) {
    let mut seed_block = [0u8; 32];
    let mut buf = Cursor::new(&mut seed_block[..]);
    buf.write_u32::<LittleEndian>(0x135782ea).unwrap();
    buf.write_u32::<LittleEndian>(0x92184728).unwrap();
    buf.write_u32::<LittleEndian>(data.len() as u32).unwrap();
    buf.write_u32::<LittleEndian>(seed as u32).unwrap();
    let mut rng: SmallRng = SeedableRng::from_seed(seed_block);
    rng.fill_bytes(data);
}

/// Return a read-only view into the raw bytes of this object
trait AsRaw : Sized {
    fn as_raw(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self as *const _ as *const u8,
                                       mem::size_of::<Self>()) }
    }
}

/// Determine whether it makes sense to test this configuration with a maximally-sized image.
/// Returns an ImageSize representing the best size to test, possibly just with the given size.
fn maximal(_size: usize) -> ImageSize {
    ImageSize::Largest
}

pub fn show_sizes() {
    // This isn't panic safe.
    for min in &[1, 2, 4, 8] {
        let msize = c::boot_trailer_sz(*min);
        println!("{:2}: {} (0x{:x})", min, msize, msize);
    }
}

#[cfg(all(not(feature = "max-align-16"), not(feature = "max-align-32"),not(feature = "max-align-64"), not(feature = "max-align-128")))]
fn test_alignments() -> &'static [usize] {
    &[1, 2, 4, 8]
}

#[cfg(feature = "max-align-16")]
fn test_alignments() -> &'static [usize] {
    &[16]
}

#[cfg(feature = "max-align-32")]
fn test_alignments() -> &'static [usize] {
    &[32]
}

#[cfg(feature = "max-align-64")]
fn test_alignments() -> &'static [usize] {
    &[64]
}

#[cfg(feature = "max-align-128")]
fn test_alignments() -> &'static [usize] {
    &[128]
}
/// The status write failure tests make writes to the status area fail.
/// On a device without erase, the trailer is cleared by writing over it,
/// so those writes fail too, and the swap stops with an error before
/// reaching the status writes that these tests are about.
fn status_fails_untestable() -> bool {
    cfg!(feature = "no-erase")
}

/// For testing, some of the tests are quite slow. These are skipped unless
/// the environment variable `MCUBOOT_RUN_SLOW_TESTS` is set.
fn skip_slow_test() -> bool {
    std::env::var_os("MCUBOOT_RUN_SLOW_TESTS").is_none()
}
/// For testing, some of the tests are incredibly slow, causing the 6 hour
/// github CI timeout to expire before completion. These are skipped unless
/// the environment variable `MCUBOOT_RUN_VERY_SLOW_TESTS` is set.
fn skip_very_slow_test() -> bool {
    std::env::var_os("MCUBOOT_RUN_VERY_SLOW_TESTS").is_none()
}
