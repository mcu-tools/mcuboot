- **Espressif:** The port is now configured with Kconfig
  (`boot/espressif/Kconfig`, `menuconfig` target). Python `kconfiglib`
  is required at configure time. `MCUBOOT_CONFIG_FILE` fragments are
  applied on top of `port/<soc>/bootloader.conf` instead of replacing
  it. `CONFIG_` lines not defined in the Kconfig are ignored with a
  warning instead of being passed to the compiler.
  Security defaults now follow ESP-IDF. When secure boot v2 is enabled,
  SoCs that support secure download mode burn the UART download eFuse
  to that mode, unless flash encryption is in development mode.
  Release-mode flash encryption selects XTS-AES pseudo rounds at low
  strength (level 1) on ESP32-C5, ESP32-C61, and ESP32-H2, and the
  bootloader burns that eFuse. ESP32-P4 selects the same option, but
  the ESP-IDF 6.0.0 source does not burn it - a newer ESP-IDF
  revision burns it on first boot when the minimum chip revision
  is 3.0 or newer.
  `SECURE_BOOT_ALLOW_JTAG` and `SECURE_BOOT_ALLOW_ROM_BASIC` stay
  hidden unless `SECURE_BOOT_INSECURE` or flash encryption development
  mode is enabled. `SECURE_BOOT_ALLOW_ROM_BASIC` is ESP32 only. On SoCs
  that have a cache-disable eFuse, development mode skips its
  write-protection, and so does release mode when JTAG stays enabled.
  Release mode otherwise burns that write-protect. ESP32-C2 and
  ESP32-P4 have no such eFuse.
