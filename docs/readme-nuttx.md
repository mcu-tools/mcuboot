# MCUboot port for NuttX

## Description

The NuttX port of MCUboot secure boot library expects that the platform provides a Flash storage with the following partitions:
- `CONFIG_MCUBOOT_PRIMARY_SLOT_PATH`: MTD partition for the application firmware image PRIMARY slot;
- `CONFIG_MCUBOOT_SECONDARY_SLOT_PATH`: MTD partition for the application firmware image SECONDARY slot;
- `CONFIG_MCUBOOT_SCRATCH_PATH`: MTD partition for the Scratch area;

Also, these are optional features that may be enabled:

- `CONFIG_MCUBOOT_WATCHDOG`: If `CONFIG_WATCHDOG` is enabled, MCUboot shall reset the watchdog timer indicated by `CONFIG_MCUBOOT_WATCHDOG_DEVPATH` to the current timeout value, preventing any imminent watchdog timeouts.
- `CONFIG_MCUBOOT_SIGNATURE_EC256`: images signed with ECDSA P-256. The public key is the C file written by `imgtool getpub -k <key.pem> -l c`; it may also define `ecdsa_pub_key2` and `ecdsa_pub_key2_len` (a second `getpub` output, renamed) for a key rotation: an image signed with either key is accepted.
- `CONFIG_MCUBOOT_ENCRYPT_EC256`: encrypted images (ECIES-P256 key exchange, AES-128-CTR). The private key is the C file written by `imgtool getpriv --minimal -k <key.pem>`.
- `CONFIG_MCUBOOT_IMAGE_ACCESS_HOOKS`: the image access hooks of `bootutil/boot_hooks.h`, implemented by the platform.
- `CONFIG_MCUBOOT_FLASH_WRITE_ALIGN`, `CONFIG_MCUBOOT_BOOT_MAX_ALIGN` and `CONFIG_MCUBOOT_MAX_IMG_SECTORS`: see [Write access alignment](#write-access-alignment).
- `CONFIG_MCUBOOT_FLASH_WRITE_SYNC`: flush the block device cache (`BIOC_FLUSH`) after each write, so that the swap status is in the flash before the next step.
- `CONFIG_MCUBOOT_UPDATEABLE_IMAGE_NUMBER`: see [Multiple images](#multiple-images).

These options are defined by the MCUboot package of the NuttX applications (`apps/boot/mcuboot`).

The porting layer of MCUboot library consists of the following interfaces:
- `<flash_map_backend/flash_map_backend.h>`, for enabling MCUboot to manage the application firmware image slots in the device storage.
- `<mcuboot_config/mcuboot_config.h>`, for configuration of MCUboot's features.
- `<mcuboot_config/mcuboot_logging.h>`, for providing logging capabilities.
- `<os/os_malloc.h>`, for providing MCUboot access to the OS memory management interfaces.
- `<sysflash/sysflash.h>`, for configuration of the system's flash area organization.

The NuttX port of MCUboot is implemented at application-level and requires minimal knowledge about characteristics of the underlying storage device. This is achieved by means of the `BCH` and `FTL` subsystems, which enable MCUboot to manage MTD partitions via character device drivers using standard POSIX filesystem operations (e.g. `open()` / `close()` / `read()` / `write()`). The partitions are opened with `O_DIRECT | O_SYNC`, so that a write programs the flash without the FTL erasing it first, and `flash_area_erase()` erases whole sectors with `MTDIOC_ERASESECTORS`.

## Creating MCUboot-compatible application firmware images

One common use case for MCUboot is to integrate it to a firmware update agent, which is an important component of a secure firmware update subsystem. Through MCUboot APIs an application is able to install a newly received application firmware image and, once this application firmware image is assured to be valid, the application may confirm it as a stable image. In case that application firmware image is deemed bogus, MCUboot provides an API for invalidating that update, which will induce a rollback procedure to the most recent stable application firmware image.

The `CONFIG_MCUBOOT_UPDATE_AGENT_EXAMPLE` example demonstrates this workflow by downloading an application firmware image from a webserver, installing it and triggering the firmware update process for the next boot after a system reset. There is also the `CONFIG_MCUBOOT_SLOT_CONFIRM_EXAMPLE`, which is a fairly simple example that just calls an MCUboot API for confirming the executing application firmware image as stable.

## Using MCUboot on NuttX as a secure boot solution

NuttX port for MCUboot also enables the creation of a secure bootloader application requiring minimal platform-specific implementation. The logical implementation for the secure boot is performed at application-level by the MCUboot library. Once MCUboot validates the application firmware image, it delegates the loading and execution of the application firmware image to a platform-specific routine, which is accessed via `boardctl(BOARDIOC_BOOT_IMAGE)` call. Each platform must then provide an implementation for the `board_boot_image()` for executing the required actions in order to boot a new application firmware image (e.g. deinitialize peripherals, load the Program Counter register with the application firmware image entry point address).

The MCUboot bootloader application may be enabled by selecting the `CONFIG_MCUBOOT_BOOTLOADER` option.

## Multiple images

`CONFIG_MCUBOOT_UPDATEABLE_IMAGE_NUMBER` (`MCUBOOT_IMAGE_NUMBER`, 1 by default) is the number of images that are updated separately, as `CONFIG_UPDATEABLE_IMAGE_NUMBER` of the Zephyr port. Image 0 is the one that boots and uses the slots above; image 1 uses `CONFIG_MCUBOOT_PRIMARY_SLOT_PATH_1` and `CONFIG_MCUBOOT_SECONDARY_SLOT_PATH_1`. The images share the scratch area. The flash area IDs are those of `<sysflash/sysflash.h>` of the Zephyr port, so that `boot_request_upgrade_multi()` and the image dependencies (`imgtool sign --dependencies`) work the same. The application must be built with the same number of images as the bootloader.

## Assumptions

### IOCTL MTD commands

The implementation of `<flash_map_backend/flash_map_backend.h>` expects that the MTD driver for a given image partition handles the following `ioctl` commands:
- `MTDIOC_GEOMETRY`, for retrieving information about the geometry of the MTD, required for the configuration of the size of each flash area.
- `MTDIOC_ERASESTATE`, for retrieving the byte value of an erased cell of the MTD, required for the implementation of `flash_area_erased_val()` interface.
- `MTDIOC_ERASESECTORS`, for erasing the sectors of the flash area in `flash_area_erase()`.

### Write access alignment

Through `flash_area_align()` interface MCUboot expects that the implementation provides the shortest data length that may be written via `flash_area_write()` interface. The NuttX implementation passes through the `BCH` and `FTL` layers, which appropriately handle the write alignment restrictions of the underlying MTD. So the NuttX implementation of `flash_area_align()` returns 1 byte by default, even if the MTD does not support byte operations.

This is not enough for a flash whose write unit can be programmed only once after an erase, such as a flash with ECC words: MCUboot writes the fields of the image trailer separately, and a second write to the same unit fails. For such a flash:

- `CONFIG_MCUBOOT_FLASH_WRITE_ALIGN` is the write unit, returned by `flash_area_align()`;
- `CONFIG_MCUBOOT_BOOT_MAX_ALIGN` is the largest write unit of the flash areas (`MCUBOOT_BOOT_MAX_ALIGN`), and the images must be signed with `imgtool --align` and `--max-align` set to the same values;
- `CONFIG_MCUBOOT_FLASH_WRITE_SYNC` makes each write reach the flash before the next one.

`CONFIG_MCUBOOT_MAX_IMG_SECTORS` (`MCUBOOT_MAX_IMG_SECTORS`, 512 by default) must be at least the number of erase sectors of the largest slot. `flash_area_get_sectors()` returns an error for a slot with more sectors.

## Limitations

### `<flash_map_backend/flash_map_backend.h>` functions are not multitasking-safe

MCUboot's documentation imposes no restrictions regarding the usage of its public interfaces, which doesn't mean they are thread-safe.
But, regarding NuttX implementation of the `<flash_map_backend/flash_map_backend.h>`, it is safe to state that they are **not** multitasking-safe. NuttX implementation manages the MTD partitions via character device drivers. As file-descriptors cannot be shared between different tasks, if one task calls `flash_area_open` and another task calls `flash_area_<read/write/close>` passing the same `struct flash_area` instance, it will result in failure.
