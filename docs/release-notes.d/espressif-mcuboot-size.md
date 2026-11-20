- Espressif: the Zephyr SoC configurations now disable printk and
  logging, lower the early HAL log level to errors, reduce the main
  stack, ISR stack and system heap, and use 4 KiB logical sectors.
  Set `CONFIG_ESP_HAL_EARLY_LOG_LEVEL=3` to restore the HAL boot
  messages and `CONFIG_LOG=y` for MCUboot's own log.
