- Fixed `boot_scramble_region()` skipping the first write block of
  a backwards scramble on devices without erase. Swap-move and
  swap-offset scramble the primary trailer this way when starting an
  upgrade, so status left by the previous swap could survive. A
  reset before the first step of the new swap recorded its own
  status then made the resumed swap skip that step, damaging the
  revert copy of the old image.
