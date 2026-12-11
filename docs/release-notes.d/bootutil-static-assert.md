- bootutil: the public headers can be included from C++ with GCC. Static
  assertions in bootutil use the new `BOOT_STATIC_ASSERT()` macro from
  `bootutil/bootutil_macros.h`, which is `static_assert` in C++ and
  `_Static_assert` in C.
