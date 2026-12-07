- Serial recovery's image list reply buffer holds a hash for each slot.
  With two slots and SHA-512 image hashes, or SHA-256 hashes and long
  versions, the list was cut short at the end of the buffer and
  clients could not decode it. A list that does not fit the buffer is
  answered with `MGMT_ERR_ENOMEM`.
