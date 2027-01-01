- Fixed the swap modes losing a pending revert if power failed while
  `copy_done` was being written and the flag then read back as neither
  set nor unset.  The unconfirmed image then stayed in the primary slot.
