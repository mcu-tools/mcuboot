- **Zephyr:** USB DFU now downloads to the primary slot when
  MCUboot is built with a single application slot. It always used
  the secondary slot before, which such a build does not boot from.
