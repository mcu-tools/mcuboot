- Zephyr sysbuild's `CONFIG_ROM_END_OFFSET` TLV size estimate now accounts
  for SHA-384 and SHA-512 image/key hashes (e.g., 208 bytes instead of
  144 bytes for ED25519 with SHA-512) and `SIG_PURE` TLVs, preventing
  images near the slot limit from overflowing into the swap trailer.
