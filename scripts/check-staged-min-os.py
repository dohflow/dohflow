#!/usr/bin/env python3
"""Check a staged release package's macOS minimum-version claims (personal-cfo-wd7ep).

Two modes, both offline; inputs are only read. Neither one is a release gate on its own:
exit 0 means only that this phase found nothing to block. No verdict is issued,
no evidence is committed, and the caller owns ordering and finalization.

  verify-set  the set rule (G9) over the five staged files.
  inspect     content observations (G0-G6) over the manifest, the updater tarball
              (members checked, then extracted into a private temporary directory
              that is removed) and a directory holding the mounted disk image. The
              caller mounts it, supplies the config committed at the release commit,
              and runs verify-set before and after.

A rule that cannot be established blocks. The approved component list below is the
only way to account for a Mach-O; no command-line flag widens it. Not checked here,
and owned by the caller: that the approval record is genuine and current, that the
checkout is at the release commit (G0.5), that the config file is that commit's, and
that the mounted directory is the staged disk image (G0.4, G1.1 image digest).

Exit status: 0 phase ok; 1 a rule failed (BLOCK <rule>); 2 usage or internal error.

Standard library only; run as `python3 -I`. No git, network or Apple tool.
"""
import argparse
import datetime
import gzip
import hashlib
import io
import json
import os
import posixpath
import re
import stat
import struct
import sys
import tarfile
import tempfile
import unicodedata
import zlib
from xml.parsers import expat

PAYLOADS = ("DohFlow.dmg", "DohFlow.app.tar.gz", "DohFlow.app.tar.gz.sig", "latest.json")
SUMS = "SHA256SUMS.txt"

# (role, phase) -> where the expected set digest comes from; None: not yet known.
PHASES = {
    ("producer", "first"): None,
    ("producer", "last"): "producer first read",
    ("reviewer", "first"): "producer post",
    ("reviewer", "last"): "producer post",
    ("publisher", "R1"): "promotion record",
    ("publisher", "R2"): "promotion record",
}

HEX64 = re.compile(r"[0-9a-f]{64}")
SUMS_LINE = re.compile(rb"([0-9a-f]{64})  ([^ *\r\n](?:[^\r\n]*[^ \r\n])?)")


class UsageError(Exception):
    pass


class Failures(list):
    def add(self, rule, detail, copy=None):
        self.append({"rule": rule, "copy": copy, "detail": detail})


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def read_regular(path):
    """The whole of a regular file. A link, a directory or a device is refused."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    with os.fdopen(os.open(path, flags), "rb") as handle:
        if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
            raise OSError("not a regular file: {}".format(path))
        return handle.read()


# --------------------------------------------------------------------- set rule

def verify_set(assets_dir, phase, role, expect_digest=None):
    """One G9 run. Returns (failures, observations)."""
    if (role, phase) not in PHASES:
        raise UsageError("no such run: role {} phase {}".format(role, phase))
    source = PHASES[(role, phase)]
    if source is None and expect_digest is not None:
        raise UsageError("the producer's first read takes no expected digest")

    failures = Failures()
    seen = {
        "phase": phase,
        "role": role,
        "time": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "location": os.path.abspath(assets_dir),
        "observed_digest": None,
        "expected_digest": expect_digest,
        "expected_digest_source": source,
        "payloads": [],
    }
    if source is not None and (expect_digest is None or not HEX64.fullmatch(expect_digest)):
        failures.add("G9.6", "an expected digest of 64 lower-case hex characters is required")

    try:
        entries = sorted(os.listdir(assets_dir))
        for name in entries:
            if name not in PAYLOADS + (SUMS,):
                failures.add("G9.1", "unexpected entry {!r}".format(name))
            elif not stat.S_ISREG(os.lstat(os.path.join(assets_dir, name)).st_mode):
                failures.add("G9.1", "{} is not a regular file".format(name))
        for name in PAYLOADS + (SUMS,):
            if name not in entries:
                failures.add("G9.1", "{} is missing".format(name))
    except OSError as error:
        failures.add("G9.6", "cannot list the location: {}".format(error))
        return failures, seen

    listed = {}
    try:
        sums = read_regular(os.path.join(assets_dir, SUMS))
    except OSError as error:
        failures.add("G9.6", "cannot read {}: {}".format(SUMS, error))
    else:
        seen["observed_digest"] = sha256(sums)
        if expect_digest is not None and HEX64.fullmatch(expect_digest) \
                and expect_digest != seen["observed_digest"]:
            failures.add("G9.2", "{} hashes to {}, expected {}".format(
                SUMS, seen["observed_digest"], expect_digest))
        listed = parse_sums(sums, failures)

    for name in PAYLOADS:
        try:
            data = read_regular(os.path.join(assets_dir, name))
        except OSError as error:
            failures.add("G9.6", "cannot read {}: {}".format(name, error))
            continue
        row = {"name": name, "size": len(data), "listed": listed.get(name), "computed": sha256(data)}
        seen["payloads"].append(row)
        if row["listed"] is not None and row["listed"] != row["computed"]:
            failures.add("G9.5", "{} does not match its entry".format(name))
    return failures, seen


def parse_sums(data, failures):
    """G9.3 form and G9.4 one-to-one. Returns {name: hex} only when both hold."""
    lines = data.split(b"\n")
    if len(lines) != 5 or lines[-1] != b"":
        failures.add("G9.3", "{} is not exactly four lines".format(SUMS))
        return {}
    matches = [SUMS_LINE.fullmatch(line) for line in lines[:-1]]
    if not all(matches):
        failures.add("G9.3", "{} holds a malformed line".format(SUMS))
        return {}
    names = [m.group(2) for m in matches]
    if sorted(names) != sorted(name.encode() for name in PAYLOADS):
        failures.add("G9.4", "entry names are {}, not each payload once".format(
            [n.decode("utf-8", "backslashreplace") for n in names]))
        return {}
    return {m.group(2).decode(): m.group(1).decode() for m in matches}


# --------------------------------------------------- versions, JSON and plists

VERSION_TEXT = re.compile(r"[0-9]+(\.[0-9]+){0,2}")


class Unreadable(Exception):
    pass


def version_key(text):
    """G4.1: three integers, or None for anything that is not a version string."""
    if not isinstance(text, str) or not VERSION_TEXT.fullmatch(text):
        return None
    parts = [int(part) for part in text.split(".")]
    return tuple(parts + [0] * (3 - len(parts)))


def unique_members(pairs):
    names = [name for name, _ in pairs]
    if len(names) != len(set(names)):
        raise Unreadable("repeated member in {}".format(names))
    return dict(pairs)


def read_json(data):
    """G4.6: one UTF-8 JSON object, no BOM, no repeated member at any depth."""
    def constant(name):
        raise Unreadable("{} is not JSON".format(name))
    try:
        value = json.loads(data.decode("utf-8"), object_pairs_hook=unique_members,
                           parse_constant=constant)
    except (ValueError, RecursionError) as error:
        raise Unreadable(str(error))
    if not isinstance(value, dict):
        raise Unreadable("not a JSON object")
    return value


def read_plist(data):
    """G4.7: returns (form, dictionary), having seen every key before mapping it."""
    if data.startswith(b"bplist"):
        form, value = "binary", read_binary_plist(data)
    else:
        form, value = "xml", read_xml_plist(data)
    if not isinstance(value, dict):
        raise Unreadable("the property list is not a dictionary")
    return form, value


def unique_keys(pairs):
    mapping = {}
    for key, value in pairs:
        if not isinstance(key, str):
            raise Unreadable("a dictionary key is not a string")
        if key in mapping:
            raise Unreadable("repeated key {!r}".format(key))
        mapping[key] = value
    return mapping


OTHER_REFERENCE = re.compile(rb"&(?!(amp|lt|gt|quot|apos|#[0-9]+|#x[0-9a-fA-F]+);)")


def read_xml_plist(data):
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        raise Unreadable("not UTF-8")
    # An external DTD makes expat skip unknown entities in silence, so refuse them here.
    if OTHER_REFERENCE.search(data):
        raise Unreadable("undeclared entity reference")
    root = ["", [], []]     # [tag, children, text]
    stack = [root]

    def declaration(_version, encoding, _standalone):
        if encoding and encoding.upper() != "UTF-8":
            raise Unreadable("declared encoding {}".format(encoding))

    def doctype(_name, _system, _public, internal_subset):
        if internal_subset:
            raise Unreadable("internal document-type subset")

    def entity(*_):
        raise Unreadable("entity declaration")

    def start(tag, _attributes):
        if len(stack) > 64:
            raise Unreadable("nested too deeply")
        node = [tag, [], []]
        stack[-1][1].append(node)
        stack.append(node)

    reader = expat.ParserCreate()
    reader.XmlDeclHandler = declaration
    reader.StartDoctypeDeclHandler = doctype
    reader.EntityDeclHandler = entity
    reader.StartElementHandler = start
    reader.EndElementHandler = lambda _tag: stack.pop()
    reader.CharacterDataHandler = lambda text: stack[-1][2].append(text)
    try:
        reader.Parse(data, True)
    except (expat.ExpatError, ValueError, LookupError) as error:
        raise Unreadable(str(error))

    top = root[1][0]
    if top[0] != "plist" or len(top[1]) != 1 or "".join(top[2]).strip():
        raise Unreadable("not a property list")
    return plist_value(top[1][0])


def plist_value(node):
    tag, children, text = node[0], node[1], "".join(node[2])
    if tag in ("dict", "array"):
        if text.strip():
            raise Unreadable("stray text in <{}>".format(tag))
        if tag == "array":
            return [plist_value(child) for child in children]
        keys, values = children[0::2], children[1::2]
        if len(keys) != len(values) or any(k[0] != "key" or k[1] for k in keys):
            raise Unreadable("a dictionary is not key and value pairs")
        return unique_keys(("".join(k[2]), plist_value(v)) for k, v in zip(keys, values))
    if children:
        raise Unreadable("elements inside <{}>".format(tag))
    if tag == "string":
        return text
    if tag in ("true", "false"):
        return tag == "true"
    if tag in ("integer", "real", "date", "data"):
        return (tag, text)
    raise Unreadable("unknown element <{}>".format(tag))


def read_binary_plist(data):
    if len(data) < 40 or not data.startswith(b"bplist00"):
        raise Unreadable("not a bplist00")
    offset_size, ref_size, count, top, table = struct.unpack(">6x2B3Q", data[-32:])
    if not (1 <= offset_size <= 8 and 1 <= ref_size <= 8 and top < count <= 100000
            and 8 <= table and table + count * offset_size <= len(data) - 32):
        raise Unreadable("bad binary trailer")
    offsets = [int.from_bytes(data[table + i * offset_size:table + (i + 1) * offset_size], "big")
               for i in range(count)]
    cache, active = {}, set()

    def take(start, length):
        if start < 8 or length < 0 or start + length > table:
            raise Unreadable("an object overruns the file")
        return data[start:start + length]

    def obj(index):
        if index in cache:
            return cache[index]
        if index >= count or index in active or len(active) > 64:
            raise Unreadable("bad object reference")
        active.add(index)
        cache[index] = decode(offsets[index])
        active.discard(index)
        return cache[index]

    def decode(at):
        marker = take(at, 1)[0]
        kind, low, at = marker >> 4, marker & 0x0F, at + 1
        if marker in (0x00, 0x08, 0x09):
            return {0x00: None, 0x08: False, 0x09: True}[marker]
        if kind == 1 and low <= 4:
            return int.from_bytes(take(at, 1 << low), "big", signed=low >= 3)
        if marker in (0x22, 0x23):
            return struct.unpack(">f" if low == 2 else ">d", take(at, 1 << low))[0]
        if marker == 0x33:
            return ("date", take(at, 8))
        if kind == 8:
            return ("uid", take(at, low + 1))
        if low == 0x0F:
            size = take(at, 1)[0]
            if size >> 4 != 1 or size & 0x0F > 3:
                raise Unreadable("bad length")
            width = 1 << (size & 0x0F)
            low, at = int.from_bytes(take(at + 1, width), "big"), at + 1 + width
        if kind == 4:
            return ("data", take(at, low))
        if kind in (5, 6):
            try:
                return take(at, low * (kind - 4)).decode("ascii" if kind == 5 else "utf-16-be")
            except UnicodeDecodeError:
                raise Unreadable("bad string")
        if kind in (0xA, 0xD):
            total = low * (2 if kind == 0xD else 1)
            raw = take(at, total * ref_size)
            refs = [int.from_bytes(raw[i:i + ref_size], "big") for i in range(0, len(raw), ref_size)]
            if kind == 0xA:
                return [obj(ref) for ref in refs]
            return unique_keys((obj(k), obj(v)) for k, v in zip(refs[:low], refs[low:]))
        raise Unreadable("unsupported object 0x{:02x}".format(marker))

    return obj(top)


# ----------------------------------------------------------------------- Mach-O
# Constants: macOS 27.0 SDK headers. <mach-o/loader.h> magic :73-93, load commands
# :279-341, platforms :1325-1330, version nibbles xxxx.yy.zz :1298-1313;
# <mach-o/fat.h> :54-80 (the fat header is big-endian on disk); <mach/machine.h>
# cpu types :87-111, subtype mask :136, subtypes :247-344; <ar.h> ARMAG :55.

THIN_MAGIC = {b"\xfe\xed\xfa\xce": (">", False), b"\xce\xfa\xed\xfe": ("<", False),
              b"\xfe\xed\xfa\xcf": (">", True), b"\xcf\xfa\xed\xfe": ("<", True)}
FAT_MAGIC = {b"\xca\xfe\xba\xbe": (">", False), b"\xbe\xba\xfe\xca": ("<", False),
             b"\xca\xfe\xba\xbf": (">", True), b"\xbf\xba\xfe\xca": ("<", True)}
ARCHIVE_MAGIC = (b"!<arch>\n", b"!<thin>\n")
ARCHS = {(0x0100000C, 0): "arm64", (0x0100000C, 2): "arm64e", (0x01000007, 3): "x86_64",
         (0x01000007, 8): "x86_64h", (7, 3): "i386"}
CPU_ARCH_ABI64 = 0x01000000
LITTLE_ENDIAN_CPUS = (0x0100000C, 0x01000007)    # arm64, x86_64: <machine/endian.h>
SUBTYPE_MASK = 0x00FFFFFF
MH_EXECUTE = 0x2            # <mach-o/loader.h> :119
MAX_ALIGN = 15              # 32 KiB; a chosen bound, above the 16 KiB arm64 page
LC_BUILD_VERSION = 0x32
# LC_VERSION_MIN_{MACOSX,IPHONEOS,TVOS,WATCHOS} -> platform number
LC_VERSION_MIN = {0x24: 1, 0x25: 2, 0x2F: 3, 0x30: 4}
PLATFORM_MACOS = 1
LC_RPATH = 0x8000001C
LC_DYLIBS = {0xC: "load", 0x80000018: "weak", 0x8000001F: "reexport", 0x20: "lazy",
             0x80000023: "upward"}


def arch_name(cputype, subtype):
    subtype &= SUBTYPE_MASK
    return ARCHS.get((cputype, subtype), "cpu-{}-{}".format(cputype, subtype))


def dotted(raw):
    return "{}.{}.{}".format(raw >> 16, (raw >> 8) & 0xFF, raw & 0xFF)


def command_string(body, order, least):
    """The NUL-terminated string a load command points to, or None."""
    if len(body) < least:
        return None
    offset = struct.unpack_from(order + "I", body, 8)[0]
    end = body.find(b"\0", offset)
    if offset < least or offset >= len(body) or end < 0:
        return None
    try:
        return body[offset:end].decode("utf-8")
    except UnicodeDecodeError:
        return None


def parse_slice(data):
    """One thin image. Returns (observation, problems)."""
    order, is64 = THIN_MAGIC[data[:4]]
    header = 32 if is64 else 28
    seen = {"arch": None, "cputype": None, "filetype": None, "minimum": None, "dylibs": [],
            "rpaths": [], "commands": []}
    problems, minimums = [], []
    if len(data) < header:
        return seen, ["truncated header"]
    _, cputype, subtype, filetype, ncmds, sizeofcmds, _ = struct.unpack_from(order + "7I", data)
    seen.update(arch=arch_name(cputype, subtype), cputype=cputype, filetype=filetype)
    end = header + sizeofcmds
    if end > len(data):
        return seen, ["load commands overrun the file"]
    at = header
    for _ in range(ncmds):
        if at + 8 > end:
            problems.append("load commands overrun sizeofcmds")
            break
        command, size = struct.unpack_from(order + "2I", data, at)
        if size < 8 or size % (8 if is64 else 4) or at + size > end:
            problems.append("bad load command size {}".format(size))
            break
        body, at = data[at:at + size], at + size
        seen["commands"].append(command)
        if command == LC_BUILD_VERSION:
            if size < 24 or size != 24 + 8 * struct.unpack_from(order + "I", body, 20)[0]:
                problems.append("bad build-version command")
                continue
            platform, minos, sdk = struct.unpack_from(order + "3I", body, 8)
            minimums.append(("LC_BUILD_VERSION", platform, minos, sdk))
        elif command in LC_VERSION_MIN:
            if size != 16:
                problems.append("bad version-min command")
                continue
            minos, sdk = struct.unpack_from(order + "2I", body, 8)
            minimums.append(("LC_VERSION_MIN", LC_VERSION_MIN[command], minos, sdk))
        elif command in LC_DYLIBS:
            name = command_string(body, order, 24)
            if name is None:
                problems.append("unreadable dylib name")
                continue
            seen["dylibs"].append({"command": LC_DYLIBS[command], "name": name})
        elif command == LC_RPATH:
            path = command_string(body, order, 12)
            if path is None:
                problems.append("unreadable run path")
                continue
            seen["rpaths"].append(path)
    else:
        if at != end:
            problems.append("load commands do not fill sizeofcmds")

    if len(minimums) != 1:
        problems.append("{} minimum-OS commands".format(len(minimums)))
    elif minimums[0][1] != PLATFORM_MACOS:
        problems.append("minimum-OS command is for platform {}".format(minimums[0][1]))
    else:
        form, platform, raw, sdk = minimums[0]
        seen["minimum"] = {"form": form, "platform": platform, "raw": raw,
                           "decoded": dotted(raw), "sdk_raw": sdk}
    return seen, problems


def classify(data):
    """G2.2 by content. None for a file that is neither Mach-O nor archive, else
    {"slices": [...], "universal": bool, "problems": [(rule, detail)]}."""
    magic = data[:4]
    result = {"slices": [], "universal": magic in FAT_MAGIC, "problems": []}
    problems = result["problems"]

    def add_slice(part):
        seen, found = parse_slice(part)
        order, header64 = THIN_MAGIC[part[:4]]
        cpu = seen["cputype"]
        if cpu in LITTLE_ENDIAN_CPUS and order != "<":
            problems.append(("G3.1", "Mach-O byte order disagrees with {} ABI".format(seen["arch"])))
        if cpu is not None and header64 != bool(cpu & CPU_ARCH_ABI64):
            problems.append(("G3.1", "Mach-O header width disagrees with {} ABI".format(seen["arch"])))
        result["slices"].append(seen)
        problems.extend(("G3.2", detail) for detail in found)
        return seen

    if data[:8] in ARCHIVE_MAGIC:
        problems.append(("G2.2", "static archive"))
    elif magic in THIN_MAGIC:
        add_slice(data)
    elif magic in FAT_MAGIC:
        order, is64 = FAT_MAGIC[magic]
        if order != ">":
            problems.append(("G2.2", "universal table is not big-endian"))
        entry = 32 if is64 else 20
        count = struct.unpack_from(order + "I", data, 4)[0] if len(data) >= 8 else 0
        table_end = 8 + count * entry
        if not 0 < count <= 16 or table_end > len(data):
            problems.append(("G2.2", "unreadable universal header"))
            return result
        spans = []
        for index in range(count):
            cputype, subtype, offset, size, align = struct.unpack_from(
                order + ("2I2QI" if is64 else "5I"), data, 8 + index * entry)
            if align > MAX_ALIGN or offset % (1 << align):
                problems.append(("G2.2", "slice offset {} breaks the declared alignment 2^{}".format(
                    offset, align)))
            if offset < table_end or any(offset < b and a < offset + size for a, b in spans):
                problems.append(("G2.2", "overlapping universal slices"))
                continue
            spans.append((offset, offset + size))
            part = data[offset:offset + size]
            if offset + size > len(data):
                problems.append(("G3.2", "slice is truncated"))
                if part[:4] not in THIN_MAGIC:
                    continue
            if part[:4] not in THIN_MAGIC:
                problems.append(("G2.2", "universal slice is not a Mach-O"))
                continue
            seen = add_slice(part)
            if (seen["cputype"], seen["arch"]) != (cputype, arch_name(cputype, subtype)) \
                    and seen["cputype"] is not None:
                problems.append(("G3.2", "slice header and universal header disagree"))
        archs = [s["arch"] for s in result["slices"]]
        if len(archs) != len(set(archs)):
            problems.append(("G3.1", "an architecture is listed twice"))
    else:
        return None
    return result


# ------------------------------------------------------------------- containers

APP = "DohFlow.app"
PLIST = "Contents/Info.plist"
MANIFEST_MEMBERS = {"version", "notes", "pub_date", "minimumSystemVersion", "platforms"}
MANIFEST_PLATFORMS = {"darwin-aarch64", "darwin-x86_64"}
MANIFEST_PLATFORM_MEMBERS = {"url", "signature"}
SYSTEM_ROOTS = ("/usr/lib/", "/System/Library/")
TAR_LIMIT = 1 << 30
APPROVED_COMPONENTS = (
    {"path": "Contents/MacOS/personal-cfo-desktop", "role": "main",
     "archs": ("arm64", "x86_64")},
)


def fold(name):
    """Names that one macOS volume could treat as the same entry compare equal."""
    return unicodedata.normalize("NFD", unicodedata.normalize("NFD", name).casefold())


class Tree:
    """One app copy: entries by relative path, and the bytes of its regular files."""

    def __init__(self):
        self.entries, self.data = {}, {}

    def file(self, path, data, mode):
        self.entries[path] = {"type": "file", "size": len(data), "sha256": sha256(data),
                              "mode": stat.S_IMODE(mode)}
        self.data[path] = data

    def directory(self, path, mode):
        self.entries[path] = {"type": "dir", "mode": stat.S_IMODE(mode)}

    def resolve(self, path, strict=False):
        """Where `path` leads inside the app, following links; None if it leaves or loops.
        `strict` also requires everything it passes through to be an existing directory."""
        links = {fold(p): e["target"] for p, e in self.entries.items() if e["type"] == "link"}
        pending, done, hops = path.split("/"), [], 0
        while pending:
            if strict and done and self.entries.get("/".join(done), {}).get("type") != "dir":
                return None
            part = pending.pop(0)
            if part in ("", "."):
                continue
            if part == "..":
                if not done:
                    return None
                done.pop()
                continue
            done.append(part)
            target = links.get(fold("/".join(done)))
            if target is not None:
                hops += 1
                if hops > 40 or target.startswith("/"):
                    return None
                done.pop()
                pending = target.split("/") + pending
        return "/".join(done)

    def escaping_links(self):
        found = []
        for path, entry in sorted(self.entries.items()):
            if entry["type"] == "link" and (entry["target"].startswith("/")
                                            or self.resolve(path) is None):
                found.append(path)
        return found


def read_volume(root, failures):
    """G1.1: the whole volume. Returns (app tree, entries outside the app) or None."""
    app, outside, pending, app_is_directory = Tree(), {}, [""], False
    try:
        while pending:
            parent = pending.pop()
            with os.scandir(os.path.join(root, parent) if parent else root) as listing:
                for item in listing:
                    path = posixpath.join(parent, item.name)
                    inner = path[len(APP) + 1:] if path.startswith(APP + "/") else None
                    mode = item.stat(follow_symlinks=False).st_mode
                    # Elevated access must not hide an unreadable package.
                    if (stat.S_ISREG(mode) or stat.S_ISDIR(mode)) and not mode & stat.S_IRUSR:
                        raise PermissionError("owner cannot read {!r}".format(path))
                    if stat.S_ISDIR(mode) and not mode & stat.S_IXUSR:
                        raise PermissionError("owner cannot search {!r}".format(path))
                    if path == APP:
                        app_is_directory = stat.S_ISDIR(mode)
                        if app_is_directory:
                            app.directory(".", mode)
                    if stat.S_ISREG(mode):
                        data = read_regular(item.path)
                        if inner is not None:
                            app.file(inner, data, mode)
                            continue
                        entry = {"type": "file", "size": len(data), "sha256": sha256(data)}
                        if classify(data) is not None:
                            failures.add("G1.1", "Mach-O or archive outside the app: {}".format(path))
                    elif stat.S_ISDIR(mode):
                        entry = {"type": "dir", "mode": stat.S_IMODE(mode)}
                        pending.append(path)
                    elif stat.S_ISLNK(mode):
                        entry = {"type": "link", "target": os.readlink(item.path)}
                    else:
                        failures.add("G1.3", "special file on the volume: {}".format(path))
                        continue
                    if inner is not None:
                        app.entries[inner] = entry
                    elif path != APP:
                        outside[path] = entry
    except OSError as error:
        failures.add("G1.3", "cannot read the volume: {}".format(error))
        return None
    if not app_is_directory:
        failures.add("G1.1", "no {} directory at the volume root".format(APP))
        return None
    for path in app.escaping_links():
        # Content rule, not a container failure: the rest is still inspected.
        failures.add("G2.1", "link leaves the app: {}".format(path), "dmg")
    return app, outside


def open_tarball(path):
    """G1.3: the member list and the whole stream, refusing anything cut short."""
    with gzip.GzipFile(fileobj=io.BytesIO(read_regular(path))) as stream:
        raw = stream.read(TAR_LIMIT + 1)
    if len(raw) > TAR_LIMIT:
        raise Unreadable("tarball larger than the inspection limit")
    archive = tarfile.open(fileobj=io.BytesIO(raw), mode="r:")
    members = archive.getmembers()
    if not members:
        raise Unreadable("empty tarball")
    last = members[-1]
    end = last.offset_data + ((last.size + 511) // 512 * 512 if last.isreg() else 0)
    # tarfile stops in silence at a bad header or a missing end marker.
    if len(raw) - end < 1024 or raw[end:].strip(b"\0"):
        raise Unreadable("the archive does not end cleanly")
    return archive, members


def materialize(view, root):
    """Write an already accepted member view under the empty directory `root`.
    Links go last, so nothing is ever written through one."""
    app = os.path.join(root, APP)
    os.mkdir(app, 0o700)
    ordered = sorted((p, e) for p, e in view.entries.items() if p != ".")
    for path, entry in ordered:
        if entry["type"] == "dir":
            os.mkdir(os.path.join(app, path), 0o700)
    for path, entry in ordered:
        if entry["type"] == "file":
            with open(os.path.join(app, path), "xb", opener=lambda p, f: os.open(p, f, 0o600)) as handle:
                handle.write(view.data[path])
    for path, entry in ordered:
        if entry["type"] == "link":
            os.symlink(entry["target"], os.path.join(app, path))


def extract(view, failures):
    """G1.2: the accepted members, extracted into a new private directory and read back.
    Check the private scratch modes, never apply member privileges or substitute
    scratch permissions for the declared modes in the comparison inventory."""
    try:
        with tempfile.TemporaryDirectory(prefix="staged-min-os.") as root:
            materialize(view, root)
            found = Failures()
            volume = read_volume(root, found)
    except OSError as error:
        failures.add("G1.3", "cannot extract the tarball: {}".format(error), "tarball")
        return None
    scratch_modes = {"file": 0o600, "dir": 0o700}
    expected = {path: dict(entry, mode=scratch_modes[entry["type"]]) if "mode" in entry else entry
                for path, entry in view.entries.items()}
    if found or volume is None or volume[1] or volume[0].entries != expected:
        failures.add("G1.3", "the extracted tree differs from the member list", "tarball")
        return None
    return view


def read_tarball(path, failures):
    """G1.2: every member, links included, is accepted before anything is written."""
    try:
        archive, members = open_tarball(path)
        spellings, names, kinds, bad = {}, set(), {}, False

        def block(detail):
            failures.add("G1.2", detail, "tarball")

        for member in members:
            name, parts = member.name, member.name.split("/")
            if any(part in ("", ".", "..") for part in parts) or parts[0] != APP:
                block("member outside {} or not canonical: {!r}".format(APP, name))
                bad = True
                continue
            if not (member.isdir() or member.issym() or (member.isreg() and member.sparse is None)) \
                    or (name == APP and not member.isdir()):
                block("member type not allowed: {!r}".format(name))
                bad = True
            if (member.isreg() or member.isdir()) and not member.mode & stat.S_IRUSR:
                raise Unreadable("owner cannot read {!r}".format(name))
            if member.isdir() and not member.mode & stat.S_IXUSR:
                block("directory its owner cannot search: {!r}".format(name))
                bad = True
            for depth in range(1, len(parts) + 1):
                prefix = "/".join(parts[:depth])
                if spellings.setdefault(fold(prefix), prefix) != prefix:
                    block("paths differ only in case or form: {!r}".format(prefix))
                    bad = True
            if fold(name) in names:
                block("two members with one path: {!r}".format(name))
                bad = True
            names.add(fold(name))
            kinds[name] = "dir" if member.isdir() else "other"
        for name in kinds:
            parts = name.split("/")
            for depth in range(1, len(parts)):
                if kinds.get("/".join(parts[:depth]), "dir") != "dir":
                    block("member beneath a file or link: {!r}".format(name))
                    bad = True
        if bad:
            return None

        view = Tree()
        # Implicit parents have no member mode; use the conventional 0755.
        view.directory(".", 0o755)
        for member in members:
            inner = member.name[len(APP) + 1:]
            parts = inner.split("/")
            for depth in range(1, len(parts)):
                view.entries.setdefault("/".join(parts[:depth]), {"type": "dir", "mode": 0o755})
            if member.isreg():
                data = archive.extractfile(member).read()
                if len(data) != member.size:
                    raise Unreadable("short member {!r}".format(member.name))
                view.file(inner, data, member.mode)
            elif member.issym():
                view.entries[inner] = {"type": "link", "target": member.linkname}
            else:
                view.directory(inner or ".", member.mode)
    except (OSError, EOFError, zlib.error, tarfile.TarError, Unreadable, ValueError) as error:
        failures.add("G1.3", "cannot read the tarball: {}".format(error), "tarball")
        return None
    escaping = view.escaping_links()
    for path in escaping:
        failures.add("G1.2", "link leaves the app: {}".format(path), "tarball")
        failures.add("G2.1", "link leaves the app: {}".format(path), "tarball")
    return None if escaping else extract(view, failures)


# ---------------------------------------------------------------------- content

def check_copy(copy, app, floor, version, components, failures):
    """G2-G5 and the plist rules for one app copy. Returns its observations."""
    approved = {entry["path"]: entry for entry in components}
    main = next(entry["path"] for entry in components if entry["role"] == "main")
    machos = {}

    def block(rule, detail):
        failures.add(rule, detail, copy)

    for path, data in sorted(app.data.items()):
        found = classify(data)
        if found is None:
            continue
        for rule, detail in found["problems"]:
            block(rule, "{}: {}".format(path, detail))
        if not found["slices"]:
            continue
        machos[path] = {"universal": found["universal"], "slices": found["slices"]}

        entry = approved.get(path)
        archs = sorted({s["arch"] for s in found["slices"] if s["arch"]})
        if entry is None:
            block("G2.3", "unlisted Mach-O: {}".format(path))
        if path == main:
            if not found["universal"] or len(found["slices"]) != len(entry["archs"]) \
                    or archs != sorted(entry["archs"]):
                block("G3.1", "main executable slices are {}".format(archs))
            if any(s["filetype"] != MH_EXECUTE for s in found["slices"]):
                block("G3.1", "a main slice is not an executable (MH_EXECUTE)")
            if app.entries[path]["mode"] & 0o111 != 0o111:
                block("G3.1", "main executable lacks execute permission")
        elif entry is not None and archs != sorted(entry["archs"]):
            block("G2.3", "{}: slices are {}, approved {}".format(path, archs, entry["archs"]))

        limit = floor
        if entry is not None and path != main:
            limit = min(floor, version_key(entry["max_min"]))
        for part in found["slices"]:
            if part["minimum"] is None:
                continue
            raw = part["minimum"]["raw"]
            value = (raw >> 16, (raw >> 8) & 0xFF, raw & 0xFF)
            where = "{} [{}] minimum is {}".format(path, part["arch"], part["minimum"]["decoded"])
            if path == main:
                if value != floor:
                    block("G4.2", where)
            elif value > limit:
                block("G4.3", where)

    for path in approved:
        if path not in machos:
            block("G2.3", "approved component is not a Mach-O in this copy: {}".format(path))
    check_dependencies(app, machos, main, block)
    return {"entries": app.entries, "machos": machos,
            "plist": check_plist(app, main, floor, version, block)}


def check_dependencies(app, machos, main, block):
    """G5.2: a system path, or an inventoried Mach-O in this copy with the same slice."""
    def expand(text, loader):
        for token, base in (("@executable_path", posixpath.dirname(main)),
                            ("@loader_path", posixpath.dirname(loader))):
            if text == token or text.startswith(token + "/"):
                return base + text[len(token):]
        return None

    def carries(path, arch):
        return path in machos and any(s["arch"] == arch for s in machos[path]["slices"])

    def resolve(name, loader, part):
        if name.startswith(SYSTEM_ROOTS):
            return "system" if posixpath.normpath(name) == name else None
        if not name.startswith("@rpath/"):
            path = expand(name, loader)
            target = None if path is None else app.resolve(path, strict=True)
            return target if carries(target, part["arch"]) else None
        searched = [(rpath, loader) for rpath in part["rpaths"]]
        if loader != main:
            searched += [(rpath, main) for other in machos.get(main, {}).get("slices", [])
                         if other["arch"] == part["arch"] for rpath in other["rpaths"]]
        for rpath, owner in searched:
            base = expand(rpath, owner)
            # A search directory outside the app is tried first at run time: unaccounted.
            if base is None or app.resolve(base + name[len("@rpath"):]) is None:
                return None
            path = app.resolve(base + name[len("@rpath"):], strict=True)
            if path is None:    # nothing there at run time: the next run path is tried
                continue
            if carries(path, part["arch"]):
                return path
            if path in app.entries:
                return None
        return None

    for loader, image in sorted(machos.items()):
        for part in image["slices"]:
            for dependency in part["dylibs"]:
                dependency["resolves_to"] = resolve(dependency["name"], loader, part)
                if dependency["resolves_to"] is None:
                    block("G5.2", "{} [{}]: unaccounted dependency {}".format(
                        loader, part["arch"], dependency["name"]))


def check_plist(app, main, floor, version, block):
    data = app.data.get(PLIST)
    if data is None:
        block("G4.4", "{} is absent or not a regular file".format(PLIST))
        return None
    try:
        form, values = read_plist(data)
    except Unreadable as error:
        block("G4.7", "{}: {}".format(PLIST, error))
        return None
    text = values.get("LSMinimumSystemVersion")
    if isinstance(text, str) and version_key(text) is None:
        block("G4.1", "LSMinimumSystemVersion {!r} is not a version".format(text))
    if version_key(text) != floor:
        block("G4.4", "LSMinimumSystemVersion is {!r}".format(text))
    if "LSMinimumSystemVersionByArchitecture" in values:
        block("G4.4", "LSMinimumSystemVersionByArchitecture is present")
    if values.get("CFBundleExecutable") != posixpath.basename(main):
        block("G2.4", "CFBundleExecutable is {!r}".format(values.get("CFBundleExecutable")))
    if values.get("CFBundleShortVersionString") != version:
        block("G6.4", "CFBundleShortVersionString is {!r}".format(
            values.get("CFBundleShortVersionString")))
    identifier = values.get("CFBundleIdentifier")
    if not isinstance(identifier, str) or not identifier:
        block("G6.4", "CFBundleIdentifier is absent")
    return {"form": form, "sha256": sha256(data), "LSMinimumSystemVersion": text,
            "CFBundleIdentifier": identifier}


def check_manifest(path, floor, version, failures):
    try:
        manifest = read_json(read_regular(path))
    except (OSError, Unreadable) as error:
        failures.add("G4.6", "latest.json: {}".format(error))
        return None
    platforms = manifest.get("platforms")
    if set(manifest) != MANIFEST_MEMBERS or not isinstance(platforms, dict) \
            or set(platforms) != MANIFEST_PLATFORMS \
            or any(not isinstance(p, dict) or set(p) != MANIFEST_PLATFORM_MEMBERS
                   for p in platforms.values()):
        failures.add("G4.6", "latest.json members are not exactly the writer's")
    text = manifest.get("minimumSystemVersion")
    if isinstance(text, str) and version_key(text) is None:
        failures.add("G4.1", "minimumSystemVersion {!r} is not a version".format(text))
    if version_key(text) != floor:
        failures.add("G4.5", "minimumSystemVersion is {!r}".format(text))
    if manifest.get("version") != version:
        failures.add("G4.5", "version is {!r}".format(manifest.get("version")))
    return {"minimumSystemVersion": text, "version": manifest.get("version")}


def compare_copies(dmg, tar, trees, failures):
    """G6. No expected difference is approved, so every difference blocks."""
    machos = set(dmg["machos"]) | set(tar["machos"])
    for path in sorted(set(trees[0].entries) | set(trees[1].entries)):
        left, right = trees[0].entries.get(path), trees[1].entries.get(path)
        if path in machos:
            if path not in dmg["machos"] or path not in tar["machos"] or left != right:
                failures.add("G6.1", "Mach-O differs between the copies: {}".format(path))
        elif left != right:
            rule = "G6.2" if path == PLIST else "G6.3"
            failures.add(rule, "differs between the copies: {}".format(path))
    ids = [copy["plist"] and copy["plist"]["CFBundleIdentifier"] for copy in (dmg, tar)]
    if dmg["plist"] and tar["plist"] and ids[0] != ids[1]:
        failures.add("G6.4", "CFBundleIdentifier differs between the copies")


def config_floor(config_path, failures):
    try:
        value = read_json(read_regular(config_path))
    except (OSError, Unreadable) as error:
        failures.add("G4.6", "config at the release commit: {}".format(error))
        return None
    for name in ("bundle", "macOS", "minimumSystemVersion"):
        value = value.get(name) if isinstance(value, dict) else None
    return value


def inspect_staged(assets_dir, dmg_root, config_path, release_sha, floor, version, approval_id,
                   components=APPROVED_COMPONENTS):
    """Content observations. Returns (failures, observations); never a verdict."""
    failures = Failures()
    seen = {"inputs": {"approval_id": approval_id, "release_sha": release_sha, "floor": floor,
                       "version": version}}
    wanted = version_key(floor)
    if not re.fullmatch(r"[0-9a-f]{40}", release_sha):
        failures.add("G0.1", "release commit is not 40 lower-case hex characters")
    if wanted is None:
        failures.add("G0.1", "floor is not a version")
    for label, text in (("version", version), ("approval ID", approval_id)):
        if not re.fullmatch(r"\S+", text):
            failures.add("G0.1", "{} is empty or holds white space".format(label))
    if failures:
        return failures, seen

    seen["config_floor"] = config_floor(config_path, failures)
    if version_key(seen["config_floor"]) != wanted:
        failures.add("G0.2", "the config's floor is {!r}, approved {}".format(
            seen["config_floor"], floor))
    if failures:
        return failures, seen

    volume = read_volume(dmg_root, failures)
    tar = read_tarball(os.path.join(assets_dir, "DohFlow.app.tar.gz"), failures)
    if volume is None or tar is None or any(f["rule"].startswith("G1.") for f in failures):
        return failures, seen
    dmg, seen["volume_outside_app"] = volume

    seen["copies"] = {
        name: check_copy(name, tree, wanted, version, components, failures)
        for name, tree in (("dmg", dmg), ("tarball", tar))}
    seen["manifest"] = check_manifest(os.path.join(assets_dir, "latest.json"), wanted, version,
                                      failures)
    compare_copies(seen["copies"]["dmg"], seen["copies"]["tarball"], (dmg, tar), failures)
    return failures, seen


# ------------------------------------------------------------------------ entry

def parser():
    top = argparse.ArgumentParser(prog="check-staged-min-os.py", description=__doc__,
                                  formatter_class=argparse.RawDescriptionHelpFormatter,
                                  allow_abbrev=False)
    modes = top.add_subparsers(dest="mode", required=True)
    one = modes.add_parser("verify-set", allow_abbrev=False)
    one.add_argument("--assets-dir", required=True)
    one.add_argument("--phase", required=True, choices=["first", "last", "R1", "R2"])
    one.add_argument("--role", required=True, choices=["producer", "reviewer", "publisher"])
    one.add_argument("--expect-set-digest")
    two = modes.add_parser("inspect", allow_abbrev=False)
    for name in ("--assets-dir", "--dmg-root", "--config-at-sha", "--release-sha", "--floor",
                 "--version", "--approval-id"):
        two.add_argument(name, required=True)
    return top


def main(argv=None):
    args = parser().parse_args(argv)
    try:
        if args.mode == "verify-set":
            failures, observations = verify_set(
                args.assets_dir, args.phase, args.role, args.expect_set_digest)
        else:
            failures, observations = inspect_staged(
                args.assets_dir, args.dmg_root, args.config_at_sha, args.release_sha,
                args.floor, args.version, args.approval_id)
    except UsageError as error:
        print("check-staged-min-os: usage: {}".format(error), file=sys.stderr)
        return 2
    except Exception as error:  # anything unforeseen blocks
        print("check-staged-min-os: internal error: {!r}".format(error), file=sys.stderr)
        return 2
    json.dump({"mode": args.mode, "status": "blocked" if failures else "phase-ok",
               "failures": failures, "observations": observations},
              sys.stdout, indent=1, sort_keys=True)
    sys.stdout.write("\n")
    for failure in failures:
        print("BLOCK {}: {}".format(failure["rule"], failure["detail"]), file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
