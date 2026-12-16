/*
 * SPDX-License-Identifier: Apache-2.0
 *
 * Copyright (c) 2026 Yu Jiacheng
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
 */

/*
 * Power-loss-safe ping-pong append-only swap status log for large
 * write-block-size flash devices (RFC #2122).
 *
 * Layout inside the primary slot trailer (immediately preceding the
 * erase-sector-aligned trailer info block):
 *
 *   [ Bank 0: MCUBOOT_SWAP_STATUS_BANK_SIZE bytes ]
 *   [ Bank 1: MCUBOOT_SWAP_STATUS_BANK_SIZE bytes ]
 *   [ Trailer info sector(s): ALIGN_UP(boot_trailer_info_sz(), BANK_SIZE) ]
 *
 * Each bank holds (BANK_SIZE / rec_sz) append-only status records, where
 * rec_sz = ALIGN_UP(sizeof(struct boot_compact_status_rec), flash_align).
 *
 * Crash-consistency invariants:
 *   1. Records are never overwritten in place; updates append to the next
 *      erased slot in the active bank with seq = best_seq + 1.
 *   2. When the active bank is full, the inactive bank is erased first,
 *      then seq + 1 is written to slot 0 of the inactive bank. The active
 *      bank remains untouched throughout.
 *   3. Any torn/corrupted write fails CRC-32 validation and is ignored on
 *      recovery, leaving the previous committed record (best_seq) intact.
 *   4. On reboot, scanning both banks and selecting the valid record with
 *      the highest monotonic seq recovers the exact last committed state.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

#include "bootutil/bootutil.h"
#include "bootutil/bootutil_log.h"
#include "bootutil_priv.h"
#include "swap_priv.h"
#include "mcuboot_config/mcuboot_config.h"

#if defined(MCUBOOT_SWAP_STATUS_COMPACT) && defined(MCUBOOT_SWAP_USING_MOVE)

BOOT_LOG_MODULE_DECLARE(mcuboot);

#define BOOT_COMPACT_STATUS_MAGIC 0x4D435354U /* "MCST" */

struct boot_compact_status_rec {
    uint32_t magic;
    uint32_t seq;
    uint16_t idx;
    uint8_t  op;
    uint8_t  state;
    uint32_t crc32;
};

struct compact_scan_result {
    bool has_best;
    struct boot_compact_status_rec best;
    uint8_t best_bank;
    uint32_t next_free_slot[2];
};

static uint32_t
compact_crc32(const uint8_t *data, size_t len)
{
    uint32_t crc = 0xFFFFFFFFU;
    size_t i;
    int bit;

    for (i = 0; i < len; i++) {
        crc ^= (uint32_t)data[i];
        for (bit = 0; bit < 8; bit++) {
            if ((crc & 1U) != 0U) {
                crc = (crc >> 1) ^ 0xEDB88320U;
            } else {
                crc >>= 1;
            }
        }
    }

    return ~crc;
}

static uint32_t
compact_rec_size(uint32_t align)
{
    uint32_t sz = (uint32_t)sizeof(struct boot_compact_status_rec);

    if (align == 0U) {
        align = 1U;
    }
    return ((sz + align - 1U) / align) * align;
}

static bool
compact_rec_valid(const struct boot_compact_status_rec *rec)
{
    uint32_t calc;

    if (rec->magic != BOOT_COMPACT_STATUS_MAGIC || rec->seq == 0U) {
        return false;
    }
    if (rec->op != BOOT_STATUS_OP_MOVE && rec->op != BOOT_STATUS_OP_SWAP) {
        return false;
    }
    if (rec->idx < BOOT_STATUS_IDX_0 ||
        rec->idx >= BOOT_STATUS_IDX_0 + BOOT_MAX_IMG_SECTORS) {
        return false;
    }
    if (rec->state < BOOT_STATUS_STATE_0 ||
        rec->state >= BOOT_STATUS_STATE_0 + BOOT_STATUS_STATE_COUNT) {
        return false;
    }

    calc = compact_crc32((const uint8_t *)rec,
                         offsetof(struct boot_compact_status_rec, crc32));
    return calc == rec->crc32;
}

static int
compact_scan(const struct flash_area *fap, struct compact_scan_result *res)
{
    uint32_t align = flash_area_align(fap);
    uint32_t rec_sz = compact_rec_size(align);
    uint32_t bank_sz = MCUBOOT_SWAP_STATUS_BANK_SIZE;
    uint32_t bank_slots = bank_sz / rec_sz;
    uint32_t base_off = boot_status_off(fap);
    uint8_t bank;
    uint32_t slot;

    if (bank_slots == 0U) {
        return BOOT_EBADARGS;
    }

    memset(res, 0, sizeof(*res));

    for (bank = 0; bank < 2U; bank++) {
        uint32_t bank_off = base_off + (uint32_t)bank * bank_sz;
        uint32_t next_free = 0U;

        for (slot = 0; slot < bank_slots; slot++) {
            struct boot_compact_status_rec rec;
            uint32_t off = bank_off + slot * rec_sz;
            int rc;

            rc = flash_area_read(fap, off, &rec, sizeof(rec));
            if (rc != 0) {
                return BOOT_EFLASH;
            }

            if (bootutil_buffer_is_erased(fap, &rec, sizeof(rec))) {
                continue;
            }

            /* Slot is non-erased (either valid or torn); never write <= slot */
            next_free = slot + 1U;

            if (compact_rec_valid(&rec)) {
                if (!res->has_best || rec.seq > res->best.seq) {
                    res->has_best = true;
                    res->best = rec;
                    res->best_bank = bank;
                }
            }
        }

        res->next_free_slot[bank] = next_free;
    }

    return 0;
}

int
swap_compact_write_status(const struct boot_loader_state *state,
                          const struct boot_status *bs)
{
    const struct flash_area *fap = BOOT_IMG_AREA(state, BOOT_SLOT_PRIMARY);
    uint32_t align = flash_area_align(fap);
    uint32_t rec_sz = compact_rec_size(align);
    uint32_t bank_sz = MCUBOOT_SWAP_STATUS_BANK_SIZE;
    uint32_t bank_slots = bank_sz / rec_sz;
    uint32_t base_off = boot_status_off(fap);
    uint8_t erased_val = flash_area_erased_val(fap);
    uint8_t buf[BOOT_MAX_ALIGN > sizeof(struct boot_compact_status_rec)
                ? BOOT_MAX_ALIGN
                : sizeof(struct boot_compact_status_rec)];
    struct compact_scan_result scan;
    struct boot_compact_status_rec rec;
    uint8_t target_bank;
    uint32_t target_slot;
    uint32_t target_off;
    int rc;

    if (rec_sz > sizeof(buf)) {
        return BOOT_EBADARGS;
    }

    rc = compact_scan(fap, &scan);
    if (rc != 0) {
        return rc;
    }

    rec.magic = BOOT_COMPACT_STATUS_MAGIC;
    rec.seq = scan.has_best ? (scan.best.seq + 1U) : 1U;
    rec.idx = (uint16_t)bs->idx;
    rec.op = bs->op;
    rec.state = bs->state;
    rec.crc32 = compact_crc32((const uint8_t *)&rec,
                              offsetof(struct boot_compact_status_rec, crc32));

    if (!scan.has_best) {
        target_bank = 0U;
        target_slot = 0U;
        if (scan.next_free_slot[0] != 0U) {
            /* Previous initial write was torn; safe to erase bank 0 */
            rc = boot_erase_region(fap, base_off, bank_sz, false);
            if (rc != 0) {
                return BOOT_EFLASH;
            }
        }
    } else if (scan.next_free_slot[scan.best_bank] < bank_slots) {
        /* Append to the active bank without erasing */
        target_bank = scan.best_bank;
        target_slot = scan.next_free_slot[target_bank];
    } else {
        /* Active bank is full: erase inactive bank first, then commit seq+1 */
        target_bank = 1U - scan.best_bank;
        target_slot = 0U;
        rc = boot_erase_region(fap, base_off + (uint32_t)target_bank * bank_sz,
                               bank_sz, false);
        if (rc != 0) {
            return BOOT_EFLASH;
        }
    }

    memset(buf, erased_val, rec_sz);
    memcpy(buf, &rec, sizeof(rec));

    target_off = base_off + (uint32_t)target_bank * bank_sz + target_slot * rec_sz;
    rc = flash_area_write(fap, target_off, buf, rec_sz);
    if (rc != 0) {
        return BOOT_EFLASH;
    }

    return 0;
}

int
swap_compact_read_status_bytes(const struct flash_area *fap,
                               struct boot_loader_state *state,
                               struct boot_status *bs)
{
    struct compact_scan_result scan;
    uint32_t move_entries;
    uint32_t found_idx;
    int rc;

    (void)state;

    rc = compact_scan(fap, &scan);
    if (rc != 0) {
        return rc;
    }

    if (!scan.has_best) {
        /* No committed status record yet */
        return 0;
    }

    /*
     * Map the last committed (op, idx, state) to the next state to resume,
     * preserving exact 1-to-1 semantics with legacy swap_move.c.
     */
    move_entries = BOOT_MAX_IMG_SECTORS * BOOT_STATUS_MOVE_STATE_COUNT;
    if (scan.best.op == BOOT_STATUS_OP_MOVE) {
        found_idx = ((uint32_t)(scan.best.idx - BOOT_STATUS_IDX_0) *
                     BOOT_STATUS_MOVE_STATE_COUNT) +
                    (uint32_t)(scan.best.state - BOOT_STATUS_STATE_0) + 1U;
    } else {
        found_idx = move_entries +
                    ((uint32_t)(scan.best.idx - BOOT_STATUS_IDX_0) *
                     BOOT_STATUS_SWAP_STATE_COUNT) +
                    (uint32_t)(scan.best.state - BOOT_STATUS_STATE_0) + 1U;
    }

    if (found_idx < move_entries) {
        bs->op = BOOT_STATUS_OP_MOVE;
        bs->idx = (found_idx / BOOT_STATUS_MOVE_STATE_COUNT) + BOOT_STATUS_IDX_0;
        bs->state = (found_idx % BOOT_STATUS_MOVE_STATE_COUNT) + BOOT_STATUS_STATE_0;
    } else {
        bs->op = BOOT_STATUS_OP_SWAP;
        bs->idx = ((found_idx - move_entries) / BOOT_STATUS_SWAP_STATE_COUNT) +
                  BOOT_STATUS_IDX_0;
        bs->state = ((found_idx - move_entries) % BOOT_STATUS_SWAP_STATE_COUNT) +
                    BOOT_STATUS_STATE_0;
    }

    return 0;
}

#endif /* MCUBOOT_SWAP_STATUS_COMPACT && MCUBOOT_SWAP_USING_MOVE */
