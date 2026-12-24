- NuttX port: new options; the defaults keep the current behavior.
  - `CONFIG_MCUBOOT_FLASH_WRITE_ALIGN`, `CONFIG_MCUBOOT_BOOT_MAX_ALIGN`
    and `CONFIG_MCUBOOT_MAX_IMG_SECTORS` for flash with a write unit
    larger than one byte, such as ECC words that can be programmed only
    once after an erase.
  - `CONFIG_MCUBOOT_FLASH_WRITE_SYNC` flushes the block device cache
    after each write.
  - `CONFIG_MCUBOOT_SIGNATURE_EC256`: ECDSA P-256 image signatures, with
    an optional second key for a key rotation.
  - `CONFIG_MCUBOOT_ENCRYPT_EC256`: encrypted images (ECIES-P256,
    AES-128-CTR).
  - `CONFIG_MCUBOOT_IMAGE_ACCESS_HOOKS`: the image access hooks.

  A write shorter than requested is now an error, and the flash map
  backend logs its calls at debug level instead of info.
