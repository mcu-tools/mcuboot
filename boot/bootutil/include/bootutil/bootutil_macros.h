/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright (c) 2025 Nordic Semiconductor ASA
 *
 */

#ifndef H_BOOTUTIL_MACROS
#define H_BOOTUTIL_MACROS

#ifndef ALIGN_UP
#define ALIGN_UP(num, align)    (((num) + ((align) - 1)) & ~((align) - 1))
#endif

#ifndef ALIGN_DOWN
#define ALIGN_DOWN(num, align)  ((num) & ~((align) - 1))
#endif

/*
 * Compile time assertion, for the bootutil headers and sources. The headers
 * can be included from C++ too, where GCC doesn't accept C11's _Static_assert.
 */
#ifndef BOOT_STATIC_ASSERT
#ifdef __cplusplus
#define BOOT_STATIC_ASSERT(expr, msg)   static_assert(expr, msg)
#else
#define BOOT_STATIC_ASSERT(expr, msg)   _Static_assert(expr, msg)
#endif
#endif

#endif
