#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Espressif Systems (Shanghai) CO LTD
#
# SPDX-License-Identifier: Apache-2.0

"""Resolve the Espressif port Kconfig and write CMake assignments.

Inputs are KEY=value files. Bool values may be y/n (Kconfig) or 1/0 (legacy
.conf fragments). Later files override earlier ones. The saved mcuboot.conf
is applied last when requested, so a menuconfig session is kept.
"""

import argparse
import os
import re
import sys


def load_kconfiglib():
    """Return the kconfiglib implementation available in this interpreter.

    ESP-IDF's Python environment exposes a kconfiglib shim that does not
    re-export the type constants. Those live on esp_kconfiglib.core, which is
    the same library. A standalone install of upstream kconfiglib is used
    when it provides them directly.
    """
    try:
        import kconfiglib
    except ImportError:
        kconfiglib = None
    if kconfiglib is not None and hasattr(kconfiglib, "BOOL"):
        return kconfiglib
    try:
        import esp_kconfiglib.core as core
    except ImportError:
        core = None
    if core is not None and hasattr(core, "BOOL") and hasattr(core, "Kconfig"):
        return core
    sys.stderr.write(
        "error: kconfiglib is required. Install it with: "
        "python3 -m pip install -r boot/espressif/tools/requirements.txt\n"
    )
    raise SystemExit(1)


kconfiglib = load_kconfiglib()
BOOL_TYPES = (kconfiglib.BOOL,)
if hasattr(kconfiglib, "TRISTATE"):
    BOOL_TYPES = (kconfiglib.BOOL, kconfiglib.TRISTATE)

ASSIGN_RE = re.compile(r"^(CONFIG_[A-Za-z0-9_]+)=(.*)$")
UNSET_RE = re.compile(r"^# (CONFIG_[A-Za-z0-9_]+) is not set$")


def symbol_name(config_name):
    prefix = "CONFIG_"
    if config_name.startswith(prefix):
        return config_name[len(prefix):]
    return config_name


def parse_conf(path):
    """Return (name, raw_value, line) pairs. raw_value is None when the symbol is unset."""
    entries = []
    with open(path, encoding="utf-8") as conf_file:
        for line_number, raw_line in enumerate(conf_file, start=1):
            line = raw_line.strip()
            if not line:
                continue
            unset = UNSET_RE.match(line)
            if unset:
                entries.append((symbol_name(unset.group(1)), None, line_number))
                continue
            if line.startswith("#"):
                continue
            raw_assignment = ASSIGN_RE.match(line)
            if raw_assignment and raw_assignment.group(2).lstrip().startswith('"'):
                assignment = raw_assignment
            else:
                assignment = ASSIGN_RE.match(line.split("#", 1)[0].strip())
            if not assignment:
                print(
                    f"warning: {path}:{line_number}: ignored line: {raw_line.rstrip()}",
                    file=sys.stderr,
                )
                continue
            value = assignment.group(2).strip()
            quoted = re.match(r'^"((?:[^\\"]|\\.)*)"', value)
            if quoted:
                value = re.sub(r"\\(.)", r"\1", quoted.group(1))
            elif len(value) >= 2 and value[0] == value[-1] and value[0] == "'":
                value = value[1:-1]
            entries.append((symbol_name(assignment.group(1)), value, line_number))
    return entries


def value_for_symbol(sym, raw_value):
    if raw_value is None:
        if sym.orig_type in BOOL_TYPES:
            return "n"
        return None
    if sym.orig_type in BOOL_TYPES:
        if raw_value in ("y", "Y", "1"):
            return "y"
        if raw_value in ("n", "N", "0"):
            return "n"
        return None
    return raw_value


def has_prompt(sym):
    return any(node.prompt for node in sym.nodes)


def select_choice(sym, assigned):
    if sym.choice is None or sym.str_value != "y":
        return
    sym.choice.set_value("y")
    for other in sym.choice.syms:
        if other is not sym:
            assigned.pop(other.name, None)


def apply_entries(kconf, path, entries, assigned, saved_path=None):
    for name, raw_value, line_number in entries:
        sym = kconf.syms.get(name)
        if sym is None:
            print(
                f"warning: {path}:{line_number}: unknown symbol CONFIG_{name}",
                file=sys.stderr,
            )
            continue
        value = value_for_symbol(sym, raw_value)
        if not has_prompt(sym):
            # Promptless symbols keep their defaults. Record a fragment
            # assignment so a mismatch is reported, without calling
            # set_value. The saved config is this script's own output.
            # A SoC capability follows Kconfig.soc_caps.in, so a fragment
            # cannot override it.
            if (value is not None and path != saved_path
                    and not name.startswith("SOC_") and not sym.env_var):
                assigned[name] = (value, path, line_number)
            continue
        # set_value() returns true for a hidden symbol without changing
        # str_value. Record it for the retry instead. Pop first so a later
        # fragment stays last: dict assignment keeps the first slot, and the
        # retry loop walks that order.
        if value is not None and sym.visibility == 0:
            assigned.pop(name, None)
            assigned[name] = (value, path, line_number)
            continue
        if value is None or not sym.set_value(value):
            print(
                f"warning: {path}:{line_number}: "
                f"cannot assign {raw_value!r} to CONFIG_{name}",
                file=sys.stderr,
            )
            continue
        select_choice(sym, assigned)
        assigned[name] = (value, path, line_number)


def check_assigned(kconf, assigned, defaults_path):
    # A fragment can name a symbol before the one it depends on.
    # Promptless symbols are only recorded so a mismatch can be reported.
    for _ in range(2):
        for name, (value, _path, _line_number) in list(assigned.items()):
            sym = kconf.syms[name]
            if not has_prompt(sym) or sym.str_value == value or sym.visibility == 0:
                continue
            if sym.set_value(value):
                select_choice(sym, assigned)
    for name, (value, path, line_number) in assigned.items():
        sym = kconf.syms[name]
        if sym.str_value == value or (path == defaults_path and sym.visibility == 0):
            continue
        print(
            f"warning: {path}:{line_number}: CONFIG_{name}={value} "
            f"was not applied (value is {sym.str_value!r})",
            file=sys.stderr,
        )


def cmake_string(value):
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def write_cmake(kconf, path):
    lines = [
        "# Generated by kconfig_gen.py. Do not edit.",
        "",
    ]
    for sym in kconf.unique_defined_syms:
        # An environment symbol is an input to this file, not a build
        # setting. A prompted symbol that is not visible is not selected.
        # Promptless symbols are emitted, including the SOC_* capabilities
        # from Kconfig.soc_caps.in. C and CMake see those as CONFIG_SOC_*.
        if sym.env_var:
            continue
        if sym.visibility == 0 and has_prompt(sym):
            continue
        name = f"CONFIG_{sym.name}"
        if sym.orig_type in BOOL_TYPES:
            if sym.str_value != "y":
                continue
            lines.append(f"set({name} 1)")
            lines.append(f"add_compile_definitions({name}=1)")
        elif sym.orig_type in (kconfiglib.INT, kconfiglib.HEX):
            if sym.str_value == "":
                continue
            lines.append(f"set({name} {sym.str_value})")
            lines.append(f"add_compile_definitions({name}={sym.str_value})")
        elif sym.orig_type == kconfiglib.STRING:
            if sym.str_value == "":
                continue
            lines.append(f"set({name} {cmake_string(sym.str_value)})")
        else:
            continue
    lines.append("")
    with open(path, "w", encoding="utf-8") as cmake_file:
        cmake_file.write("\n".join(lines))


def main():
    parser = argparse.ArgumentParser(
        description="Generate the MCUboot Espressif port configuration"
    )
    parser.add_argument("--kconfig", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument(
        "--hal-path",
        required=True,
        help="ESP-IDF checkout. Kconfig sources its SoC capability file from here",
    )
    parser.add_argument("--defaults", required=True)
    parser.add_argument("--fragment", action="append", default=[])
    parser.add_argument(
        "--config",
        required=True,
        help="Resolved configuration written for menuconfig",
    )
    parser.add_argument("--cmake", required=True, help="CMake assignments included by the build")
    parser.add_argument(
        "--load-saved",
        action="store_true",
        help="Apply the existing --config file after defaults and fragments",
    )
    args = parser.parse_args()

    hal_path = os.path.abspath(args.hal_path)
    caps = os.path.join(
        hal_path,
        "components",
        "soc",
        args.target,
        "include",
        "soc",
        "Kconfig.soc_caps.in",
    )
    if not os.path.isfile(caps):
        print(f"error: SoC capability Kconfig not found: {caps}", file=sys.stderr)
        return 1
    os.environ["ESP_HAL_PATH"] = hal_path
    os.environ["MCUBOOT_TARGET"] = args.target
    kconf = kconfiglib.Kconfig(args.kconfig, warn=False)

    assigned = {}
    sources = [args.defaults] + list(args.fragment)
    for path in sources:
        if not os.path.isfile(path):
            print(f"error: configuration file not found: {path}", file=sys.stderr)
            return 1
        apply_entries(kconf, path, parse_conf(path), assigned)

    if args.load_saved and os.path.isfile(args.config):
        # Drop fragment assignments. A menuconfig edit that hides one of
        # them is intentional, and the warning already ran when the
        # inputs changed.
        assigned.clear()
        apply_entries(
            kconf, args.config, parse_conf(args.config), assigned, args.config
        )

    check_assigned(kconf, assigned, args.defaults)

    os.makedirs(os.path.dirname(os.path.abspath(args.config)), exist_ok=True)
    kconf.write_config(args.config, header="# Generated by kconfig_gen.py. Edit with menuconfig.\n")
    write_cmake(kconf, args.cmake)
    return 0


if __name__ == "__main__":
    sys.exit(main())
