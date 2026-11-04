- **Espressif:** The port is now configured with Kconfig
  (`boot/espressif/Kconfig`, `menuconfig` target). Python `kconfiglib`
  is required at configure time. `MCUBOOT_CONFIG_FILE` fragments are
  applied on top of `port/<soc>/bootloader.conf` instead of replacing
  it. `CONFIG_` lines not defined in the Kconfig are ignored with a
  warning instead of being passed to the compiler.
