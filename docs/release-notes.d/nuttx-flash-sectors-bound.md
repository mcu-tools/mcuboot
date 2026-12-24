- NuttX port: `flash_area_get_sectors()` wrote past the end of the
  caller's array when a flash area had more sectors than
  `MCUBOOT_MAX_IMG_SECTORS`, and returned success. It now returns an
  error that names the area and the option to raise.
