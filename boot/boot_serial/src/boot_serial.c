/*
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *  http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 */
#include <assert.h>
#include <stddef.h>
#include <inttypes.h>
#include <ctype.h>
#include <stdio.h>
#include <errno.h>
#include <limits.h>

#include "sysflash/sysflash.h"

#include "bootutil/bootutil_log.h"

#ifdef __ZEPHYR__
#include <zephyr/sys/reboot.h>
#include <zephyr/sys/byteorder.h>
#include <zephyr/sys/__assert.h>
#include <zephyr/drivers/flash.h>
#include <zephyr/kernel.h>
#include <zephyr/sys/crc.h>
#include <zephyr/sys/base64.h>
#include <hal/hal_flash.h>
#elif __ESPRESSIF__
#include <bootloader_utility.h>
#include <esp_rom_sys.h>
#include <esp_crc.h>
#include <endian.h>
#include <mbedtls/base64.h>
#else
#include <bsp/bsp.h>
#include <hal/hal_system.h>
#include <hal/hal_flash.h>
#include <os/endian.h>
#include <os/os_cputime.h>
#include <crc/crc16.h>
#include <base64/base64.h>
#endif /* __ZEPHYR__ */

#include <zcbor_decode.h>
#include <zcbor_encode.h>
#include "zcbor_bulk.h"

#include <flash_map_backend/flash_map_backend.h>
#include <os/os.h>
#include <os/os_malloc.h>

#include <bootutil/image.h>
#include <bootutil/bootutil.h>

#include "boot_serial/boot_serial.h"
#include "boot_serial_priv.h"
#include "mcuboot_config/mcuboot_config.h"
#include "../src/bootutil_priv.h"

#ifdef MCUBOOT_ENC_IMAGES
#include "boot_serial/boot_serial_encryption.h"
#endif

#if (defined(BOOT_SERIAL_IMG_GRP_IMAGE_STATE) && defined(MCUBOOT_DIRECT_XIP)) || \
    (defined(MCUBOOT_SERIAL_IMG_GRP_HASH) && (defined(MCUBOOT_DIRECT_XIP) || \
    defined(MCUBOOT_RAM_LOAD)))
#include "../bootutil/src/bootutil_loader.h"
#endif

#include "bootutil/boot_hooks.h"

BOOT_LOG_MODULE_DECLARE(mcuboot);

#if !(defined(MCUBOOT_SINGLE_APPLICATION_SLOT) || \
    defined(MCUBOOT_FIRMWARE_LOADER) ||           \
    defined(MCUBOOT_SINGLE_APPLICATION_SLOT_RAM_LOAD))
#define BOOT_IMAGE_HAS_STATUS_FIELDS
#endif

#ifndef ARRAY_SIZE
#define ARRAY_SIZE ZCBOR_ARRAY_SIZE
#endif

#if defined(MCUBOOT_SHA512)
    #define IMAGE_HASH_SIZE (64)
    #define IMAGE_SHA_TLV   IMAGE_TLV_SHA512
#elif defined(MCUBOOT_SIGN_EC384)
    #define IMAGE_HASH_SIZE (48)
    #define IMAGE_SHA_TLV   IMAGE_TLV_SHA384
#else
    #define IMAGE_HASH_SIZE (32)
    #define IMAGE_SHA_TLV   IMAGE_TLV_SHA256
#endif

#ifndef MCUBOOT_SERIAL_MAX_RECEIVE_SIZE
#define MCUBOOT_SERIAL_MAX_RECEIVE_SIZE 512
#endif

#ifdef MCUBOOT_SERIAL_IMG_GRP_IMAGE_STATE
#define BOOT_SERIAL_IMAGE_STATE_SIZE_MAX 48
#else
#define BOOT_SERIAL_IMAGE_STATE_SIZE_MAX 0
#endif
#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
/*
 * The image list carries a hash for each slot, each with its "hash" key
 * (5 bytes) and byte string head (2 bytes).
 */
#define BOOT_SERIAL_HASH_SIZE_MAX ((IMAGE_HASH_SIZE + 7) * BOOT_NUM_SLOTS)
#else
#define BOOT_SERIAL_HASH_SIZE_MAX 0
#endif
#ifdef MCUBOOT_SERIAL_IMG_GRP_SLOT_INFO
#define BOOT_SERIAL_SLOT_INFO_SIZE_MAX 164
#else
#define BOOT_SERIAL_SLOT_INFO_SIZE_MAX 0
#endif

#if (128 + BOOT_SERIAL_IMAGE_STATE_SIZE_MAX + BOOT_SERIAL_HASH_SIZE_MAX) > \
    BOOT_SERIAL_SLOT_INFO_SIZE_MAX
#define BOOT_SERIAL_MAX_MESSAGE_SIZE (128 + BOOT_SERIAL_IMAGE_STATE_SIZE_MAX + \
        BOOT_SERIAL_HASH_SIZE_MAX)
#else
#define BOOT_SERIAL_MAX_MESSAGE_SIZE BOOT_SERIAL_SLOT_INFO_SIZE_MAX
#endif

#define BOOT_SERIAL_OUT_MAX     (BOOT_SERIAL_MAX_MESSAGE_SIZE * BOOT_IMAGE_NUMBER)

#define BOOT_SERIAL_FRAME_MTU   124 /* 127 - pkt start (2 bytes) and stop (1 byte) */

/* Number of estimated CBOR elements for responses */
#define CBOR_ENTRIES_SLOT_INFO_IMAGE_MAP 4
#define CBOR_ENTRIES_SLOT_INFO_SLOTS_MAP 3

#ifdef __ZEPHYR__
/* base64 lib encodes data to null-terminated string */
#define BASE64_ENCODE_SIZE(in_size) ((((((in_size) - 1) / 3) * 4) + 4) + 1)

#define CRC16_INITIAL_CRC       0       /* what to seed crc16 with */
#define CRC_CITT_POLYMINAL 0x1021

#define ntohs(x) sys_be16_to_cpu(x)
#define htons(x) sys_cpu_to_be16(x)
#elif __ESPRESSIF__
#define BASE64_ENCODE_SIZE(in_size) ((((((in_size) - 1) / 3) * 4) + 4) + 1)
#define CRC16_INITIAL_CRC       0       /* what to seed crc16 with */

#define base64_decode mbedtls_base64_decode
#define base64_encode mbedtls_base64_encode
#endif

#if (BOOT_IMAGE_NUMBER > 1)
#define IMAGES_ITER(x) for ((x) = 0; (x) < BOOT_IMAGE_NUMBER; ++(x))
#else
#define IMAGES_ITER(x)
#endif

#define SWAP_USING_OFFSET_SECTOR_UPDATE_BEGIN 1
#define BOOT_DIRECT_UPLOAD_SECONDARY_SLOT_ID_REMAINDER 0

static char in_buf[MCUBOOT_SERIAL_MAX_RECEIVE_SIZE + 1];
#ifndef MCUBOOT_SERIAL_RAW_PROTOCOL
static char dec_buf[MCUBOOT_SERIAL_MAX_RECEIVE_SIZE + 1];
#endif
const struct boot_uart_funcs *boot_uf;
static struct nmgr_hdr *bs_hdr;
static bool bs_entry;

#ifdef MCUBOOT_SERIAL_INACTIVITY_TIMEOUT
/* Restart value and progress flags for the inactivity countdown, at file
 * scope because the command handler observes progress, not the read loop.
 */
static int bs_rearm_ms;
static bool bs_rearm_pending;
static bool bs_rearm_seen;
#endif

static char bs_obuf[BOOT_SERIAL_OUT_MAX];

static void boot_serial_output(void);
static void bs_rc_rsp(int rc_code);

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
#ifdef MCUBOOT_SWAP_USING_OFFSET
static int boot_serial_get_hash(const struct image_header *hdr,
                                const struct flash_area *fap, uint8_t *hash, uint32_t start_off);
#else
static int boot_serial_get_hash(const struct image_header *hdr,
                                const struct flash_area *fap, uint8_t *hash);
#endif
#endif

#ifdef ZCBOR_CANONICAL
/* Allow 3 extra states for backup states for all commands */
#define CBOR_EXTRA_STATES 3
#else
#define CBOR_EXTRA_STATES 0
#endif

static zcbor_state_t cbor_state[2 + CBOR_EXTRA_STATES];

void reset_cbor_state(void)
{
    zcbor_new_encode_state(cbor_state, ARRAY_SIZE(cbor_state), (uint8_t *)bs_obuf,
                           sizeof(bs_obuf), 0);
}

/**
 * Function that processes MGMT_GROUP_ID_PERUSER mcumgr group and may be
 * used to process any groups that have not been processed by generic boot
 * serial implementation.
 *
 * @param[in] hdr -- the decoded header of mcumgr message;
 * @param[in] buffer -- buffer with first mcumgr message;
 * @param[in] len -- length of of data in buffer;
 * @param[out] *cs -- object with encoded response.
 *
 * @return 0 on success; non-0 error code otherwise.
 */
extern int bs_peruser_system_specific(const struct nmgr_hdr *hdr,
                                      const char *buffer,
                                      int len, zcbor_state_t *cs);

#define zcbor_tstr_put_lit_cast(state, string) \
	zcbor_tstr_encode_ptr(state, (char *)string, sizeof(string) - 1)

#ifndef MCUBOOT_USE_SNPRINTF
/*
 * Convert version into string without use of snprintf().
 */
static int
u32toa(char *tgt, uint32_t val)
{
    char *dst;
    uint32_t d = 1;
    uint32_t dgt;
    int n = 0;

    dst = tgt;
    while (val / d >= 10) {
        d *= 10;
    }
    while (d) {
        dgt = val / d;
        val %= d;
        d /= 10;
        if (n || dgt > 0 || d == 0) {
            *dst++ = dgt + '0';
            ++n;
        }
    }
    *dst = '\0';

    return dst - tgt;
}

/*
 * dst has to be able to fit "255.255.65535.4294967295" (25 characters).
 */
static void
bs_list_img_ver(char *dst, int maxlen, struct image_version *ver)
{
    int off;

    off = u32toa(dst, ver->iv_major);
    dst[off++] = '.';
    off += u32toa(dst + off, ver->iv_minor);
    dst[off++] = '.';
    off += u32toa(dst + off, ver->iv_revision);

    if (ver->iv_build_num != 0) {
        dst[off++] = '.';
        off += u32toa(dst + off, ver->iv_build_num);
    }
}
#else
/*
 * dst has to be able to fit "255.255.65535.4294967295" (25 characters).
 */
static void
bs_list_img_ver(char *dst, int maxlen, struct image_version *ver)
{
   int len;

   len = snprintf(dst, maxlen, "%hu.%hu.%hu", (uint16_t)ver->iv_major,
                  (uint16_t)ver->iv_minor, ver->iv_revision);

   if (ver->iv_build_num != 0 && len > 0 && len < maxlen) {
      snprintf(&dst[len], (maxlen - len), ".%" PRIu32, ver->iv_build_num);
   }
}
#endif /* !MCUBOOT_USE_SNPRINTF */

/*
 * List images.
 */
static void
bs_list(struct boot_loader_state *state, char *buf, int len)
{
    struct image_header hdr;
    uint32_t slot;
    const struct flash_area *fap;
    uint8_t image_index;
    bool ok;
#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
    uint8_t hash[IMAGE_HASH_SIZE];
#endif

    ok = zcbor_map_start_encode(cbor_state, 1) &&
         zcbor_tstr_put_lit_cast(cbor_state, "images") &&
         zcbor_list_start_encode(cbor_state, 5);

    if (!ok) {
        goto finish;
    }

    IMAGES_ITER(BOOT_CURR_IMG(state)) {
#if defined(MCUBOOT_SERIAL_IMG_GRP_IMAGE_STATE) || defined(MCUBOOT_SWAP_USING_OFFSET)
        int swap_status = boot_swap_type_multi(BOOT_CURR_IMG(state));
#endif
#if defined(MCUBOOT_DIRECT_XIP) || defined(MCUBOOT_RAM_LOAD)
        struct image_version image_versions[BOOT_NUM_SLOTS] = { 0x00 };
#if defined(MCUBOOT_DIRECT_XIP_REVERT) || defined(MCUBOOT_RAM_LOAD_REVERT)
        struct boot_swap_state image_swap_states[BOOT_NUM_SLOTS] = { 0x00 };
        uint8_t inactive_slot;
#endif
        uint8_t active_slot;
#endif
        image_index = BOOT_CURR_IMG(state);
        (void) image_index; /* Might be unused depending on the configuration */

#if defined(MCUBOOT_DIRECT_XIP) || defined(MCUBOOT_RAM_LOAD)
        for (slot = 0; slot < BOOT_NUM_SLOTS; slot++) {
            FIH_DECLARE(fih_rc, FIH_FAILURE);
            int rc;
            uint8_t tmpbuf[64];

            fap = BOOT_IMG_AREA(state, slot);
            if (fap == NULL) {
                continue;
            }

            rc = BOOT_HOOK_CALL(boot_read_image_header_hook,
                                BOOT_HOOK_REGULAR, image_index, slot, &hdr);
            if (rc == BOOT_HOOK_REGULAR)
            {
                rc = flash_area_read(fap, 0, &hdr, sizeof(hdr));
            }

            if (rc == 0 && hdr.ih_magic == IMAGE_MAGIC)
            {
                BOOT_HOOK_CALL_FIH(boot_image_check_hook,
                                   FIH_BOOT_HOOK_REGULAR,
                                   fih_rc, image_index, slot);
                if (FIH_EQ(fih_rc, FIH_BOOT_HOOK_REGULAR))
                {
#if defined(MCUBOOT_ENC_IMAGES)
                    if (IS_ENCRYPTED(&hdr) && MUST_DECRYPT(fap, image_index, &hdr)) {
                        FIH_CALL(boot_image_validate_encrypted, fih_rc, state, fap,
                                 &hdr, tmpbuf, sizeof(tmpbuf));
                    } else {
                        if (IS_ENCRYPTED(&hdr)) {
                            /*
                             * There is an image present which has an encrypted flag set but is
                             * not encrypted, therefore remove the flag from the header and run a
                             * normal image validation on it.
                             */
                            hdr.ih_flags &= ~ENCRYPTIONFLAGS;
                        }
#endif
                        FIH_CALL(bootutil_img_validate, fih_rc, state, &hdr,
                                 fap, tmpbuf, sizeof(tmpbuf), NULL, 0, NULL);
#if defined(MCUBOOT_ENC_IMAGES)
                    }
#endif
                }
            }

            if (FIH_NOT_EQ(fih_rc, FIH_SUCCESS)) {
                continue;
            }

#if defined(MCUBOOT_DIRECT_XIP_REVERT) || defined(MCUBOOT_RAM_LOAD_REVERT)
            rc = boot_read_swap_state(fap, &image_swap_states[slot]);
#endif

            memcpy(&image_versions[slot], &hdr.ih_ver, sizeof(struct image_version));
        }

        active_slot = (boot_compare_version(&image_versions[BOOT_SLOT_PRIMARY],
                       &image_versions[BOOT_SLOT_SECONDARY]) < 0 ? BOOT_SLOT_SECONDARY :
                                                                   BOOT_SLOT_PRIMARY);

#if defined(MCUBOOT_DIRECT_XIP_REVERT) || defined(MCUBOOT_RAM_LOAD_REVERT)
        inactive_slot = (active_slot == BOOT_SLOT_SECONDARY ? BOOT_SLOT_PRIMARY :
                                                              BOOT_SLOT_SECONDARY);
#endif
#endif

        for (slot = 0; slot < BOOT_NUM_SLOTS; slot++) {
            FIH_DECLARE(fih_rc, FIH_FAILURE);
            int rc;
            uint8_t tmpbuf[64];

#ifdef MCUBOOT_SERIAL_IMG_GRP_IMAGE_STATE
            bool confirmed = false;
            bool pending = false;
            bool permanent = false;
#endif

#ifdef MCUBOOT_SWAP_USING_OFFSET
            uint32_t start_off = 0;
#endif

            fap = BOOT_IMG_AREA(state, slot);
            if (fap == NULL) {
                continue;
            }

#ifdef MCUBOOT_SWAP_USING_OFFSET
            if (slot == BOOT_SLOT_SECONDARY && swap_status != BOOT_SWAP_TYPE_REVERT) {
                start_off = boot_img_sector_size(state, slot, 0);
                state->secondary_offset[image_index] = start_off;
            }
#endif

            rc = BOOT_HOOK_CALL(boot_read_image_header_hook,
                                BOOT_HOOK_REGULAR, image_index, slot, &hdr);
            if (rc == BOOT_HOOK_REGULAR)
            {
#ifdef MCUBOOT_SWAP_USING_OFFSET
                rc = flash_area_read(fap, start_off, &hdr, sizeof(hdr));
#else
                rc = flash_area_read(fap, 0, &hdr, sizeof(hdr));
#endif
            }

            if (rc == 0 && hdr.ih_magic == IMAGE_MAGIC)
            {
                BOOT_HOOK_CALL_FIH(boot_image_check_hook,
                                   FIH_BOOT_HOOK_REGULAR,
                                   fih_rc, image_index, slot);
                if (FIH_EQ(fih_rc, FIH_BOOT_HOOK_REGULAR))
                {
#if defined(MCUBOOT_ENC_IMAGES)
#if !defined(MCUBOOT_SINGLE_APPLICATION_SLOT)
                    if (IS_ENCRYPTED(&hdr) && MUST_DECRYPT(fap, image_index, &hdr)) {
                        FIH_CALL(boot_image_validate_encrypted, fih_rc, state, fap,
                                 &hdr, tmpbuf, sizeof(tmpbuf));
                    } else {
#endif
                        if (IS_ENCRYPTED(&hdr)) {
                            /*
                             * There is an image present which has an encrypted flag set but is
                             * not encrypted, therefore remove the flag from the header and run a
                             * normal image validation on it.
                             */
                            hdr.ih_flags &= ~ENCRYPTIONFLAGS;
                        }
#endif
                        FIH_CALL(bootutil_img_validate, fih_rc, state, &hdr,
                                 fap, tmpbuf, sizeof(tmpbuf), NULL, 0, NULL);
#if defined(MCUBOOT_ENC_IMAGES) && !defined(MCUBOOT_SINGLE_APPLICATION_SLOT)
                    }
#endif
                }
            }

            if (FIH_NOT_EQ(fih_rc, FIH_SUCCESS)) {
                continue;
            }

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
            /* Retrieve hash of image for identification */
#ifdef MCUBOOT_SWAP_USING_OFFSET
            rc = boot_serial_get_hash(&hdr, fap, hash, start_off);
#else
            rc = boot_serial_get_hash(&hdr, fap, hash);
#endif
#endif

            ok = zcbor_map_start_encode(cbor_state, 20);

#if (BOOT_IMAGE_NUMBER > 1)
            ok = ok && zcbor_tstr_put_lit_cast(cbor_state, "image") &&
                 zcbor_uint32_put(cbor_state, image_index);
#endif

            if (!ok) {
                goto finish;
            }

#ifdef MCUBOOT_SERIAL_IMG_GRP_IMAGE_STATE
#if (defined(MCUBOOT_DIRECT_XIP) && !defined(MCUBOOT_DIRECT_XIP_REVERT)) || \
    (defined(MCUBOOT_RAM_LOAD) && !defined(MCUBOOT_RAM_LOAD_REVERT))
            if (slot == active_slot)
            {
                confirmed = true;
            }
#elif defined(MCUBOOT_DIRECT_XIP_REVERT) || defined(MCUBOOT_RAM_LOAD_REVERT)
            if (image_swap_states[active_slot].magic == BOOT_MAGIC_GOOD) {
                if (image_swap_states[active_slot].image_ok == BOOT_FLAG_SET) {
                    if (slot == active_slot) {
                        confirmed = true;
                    }
                } else if (image_swap_states[active_slot].copy_done == BOOT_FLAG_SET) {
                    if (slot == inactive_slot) {
                        confirmed = true;
                    }
                } else {
                    if (slot == active_slot) {
                        pending = true;
                    } else {
                        confirmed = true;
                    }
                }
            } else if (image_swap_states[inactive_slot].magic == BOOT_MAGIC_GOOD) {
                if (image_swap_states[inactive_slot].image_ok == BOOT_FLAG_SET) {
                    if (slot == inactive_slot) {
                        confirmed = true;
                    }
                }
            }
#else
            if (swap_status == BOOT_SWAP_TYPE_NONE) {
                if (slot == BOOT_SLOT_PRIMARY) {
                    confirmed = true;
                }
            } else if (swap_status == BOOT_SWAP_TYPE_TEST) {
                if (slot == BOOT_SLOT_PRIMARY) {
                    confirmed = true;
                } else {
                    pending = true;
                }
            } else if (swap_status == BOOT_SWAP_TYPE_PERM) {
                if (slot == BOOT_SLOT_PRIMARY) {
                    confirmed = true;
                } else {
                    pending = true;
                    permanent = true;
                }
            } else if (swap_status == BOOT_SWAP_TYPE_REVERT) {
                if (slot == BOOT_SLOT_PRIMARY) {
                } else {
                    confirmed = true;
                }
            }
#endif

            if (!(hdr.ih_flags & IMAGE_F_NON_BOOTABLE)) {
                ok = zcbor_tstr_put_lit_cast(cbor_state, "bootable") &&
                     zcbor_bool_put(cbor_state, true);

                if (!ok) {
                    goto finish;
                }
            }

            if (confirmed) {
                ok = zcbor_tstr_put_lit_cast(cbor_state, "confirmed") &&
                     zcbor_bool_put(cbor_state, true);

                if (!ok) {
                    goto finish;
                }
            }

            if (pending) {
                ok = zcbor_tstr_put_lit_cast(cbor_state, "pending") &&
                     zcbor_bool_put(cbor_state, true);

                if (!ok) {
                    goto finish;
                }
            }

            if (permanent) {
                ok = zcbor_tstr_put_lit_cast(cbor_state, "permanent") &&
                     zcbor_bool_put(cbor_state, true);

                if (!ok) {
                    goto finish;
                }
            }
#endif

            ok = zcbor_tstr_put_lit_cast(cbor_state, "slot") &&
                 zcbor_uint32_put(cbor_state, slot);

            if (!ok) {
                goto finish;
            }

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
            if (rc == 0) {
                ok = zcbor_tstr_put_lit_cast(cbor_state, "hash") &&
                     zcbor_bstr_encode_ptr(cbor_state, hash, sizeof(hash));

                if (!ok) {
                    goto finish;
                }
            }
#endif

            bs_list_img_ver((char *)tmpbuf, sizeof(tmpbuf), &hdr.ih_ver);

            ok = zcbor_tstr_put_lit_cast(cbor_state, "version") &&
                 zcbor_tstr_encode_ptr(cbor_state, (char *)tmpbuf,
                                       strlen((char *)tmpbuf)) &&
                 zcbor_map_end_encode(cbor_state, 20);

            if (!ok) {
                goto finish;
            }
        }
    }

    ok = zcbor_list_end_encode(cbor_state, 5) &&
         zcbor_map_end_encode(cbor_state, 1);

finish:
    if (ok) {
        boot_serial_output();
    } else {
        reset_cbor_state();
        bs_rc_rsp(MGMT_ERR_ENOMEM);
    }
}

#if defined(MCUBOOT_SERIAL_IMG_GRP_IMAGE_STATE) && (!defined(MCUBOOT_DIRECT_XIP) || \
    defined(MCUBOOT_DIRECT_XIP_REVERT)) && (!defined(MCUBOOT_RAM_LOAD) || \
    defined(MCUBOOT_RAM_LOAD_REVERT))
/*
 * Set image state.
 */
static void
bs_set(struct boot_loader_state *state, char *buf, int len)
{
    /*
     * Expected data format.
     * {
     *   "confirm":<true for confirm, false for test>
     *   "hash":<hash of image (OPTIONAL for single image only)>
     * }
     */
    uint32_t slot = 0;
    bool active_slot = false;
    uint8_t image_index = 0;
    size_t decoded = 0;
    uint8_t hash[IMAGE_HASH_SIZE];
    bool confirm = false;
    struct zcbor_string img_hash = { 0 };
    bool ok;
    int rc;

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
    bool found = false;
#endif

    zcbor_state_t zsd[4 + CBOR_EXTRA_STATES];
    zcbor_new_decode_state(zsd, ARRAY_SIZE(zsd), (uint8_t *)buf, len, 1, NULL, 0);

    struct zcbor_map_decode_key_val image_set_state_decode[] = {
        ZCBOR_MAP_DECODE_KEY_DECODER("confirm", zcbor_bool_decode, &confirm),
#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
        ZCBOR_MAP_DECODE_KEY_DECODER("hash", zcbor_bstr_decode, &img_hash),
#endif
    };

    ok = zcbor_map_decode_bulk(zsd, image_set_state_decode, ARRAY_SIZE(image_set_state_decode),
                               &decoded) == 0;

    if (!ok) {
        rc = MGMT_ERR_EINVAL;
        goto out;
    }

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
    if ((img_hash.len != sizeof(hash) && img_hash.len != 0) ||
        (img_hash.len == 0 && BOOT_IMAGE_NUMBER > 1)) {
        /* Hash is required and was not provided or is invalid size */
        rc = MGMT_ERR_EINVAL;
        goto out;
    }

    if (img_hash.len != 0) {
        IMAGES_ITER(BOOT_CURR_IMG(state)) {
#if defined(MCUBOOT_SWAP_USING_OFFSET) || defined(MCUBOOT_SWAP_USING_MOVE) || \
    defined(MCUBOOT_SWAP_USING_SCRATCH) || defined(MCUBOOT_OVERWRITE_ONLY)
            int swap_status = boot_swap_type_multi(BOOT_CURR_IMG(state));
#endif

            image_index = BOOT_CURR_IMG(state);
            (void) image_index; /* Might be unused depending on the configuration */

            for (slot = 0; slot < BOOT_NUM_SLOTS; slot++) {
                struct image_header hdr;
                const struct flash_area *fap;
                uint8_t tmpbuf[64];

#ifdef MCUBOOT_SWAP_USING_OFFSET
                uint32_t start_off = 0;
#endif

                fap = BOOT_IMG_AREA(state, slot);
                if (fap == NULL) {
                    continue;
                }

#ifdef MCUBOOT_SWAP_USING_OFFSET
                if (slot == BOOT_SLOT_SECONDARY && swap_status != BOOT_SWAP_TYPE_REVERT) {
                    start_off = boot_img_sector_size(state, slot, 0);
                    state->secondary_offset[image_index] = start_off;
                }
#endif

                rc = BOOT_HOOK_CALL(boot_read_image_header_hook,
                                    BOOT_HOOK_REGULAR, image_index, slot, &hdr);
                if (rc == BOOT_HOOK_REGULAR)
                {
#ifdef MCUBOOT_SWAP_USING_OFFSET
                    rc = flash_area_read(fap, start_off, &hdr, sizeof(hdr));
#else
                    rc = flash_area_read(fap, 0, &hdr, sizeof(hdr));
#endif
                }

                if (rc == 0 && hdr.ih_magic == IMAGE_MAGIC)
                {
                    FIH_DECLARE(fih_rc, FIH_FAILURE);

                    BOOT_HOOK_CALL_FIH(boot_image_check_hook,
                                       FIH_BOOT_HOOK_REGULAR,
                                       fih_rc, image_index, slot);
                    if (FIH_EQ(fih_rc, FIH_BOOT_HOOK_REGULAR))
                    {
#ifdef MCUBOOT_ENC_IMAGES
                        if (IS_ENCRYPTED(&hdr)) {
                            FIH_CALL(boot_image_validate_encrypted, fih_rc, state, fap,
                                     &hdr, tmpbuf, sizeof(tmpbuf));
                        } else {
#endif
                            FIH_CALL(bootutil_img_validate, fih_rc, state, &hdr,
                                     fap, tmpbuf, sizeof(tmpbuf), NULL, 0, NULL);
#ifdef MCUBOOT_ENC_IMAGES
                        }
#endif
                    }

                    if (FIH_NOT_EQ(fih_rc, FIH_SUCCESS)) {
                        continue;
                    }
                }

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
                /* Retrieve hash of image for identification */
#ifdef MCUBOOT_SWAP_USING_OFFSET
                rc = boot_serial_get_hash(&hdr, fap, hash, start_off);
#else
                rc = boot_serial_get_hash(&hdr, fap, hash);
#endif
#endif
                if (rc == 0 && memcmp(hash, img_hash.value, sizeof(hash)) == 0) {
                    /* Hash matches, set this slot for test or confirmation */
#if defined(MCUBOOT_SWAP_USING_OFFSET) || defined(MCUBOOT_SWAP_USING_MOVE) || \
    defined(MCUBOOT_SWAP_USING_SCRATCH) || defined(MCUBOOT_OVERWRITE_ONLY)
                    if (slot == BOOT_SLOT_PRIMARY && !confirm) {
                        BOOT_LOG_ERR("Cannot mark primary image for test");
                        rc = MGMT_ERR_EINVAL;
                        goto out;
                    }

                    if (swap_status == BOOT_SWAP_TYPE_TEST || swap_status == BOOT_SWAP_TYPE_PERM)
                    {
                        /* Once a pending operation is set, it cannot be changed */
                        rc = MGMT_ERR_EBADSTATE;
                        goto out;
                    }
                    else if (swap_status == BOOT_SWAP_TYPE_REVERT && slot == BOOT_SLOT_SECONDARY)
                    {
                        /*
                         * Since the image is going to be reverted on next boot, it cannot be
                         * confirmed
                         */
                        rc = MGMT_ERR_EBADSTATE;
                        goto out;
                    }
                    else if (swap_status == BOOT_SWAP_TYPE_REVERT && !confirm)
                    {
                        rc = MGMT_ERR_EBADSTATE;
                        goto out;
                    }

                    if (swap_status == BOOT_SWAP_TYPE_TEST || swap_status == BOOT_SWAP_TYPE_PERM)
                    {
                        active_slot = (slot == BOOT_SLOT_SECONDARY ? true : false);
                    }
                    else
                    {
                        active_slot = (slot == BOOT_SLOT_PRIMARY ? true : false);
                    }
#endif
#if defined(MCUBOOT_DIRECT_XIP_REVERT) || defined(MCUBOOT_RAM_LOAD_REVERT)
                    struct image_version image_versions[BOOT_NUM_SLOTS] = { 0x00 };
                    struct boot_swap_state image_swap_state = { 0x00 };
                    uint8_t active_slot;
                    uint8_t other_slot = (slot == BOOT_SLOT_SECONDARY ? BOOT_SLOT_PRIMARY :
                                                                        BOOT_SLOT_SECONDARY);
                    FIH_DECLARE(fih_rc, FIH_FAILURE);

                    memcpy(&image_versions[slot], &hdr.ih_ver, sizeof(struct image_version));

                    fap = BOOT_IMG_AREA(state, other_slot);
                    if (fap == NULL) {
                        active_slot = slot;
                        goto check_slot;
                    }

                    rc = BOOT_HOOK_CALL(boot_read_image_header_hook,
                                        BOOT_HOOK_REGULAR, image_index, other_slot, &hdr);
                    if (rc == BOOT_HOOK_REGULAR)
                    {
                        rc = flash_area_read(fap, 0, &hdr, sizeof(hdr));
                    }

                    if (rc == 0 && hdr.ih_magic == IMAGE_MAGIC)
                    {
                        BOOT_HOOK_CALL_FIH(boot_image_check_hook,
                                           FIH_BOOT_HOOK_REGULAR,
                                           fih_rc, image_index, other_slot);
                        if (FIH_EQ(fih_rc, FIH_BOOT_HOOK_REGULAR))
                        {
#if defined(MCUBOOT_ENC_IMAGES)
                            if (IS_ENCRYPTED(&hdr) && MUST_DECRYPT(fap, image_index, &hdr)) {
                                FIH_CALL(boot_image_validate_encrypted, fih_rc, state, fap,
                                         &hdr, tmpbuf, sizeof(tmpbuf));
                            } else {
                                if (IS_ENCRYPTED(&hdr)) {
                                    /*
                                     * There is an image present which has an encrypted flag set but
                                     * is not encrypted, therefore remove the flag from the header
                                     * and run a normal image validation on it.
                                     */
                                    hdr.ih_flags &= ~ENCRYPTIONFLAGS;
                                }
#endif
                                FIH_CALL(bootutil_img_validate, fih_rc, state, &hdr,
                                         fap, tmpbuf, sizeof(tmpbuf), NULL, 0, NULL);
#if defined(MCUBOOT_ENC_IMAGES)
                            }
#endif
                        }
                    }

                    if (FIH_NOT_EQ(fih_rc, FIH_SUCCESS)) {
                        active_slot = slot;
                        goto check_slot;
                    }

                    memcpy(&image_versions[other_slot], &hdr.ih_ver, sizeof(struct image_version));
                    active_slot = (boot_compare_version(&image_versions[BOOT_SLOT_PRIMARY],
                                   &image_versions[BOOT_SLOT_SECONDARY]) < 0 ?
                                   BOOT_SLOT_SECONDARY : BOOT_SLOT_PRIMARY);

check_slot:
                    if (slot != active_slot) {
                        BOOT_LOG_ERR("Highest version slot is not being set as active");
                        rc = MGMT_ERR_EBADSTATE;
                        goto out;
                    }

                    fap = BOOT_IMG_AREA(state, slot);
                    rc = boot_read_swap_state(fap, &image_swap_state);

                    if (image_swap_state.magic == BOOT_MAGIC_GOOD) {
                        if (image_swap_state.image_ok == BOOT_FLAG_SET) {
                            rc = MGMT_ERR_EBADSTATE;
                            goto out;
                        } else if (image_swap_state.copy_done == BOOT_FLAG_SET && !confirm) {
                            rc = MGMT_ERR_EBADSTATE;
                            goto out;
                        }
                    }

                    /*
                     * Since we control the confirm flag ourselves, never specify that this is
                     * the active image
                     */
                    active_slot = 0;
#endif
                    found = true;
                    goto set_image_state;
                }
            }
        }

        if (!found) {
            /* Image was not found with specified hash */
            BOOT_LOG_ERR("Did not find image with specified hash");
            rc = MGMT_ERR_ENOENT;
            goto out;
        }
    }
#endif

set_image_state:
    rc = boot_set_next(BOOT_IMG_AREA(state, slot), active_slot, confirm);

out:
    if (rc == 0) {
        /* Success - return updated list of images */
        bs_list(state, buf, len);
    } else {
        /* Error code, only return the error */
        zcbor_map_start_encode(cbor_state, 10);
        zcbor_tstr_put_lit_cast(cbor_state, "rc");
        zcbor_int32_put(cbor_state, rc);
        zcbor_map_end_encode(cbor_state, 10);

        boot_serial_output();
    }
}
#endif

/*
 * Send rc code only.
 */
static void
bs_rc_rsp(int rc_code)
{
    zcbor_map_start_encode(cbor_state, 10);
    zcbor_tstr_put_lit_cast(cbor_state, "rc");
    zcbor_int32_put(cbor_state, rc_code);
    zcbor_map_end_encode(cbor_state, 10);
    boot_serial_output();
}

static void
bs_list_set(uint8_t op, char *buf, int len)
{
    int rc;
    struct boot_loader_state *state;
    bool area_opened = false;

    state = boot_get_loader_state();
    boot_state_init(state);

    rc = boot_open_all_flash_areas(state);
    if (rc != 0) {
        BOOT_LOG_ERR("Failed to open flash areas: %d", rc);
        rc = MGMT_ERR_EUNKNOWN;
        goto out;
    }

    area_opened = true;

#if !defined(MCUBOOT_DIRECT_XIP) && !defined(MCUBOOT_RAM_LOAD)
    IMAGES_ITER(BOOT_CURR_IMG(state)) {
        rc = boot_read_sectors(state, NULL);
        if (rc != 0) {
            BOOT_LOG_ERR("Failed to read sectors: %d", rc);
            rc = MGMT_ERR_EUNKNOWN;
            goto out;
        }
    }
#endif

    if (op == NMGR_OP_READ) {
        bs_list(state, buf, len);
    } else {
#if defined(MCUBOOT_SERIAL_IMG_GRP_IMAGE_STATE) && (!defined(MCUBOOT_DIRECT_XIP) || \
    defined(MCUBOOT_DIRECT_XIP_REVERT)) && (!defined(MCUBOOT_RAM_LOAD) || \
    defined(MCUBOOT_RAM_LOAD_REVERT))
        bs_set(state, buf, len);
#else
        rc = MGMT_ERR_ENOTSUP;
#endif
    }

out:
    if (area_opened) {
        boot_close_all_flash_areas(state);
    }
    boot_state_clear(state);

    if (rc != 0) {
        bs_rc_rsp(rc);
    }

    reset_cbor_state();
}

#ifdef MCUBOOT_SERIAL_IMG_GRP_SLOT_INFO
static void
bs_slot_info(uint8_t op, char *buf, int len)
{
    uint32_t slot, area_id;
    const struct flash_area *fap;
    uint8_t image_index = 0;
    int rc;
    bool ok = true;
    const struct image_max_size *image_max_sizes;

    if (op != NMGR_OP_READ) {
        bs_rc_rsp(MGMT_ERR_ENOTSUP);
        return;
    }

    image_max_sizes = boot_get_max_app_size();

    ok = zcbor_map_start_encode(cbor_state, 1) &&
         zcbor_tstr_put_lit_cast(cbor_state, "images") &&
         zcbor_list_start_encode(cbor_state, MCUBOOT_IMAGE_NUMBER);
    if (!ok) {
        goto finish;
    }

    IMAGES_ITER(image_index) {
        for (slot = 0; slot < BOOT_NUM_SLOTS; slot++) {
            if (slot == 0) {
                ok = zcbor_map_start_encode(cbor_state, CBOR_ENTRIES_SLOT_INFO_IMAGE_MAP) &&
                     zcbor_tstr_put_lit(cbor_state, "image") &&
                     zcbor_uint32_put(cbor_state, (uint32_t)image_index) &&
                     zcbor_tstr_put_lit(cbor_state, "slots") &&
                     zcbor_list_start_encode(cbor_state, BOOT_NUM_SLOTS);

                if (!ok) {
                        goto finish;
                }
            }

            ok = zcbor_map_start_encode(cbor_state, CBOR_ENTRIES_SLOT_INFO_SLOTS_MAP) &&
                 zcbor_tstr_put_lit(cbor_state, "slot") &&
                 zcbor_uint32_put(cbor_state, slot);

            if (!ok) {
                goto finish;
            }

            area_id = flash_area_id_from_multi_image_slot(image_index, slot);
            rc = flash_area_open(area_id, &fap);

            if (rc) {
                ok = zcbor_tstr_put_lit(cbor_state, "rc") &&
                     zcbor_int32_put(cbor_state, rc) &&
                     zcbor_map_end_encode(cbor_state, CBOR_ENTRIES_SLOT_INFO_SLOTS_MAP);

                if (ok && slot == (BOOT_NUM_SLOTS - 1)) {
                    ok = zcbor_list_end_encode(cbor_state, BOOT_NUM_SLOTS) &&
                         zcbor_map_end_encode(cbor_state, CBOR_ENTRIES_SLOT_INFO_IMAGE_MAP);
                }
            } else {
                if (sizeof(fap->fa_size) == sizeof(uint64_t)) {
                    ok = zcbor_tstr_put_lit(cbor_state, "size") &&
                         zcbor_uint64_put(cbor_state, fap->fa_size);
                } else {
                    ok = zcbor_tstr_put_lit(cbor_state, "size") &&
                         zcbor_uint32_put(cbor_state, fap->fa_size);
                }

                if (!ok) {
                    flash_area_close(fap);
                    goto finish;
                }

                /*
                 * Check if we support uploading to this slot and if so, return the
                 * image ID
                 */
#if defined(MCUBOOT_SERIAL_DIRECT_IMAGE_UPLOAD)
                ok = zcbor_tstr_put_lit(cbor_state, "upload_image_id") &&
                     zcbor_uint32_put(cbor_state, (image_index * 2 + slot + 1));
#else
#if !defined(MCUBOOT_SINGLE_APPLICATION_SLOT)
                if (slot == BOOT_SLOT_PRIMARY) {
#endif
                    ok = zcbor_tstr_put_lit(cbor_state, "upload_image_id") &&
                         zcbor_uint32_put(cbor_state, image_index);
#if !defined(MCUBOOT_SINGLE_APPLICATION_SLOT)
                }
#endif
#endif

                flash_area_close(fap);

                if (!ok) {
                    goto finish;
                }

                ok = zcbor_map_end_encode(cbor_state, CBOR_ENTRIES_SLOT_INFO_SLOTS_MAP);

                if (!ok) {
                        goto finish;
                }

                if (slot == (BOOT_NUM_SLOTS - 1)) {
                    ok = zcbor_list_end_encode(cbor_state, BOOT_NUM_SLOTS);

                    if (!ok) {
                        goto finish;
                    }

                    if (image_max_sizes[image_index].calculated == true) {
                        ok = zcbor_tstr_put_lit(cbor_state, "max_image_size") &&
                             zcbor_uint32_put(cbor_state,
                                              image_max_sizes[image_index].max_size);

                        if (!ok) {
                            goto finish;
                        }
                    }

                    ok = zcbor_map_end_encode(cbor_state, CBOR_ENTRIES_SLOT_INFO_IMAGE_MAP);
                }
            }

            if (!ok) {
                goto finish;
            }
        }
    }

    ok = zcbor_list_end_encode(cbor_state, MCUBOOT_IMAGE_NUMBER) &&
         zcbor_map_end_encode(cbor_state, 1);

finish:
    if (ok) {
        boot_serial_output();
    } else {
        reset_cbor_state();
        bs_rc_rsp(MGMT_ERR_ENOMEM);
    }
}
#endif

#ifdef MCUBOOT_ERASE_PROGRESSIVELY
/** Erases range of flash, aligned to sector size
 *
 * Function will erase all sectors withing [start, end] range; it does not check
 * the @p start for alignment, and it will use @p end to find boundaries of las
 * sector to erase. Function returns offset of the first byte past the last
 * erased sector, so basically offset of next sector to be erased if needed.
 * The function is intended to be called iteratively with previously returned
 * offset as @p start.
 *
 * @param   start starting offset, aligned to sector offset;
 * @param   end ending offset, maybe anywhere within sector;
 *
 * @retval On success: offset of the first byte past last erased sector;
 *         On failure: -EINVAL.
 */
static off_t erase_range(const struct flash_area *fap, off_t start, off_t end)
{
    struct flash_sector sect;
    size_t size;
    int rc;

    if (end >= flash_area_get_size(fap)) {
        return -EINVAL;
    }

    if (end < start) {
        return start;
    }

    if (flash_area_get_sector(fap, end, &sect)) {
        return -EINVAL;
    }

    size = flash_sector_get_off(&sect) + flash_sector_get_size(&sect) - start;
    BOOT_LOG_DBG("Erasing range 0x%jx:0x%jx", (intmax_t)start,
		 (intmax_t)(start + size - 1));

    rc = boot_erase_region(fap, start, size, false);
    if (rc != 0) {
        BOOT_LOG_ERR("Error %d while erasing range", rc);
        return -EINVAL;
    }

    return start + size;
}
#endif

/*
 * Size of the buffer used to pad the last, unaligned, part of an upload to
 * the flash write alignment; this bounds the write alignment supported.
 */
#if defined(MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE) && MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE > 0
#define BOOT_SERIAL_TAIL_BUFFER_SIZE                            \
    (MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE > BOOT_MAX_ALIGN ?    \
     MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE : BOOT_MAX_ALIGN)
#else
#define BOOT_SERIAL_TAIL_BUFFER_SIZE BOOT_MAX_ALIGN
#endif

/*
 * Image upload request.
 */
static void
bs_upload(char *buf, int len)
{
    static size_t img_size;             /* Total image size, held for duration of upload */
    static uint32_t curr_off;           /* Expected current offset */
    const uint8_t *img_chunk = NULL;    /* Pointer to buffer with received image chunk */
    size_t img_chunk_len = 0;           /* Length of received image chunk */
    size_t img_chunk_off = SIZE_MAX;    /* Offset of image chunk within image  */
    size_t rem_bytes;                   /* Reminder bytes after aligning chunk write to
                                         * to flash alignment */
    size_t align;                       /* Write alignment of the target flash area */
    uint32_t img_num_tmp = UINT_MAX;    /* Temp variable for image number */
    static uint32_t img_num = 0;
    size_t img_size_tmp = SIZE_MAX;     /* Temp variable for image size */
    const struct flash_area *fap = NULL;
    int rc;
    struct zcbor_string img_chunk_data = { 0 };
    size_t decoded = 0;
    bool ok;
#ifdef MCUBOOT_ERASE_PROGRESSIVELY
    static off_t not_yet_erased = 0;    /* Offset of next byte to erase; writes to flash
                                         * are done in consecutive manner and erases are done
                                         * to allow currently received chunk to be written;
                                         * this state variable holds information where last
                                         * erase has stopped to let us know whether erase
                                         * is needed to be able to write current chunk.
                                         */
#ifdef BOOT_IMAGE_HAS_STATUS_FIELDS
    static struct flash_sector status_sector;
#endif
#endif /* MCUBOOT_ERASE_PROGRESSIVELY */
#ifdef MCUBOOT_SWAP_USING_OFFSET
    static uint32_t start_off = 0;
#endif

    zcbor_state_t zsd[4 + CBOR_EXTRA_STATES];
    zcbor_new_decode_state(zsd, ARRAY_SIZE(zsd), (uint8_t *)buf, len, 1, NULL, 0);

    struct zcbor_map_decode_key_val image_upload_decode[] = {
        ZCBOR_MAP_DECODE_KEY_DECODER("image", zcbor_uint32_decode, &img_num_tmp),
        ZCBOR_MAP_DECODE_KEY_DECODER("data", zcbor_bstr_decode, &img_chunk_data),
        ZCBOR_MAP_DECODE_KEY_DECODER("len", zcbor_size_decode, &img_size_tmp),
        ZCBOR_MAP_DECODE_KEY_DECODER("off", zcbor_size_decode, &img_chunk_off),
    };

    ok = zcbor_map_decode_bulk(zsd, image_upload_decode, ARRAY_SIZE(image_upload_decode),
                               &decoded) == 0;

    if (!ok) {
        goto out_invalid_data;
    }

    img_chunk = img_chunk_data.value;
    img_chunk_len = img_chunk_data.len;

    /*
     * Expected data format.
     * {
     *   "image":<image number in a multi-image set (OPTIONAL)>
     *   "data":<image data>
     *   "len":<image len>
     *   "off":<current offset of image data>
     * }
     */

    if (img_chunk_off == SIZE_MAX || img_chunk == NULL) {
        /*
         * Offset must be set in every block.
         */
        goto out_invalid_data;
    }

    /* Use image number only from packet with offset == 0. */
    if (img_chunk_off == 0) {
        if (img_num_tmp != UINT_MAX) {
            img_num = img_num_tmp;
        } else {
            img_num = 0;
        }
    }

#if !defined(MCUBOOT_SERIAL_DIRECT_IMAGE_UPLOAD)
    if (img_num >= BOOT_IMAGE_NUMBER) {
        rc = MGMT_ERR_ENOENT;
        goto out;
    }

    rc = flash_area_open(flash_area_id_from_multi_image_slot(img_num, 0), &fap);
#else
    rc = flash_area_open(flash_area_id_from_direct_image(img_num), &fap);
#endif
    if (rc) {
        rc = MGMT_ERR_EINVAL;
        goto out;
    }

    /* The last chunk is padded to the write alignment in a fixed size buffer */
    align = flash_area_align(fap);
    if (align == 0 || align > BOOT_SERIAL_TAIL_BUFFER_SIZE) {
        rc = MGMT_ERR_EINVAL;
        goto out;
    }

    if (img_chunk_off == 0) {
        /* Receiving chunk with 0 offset resets the upload state; this basically
         * means that upload has started from beginning.
         */
        const size_t area_size = flash_area_get_size(fap);

        curr_off = 0;
#if defined(MCUBOOT_ERASE_PROGRESSIVELY) && defined(BOOT_IMAGE_HAS_STATUS_FIELDS)
        /* Get trailer sector information; this is done early because inability to get
         * that sector information means that upload will not work anyway.
         * TODO: This is single occurrence issue, it should get detected during tests
         * and fixed otherwise you are deploying broken mcuboot.
         */
        if (flash_area_get_sector(fap, boot_status_off(fap), &status_sector)) {
            rc = MGMT_ERR_EUNKNOWN;
            BOOT_LOG_ERR("Unable to determine flash sector of the image trailer");
            goto out;
         }
#endif

#if defined(MCUBOOT_VALIDATE_PRIMARY_SLOT_ONCE)
        /* We are using swap state at end of flash area to store validation
         * result. Make sure the user cannot write it from an image to skip validation.
         */
        if (img_size_tmp > (area_size - BOOT_MAGIC_SZ)) {
            goto out_invalid_data;
        }
#else
        if (img_size_tmp > area_size) {
            goto out_invalid_data;
        }

#endif

#ifndef MCUBOOT_ERASE_PROGRESSIVELY
        /* Non-progressive erase erases entire image slot when first chunk of
         * an image is received.
         */
        rc = boot_erase_region(fap, 0, area_size, false);
        if (rc) {
            goto out_invalid_data;
        }
#else
        not_yet_erased = 0;
#endif

        /* Ensure that the boot status flags are erased to prevent stale flag reuse */
#ifndef MCUBOOT_ERASE_PROGRESSIVELY
        if (!device_requires_erase(fap)) {
            rc = boot_scramble_region(fap, boot_swap_info_off(fap),
                                      (flash_area_get_size(fap) - boot_swap_info_off(fap)), false);
            if (rc) {
                goto out_invalid_data;
            }
        }
#else
        rc = boot_scramble_region(fap, boot_swap_info_off(fap),
                                  (flash_area_get_size(fap) - boot_swap_info_off(fap)), false);
        if (rc) {
            goto out_invalid_data;
        }
#endif

        img_size = img_size_tmp;
        BOOT_LOG_INF("Upload started: %u bytes, image %u",
                     (unsigned int)img_size, (unsigned int)img_num);

#if defined(MCUBOOT_SWAP_USING_OFFSET) && defined(MCUBOOT_SERIAL_DIRECT_IMAGE_UPLOAD)
        if (img_num > 0 &&
            (img_num % BOOT_NUM_SLOTS) == BOOT_DIRECT_UPLOAD_SECONDARY_SLOT_ID_REMAINDER) {
#if defined(MCUBOOT_LOGICAL_SECTOR_SIZE) && MCUBOOT_LOGICAL_SECTOR_SIZE != 0
            /* The swap algorithms position slots by logical sectors, so the image
             * in the secondary slot starts one logical sector in; the physical
             * sector reported by the flash driver may be smaller.
             */
            start_off = MCUBOOT_LOGICAL_SECTOR_SIZE;
#else
            uint32_t num_sectors = SWAP_USING_OFFSET_SECTOR_UPDATE_BEGIN;
            struct flash_sector sector_data;

            rc = flash_area_get_sectors(fap->fa_id, &num_sectors, &sector_data);

            if ((rc != 0 && rc != -ENOMEM) ||
                num_sectors != SWAP_USING_OFFSET_SECTOR_UPDATE_BEGIN) {
                rc = MGMT_ERR_ENOENT;
                goto out;
            }

            start_off = sector_data.fs_size;
#endif
        } else {
            start_off = 0;
        }
#endif
    } else if (img_chunk_off != curr_off) {
        /* If received chunk offset does not match expected one jump, pretend
         * success and jump to out; out will respond to client with success
         * and request the expected offset, held by curr_off.
         */
        rc = 0;
        goto out;
    } else if (curr_off + img_chunk_len > img_size) {
        rc = MGMT_ERR_EINVAL;
        goto out;
    }

#ifdef MCUBOOT_ERASE_PROGRESSIVELY
    /* Progressive erase will erase enough flash, aligned to sector size,
     * as needed for the current chunk to be written.
     */
#ifdef MCUBOOT_SWAP_USING_OFFSET
    not_yet_erased = erase_range(fap, not_yet_erased,
                                 curr_off + img_chunk_len - 1 + start_off);
#else
    not_yet_erased = erase_range(fap, not_yet_erased,
                                 curr_off + img_chunk_len - 1);
#endif

    if (not_yet_erased < 0) {
        rc = MGMT_ERR_EINVAL;
        goto out;
    }
#endif

    /* Writes are aligned to flash write alignment, so may drop a few bytes
     * from the end of the buffer; we will request these bytes again with
     * new buffer by responding with request for offset after the last aligned
     * write.
     */
    rem_bytes = img_chunk_len % align;
    img_chunk_len -= rem_bytes;

    if (curr_off + img_chunk_len + rem_bytes < img_size) {
        rem_bytes = 0;
    }

    BOOT_LOG_DBG("Writing at 0x%x until 0x%x", curr_off, curr_off + (uint32_t)img_chunk_len);
    /* Write flash aligned chunk, note that img_chunk_len now holds aligned length */
#if defined(MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE) && MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE > 0
    if (align > 1 &&
        (((size_t)img_chunk) & (align - 1)) != 0) {
        /* Buffer address incompatible with write address, use buffer to write */
        size_t write_size = MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE;
        uint8_t wbs_aligned[MCUBOOT_SERIAL_UNALIGNED_BUFFER_SIZE];

        while (img_chunk_len >= align) {
            if (write_size > img_chunk_len) {
                write_size = img_chunk_len;
            }

            memset(wbs_aligned, flash_area_erased_val(fap), sizeof(wbs_aligned));
            memcpy(wbs_aligned, img_chunk, write_size);

#ifdef MCUBOOT_SWAP_USING_OFFSET
            rc = flash_area_write(fap, curr_off + start_off, wbs_aligned, write_size);
#else
            rc = flash_area_write(fap, curr_off, wbs_aligned, write_size);
#endif

            if (rc != 0) {
                goto out;
            }

            curr_off += write_size;
            img_chunk += write_size;
            img_chunk_len -= write_size;
        }
    } else {
#ifdef MCUBOOT_SWAP_USING_OFFSET
        rc = flash_area_write(fap, curr_off + start_off, img_chunk, img_chunk_len);
#else
        rc = flash_area_write(fap, curr_off, img_chunk, img_chunk_len);
#endif
    }
#else
#ifdef MCUBOOT_SWAP_USING_OFFSET
    rc = flash_area_write(fap, curr_off + start_off, img_chunk, img_chunk_len);
#else
    rc = flash_area_write(fap, curr_off, img_chunk, img_chunk_len);
#endif
#endif

    if (rc == 0 && rem_bytes) {
        /* Non-zero rem_bytes means that last chunk needs alignment; the aligned
         * part, in the img_chunk_len - rem_bytes count bytes, has already been
         * written by the above write, so we are left with the rem_bytes.
         */
        uint8_t wbs_aligned[BOOT_SERIAL_TAIL_BUFFER_SIZE];

        memset(wbs_aligned, flash_area_erased_val(fap), sizeof(wbs_aligned));
        memcpy(wbs_aligned, img_chunk + img_chunk_len, rem_bytes);

#ifdef MCUBOOT_SWAP_USING_OFFSET
        rc = flash_area_write(fap, curr_off + img_chunk_len + start_off, wbs_aligned,
                              align);
#else
        rc = flash_area_write(fap, curr_off + img_chunk_len, wbs_aligned,
                              align);
#endif
    }

    if (rc == 0) {
        curr_off += img_chunk_len + rem_bytes;
        if (curr_off == img_size) {
#if defined(MCUBOOT_ERASE_PROGRESSIVELY) && defined(BOOT_IMAGE_HAS_STATUS_FIELDS)
            /* Assure that sector for image trailer was erased. If the image
             * reached that sector, it was erased before the chunk was written
             * there: erasing it again would wipe the end of the image.
             */
            off_t start = flash_sector_get_off(&status_sector);

            if (start >= not_yet_erased && erase_range(fap, start, start) < 0) {
                rc = MGMT_ERR_EUNKNOWN;
                goto out;
            }
#endif
            rc = BOOT_HOOK_CALL(boot_serial_uploaded_hook, 0, img_num, fap,
                                img_size);
            if (rc) {
                BOOT_LOG_ERR("Error %d post upload hook", rc);
                goto out;
            }
            BOOT_LOG_INF("Upload complete: %u bytes, image %u",
                         (unsigned int)img_size, (unsigned int)img_num);
        }
    } else {
out_invalid_data:
        rc = MGMT_ERR_EINVAL;
    }

out:
    BOOT_LOG_DBG("RX: 0x%x", rc);
    zcbor_map_start_encode(cbor_state, 10);
    zcbor_tstr_put_lit_cast(cbor_state, "rc");
    zcbor_int32_put(cbor_state, rc);
    if (rc == 0) {
        zcbor_tstr_put_lit_cast(cbor_state, "off");
        zcbor_uint32_put(cbor_state, curr_off);
    }
    zcbor_map_end_encode(cbor_state, 10);

    boot_serial_output();

#ifdef MCUBOOT_ENC_IMAGES
    /* Last chunk received: decrypt the image in place if it is encrypted.
     * Without direct upload img_num always names a primary slot; with it, an
     * upload into a secondary slot is decrypted by the swap instead.
     */
    if (rc == 0 && fap != NULL && curr_off == img_size
#if defined(MCUBOOT_SERIAL_DIRECT_IMAGE_UPLOAD)
        && !(img_num > 0 &&
             (img_num % BOOT_NUM_SLOTS) == BOOT_DIRECT_UPLOAD_SECONDARY_SLOT_ID_REMAINDER)
#endif
       ) {
        rc = boot_handle_enc_fw(fap);
        if (rc != 0) {
            BOOT_LOG_ERR("Error %d decrypting uploaded image", rc);
        }
    }
#endif

    flash_area_close(fap);
}

#ifdef MCUBOOT_BOOT_MGMT_ECHO
static void
bs_echo(char *buf, int len)
{
    struct zcbor_string value = { 0 };
    struct zcbor_string key;
    bool ok;
    uint32_t rc = MGMT_ERR_EINVAL;

    zcbor_state_t zsd[4 + CBOR_EXTRA_STATES];
    zcbor_new_decode_state(zsd, ARRAY_SIZE(zsd), (uint8_t *)buf, len, 1, NULL, 0);

    if (!zcbor_map_start_decode(zsd)) {
        goto out;
    }

    do {
        ok = zcbor_tstr_decode(zsd, &key);

        if (ok) {
            if (key.len == 1 && *key.value == 'd') {
                ok = zcbor_tstr_decode(zsd, &value);
                break;
            }

            ok = zcbor_any_skip(zsd, NULL);
        }
    } while (ok);

    if (!ok || !zcbor_map_end_decode(zsd)) {
        goto out;
    }

    zcbor_map_start_encode(cbor_state, 10);
    zcbor_tstr_put_lit(cbor_state, "r");
    if (zcbor_tstr_encode(cbor_state, &value) && zcbor_map_end_encode(cbor_state, 10)) {
        boot_serial_output();
        return;
    } else {
        rc = MGMT_ERR_ENOMEM;
    }

out:
    reset_cbor_state();
    bs_rc_rsp(rc);
}
#endif

#ifdef MCUBOOT_BOOT_MGMT_MCUMGR_PARAMS
/*
 * Reports the SMP transport buffer parameters so that clients can negotiate
 * optimal serial fragmentation, mirroring the mcumgr OS group "MCUmgr
 * parameters" command provided by Zephyr's SMP server. The serial recovery
 * reassembles one command at a time into a single buffer, hence a buffer
 * count of 1. The line length is not reported; enabling this command requires
 * BOOT_MAX_LINE_INPUT_LEN to remain at the standard 128-byte fragment size.
 */
static void
bs_mcumgr_params(char *buf, int len)
{
    static const uint_fast32_t max_num = 2;
    bool ok = zcbor_map_start_encode(cbor_state, max_num) &&
              zcbor_tstr_put_lit_cast(cbor_state, "buf_size") &&
              zcbor_uint32_put(cbor_state, MCUBOOT_SERIAL_MAX_RECEIVE_SIZE) &&
              zcbor_tstr_put_lit_cast(cbor_state, "buf_count") &&
              zcbor_uint32_put(cbor_state, 1) &&
              zcbor_map_end_encode(cbor_state, max_num);

    if (ok) {
        boot_serial_output();
    } else {
        reset_cbor_state();
        bs_rc_rsp(MGMT_ERR_ENOMEM);
    }
}
#endif

/*
 * Reset, and (presumably) boot to newly uploaded image. Flush console
 * before restarting.
 */
static void
bs_reset(char *buf, int len)
{
    int rc = BOOT_HOOK_CALL(boot_reset_request_hook, 0, false);
    if (rc == BOOT_RESET_REQUEST_HOOK_BUSY) {
	rc = MGMT_ERR_EBUSY;
    } else {
        /* Currently whatever else is returned it is just converted
         * to 0/no error. Boot serial starts accepting "force" parameter
         * in command this needs to change.
         */
         rc = 0;
    }
    bs_rc_rsp(rc);

    if (rc == 0) {
        BOOT_LOG_INF("Reset requested via serial recovery");
#ifdef __ZEPHYR__
#ifdef CONFIG_MULTITHREADING
        k_sleep(K_MSEC(250));
#else
        k_busy_wait(250000);
#endif
        /* After the wait: LOG_PANIC while USB is still active overflows the UDC stack */
        ZEPHYR_BOOT_LOG_STOP();
        sys_reboot(SYS_REBOOT_COLD);
#elif __ESPRESSIF__
        esp_rom_delay_us(250000);
        bootloader_reset();
#else
        os_cputime_delay_usecs(250000);
        hal_system_reset();
#endif
    }
}

/*
 * Parse incoming line of input from console.
 * Expect newtmgr protocol with serial transport.
 */
void
boot_serial_input(char *buf, int len)
{
    struct nmgr_hdr *hdr;

    hdr = (struct nmgr_hdr *)buf;
    if (len < sizeof(*hdr) ||
      (hdr->nh_op != NMGR_OP_READ && hdr->nh_op != NMGR_OP_WRITE) ||
      (ntohs(hdr->nh_len) < len - sizeof(*hdr))) {
        return;
    }
    bs_hdr = hdr;
    hdr->nh_group = ntohs(hdr->nh_group);

    buf += sizeof(*hdr);
    len -= sizeof(*hdr);

    reset_cbor_state();

    /*
     * Limited support for commands.
     */
    if (hdr->nh_group == MGMT_GROUP_ID_IMAGE) {
        switch (hdr->nh_id) {
        case IMGMGR_NMGR_ID_STATE:
            bs_list_set(hdr->nh_op, buf, len);
            break;
        case IMGMGR_NMGR_ID_UPLOAD:
            bs_upload(buf, len);
            break;
#ifdef MCUBOOT_SERIAL_IMG_GRP_SLOT_INFO
        case IMGMGR_NMGR_ID_SLOT_INFO:
            bs_slot_info(hdr->nh_op, buf, len);
            break;
#endif
        default:
            bs_rc_rsp(MGMT_ERR_ENOTSUP);
            break;
        }
    } else if (hdr->nh_group == MGMT_GROUP_ID_DEFAULT) {
        switch (hdr->nh_id) {
#ifdef MCUBOOT_BOOT_MGMT_ECHO
        case NMGR_ID_ECHO:
            bs_echo(buf, len);
            break;
#endif
        case NMGR_ID_CONS_ECHO_CTRL:
            bs_rc_rsp(0);
            break;
        case NMGR_ID_RESET:
            bs_reset(buf, len);
            break;
#ifdef MCUBOOT_BOOT_MGMT_MCUMGR_PARAMS
        case NMGR_ID_MCUMGR_PARAMS:
            bs_mcumgr_params(buf, len);
            break;
#endif
        default:
            bs_rc_rsp(MGMT_ERR_ENOTSUP);
            break;
        }
    } else if (MCUBOOT_PERUSER_MGMT_GROUP_ENABLED == 1) {
        if (bs_peruser_system_specific(hdr, buf, len, cbor_state) == 0) {
            boot_serial_output();
        }
    } else {
        bs_rc_rsp(MGMT_ERR_ENOTSUP);
    }
#ifdef MCUBOOT_SERIAL_WAIT_FOR_DFU
#ifdef MCUBOOT_SERIAL_INACTIVITY_TIMEOUT
    if (bs_rearm_ms > 0) {
        /* Restart the countdown: the loop should end on silence, not on a
         * finished transfer.
         */
        bs_rearm_pending = true;
        bs_rearm_seen = true;
    } else
#endif
    {
        bs_entry = true;
    }
#endif
}

static void
boot_serial_output(void)
{
    char *data;
    int len;
#ifndef MCUBOOT_SERIAL_RAW_PROTOCOL
    int out;
    uint16_t crc;
    uint16_t totlen;
    char pkt_cont[2] = { SHELL_NLIP_DATA_START1, SHELL_NLIP_DATA_START2 };
    char pkt_start[2] = { SHELL_NLIP_PKT_START1, SHELL_NLIP_PKT_START2 };
    char buf[BOOT_SERIAL_OUT_MAX + sizeof(*bs_hdr) + sizeof(crc) + sizeof(totlen)];
    char encoded_buf[BASE64_ENCODE_SIZE(sizeof(buf))];
#endif

    data = bs_obuf;
    len = (uintptr_t)cbor_state->payload_mut - (uintptr_t)bs_obuf;

    bs_hdr->nh_op++;
    bs_hdr->nh_flags = 0;
    bs_hdr->nh_len = htons(len);
    bs_hdr->nh_group = htons(bs_hdr->nh_group);

#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL
    boot_uf->write((const char *)bs_hdr, sizeof(*bs_hdr));
    boot_uf->write(data, len);
#else
#ifdef __ZEPHYR__
    crc =  crc16_itu_t(CRC16_INITIAL_CRC, (uint8_t *)bs_hdr, sizeof(*bs_hdr));
    crc =  crc16_itu_t(crc, data, len);
#elif __ESPRESSIF__
    /* For ESP32 it was used the CRC API in rom/crc.h */
    crc =  ~esp_crc16_be(~CRC16_INITIAL_CRC, (uint8_t *)bs_hdr, sizeof(*bs_hdr));
    crc =  ~esp_crc16_be(~crc, (uint8_t *)data, len);
#else
    crc = crc16_ccitt(CRC16_INITIAL_CRC, bs_hdr, sizeof(*bs_hdr));
    crc = crc16_ccitt(crc, data, len);
#endif
    crc = htons(crc);

    totlen = len + sizeof(*bs_hdr) + sizeof(crc);
    totlen = htons(totlen);

    memcpy(buf, &totlen, sizeof(totlen));
    totlen = sizeof(totlen);
    memcpy(&buf[totlen], bs_hdr, sizeof(*bs_hdr));
    totlen += sizeof(*bs_hdr);
    memcpy(&buf[totlen], data, len);
    totlen += len;
    memcpy(&buf[totlen], &crc, sizeof(crc));
    totlen += sizeof(crc);
#ifdef __ZEPHYR__
    size_t enc_len;
    base64_encode(encoded_buf, sizeof(encoded_buf), &enc_len, buf, totlen);
    totlen = enc_len;
#elif __ESPRESSIF__
    size_t enc_len;
    base64_encode((unsigned char *)encoded_buf, sizeof(encoded_buf), &enc_len, (unsigned char *)buf, totlen);
    totlen = enc_len;
#else
    totlen = base64_encode(buf, totlen, encoded_buf, 1);
#endif

    out = 0;
    while (out < totlen) {
        if (out == 0) {
            boot_uf->write(pkt_start, sizeof(pkt_start));
        } else {
            boot_uf->write(pkt_cont, sizeof(pkt_cont));
        }

        len = MIN(BOOT_SERIAL_FRAME_MTU, totlen - out);
        boot_uf->write(&encoded_buf[out], len);

        out += len;

        boot_uf->write("\n", 1);
    }
#endif /* MCUBOOT_SERIAL_RAW_PROTOCOL */

    BOOT_LOG_DBG("TX");
}

#ifndef MCUBOOT_SERIAL_RAW_PROTOCOL
/*
 * Returns 1 if full packet has been received.
 */
static int
boot_serial_in_dec(char *in, int inlen, char *out, int *out_off, int maxout)
{
    int decoded_len;
    uint16_t crc;
    uint16_t len;

#ifdef __ZEPHYR__
    size_t rc;
    int err;
    err = base64_decode( &out[*out_off], maxout - *out_off, &rc, in, inlen - 2);
    if (err) {
        return -1;
    }
    decoded_len = (int)rc;
#elif __ESPRESSIF__
    size_t rc;
    int err;
    err = base64_decode((unsigned char *)&out[*out_off], maxout - *out_off, &rc, (unsigned char *)in, inlen);
    if (err) {
        return -1;
    }
    decoded_len = (int)rc;
#else
    int rc;
    if (*out_off + base64_decode_len(in) >= maxout) {
        return -1;
    }
    rc = base64_decode(in, &out[*out_off]);
    if (rc < 0) {
        return -1;
    }
    decoded_len = rc;
#endif

    *out_off += decoded_len;
    if (*out_off <= sizeof(uint16_t)) {
        return 0;
    }

    len = ntohs(*(uint16_t *)out);
    if (len != *out_off - sizeof(uint16_t)) {
        return 0;
    }

    out += sizeof(uint16_t);
#ifdef __ZEPHYR__
    crc = crc16_itu_t(CRC16_INITIAL_CRC, out, len);
#elif __ESPRESSIF__
    crc = ~esp_crc16_be(~CRC16_INITIAL_CRC, (uint8_t *)out, len);
#else
    crc = crc16_ccitt(CRC16_INITIAL_CRC, out, len);
#endif
    if (crc || len <= sizeof(crc)) {
        return 0;
    }
    *out_off -= sizeof(crc);
    out[*out_off] = '\0';

    return 1;
}
#endif /* !MCUBOOT_SERIAL_RAW_PROTOCOL */

#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL
/* Dispatch every complete raw SMP packet at the front of "buf" (length from the
 * SMP header, capacity "max_input") via boot_serial_input(), keeping any
 * trailing bytes; returns the count of unconsumed bytes left in "buf".
 */
static int
boot_serial_input_raw(char *buf, int len, int max_input)
{
    while (len >= (int)sizeof(struct nmgr_hdr)) {
        const struct nmgr_hdr *hdr = (const struct nmgr_hdr *)buf;
        const int pkt_len = (int)sizeof(*hdr) + ntohs(hdr->nh_len);

        if ((hdr->nh_op != NMGR_OP_READ && hdr->nh_op != NMGR_OP_WRITE) ||
            pkt_len > max_input) {
            /*
             * Not a valid request, or larger than the receive buffer. The raw
             * stream has no framing to resynchronise on, so discard everything
             * buffered and rely on the input timeout to recover.
             */
            return 0;
        }

        if (len < pkt_len) {
            /* More fragments expected. */
            break;
        }

        boot_serial_input(buf, pkt_len);

        /* Preserve any bytes that belong to the following packet. */
        if (len > pkt_len) {
            memmove(buf, buf + pkt_len, (size_t)(len - pkt_len));
            len -= pkt_len;
        } else {
            len = 0;
        }
    }

    return len;
}
#endif /* MCUBOOT_SERIAL_RAW_PROTOCOL */

/*
 * Task which waits reading console, expecting to get image over
 * serial port.
 */
static void
boot_serial_read_console(const struct boot_uart_funcs *f,int timeout_in_ms)
{
    int rc;
    int off;
#ifndef MCUBOOT_SERIAL_RAW_PROTOCOL
    int dec_off = 0;
#endif
    int full_line;
    int max_input;
    int elapsed_in_ms = 0;
#ifdef MCUBOOT_SERIAL_WAIT_FOR_DFU
    /* Start of the iteration charged against the timeout; rolled forward at
     * the loop's end so every ms in the loop counts, not just f->read().
     */
    uint32_t start = k_uptime_get_32();
    uint32_t now;
#endif
#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL_INPUT_TIMEOUT
    uint32_t raw_input_start = 0;
#endif

#ifndef MCUBOOT_SERIAL_WAIT_FOR_DFU
    bool allow_idle = true;
#endif

    boot_uf = f;
    max_input = sizeof(in_buf);

    off = 0;
    while (timeout_in_ms > 0 || bs_entry) {
        /*
         * Don't enter CPU idle state here if timeout based serial recovery is
         * used as otherwise the boot process hangs forever, waiting for input
         * from serial console (if single-thread mode is used).
         */
#ifndef MCUBOOT_SERIAL_WAIT_FOR_DFU
        /*
         * Stay out of CPU idle while a partial raw packet is buffered, so the
         * input-expiration timeout below is enforced promptly.
         */
        if (allow_idle == true
#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL_INPUT_TIMEOUT
            && off == 0
#endif
            ) {
            MCUBOOT_CPU_IDLE();
            allow_idle = false;
        }
#endif
        MCUBOOT_WATCHDOG_FEED();
        rc = f->read(in_buf + off, sizeof(in_buf) - off, &full_line);
        if (rc <= 0 && !full_line) {
#ifdef CONFIG_BOARD_NATIVE_SIM
            /* Let receive threads run and simulated time advance. */
            k_sleep(K_TICKS(1));
#endif
#ifndef MCUBOOT_SERIAL_WAIT_FOR_DFU
            allow_idle = true;
#endif
            goto check_timeout;
        }
        off += rc;
#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL
        /*
         * Raw protocol: bytes are accumulated until one or more full SMP
         * packets have been received; a single read may carry several complete
         * packets (or a packet plus the start of the next). Dispatch all
         * complete packets and keep any trailing bytes for the next read.
         */
#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL_INPUT_TIMEOUT
        /*
         * New data arrived; restart the inactivity window so the timeout below
         * fires only after a partial packet has stalled, not mid-transfer.
         */
        raw_input_start = os_uptime_get_ms_32();
#endif
        off = boot_serial_input_raw(in_buf, off, max_input);
#else
        if (!full_line) {
            if (off == max_input) {
                /*
                 * Full line, no newline yet. Reset the input buffer.
                 */
                off = 0;
            }
            goto check_timeout;
        }
        if (in_buf[0] == SHELL_NLIP_PKT_START1 &&
          in_buf[1] == SHELL_NLIP_PKT_START2) {
            dec_off = 0;
            rc = boot_serial_in_dec(&in_buf[2], off - 2, dec_buf, &dec_off, max_input);
        } else if (in_buf[0] == SHELL_NLIP_DATA_START1 &&
          in_buf[1] == SHELL_NLIP_DATA_START2) {
            rc = boot_serial_in_dec(&in_buf[2], off - 2, dec_buf, &dec_off, max_input);
        }

        /* serve errors: out of decode memory, or bad encoding */
        if (rc == 1) {
            boot_serial_input(&dec_buf[2], dec_off - 2);
        }
        off = 0;
#endif /* MCUBOOT_SERIAL_RAW_PROTOCOL */
check_timeout:
#ifdef MCUBOOT_SERIAL_RAW_PROTOCOL_INPUT_TIMEOUT
        if (off > 0 && (os_uptime_get_ms_32() - raw_input_start) >=
                       MCUBOOT_SERIAL_RAW_PROTOCOL_INPUT_TIMEOUT_MS) {
            /* Stalled partial raw packet expired; discard it. */
            off = 0;
        }
#endif
        /* Subtract elapsed time */
#ifdef MCUBOOT_SERIAL_WAIT_FOR_DFU
        now = k_uptime_get_32();
        elapsed_in_ms = (int)(now - start);
        start = now;
#endif
        timeout_in_ms -= elapsed_in_ms;
#ifdef MCUBOOT_SERIAL_INACTIVITY_TIMEOUT
        if (bs_rearm_pending) {
            bs_rearm_pending = false;
            timeout_in_ms = bs_rearm_ms;
        }
#endif
    }
}

/*
 * Task which waits reading console, expecting to get image over
 * serial port.
 */
void
boot_serial_start(const struct boot_uart_funcs *f)
{
#ifdef MCUBOOT_SERIAL_INACTIVITY_TIMEOUT
    bs_rearm_ms = 0;
#endif
#if defined(MCUBOOT_RAM_LOAD)
    boot_set_image_data_in_nvm();
#endif
    bs_entry = true;
    boot_serial_read_console(f,0);
}

#ifdef MCUBOOT_SERIAL_WAIT_FOR_DFU
/*
 * Task which waits reading console for a certain amount of timeout.
 * If within this timeout no mcumgr command is received, the function is
 * returning, else the serial boot is never exited
 */
void
boot_serial_check_start(const struct boot_uart_funcs *f, int timeout_in_ms)
{
#ifdef MCUBOOT_SERIAL_INACTIVITY_TIMEOUT
    bs_rearm_ms = 0;
#endif
    bs_entry = false;
    boot_serial_read_console(f,timeout_in_ms);
}

#ifdef MCUBOOT_SERIAL_INACTIVITY_TIMEOUT
/*
 * Returns once timeout_in_ms pass without an MCUmgr command; each command
 * restarts the countdown with rearm_in_ms. Return value tells an aborted
 * session apart from a window that simply expired.
 */
bool
boot_serial_start_inactivity(const struct boot_uart_funcs *f, int timeout_in_ms,
                             int rearm_in_ms)
{
    bs_rearm_ms = rearm_in_ms;
    bs_rearm_pending = false;
    bs_rearm_seen = false;
    bs_entry = false;
    boot_serial_read_console(f,timeout_in_ms);

    return bs_rearm_seen;
}
#endif
#endif

#ifdef MCUBOOT_SERIAL_IMG_GRP_HASH
/* Function to find the hash of an image, returns 0 on success. */
#ifdef MCUBOOT_SWAP_USING_OFFSET
static int boot_serial_get_hash(const struct image_header *hdr,
                                const struct flash_area *fap, uint8_t *hash, uint32_t start_off)
#else
static int boot_serial_get_hash(const struct image_header *hdr,
                                const struct flash_area *fap, uint8_t *hash)
#endif
{
    struct image_tlv_iter it;
    uint32_t offset;
    uint16_t len;
    uint16_t type;
    int rc;

    /* Manifest data is concatenated to the end of the image.
     * It is encoded in TLV format.
     */
#if defined(MCUBOOT_SWAP_USING_OFFSET)
    it.start_off = start_off;
#endif

    rc = bootutil_tlv_iter_begin(&it, hdr, fap, IMAGE_TLV_ANY, false);
    if (rc) {
        return -1;
    }

    /* Traverse through the TLV area to find the image hash TLV. */
    while (true) {
        rc = bootutil_tlv_iter_next(&it, &offset, &len, &type);
        if (rc < 0) {
            return -1;
        } else if (rc > 0) {
            break;
        }

        if (type == IMAGE_SHA_TLV) {
            /* Get the image's hash value from the manifest section. */
            if (len != IMAGE_HASH_SIZE) {
                return -1;
            }

            rc = flash_area_read(fap, offset, hash, len);
            if (rc) {
                return -1;
            }

            return 0;
        }
    }

    return -1;
}
#endif
