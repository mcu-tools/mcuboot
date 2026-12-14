- Fixed `boot_serial` `bs_slot_info` sending a second response after
  `MGMT_ERR_ENOTSUP` on non-read operations or after `MGMT_ERR_ENOMEM`
  on encode failure.
