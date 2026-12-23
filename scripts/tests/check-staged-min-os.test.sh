#!/usr/bin/env bash
#
# Offline directory-layer tests for scripts/check-staged-min-os.py (personal-cfo-wd7ep).
#
# Every package, app bundle and Mach-O here is invented bytes generated into a
# temporary directory: header-sized synthetic files, no compiled binary, no real
# package or disk image. The "mounted volume" is a plain directory. Nothing is
# built, mounted, executed or fetched.
#
# Row ids (P1, L2, C7, K5, ...) are the staged minimum-macOS gate's case matrix.
#
# NOT COVERED: attaching a real disk image (macOS-only container layer), the
# publisher wiring, evidence finalization, and the rows only an operator can check.
#
# RUN
#   bash scripts/tests/check-staged-min-os.test.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
export CHECKER="$REPO_ROOT/scripts/check-staged-min-os.py"
[ -f "$CHECKER" ] || { echo "no checker at $CHECKER" >&2; exit 1; }

PYTHONDONTWRITEBYTECODE=1 python3 - <<'PY'
import datetime
import gzip
import hashlib
import importlib.util
import io
import json
import os
import plistlib
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest

CHECKER = os.environ["CHECKER"]


def load_checker(source=None):
    """Load the checker as a module; `source` loads a mutated copy instead."""
    spec = importlib.util.spec_from_file_location("staged_min_os", CHECKER)
    module = importlib.util.module_from_spec(spec)
    if source is None:
        with open(CHECKER, "rb") as handle:
            source = handle.read().decode("utf-8")
    exec(compile(source, CHECKER, "exec"), module.__dict__)
    return module


checker = load_checker()

PAYLOADS = ("DohFlow.dmg", "DohFlow.app.tar.gz", "DohFlow.app.tar.gz.sig", "latest.json")
SUMS = "SHA256SUMS.txt"


def sha(data):
    return hashlib.sha256(data).hexdigest()


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as handle:
        handle.write(data)


def read(path):
    with open(path, "rb") as handle:
        return handle.read()


def sums_line(name, data):
    return "{}  {}\n".format(sha(data), name).encode()


def write_sums(directory):
    write(os.path.join(directory, SUMS),
          b"".join(sums_line(n, read(os.path.join(directory, n))) for n in PAYLOADS))


def digest(directory):
    return sha(read(os.path.join(directory, SUMS)))


def rules(failures):
    return sorted({f["rule"] for f in failures})


class Base(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="staged-min-os-test.")
        self.addCleanup(self._tmp.cleanup)
        self.tmp = self._tmp.name


# ---------------------------------------------------------------- set rule (G9)

class SetRule(Base):
    module = checker

    def setUp(self):
        super().setUp()
        self.assets = os.path.join(self.tmp, "release-assets")
        for index, name in enumerate(PAYLOADS):
            write(os.path.join(self.assets, name), b"invented payload %d" % index)
        write_sums(self.assets)
        self.d = digest(self.assets)

    def path(self, name):
        return os.path.join(self.assets, name)

    def run_set(self, phase="first", role="producer", expect=None):
        return self.module.verify_set(self.assets, phase, role, expect)

    def lines(self):
        return read(self.path(SUMS)).splitlines(True)

    def set_sums(self, lines):
        write(self.path(SUMS), b"".join(lines))

    def assertRules(self, result, *expected):
        self.assertEqual(rules(result[0]), sorted(expected), result[0])

    def test_P1_valid_set_for_every_phase_and_role(self):
        self.assertRules(self.run_set())
        for phase, role in (("last", "producer"), ("first", "reviewer"), ("last", "reviewer"),
                            ("R1", "publisher"), ("R2", "publisher")):
            self.assertRules(self.run_set(phase, role, self.d))

    def test_P1_observations(self):
        _, seen = self.run_set("first", "reviewer", self.d)
        self.assertEqual(seen["observed_digest"], self.d)
        self.assertEqual(seen["expected_digest"], self.d)
        self.assertEqual([p["name"] for p in seen["payloads"]], list(PAYLOADS))
        for row in seen["payloads"]:
            data = read(self.path(row["name"]))
            self.assertEqual((row["size"], row["listed"], row["computed"]),
                             (len(data), sha(data), sha(data)))
        self.assertEqual(len({self.d} | {p["computed"] for p in seen["payloads"]}), 5)

    def test_only_producer_first_omits_the_digest(self):
        for phase, role in (("last", "producer"), ("first", "reviewer"), ("last", "reviewer"),
                            ("R1", "publisher"), ("R2", "publisher")):
            self.assertRules(self.run_set(phase, role, None), "G9.6")
        with self.assertRaises(checker.UsageError):
            self.run_set("first", "producer", self.d)
        for phase, role in (("R1", "producer"), ("first", "publisher"), ("R2", "reviewer")):
            with self.assertRaises(checker.UsageError):
                self.run_set(phase, role, self.d)

    def test_malformed_expected_digest(self):
        for bad in ("", "abc", self.d.upper(), self.d + "\n"):
            self.assertRules(self.run_set("R1", "publisher", bad), "G9.6")

    def test_W3_entry_does_not_match_file(self):
        lines = self.lines()
        lines[1] = sums_line(PAYLOADS[1], b"something else")
        self.set_sums(lines)
        self.assertRules(self.run_set(), "G9.5")

    def test_X6_sixth_entry(self):
        write(self.path(".DS_Store"), b"x")
        self.assertRules(self.run_set(), "G9.1")

    def test_G9_1_missing_link_and_directory(self):
        os.remove(self.path(PAYLOADS[2]))
        self.assertRules(self.run_set(), "G9.1", "G9.6")
        os.mkdir(self.path(PAYLOADS[2]))
        self.assertRules(self.run_set(), "G9.1", "G9.6")
        os.rmdir(self.path(PAYLOADS[2]))
        outside = os.path.join(self.tmp, "outside")
        write(outside, b"invented payload 2")
        os.symlink(outside, self.path(PAYLOADS[2]))
        self.assertRules(self.run_set(), "G9.1", "G9.6")

    def test_G9_6_unlistable_location(self):
        self.assets = os.path.join(self.tmp, "absent")
        self.assertRules(self.run_set(), "G9.6")

    def test_C1_one_name_twice_one_missing(self):
        lines = self.lines()
        self.set_sums([lines[0], lines[0], lines[2], lines[3]])
        self.assertRules(self.run_set(), "G9.4")

    def test_C2_fifth_line(self):
        self.set_sums(self.lines() + [self.lines()[1]])
        self.assertRules(self.run_set(), "G9.3")

    def test_C3_alias(self):
        lines = self.lines()
        lines[1] = lines[1].replace(b"  ", b"  ./")
        self.set_sums(lines)
        self.assertRules(self.run_set(), "G9.4")

    def test_C4_upper_case_hex(self):
        lines = self.lines()
        lines[0] = lines[0][:64].upper() + lines[0][64:]
        self.set_sums(lines)
        self.assertRules(self.run_set(), "G9.3")

    def test_C5_entry_names_the_sums_file(self):
        lines = self.lines()
        lines[3] = lines[3].replace(b"latest.json", SUMS.encode())
        self.set_sums(lines)
        self.assertRules(self.run_set(), "G9.4")

    def test_G9_3_other_malformed_forms(self):
        good = b"".join(self.lines())
        first = self.lines()[0]
        for bad in (good[:-1], good + b"\n", good.replace(b"\n", b"\r\n"), b"\xef\xbb\xbf" + good,
                    good.replace(b"  ", b" *"), good.replace(b"  ", b"  *"), b"\\" + good,
                    b" " + good, good.replace(first, first[:-1] + b" \n"), good.replace(first, first[1:])):
            write(self.path(SUMS), bad)
            self.assertRules(self.run_set(), "G9.3")

    def test_C6_consistent_set_other_digest(self):
        write(self.path(PAYLOADS[0]), b"a different image")
        write_sums(self.assets)
        self.assertRules(self.run_set("first", "reviewer", self.d), "G9.2")

    def test_W5_W8_regenerated_set_fails_recheck(self):
        write(self.path(PAYLOADS[1]), b"a different tarball")
        write_sums(self.assets)
        self.assertRules(self.run_set("R1", "publisher", self.d), "G9.2")
        self.assertRules(self.run_set("R2", "publisher", self.d), "G9.2")

    def test_C7_C8_payload_replaced_digest_unchanged(self):
        write(self.path(PAYLOADS[1]), b"a different tarball")
        self.assertEqual(digest(self.assets), self.d)
        self.assertRules(self.run_set("R1", "publisher", self.d), "G9.5")
        self.assertRules(self.run_set("R2", "publisher", self.d), "G9.5")

    def test_C9_missing_and_C10_sixth_asset_at_R2(self):
        write(self.path("extra"), b"x")
        self.assertRules(self.run_set("R2", "publisher", self.d), "G9.1")
        os.remove(self.path("extra"))
        os.remove(self.path(PAYLOADS[3]))
        self.assertRules(self.run_set("R2", "publisher", self.d), "G9.1", "G9.6")

    def test_C11_replaced_between_first_and_last_read(self):
        for role, first_expect in (("producer", None), ("reviewer", self.d)):
            write(self.path(PAYLOADS[1]), b"invented payload 1")
            self.assertRules(self.run_set("first", role, first_expect))
            write(self.path(PAYLOADS[1]), b"swapped after inspection")
            self.assertRules(self.run_set("last", role, self.d), "G9.5")

    def cli(self, *args):
        return subprocess.run([sys.executable, "-I", CHECKER, *args], capture_output=True, text=True)

    def test_cli_verify_set_exit_codes(self):
        base = ["verify-set", "--assets-dir", self.assets]
        ok = self.cli(*base, "--phase", "first", "--role", "producer")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(json.loads(ok.stdout)["status"], "phase-ok")
        self.assertNotIn("PASS", ok.stdout + ok.stderr)
        bad = self.cli(*base, "--phase", "R1", "--role", "publisher", "--expect-set-digest", "0" * 64)
        self.assertEqual(bad.returncode, 1)
        self.assertIn("BLOCK G9.2", bad.stderr)
        usage = self.cli(*base, "--phase", "R1", "--role", "producer")
        self.assertEqual(usage.returncode, 2)
        self.assertEqual(self.cli("verify-set").returncode, 2)



# ------------------------------------------------------------ synthetic inputs

SOURCE_SHA = "0123456789abcdef0123456789abcdef01234567"
APPROVAL = "synthetic-approval-1"
VERSION = "9.8.7"
MAIN = "Contents/MacOS/personal-cfo-desktop"
HELPER = "Contents/Frameworks/libsynthetic.dylib"
PLIST = "Contents/Info.plist"

ARM64, ARM64E = (0x0100000C, 0), (0x0100000C, 2)
X86_64 = (0x01000007, 3)
LOAD_DYLIB, LOAD_WEAK, LOAD_UPWARD = 0xC, 0x80000018, 0x80000023
BUILD_VERSION, VERSION_MIN_MACOS, VERSION_MIN_IOS = 0x32, 0x24, 0x25


def version(major, minor=0, patch=0):
    return (major << 16) | (minor << 8) | patch


def build(minos, platform=1):
    return struct.pack("<6I", BUILD_VERSION, 24, platform, minos, version(27), 0)


def version_min(minos, command=VERSION_MIN_MACOS):
    return struct.pack("<4I", command, 16, minos, version(27))


def padded(text):
    raw = text.encode() + b"\0"
    return raw + b"\0" * (-len(raw) % 8)


def dylib(name, command=LOAD_DYLIB):
    raw = padded(name)
    return struct.pack("<6I", command, 24 + len(raw), 24, 0, 0, 0) + raw


def rpath(path):
    raw = padded(path)
    total = 12 + len(raw)
    fill = -total % 8
    return struct.pack("<3I", 0x8000001C, total + fill, 12) + raw + b"\0" * fill


def thin(arch, *commands):
    body = b"".join(commands)
    return struct.pack("<8I", 0xFEEDFACF, arch[0], arch[1], 2, len(commands), len(body), 0, 0) + body


def fat(*slices):
    """slices: (arch, bytes). The fat header is big-endian, slices 16-byte aligned."""
    offset = (8 + 20 * len(slices) + 15) // 16 * 16
    table, body = b"", b""
    for arch, data in slices:
        table += struct.pack(">5I", arch[0], arch[1], offset + len(body), len(data), 4)
        body += data + b"\0" * (-len(data) % 16)
    head = struct.pack(">2I", 0xCAFEBABE, len(slices)) + table
    return head + b"\0" * (offset - len(head)) + body


def fat_as(order, wide, *slices):
    """A universal file with a chosen table byte order and width; fat() is the usual form."""
    entry, magic = (32, 0xCAFEBABF) if wide else (20, 0xCAFEBABE)
    offset = (8 + entry * len(slices) + 15) // 16 * 16
    table, body = b"", b""
    for arch, data in slices:
        fields = (arch[0], arch[1], offset + len(body), len(data), 4) + ((0,) if wide else ())
        table += struct.pack(order + ("2I2Q2I" if wide else "5I"), *fields)
        body += data + b"\0" * (-len(data) % 16)
    head = struct.pack(order + "2I", magic, len(slices)) + table
    return head + b"\0" * (offset - len(head)) + body


def big_endian(image):
    """Byte-swap an image made only of 32-bit words (header plus build version)."""
    words = len(image) // 4
    return struct.pack(">%dI" % words, *struct.unpack("<%dI" % words, image))


def universal(arm=(15, 0), intel=(15, 0), extra=()):
    commands = [dylib("/usr/lib/libSystem.B.dylib"), *extra]
    return fat((ARM64, thin(ARM64, build(version(*arm)), *commands)),
               (X86_64, thin(X86_64, version_min(version(*intel)), *commands)))


def plist_values(floor="15.0", ver=VERSION, **more):
    values = {"CFBundleExecutable": "personal-cfo-desktop", "CFBundleIdentifier": "test.invented.app",
              "CFBundleShortVersionString": ver, "LSMinimumSystemVersion": floor}
    values.update(more)
    return values


def xml_plist(values=None, raw_extra=""):
    data = plistlib.dumps(values if values is not None else plist_values())
    if raw_extra:
        data = data.replace(b"</dict>\n</plist>", raw_extra.encode() + b"</dict>\n</plist>")
    return data


def binary_plist(pairs):
    """A bplist00 dictionary of strings written pair by pair, so a key may repeat."""
    strings = [k for k, _ in pairs] + [v for _, v in pairs]
    count = len(pairs)
    objects = [bytes([0xD0 | count]) + bytes(range(1, 2 * count + 1))]
    for text in strings:
        raw = text.encode("ascii")
        head = bytes([0x50 | len(raw)]) if len(raw) < 15 else bytes([0x5F, 0x10, len(raw)])
        objects.append(head + raw)
    out, offsets = b"bplist00", []
    for item in objects:
        offsets.append(len(out))
        out += item
    table = len(out)
    out += b"".join(struct.pack(">H", o) for o in offsets)
    return out + struct.pack(">6x2B3Q", 2, 1, len(objects), 0, table)


def manifest(floor="15.0", ver=VERSION):
    platform = {"url": "https://example.invalid/DohFlow.app.tar.gz", "signature": "invented"}
    return json.dumps({"version": ver, "notes": "invented", "pub_date": "2000-01-01T00:00:00Z",
                       "minimumSystemVersion": floor,
                       "platforms": {"darwin-aarch64": platform, "darwin-x86_64": platform}}).encode()


def config(floor="15.0"):
    return json.dumps({"bundle": {"macOS": {"minimumSystemVersion": floor}}}).encode()


class Link(str):
    """A symbolic link's target, as an app entry."""


def app_files(floor="15.0"):
    return {PLIST: xml_plist(plist_values(floor)), MAIN: universal(),
            "Contents/Resources/data.txt": b"invented resource"}


def usual_mode(path, value):
    """What a bundler writes: searchable directories and an executable main."""
    return 0o755 if value is None or path.endswith(MAIN) else 0o644


def tar_member(name, value, mode=None):
    info = tarfile.TarInfo(name)
    info.mtime = 0
    info.mode = usual_mode(name, value) if mode is None else mode
    if value is None:
        info.type = tarfile.DIRTYPE
        return info, None
    if isinstance(value, Link):
        info.type, info.linkname = tarfile.SYMTYPE, str(value)
        return info, None
    info.size = len(value)
    return info, io.BytesIO(value)


def tar_bytes(members, modes={}):
    """members: (name, bytes | Link | None for a directory), written in order.
    modes: app-relative path -> mode, overriding the usual one."""
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.GNU_FORMAT) as tar:
        for name, value in members:
            tar.addfile(*tar_member(name, value, modes.get(name[len("DohFlow.app/"):])))
    return gzip.compress(out.getvalue(), mtime=0)


def members_of(app):
    return [("DohFlow.app", None)] + [("DohFlow.app/" + k, v) for k, v in sorted(app.items())]


class Case:
    """P1. A row changes fields of this and nothing else."""

    def __init__(self, floor="15.0"):
        self.floor = floor
        self.dmg = app_files(floor)
        self.tar = app_files(floor)
        self.volume = {}              # extra entries at the volume root
        self.dmg_modes = {}           # app-relative path -> mode, in the volume copy
        self.tar_modes = {}           # the same for the tarball copy
        self.members = None           # raw tar members, overriding self.tar
        self.tarball = None           # raw tarball bytes
        self.manifest = manifest(floor)
        self.config = config(floor)
        self.components = []          # approved components beyond the main executable

    def both(self, path, value):
        for app in (self.dmg, self.tar):
            app[path] = value

    def both_main(self, data):
        self.both(MAIN, data)

    def helper(self, data=None, path=HELPER, link=True):
        if data is None:
            data = universal((13, 0), (13, 0))
        self.both(path, data)
        if link:
            self.both_main(universal(extra=[dylib("@rpath/libsynthetic.dylib"),
                                            rpath("@executable_path/../Frameworks")]))
        self.components = [{"path": path, "role": "component", "archs": ("arm64", "x86_64"),
                            "max_min": "15.0"}]

    def stage(self, root):
        self.assets = os.path.join(root, "release-assets")
        self.mount = os.path.join(root, "volume")
        self.config_path = os.path.join(root, "config-at-sha.json")
        tarball = self.tarball
        if tarball is None:
            tarball = tar_bytes(self.members if self.members is not None else members_of(self.tar),
                                self.tar_modes)
        for name, data in zip(PAYLOADS, (b"invented opaque image", tarball, b"invented signature",
                                         self.manifest)):
            write(os.path.join(self.assets, name), data)
        write_sums(self.assets)
        entries = {"DohFlow.app/" + k: v for k, v in self.dmg.items()}
        entries.update(self.volume)
        os.makedirs(self.mount)
        for path, value in entries.items():
            full = os.path.join(self.mount, path)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            if isinstance(value, Link):
                os.symlink(value, full)
            else:
                write(full, value)
                os.chmod(full, usual_mode(path, value))
        for directory, _, _ in os.walk(self.mount):
            os.chmod(directory, 0o755)
        for path, mode in self.dmg_modes.items():
            os.chmod(os.path.join(self.mount, "DohFlow.app", path), mode)
        write(self.config_path, self.config)
        return self


class Rows(Base):
    module = checker

    def inspect(self, case, **inputs):
        root = tempfile.mkdtemp(dir=self.tmp)
        case.stage(root)
        given = dict(release_sha=SOURCE_SHA, floor=case.floor, version=VERSION, approval_id=APPROVAL)
        given.update(inputs)
        components = self.module.APPROVED_COMPONENTS + tuple(case.components)
        return self.module.inspect_staged(case.assets, case.mount, case.config_path,
                                          components=components, **given)

    def assertRow(self, case, *expected):
        # A content row must not be masked by the set rule: the sums are regenerated.
        failures, seen = self.inspect(case)
        self.assertEqual(rules(failures), sorted(expected), failures)
        self.assertEqual(rules(checker.verify_set(case.assets, "first", "producer")[0]), [])
        return seen


class Controls(Rows):
    def test_P1(self):
        seen = self.assertRow(Case())
        for copy in ("dmg", "tarball"):
            main = seen["copies"][copy]["machos"][MAIN]
            self.assertEqual(sorted(s["arch"] for s in main["slices"]), ["arm64", "x86_64"])
            self.assertEqual({s["minimum"]["decoded"] for s in main["slices"]}, {"15.0.0"})
            self.assertEqual(seen["copies"][copy]["plist"]["form"], "xml")
        self.assertEqual(seen["inputs"], {"approval_id": APPROVAL, "release_sha": SOURCE_SHA,
                                          "floor": "15.0", "version": VERSION})

    def test_P2_spelling(self):
        case = Case()
        case.manifest = manifest("15")
        seen = self.assertRow(case)
        self.assertEqual(seen["manifest"]["minimumSystemVersion"], "15")

    def test_P3_approved_helper_lower(self):
        case = Case()
        case.helper()
        seen = self.assertRow(case)
        lower = seen["copies"]["dmg"]["machos"][HELPER]["slices"]
        self.assertEqual({s["minimum"]["decoded"] for s in lower}, {"13.0.0"})

    def test_P_binary_plist_and_volume_extras(self):
        case = Case()
        case.both(PLIST, plistlib.dumps(plist_values(), fmt=plistlib.FMT_BINARY))
        case.volume = {"Applications": Link("/Applications"), ".background/art.png": b"art"}
        seen = self.assertRow(case)
        self.assertEqual(seen["copies"]["tarball"]["plist"]["form"], "binary")

    def test_P_framework_links_and_loader_path(self):
        case = Case()
        framework = "Contents/Frameworks/S.framework/"
        case.helper(path=framework + "Versions/A/S", link=False)
        case.both(framework + "Versions/Current", Link("A"))
        case.both(framework + "S", Link("Versions/Current/S"))
        case.both_main(universal(extra=[
            dylib("@loader_path/../Frameworks/S.framework/S", LOAD_WEAK),
            dylib("@executable_path/../Frameworks/S.framework/Versions/Current/S", LOAD_UPWARD)]))
        self.assertRow(case)

    def test_bplist_reader_agrees_with_plistlib(self):
        value = {"a": "x" * 40, "b": [1, 2.5, True, False, b"d", {"c": "\u00e9"}], "d": 2 ** 40,
                 "e": datetime.datetime(2001, 2, 3), **{"k%02d" % i: i for i in range(20)}}
        data = plistlib.dumps(value, fmt=plistlib.FMT_BINARY)
        self.assertEqual(checker.read_binary_plist(data)["a"], value["a"])
        self.assertEqual(sorted(checker.read_binary_plist(data)), sorted(value))


class ContentRows(Rows):
    def row_L1(self):
        case = Case()
        case.both_main(universal((14, 0), (14, 0)))
        self.assertRow(case, "G4.2")

    def row_L2(self):
        case = Case()
        case.both_main(universal((15, 0), (14, 0)))
        self.assertRow(case, "G4.2")

    def row_L3(self):
        case = Case()
        case.config = config("14.0")
        seen = self.assertRow(case, "G0.2")
        self.assertNotIn("copies", seen)

    def row_H1(self):
        case = Case()
        case.both_main(universal((26, 0), (26, 0)))
        self.assertRow(case, "G4.2")

    def row_H2(self):
        case = Case()
        case.helper(universal((15, 0), (15, 4)))
        self.assertRow(case, "G4.3")

    def row_H3(self):
        case = Case()
        case.dmg[MAIN] = universal((26, 0), (26, 0))
        self.assertRow(case, "G4.2", "G6.1")

    def row_H4(self):
        case = Case("15.9")
        case.helper(universal((15, 9), (15, 10)))
        case.components[0]["max_min"] = "15.9"
        case.both_main(universal((15, 9), (15, 9), extra=[
            dylib("@executable_path/../Frameworks/libsynthetic.dylib")]))
        self.assertRow(case, "G4.3")

    def row_M1(self):
        case = Case()
        case.both_main(fat((ARM64, thin(ARM64)), (X86_64, thin(X86_64, build(version(15))))))
        self.assertRow(case, "G3.2")

    def row_M2(self):
        case = Case()
        case.both_main(fat((ARM64, thin(ARM64, build(version(15)), build(version(15), platform=6))),
                           (X86_64, thin(X86_64, build(version(15))))))
        self.assertRow(case, "G3.2")

    def row_M3(self):
        case = Case()
        values = plist_values()
        del values["LSMinimumSystemVersion"]
        case.tar[PLIST] = xml_plist(values)
        self.assertRow(case, "G4.4", "G6.2")

    def row_M4(self):
        case = Case()
        case.both(PLIST, xml_plist(plist_values("10.13")))
        self.assertRow(case, "G4.4")

    def row_M5(self):
        case = Case()
        case.manifest = manifest().replace(b'"minimumSystemVersion": "15.0", ', b"")
        self.assertRow(case, "G4.5", "G4.6")
        case = Case()
        case.manifest = manifest("15.x")
        self.assertRow(case, "G4.1", "G4.5")

    def row_M6(self):
        case = Case()
        case.both_main(thin(ARM64, build(version(15))))
        self.assertRow(case, "G3.1")
        case = Case()
        case.both_main(fat((ARM64E, thin(ARM64E, build(version(15)))),
                           (X86_64, thin(X86_64, build(version(15))))))
        self.assertRow(case, "G3.1")

    def row_M7(self):
        case = Case()
        case.both_main(universal()[:-24])
        self.assertRow(case, "G3.2")

    def row_U1(self):
        case = Case()
        case.both("Contents/Resources/tool", universal((13, 0), (13, 0)))
        self.assertRow(case, "G2.3")

    def row_U2(self):
        for extra in ([dylib("/opt/homebrew/lib/libx.dylib")], [dylib("@rpath/libmissing.dylib")],
                      [dylib("@rpath/libmissing.dylib"), rpath("@executable_path/../Frameworks")],
                      [dylib("/usr/lib/../local/lib/libx.dylib")], [dylib("libx.dylib")]):
            case = Case()
            case.both_main(universal(extra=extra))
            self.assertRow(case, "G5.2")

    def row_U3(self):
        case = Case()
        case.helper(thin(ARM64, build(version(13))))
        self.assertRow(case, "G2.3", "G5.2")

    def row_U4(self):
        case = Case()
        case.both("Contents/Resources/lib.bin", b"!<arch>\ninvented")
        self.assertRow(case, "G2.2")

    def row_U5(self):
        case = Case()
        case.volume = {"helper": thin(ARM64, build(version(13)))}
        self.assertRow(case, "G1.1")

    def row_W1(self):
        case = Case()
        case.dmg[PLIST] = xml_plist(plist_values(ver="9.8.6"))
        case.dmg[MAIN] = universal(extra=[rpath("/usr/lib/swift")])
        self.assertRow(case, "G6.1", "G6.2", "G6.4")

    def row_W4(self):
        case = Case()
        case.tar[PLIST] = xml_plist(plist_values(Extra="1"))
        self.assertRow(case, "G6.2")

    def row_X1(self):
        case = Case()
        case.members = members_of(case.tar) + [("DohFlow.app/../escape", b"x")]
        self.assertRow(case, "G1.2")

    def row_X2(self):
        for cut in (lambda b: b[:len(b) // 2],                                # broken gzip
                    lambda b: gzip.compress(gzip.decompress(b)[:1536]),       # tar cut short
                    lambda b: gzip.compress(gzip.decompress(b) + b"trailing")):
            case = Case()
            case.tarball = cut(tar_bytes(members_of(case.tar)))
            self.assertRow(case, "G1.3")

    def row_X3(self):
        case = Case()
        case.both("Contents/Resources/out", Link("../../../outside"))
        self.assertRow(case, "G1.2", "G2.1")
        case = Case()
        case.dmg["Contents/Resources/out"] = Link("/etc/hosts")
        self.assertRow(case, "G2.1", "G6.3")

    def row_X4(self):
        case = Case()
        case.both(PLIST, xml_plist(plist_values(CFBundleExecutable="other")))
        self.assertRow(case, "G2.4")

    def row_X5(self):
        case = Case()
        case.tar["Contents/Resources/data.txt"] = b"different resource"
        self.assertRow(case, "G6.3")

    def row_X7(self):
        case = Case()
        case.both(PLIST, xml_plist(plist_values(LSMinimumSystemVersionByArchitecture={})))
        self.assertRow(case, "G4.4")

    def duplicate_manifest(self, first, second_key='"minimumSystemVersion"', second="15.0"):
        case = Case()
        case.manifest = manifest(second).replace(
            b'"minimumSystemVersion"',
            '"minimumSystemVersion": "{}", {}'.format(first, second_key).encode(), 1)
        return case

    def row_K1(self):
        self.assertRow(self.duplicate_manifest("14.0"), "G4.6")

    def row_K2(self):
        self.assertRow(self.duplicate_manifest("15.0"), "G4.6")

    def row_K3(self):
        self.assertRow(self.duplicate_manifest("14.0", '"minimum\\u0053ystemVersion"'), "G4.6")

    def row_K4(self):
        case = Case()
        case.manifest = manifest().replace(
            b'"minimumSystemVersion"', b'"MinimumSystemVersion": "14.0", "minimumSystemVersion"')
        self.assertRow(case, "G4.6")

    def row_K5(self):
        key = "<key>LSMinimumSystemVersion</key><string>15.0</string>"
        data = xml_plist(plist_values("14.0"), raw_extra=key)
        self.assertEqual(plistlib.loads(data)["LSMinimumSystemVersion"], "15.0")
        case = Case()
        case.both(PLIST, data)
        self.assertRow(case, "G4.7")

    def row_K6(self):
        pairs = list(plist_values("14.0").items()) + [("LSMinimumSystemVersion", "15.0")]
        data = binary_plist(pairs)
        self.assertEqual(plistlib.loads(data)["LSMinimumSystemVersion"], "15.0")
        case = Case()
        case.both(PLIST, data)
        self.assertRow(case, "G4.7")

    def row_K7(self):
        case = Case()
        case.config = (b'{"bundle": {"macOS": {"minimumSystemVersion": "14.0", '
                       b'"minimumSystemVersion": "15.0"}}}')
        seen = self.assertRow(case, "G0.2", "G4.6")
        self.assertNotIn("copies", seen)

    def row_K8(self):
        case = Case()
        older = ("DohFlow.app/" + PLIST, xml_plist(plist_values("14.0")))
        for name in (older[0], "DohFlow.app/Contents/info.plist", "DohFlow.app/contents/x"):
            case = Case()
            case.members = [("DohFlow.app/" + "Contents", None), (name, older[1])] + members_of(case.tar)[1:]
            seen = self.assertRow(case, "G1.2")
            self.assertNotIn("copies", seen)

    def row_K9(self):
        case = Case()
        case.helper(fat((ARM64, thin(ARM64, build(version(13)))),
                        (X86_64, thin(X86_64, build(version(13)))),
                        (X86_64, thin(X86_64, build(version(26))))))
        self.assertRow(case, "G3.1", "G4.3")


CONTENT_ROWS = ("L1 L2 L3 H1 H2 H3 H4 M1 M2 M3 M4 M5 M6 M7 U1 U2 U3 U4 U5 W1 W4 "
                "X1 X2 X3 X4 X5 X7 K1 K2 K3 K4 K5 K6 K7 K8 K9").split()
for _row in CONTENT_ROWS:
    setattr(ContentRows, "test_" + _row, getattr(ContentRows, "row_" + _row))


class Hardening(Rows):
    """Cases beyond the matrix, one per rule clause that no row reaches."""

    def test_G0_inputs(self):
        for bad in (dict(release_sha="abc"), dict(release_sha=SOURCE_SHA.upper()),
                    dict(approval_id=""), dict(approval_id="a b"), dict(version=""),
                    dict(floor="15.x"), dict(floor="15.0\n")):
            failures, seen = self.inspect(Case(), **bad)
            self.assertEqual(rules(failures), ["G0.1"], bad)
            self.assertNotIn("copies", seen)

    def test_G4_1(self):
        key = checker.version_key
        self.assertEqual(key("15"), key("15.0.0"))
        self.assertGreater(key("15.10"), key("15.9"))
        self.assertLess(key("9.0"), key("15.0"))
        for bad in ("", "15.", "1.2.3.4", "15.0 ", "15.0\n", "\u0661\u0665", "v15", 15, None):
            self.assertIsNone(key(bad), bad)

    def test_volume_needs_exactly_the_app(self):
        case = Case()
        case.dmg = {}
        case.volume = {"Other.txt": b"x"}
        self.assertRow(case, "G1.1")
        case = Case()
        case.dmg = {}
        case.volume = {"DohFlow.app": Link("/Applications/DohFlow.app")}
        self.assertRow(case, "G1.1")

    def test_tar_member_forms(self):
        for extra in (("/abs", b"x"), ("outside", b"x"), ("./DohFlow.app/x", b"x"),
                      ("DohFlow.app//x", b"x"),
                      ("DohFlow.app/Contents/MacOS/personal-cfo-desktop/x", b"x")):
            case = Case()
            case.members = members_of(case.tar) + [extra]
            self.assertRow(case, "G1.2")
        case = Case()
        out = io.BytesIO()
        with tarfile.open(fileobj=out, mode="w") as tar:
            for name, value in members_of(case.tar):
                tar.addfile(*tar_member(name, value))
            hard = tarfile.TarInfo("DohFlow.app/hard")
            hard.type, hard.linkname = tarfile.LNKTYPE, "DohFlow.app/" + MAIN
            tar.addfile(hard)
        case.tarball = gzip.compress(out.getvalue())
        self.assertRow(case, "G1.2")

    def test_link_loop_and_chain_escape(self):
        case = Case()
        case.dmg["Contents/a"] = Link("b")
        case.dmg["Contents/b"] = Link("a")
        self.assertRow(case, "G2.1", "G6.3")
        case = Case()
        case.dmg["Contents/up"] = Link("..")
        case.dmg["Contents/Resources/out"] = Link("../up/../x")
        self.assertRow(case, "G2.1", "G6.3")

    def test_listed_component_absent(self):
        case = Case()
        case.helper(link=False)
        del case.dmg[HELPER], case.tar[HELPER]
        self.assertRow(case, "G2.3")

    def test_classification(self):
        java = struct.pack(">2I", 0xCAFEBABE, 52) + b"\0" * 40
        for data in (java, struct.pack(">I", 0xCAFEBABE), b"!<thin>\n"):
            case = Case()
            case.both("Contents/Resources/blob", data)
            self.assertRow(case, "G2.2")

    def test_load_command_bounds(self):
        short = struct.pack("<2I", 0x19, 4)                  # cmdsize below the minimum
        overrun = struct.pack("<2I", 0x19, 4096)             # past sizeofcmds
        unterminated = struct.pack("<6I", LOAD_DYLIB, 32, 24, 0, 0, 0) + b"/usr/lib"
        for command in (short, overrun, unterminated, version_min(version(15), VERSION_MIN_IOS),
                        build(version(15), platform=2)):
            case = Case()
            case.both_main(fat((ARM64, thin(ARM64, command)),
                               (X86_64, thin(X86_64, build(version(15))))))
            self.assertRow(case, "G3.2")

    def test_weak_dependency_is_still_checked(self):
        case = Case()
        case.both_main(universal(extra=[dylib("/opt/x.dylib", LOAD_WEAK)]))
        self.assertRow(case, "G5.2")

    def test_earlier_rpath_outside_the_app_blocks(self):
        case = Case()
        case.helper(link=False)
        case.both_main(universal(extra=[dylib("@rpath/libsynthetic.dylib"), rpath("/usr/local/lib"),
                                        rpath("@executable_path/../Frameworks")]))
        self.assertRow(case, "G5.2")

    def test_executable_bit_drift_either_way(self):
        directory = "Contents/Resources"
        for path, value, usual, changed, expected in (
                (MAIN, universal(), 0o755, 0o644, ("G3.1", "G6.1")),
                ("Contents/Resources/data.txt", b"invented resource", 0o644, 0o755, ("G6.3",)),
                (directory, None, 0o755, 0o700, ("G6.3",))):
            for side in ("dmg", "tar"):
                case = Case()
                if value is None:              # list the directory in the tarball too
                    case.tar[path] = None
                case.dmg_modes[path] = case.tar_modes[path] = usual
                getattr(case, side + "_modes")[path] = changed
                self.assertRow(case, *expected)

    def test_non_execute_mode_drift_either_way(self):
        for path, mode, rule in (("Contents/Resources/data.txt", 0o666, "G6.3"),
                                 (PLIST, 0o444, "G6.2"), (MAIN, 0o555, "G6.1"),
                                 ("Contents/Resources", 0o775, "G6.3"), (".", 0o555, "G6.3")):
            for side in ("dmg", "tar"):
                with self.subTest(path=path, side=side):
                    case = Case()
                    case.tar["Contents/Resources"] = None
                    if side == "tar":
                        case.tar_modes["" if path == "." else path] = mode
                    else:
                        case.dmg_modes[path] = mode
                    self.assertRow(case, rule)

    def test_special_bits_are_compared_but_not_materialized(self):
        self.module = load_checker()
        original = self.module.materialize

        def check_scratch(view, root):
            original(view, root)
            app = os.path.join(root, "DohFlow.app")
            for path, mode in ((MAIN, 0o600), ("Contents/Resources", 0o700), (".", 0o700)):
                self.assertEqual(os.stat(os.path.join(app, path)).st_mode & 0o7777, mode)

        self.module.materialize = check_scratch
        for path, mode, rule in ((MAIN, 0o4755, "G6.1"), ("Contents/Resources", 0o2755, "G6.3"),
                                 ("", 0o1755, "G6.3")):
            with self.subTest(path=path):
                case = Case()
                case.tar["Contents/Resources"] = None
                case.tar_modes[path] = mode
                seen = self.assertRow(case, rule)
                self.assertEqual(seen["copies"]["tarball"]["entries"][path or "."]["mode"], mode)

    def test_matching_nondefault_modes_survive_readback(self):
        case = Case()
        case.tar["Contents/Resources"] = None
        modes = {MAIN: 0o555, PLIST: 0o444, "Contents/Resources": 0o750, "Contents/Resources/data.txt": 0o640}
        case.dmg_modes.update(modes)
        case.tar_modes.update(modes)
        for copy in self.assertRow(case)["copies"].values():
            for path, mode in modes.items():
                self.assertEqual(copy["entries"][path]["mode"], mode)

    def test_app_root_mode_drift(self):
        case = Case()
        case.dmg_modes["."] = 0o700
        self.assertRow(case, "G6.3")

    def test_main_must_be_executable(self):
        for mode in (0o644, 0o700, 0o744):
            case = Case()
            case.dmg_modes[MAIN] = case.tar_modes[MAIN] = mode
            self.assertRow(case, "G3.1")

    def test_main_slices_must_be_executables(self):
        data = bytearray(universal())
        struct.pack_into("<I", data, 48 + 12, 6)              # MH_DYLIB, first slice only
        case = Case()
        case.both_main(bytes(data))
        self.assertRow(case, "G3.1")

    def test_main_header_width_matches_cpu_abi(self):
        for target in (ARM64, X86_64):
            with self.subTest(target=target):
                slices = []
                for arch in (ARM64, X86_64):
                    image = thin(arch, build(version(15)))
                    if arch == target:
                        # MH_MAGIC has no reserved word. Keep the load commands valid.
                        image = struct.pack("<I", 0xFEEDFACE) + image[4:28] + image[32:]
                    slices.append((arch, image))
                case = Case()
                case.both_main(fat(*slices))
                self.assertRow(case, "G3.1")

    def test_universal_table_byte_order_and_width(self):
        slices = [(arch, thin(arch, build(version(15)))) for arch in (ARM64, X86_64)]
        for wide in (False, True):
            for order, expected in ((">", []), ("<", ["G2.2"])):
                with self.subTest(wide=wide, order=order):
                    case = Case()
                    case.both_main(fat_as(order, wide, *slices))
                    self.assertRow(case, *expected)

    def test_main_slice_byte_order_per_target(self):
        for target in (ARM64, X86_64):
            for swap, expected in ((False, []), (True, ["G3.1"])):
                with self.subTest(target=target, swap=swap):
                    slices = []
                    for arch in (ARM64, X86_64):
                        image = thin(arch, build(version(15)))
                        if swap and arch == target:
                            image = big_endian(image)
                        slices.append((arch, image))
                    case = Case()
                    case.both_main(fat(*slices))
                    self.assertRow(case, *expected)

    def test_declared_fat_alignment(self):
        for align in (14, 16, 0xFFFFFFFF):
            data = bytearray(universal())
            self.assertEqual(struct.unpack_from(">I", data, 16)[0], 48)    # first slice offset
            struct.pack_into(">I", data, 24, align)
            case = Case()
            case.both_main(bytes(data))
            self.assertRow(case, "G2.2")

    def test_dependency_through_a_missing_directory_or_a_file(self):
        tail = "/../../Frameworks/libsynthetic.dylib"
        for extra in (
                [dylib("@executable_path/absent" + tail)],
                [dylib("@executable_path/personal-cfo-desktop" + tail)],
                [dylib("@loader_path/absent" + tail)],
                [dylib("@executable_path/../Frameworks/libsynthetic.dylib/")],
                [dylib("@executable_path/hop" + tail)],            # a link to a regular file
                [dylib("@rpath/libsynthetic.dylib"),
                 rpath("@executable_path/absent/../../Frameworks")],
                [dylib("@rpath/libsynthetic.dylib"),
                 rpath("@executable_path/personal-cfo-desktop/../../Frameworks")],
                [dylib("@rpath/absent/../libsynthetic.dylib"),
                 rpath("@executable_path/../Frameworks")]):
            case = Case()
            case.helper(link=False)
            case.both("Contents/MacOS/hop", Link("personal-cfo-desktop"))
            case.both_main(universal(extra=extra))
            self.assertRow(case, "G5.2")

    def test_P_later_run_path_after_a_missing_one(self):
        case = Case()
        case.helper(link=False)
        case.both_main(universal(extra=[
            dylib("@rpath/libsynthetic.dylib"), rpath("@executable_path/absent/../../Frameworks"),
            rpath("@executable_path/../Frameworks")]))
        self.assertRow(case)

    def with_temp_root(self, root, case):
        previous, tempfile.tempdir = tempfile.tempdir, root
        try:
            return self.inspect(case)
        finally:
            tempfile.tempdir = previous

    def test_tarball_is_extracted_into_a_fresh_directory_and_removed(self):
        self.module = load_checker()
        scratch = tempfile.mkdtemp(dir=self.tmp)
        extracted, original = [], self.module.materialize

        def spy(view, root):
            extracted.append((os.path.dirname(root), os.listdir(root), os.stat(root).st_mode & 0o777))
            original(view, root)

        self.module.materialize = spy
        case = Case()
        case.stage(tempfile.mkdtemp(dir=self.tmp))
        previous, tempfile.tempdir = tempfile.tempdir, scratch
        try:
            failures, _ = self.module.inspect_staged(
                case.assets, case.mount, case.config_path, SOURCE_SHA, "15.0", VERSION, APPROVAL)
        finally:
            tempfile.tempdir = previous
        self.assertEqual(rules(failures), [])
        self.assertEqual(extracted, [(scratch, [], 0o700)])
        self.assertEqual(os.listdir(scratch), [])

    def test_extraction_failure_blocks(self):
        failures, seen = self.with_temp_root(os.path.join(self.tmp, "absent"), Case())
        self.assertEqual(rules(failures), ["G1.3"], failures)
        self.assertNotIn("copies", seen)

    def test_extracted_tree_must_equal_the_member_list(self):
        app = "DohFlow.app/"
        for damage in (lambda r: os.remove(os.path.join(r, app + MAIN)),
                       lambda r: write(os.path.join(r, app + "Contents/extra"), b"x"),
                       lambda r: write(os.path.join(r, app + PLIST), b"changed"),
                       lambda r: os.chmod(os.path.join(r, app + MAIN), 0o644),
                       lambda r: write(os.path.join(r, "beside"), b"x")):
            self.module = load_checker()

            def damaged(view, root, original=self.module.materialize, damage=damage):
                original(view, root)
                damage(root)

            self.module.materialize = damaged
            failures, seen = self.inspect(Case())
            self.assertEqual(rules(failures), ["G1.3"], failures)
            self.assertNotIn("copies", seen)

    def test_nothing_is_written_before_every_member_is_accepted(self):
        for extra in (("DohFlow.app/z", Link("../../outside")), ("DohFlow.app/../z", b"x"),
                      ("DohFlow.app/z", Link("/etc/hosts"))):
            case = Case()
            case.members = members_of(case.tar) + [extra]
            # No usable temporary root: any attempt to extract would add G1.3.
            failures, seen = self.with_temp_root(os.path.join(self.tmp, "absent"), case)
            self.assertNotIn("G1.3", rules(failures), failures)
            self.assertIn("G1.2", rules(failures))
            self.assertNotIn("copies", seen)

    def test_unreadable_content_blocks_even_with_scratch_access(self):
        for path, mode in (("Contents/Resources/data.txt", 0), (PLIST, 0), (MAIN, 0o111),
                           ("Contents/Resources", 0o311), (".", 0o311)):
            for side in ("tar", "dmg"):
                with self.subTest(path=path, side=side):
                    case = Case()
                    case.tar["Contents/Resources"] = None
                    if side == "tar":
                        case.tar_modes["" if path == "." else path] = mode
                    else:
                        case.dmg_modes[path] = mode
                    self.assertNotIn("copies", self.assertRow(case, "G1.3"))

    def test_unsearchable_directory_member_blocks(self):
        case = Case()
        case.tar["Contents/Resources"] = None
        case.tar_modes["Contents/Resources"] = 0o644
        self.assertRow(case, "G1.2")

    def test_identifier_differs(self):
        case = Case()
        case.tar[PLIST] = xml_plist(plist_values(CFBundleIdentifier="test.other"))
        self.assertRow(case, "G6.2", "G6.4")

    def test_plist_unreadable(self):
        good = xml_plist()
        entity = good.replace(b'plist.dtd">', b'plist.dtd" [<!ENTITY v "15.0">]>') if b'plist.dtd">' in good \
            else good.replace(b'1.0.dtd">', b'1.0.dtd" [<!ENTITY v "15.0">]>')
        for data in (entity, good.replace(b">15.0<", b">&v;<"), b"{ a = b; }", good[:80],
                     good.replace(b"<dict>", b"<dict>stray"), b"bplist00short",
                     good.decode().replace("UTF-8", "UTF-16").encode("utf-16")):
            case = Case()
            case.both(PLIST, data)
            self.assertRow(case, "G4.7")

    def test_xml_key_compared_after_references(self):
        case = Case()
        case.both(PLIST, xml_plist(raw_extra="<key>LSMinimumSystem&#86;ersion</key><string>15.0</string>"))
        self.assertRow(case, "G4.7")

    def test_json_unreadable(self):
        for data in (b"\xef\xbb\xbf" + manifest(), manifest() + b"{}", b"[]", b"{",
                     manifest().replace(b'"invented"', b"NaN", 1), b"[" * 100000,
                     manifest().decode().encode("utf-16")):
            case = Case()
            case.manifest = data
            self.assertRow(case, "G4.6")

    def test_manifest_version_and_member_sets(self):
        case = Case()
        case.manifest = manifest(ver="9.8.6")
        self.assertRow(case, "G4.5")
        case = Case()
        case.manifest = manifest().replace(b"darwin-x86_64", b"darwin-other")
        self.assertRow(case, "G4.6")

    def test_cli_inspect(self):
        case = Case().stage(tempfile.mkdtemp(dir=self.tmp))
        command = [sys.executable, "-I", CHECKER, "inspect", "--assets-dir", case.assets,
                   "--dmg-root", case.mount, "--config-at-sha", case.config_path,
                   "--release-sha", SOURCE_SHA, "--floor", "15.0", "--version", VERSION,
                   "--approval-id", APPROVAL]
        ok = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual((ok.returncode, ok.stderr), (0, ""))
        self.assertEqual(json.loads(ok.stdout)["status"], "phase-ok")
        self.assertNotIn("PASS", ok.stdout)
        command[command.index("15.0")] = "26.0"
        bad = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(bad.returncode, 1)
        self.assertIn("BLOCK G0.2", bad.stderr)
        missing = subprocess.run(command[:-2], capture_output=True, text=True)
        self.assertEqual(missing.returncode, 2)
        widened = subprocess.run(command + ["--components", "x"], capture_output=True, text=True)
        self.assertEqual(widened.returncode, 2)


class Mutations(unittest.TestCase):
    """Each deliberate weakening must turn its named rows red (an assertion, not a crash)."""

    with open(CHECKER, encoding="utf-8") as handle:
        source = handle.read()

    def outcome(self, mutant, name):
        kind = next(k for k in (ContentRows, Controls, SetRule, Hardening) if hasattr(k, name))
        case = kind(name)
        case.module = mutant
        result = unittest.TestResult()
        case.run(result)
        return "error" if result.errors else "red" if result.failures else "green"

    POSITIVE = ("test_P1", "test_P2_spelling", "test_P3_approved_helper_lower")

    def mutate(self, old, new, red, green=()):
        """An ordinary weakening: the named rows turn red, P1-P3 stay green."""
        self.check_mutant(old, new, red, self.POSITIVE + tuple(green))

    def check_mutant(self, old, new, red, green):
        self.assertEqual(self.source.count(old), 1, "mutation anchor: " + old)
        mutant = load_checker(self.source.replace(old, new))
        for name in red:
            self.assertEqual((name, self.outcome(mutant, name)), (name, "red"))
        for name in green:
            self.assertEqual((name, self.outcome(mutant, name)), (name, "green"))

    def test_text_comparison(self):
        self.mutate("elif value > limit:",
                    'elif "{}.{}".format(*value) > "{}.{}".format(*limit):', ["test_H4"])

    def test_one_copy_read_twice(self):
        self.mutate('dmg, seen["volume_outside_app"] = volume',
                    'dmg, seen["volume_outside_app"] = volume\n    tar = dmg', ["test_H3", "test_W4"])

    def test_fixed_main_path(self):
        self.mutate("in sorted(app.data.items()):",
                    'in [(p, app.data[p]) for p in approved if p in app.data]:', ["test_U1"])

    def test_first_slice_only(self):
        self.mutate('for part in found["slices"]:', 'for part in found["slices"][:1]:', ["test_L2"])

    def test_missing_command_as_zero(self):
        self.mutate("    if len(minimums) != 1:",
                    '    if not minimums:\n        minimums.append(("LC_BUILD_VERSION", 1, 0, 0))\n'
                    "    if len(minimums) != 1:", ["test_M1"])

    def test_four_lines_each_verifies(self):
        self.mutate("if sorted(names) != sorted(name.encode() for name in PAYLOADS):", "if False:",
                    ["test_C1_one_name_twice_one_missing"],
                    ["test_P1_valid_set_for_every_phase_and_role"])

    def test_own_bytes_not_hashed(self):
        self.mutate('if row["listed"] is not None and row["listed"] != row["computed"]:',
                    "if False:", ["test_C7_C8_payload_replaced_digest_unchanged"],
                    ["test_P1_valid_set_for_every_phase_and_role"])

    def test_plain_json_load(self):
        self.mutate("object_pairs_hook=unique_members,", "", ["test_K1", "test_K7"])

    def test_plain_plist_load(self):
        self.mutate('    if data.startswith(b"bplist"):\n        form, value',
                    '    return "xml", __import__("plistlib").loads(data)\n'
                    '    if data.startswith(b"bplist"):\n        form, value', ["test_K5", "test_K6"])

    def test_names_compared_before_decoding(self):
        self.mutate(
            "object_pairs_hook=unique_members,",
            'object_pairs_hook=lambda p: (_ for _ in ()).throw(Unreadable("raw")) if len('
            're.findall(rb\'"[^"]*"(?=: "1[45])\', data)) != len(set(re.findall(rb\'"[^"]*"(?=: "1[45])\', '
            "data))) else dict(p),", ["test_K3"], ["test_K2"])

    def test_tarball_collapsed_before_listing(self):
        self.mutate("archive, members = open_tarball(path)\n",
                    "archive, members = open_tarball(path)\n"
                    "        members = list({fold(m.name): m for m in members}.values())\n",
                    ["test_K8"])

    def test_execute_permission_ignored(self):
        self.mutate('if app.entries[path]["mode"] & 0o111 != 0o111:', "if False:",
                    ["test_main_must_be_executable"])

    def test_filetype_ignored(self):
        self.mutate('if any(s["filetype"] != MH_EXECUTE for s in found["slices"]):', "if False:",
                    ["test_main_slices_must_be_executables"])

    def test_alignment_ignored(self):
        self.mutate("if align > MAX_ALIGN or offset % (1 << align):", "if False:",
                    ["test_declared_fat_alignment"])

    def test_universal_table_byte_order_ignored(self):
        self.mutate('if order != ">":', "if False:",
                    ["test_universal_table_byte_order_and_width"])

    def test_slice_byte_order_ignored(self):
        self.mutate('if cpu in LITTLE_ENDIAN_CPUS and order != "<":', "if False:",
                    ["test_main_slice_byte_order_per_target"])

    def test_missing_directories_walked_through(self):
        self.mutate("if strict and done and", "if False and",
                    ["test_dependency_through_a_missing_directory_or_a_file"])

    # Intentional P1-red controls: these weakenings must break the valid case itself.
    def test_control_payload_compared_with_D(self):
        self.check_mutant('row["listed"] != row["computed"]:', 'seen["observed_digest"] != row["computed"]:',
                    ["test_P1_valid_set_for_every_phase_and_role"], [])

    def test_control_repeat_across_objects(self):
        self.check_mutant("    if len(names) != len(set(names)):",
                    "    unique_members.seen = getattr(unique_members, 'seen', []) + names\n"
                    "    if len(unique_members.seen) != len(set(unique_members.seen)):",
                    ["test_P1"], [])


unittest.main(argv=["check-staged-min-os"], verbosity=1)
PY
