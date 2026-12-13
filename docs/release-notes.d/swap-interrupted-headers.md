- With swap-scratch, swap-move or swap-offset, a failure to read the image
  headers of an interrupted swap (for example an erased or out-of-range
  swap size, or a flash read error) now fails the boot. Previously the
  boot went on as if no swap was pending, so without
  `MCUBOOT_VALIDATE_PRIMARY_SLOT` a partly swapped primary slot could be
  booted without being validated.