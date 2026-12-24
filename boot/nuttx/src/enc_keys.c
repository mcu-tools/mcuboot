/****************************************************************************
 * boot/nuttx/src/enc_keys.c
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

#ifdef MCUBOOT_ENCRYPT_EC256

/* The private key comes from the file of CONFIG_MCUBOOT_ENCRYPT_KEY_FILE,
 * written by "imgtool getpriv --minimal -k <key.pem>".  encrypted.c finds it
 * through boot_enc_retrieve_private_key().
 */

extern const unsigned char enc_priv_key[];
extern const unsigned int enc_priv_key_len;

const struct bootutil_key bootutil_enc_key =
{
  .key = enc_priv_key,
  .len = &enc_priv_key_len,
};

#endif /* MCUBOOT_ENCRYPT_EC256 */
