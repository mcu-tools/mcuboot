# SPDX-License-Identifier: Apache-2.0

import struct

import click
import pytest
from imgtool.image import (
    TLV,
    TLV_INFO_MAGIC,
    TLV_VENDOR_RES_MAX,
    TLV_VENDOR_RES_MIN,
)


@pytest.mark.parametrize("kind", [TLV_VENDOR_RES_MIN, TLV_VENDOR_RES_MAX])
def test_custom_tlv_in_range(kind):
    tlv = TLV("little")
    tlv.add(kind, b"\x01\x02")
    assert tlv.get() == (struct.pack("<HH", TLV_INFO_MAGIC, 4 + 4 + 2) +
                         struct.pack("<HH", kind, 2) + b"\x01\x02")


@pytest.mark.parametrize("kind", [TLV_VENDOR_RES_MIN - 1, TLV_VENDOR_RES_MAX + 1])
def test_custom_tlv_out_of_range(kind):
    tlv = TLV("little")
    with pytest.raises(click.UsageError) as excinfo:
        tlv.add(kind, b"\x01")
    msg = excinfo.value.message
    assert f"0x{kind:04x}" in msg
    assert (f"between 0x{TLV_VENDOR_RES_MIN:04x} and "
            f"0x{TLV_VENDOR_RES_MAX:04x}") in msg
