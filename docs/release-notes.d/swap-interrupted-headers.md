- Without `MCUBOOT_VALIDATE_PRIMARY_SLOT`, when a swap status is found
  but the image headers can't be read with it (for example an erased or
  out-of-range swap size, or a flash read error), the primary slot is now
  validated before the boot goes on, and the boot fails if it is not
  valid. Previously only its image magic was checked, so a partly swapped
  primary slot could be booted.
