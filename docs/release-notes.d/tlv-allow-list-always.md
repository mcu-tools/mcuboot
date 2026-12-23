- The TLV allow list is always checked again, as it was before v2.3.0.
  Since v2.3.0 the check was only compiled in when the configuration
  defined `MCUBOOT_USE_TLV_ALLOW_LIST`, so an `mcuboot_config.h` that
  did not define it accepted any TLV in the unprotected TLV area.
  An image is now rejected when its unprotected TLV area holds a TLV
  other than the image hash, the signature, the public key or its hash,
  or an encryption key TLV. `IMAGE_TLV_SEC_CNT`, `IMAGE_TLV_BOOT_RECORD`,
  the UUID TLVs and all other TLVs must be in the protected TLV area.
  `MCUBOOT_USE_TLV_ALLOW_LIST` is no longer used, and the Zephyr option
  `CONFIG_MCUBOOT_USE_TLV_ALLOW_LIST` is deprecated and has no effect.
