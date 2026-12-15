# SPDX-License-Identifier: Apache-2.0

import hashlib
import struct
from pathlib import Path

import pytest
from click.testing import CliRunner
from imgtool.image import (
    IMAGE_MAGIC, TLV_INFO_MAGIC, TLV_PROT_INFO_MAGIC, TLV_VALUES, Image, VerifyResult,
)
from imgtool.main import imgtool


def image_bytes(tlvs, total=None):
    header = struct.pack('<IIHHIIBBHII', IMAGE_MAGIC, 0, 32, 0, 0, 0,
                         1, 0, 0, 0, 0)
    return header + struct.pack('<HH', TLV_INFO_MAGIC,
                                len(tlvs) + 4 if total is None else total) + tlvs


@pytest.mark.parametrize('tlvs,total', [
    (b'\x10', None),
    (struct.pack('<BBH', 0x10, 0, 32) + b'\x00', None),
    (struct.pack('<BBH', 0x10, 0, 32), 40),
    (b'', 3),
    # A value must stay inside the declared TLV area, even with file padding.
    (struct.pack('<BBH', 0x10, 0, 32) + bytes(32), 8),
    # SIG_PURE must not stop validation of subsequent TLVs.
    (struct.pack('<BBH', 0x25, 0, 0) + b'\x10', None),
])
def test_verify_malformed_tlv(tmp_path, tlvs, total):
    path = tmp_path / 'malformed.bin'
    path.write_bytes(image_bytes(tlvs, total))
    result = CliRunner().invoke(imgtool, ['verify', str(path)])
    assert result.exit_code == 1
    assert 'Invalid TLV size' in result.output
    assert isinstance(result.exception, SystemExit)


def test_verify_valid_hash(tmp_path):
    header = image_bytes(b'')[:32]
    digest = hashlib.sha256(header).digest()
    path = tmp_path / 'valid.bin'
    path.write_bytes(image_bytes(struct.pack('<BBH', 0x10, 0, len(digest)) + digest))
    assert Image.verify(str(path), None) == (
        VerifyResult.OK, (1, 0, 0, 0), digest, None)


@pytest.mark.parametrize('tail', [b'', b'\x07', struct.pack('<HH', 0x6908, 4),
                                  struct.pack('<HH', 0x6908, 3),
                                  struct.pack('<HH', 0x6908, 100)])
def test_verify_truncated_tlv_info(tmp_path, tail):
    path = tmp_path / 'truncated.bin'
    path.write_bytes(image_bytes(b'')[:32] + tail)
    assert Image.verify(str(path), None) == (
        VerifyResult.INVALID_TLV_SIZE, None, None, None)


@pytest.mark.parametrize('pure', [False, True])
@pytest.mark.parametrize('security_counter', [None, 42])
def test_verify_signed_image(tmp_path, pure, security_counter):
    runner = CliRunner()
    key = Path(__file__).parents[2] / 'root-ed25519.pem'
    source = tmp_path / 'firmware.bin'
    signed = tmp_path / 'signed.bin'
    source.write_bytes(bytes(range(256)))
    args = ['sign', '--key', str(key), '--header-size', '32', '--pad-header',
            '--slot-size', '4096', '--version', '1.0.0', '--align', '4',
            str(source), str(signed)]
    if pure:
        args.append('--pure')
    if security_counter is not None:
        args.extend(['--security-counter', str(security_counter)])
    result = runner.invoke(imgtool, args)
    assert result.exit_code == 0, result.output
    if security_counter is not None:
        data = signed.read_bytes()
        header_size, protected_size, image_size = struct.unpack_from('<HHI', data, 8)
        protected_offset = header_size + image_size
        magic, total = struct.unpack_from('<HH', data, protected_offset)
        assert magic == TLV_PROT_INFO_MAGIC
        assert total == protected_size == 12
        tlv_type, reserved, length, counter = struct.unpack_from(
            '<BBHI', data, protected_offset + 4)
        assert (tlv_type, reserved, length, counter) == (
            TLV_VALUES['SEC_CNT'], 0, 4, security_counter)
    result = runner.invoke(imgtool, ['verify', '--key', str(key), str(signed)])
    assert result.exit_code == 0, result.output
    assert 'Image was correctly validated' in result.output
