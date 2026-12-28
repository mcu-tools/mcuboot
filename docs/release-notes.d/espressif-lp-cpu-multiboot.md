- **Espressif:** The second image can boot on the LP-CPU
  (`CONFIG_ESP_LP_CORE_BOOT`) on ESP32-C5, ESP32-C6, and ESP32-P4.
  It requires two images and cannot be combined with multi-processor
  boot. The bootloader loads image 1 into LP RAM and starts the LP-CPU,
  then boots image 0 on the HP CPU. Image 1 has its own primary and
  secondary slots. Its HP IRAM and DRAM sizes must be 0, its code and
  data are the LP segments, and its entry is the LP reset vector
  (LP RAM base + 0x80). A deep-sleep wakeup leaves the LP image in
  LP RAM and does not load or start it again.
