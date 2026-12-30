- Fixed swap-using-scratch losing a pending revert after two power
  losses at the start of the revert, when the image ends before the
  sectors that hold the trailer.  The unconfirmed image then stayed in
  the primary slot and the old image was never restored.
