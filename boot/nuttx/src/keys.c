/****************************************************************************
 * boot/nuttx/src/keys.c
 *
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 *
 ****************************************************************************/

/****************************************************************************
 * Included Files
 ****************************************************************************/

#include <nuttx/config.h>

#include <bootutil/sign_key.h>

#include "mcuboot_config/mcuboot_config.h"

/****************************************************************************
 * Public Data
 ****************************************************************************/

#ifdef MCUBOOT_SIGN_EC256

/* The keys come from the file of CONFIG_MCUBOOT_SIGNATURE_KEY_FILE, written
 * by "imgtool getpub -k <key.pem> -l c" (ecdsa_pub_key).  For a key
 * rotation the file may also define ecdsa_pub_key2 and ecdsa_pub_key2_len
 * (a second getpub output, renamed): an image signed with either key is
 * accepted, the KEYHASH TLV of the image picks the key.  Without it the
 * second entry is empty, and no key hash matches an empty key.
 */

extern const unsigned char ecdsa_pub_key[];
extern const unsigned int ecdsa_pub_key_len;

__attribute__((weak)) const unsigned char ecdsa_pub_key2[1];
__attribute__((weak)) const unsigned int ecdsa_pub_key2_len;

const struct bootutil_key bootutil_keys[] =
{
  {
    .key = ecdsa_pub_key,
    .len = &ecdsa_pub_key_len,
  },
  {
    .key = ecdsa_pub_key2,
    .len = &ecdsa_pub_key2_len,
  },
};

const int bootutil_key_cnt = sizeof(bootutil_keys) /
                             sizeof(bootutil_keys[0]);

#endif /* MCUBOOT_SIGN_EC256 */
