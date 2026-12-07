"""Offline Unix release packager. No archive extraction or payload execution."""
import argparse
import bz2
import gzip
import json
import lzma
import os
import re
import shutil
import stat
import sys
import tarfile
import struct
import zipfile
import zlib
from contextlib import ExitStack, contextmanager
from pathlib import Path

NAMES = ('emo', 'emo-mcp', 'emo-daemon')
DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
READ = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
COMPONENT = re.compile(r'[A-Za-z0-9][A-Za-z0-9._ -]{0,79}\Z')
# Generous package-format limits, not product size or performance targets.
MAX_FILE = 512 * 1024 * 1024


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


@contextmanager
def directory(path, create=False):
    """Walk from cwd or / without following symlink components."""
    path = Path(path)
    require('..' not in path.parts, 'parent traversal is not supported')
    fd = os.open('/' if path.is_absolute() else '.', DIRECTORY)
    try:
        for part in path.parts[int(path.is_absolute()):]:
            if create:
                try:
                    os.mkdir(part, 0o700, dir_fd=fd)
                except FileExistsError:
                    pass
            child = os.open(part, DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def executable(mode):
    return stat.S_ISREG(mode) and mode & 0o100 and not mode & 0o7000


def check_dir(fd, build=False):
    entries = set(os.listdir(fd)) if not build else set(NAMES)
    if entries == {'bin'} and not build:
        child = os.open('bin', DIRECTORY, dir_fd=fd)
        try:
            return check_flat(child, set(os.listdir(child)), False)
        finally:
            os.close(child)
    return check_flat(fd, entries, build)


def check_flat(fd, entries, build):
    require(not entries.difference(NAMES), 'unexpected package entry')
    found = []
    for name in NAMES:
        if name in entries:
            try:
                st = os.stat(name, dir_fd=fd, follow_symlinks=False)
            except FileNotFoundError:
                continue
            # Cargo may hardlink build products from deps/. Never ship that link.
            require(executable(st.st_mode) and (build or st.st_nlink == 1),
                    'expected regular executable: ' + name)
            found.append(name)
    return found


class Layout:
    """Accept one sibling trio: flat, bin/, or a single wrapper (optionally /bin)."""
    def __init__(self):
        self.entries = set()
        self.dirs = set()
        self.files = set()
        self.parent = None

    def add(self, raw, is_dir, mode):
        name = raw.removeprefix('./')
        if is_dir:
            name = name.removesuffix('/')
        path = () if is_dir and raw in ('.', './') else tuple(name.split('/'))
        require(all(COMPONENT.fullmatch(p) for p in path),
                'unsafe package member name')
        require(path not in self.entries and len(self.entries) < 6, 'duplicate or extra entry')
        self.entries.add(path)
        if is_dir:
            self.dirs.add(path)
        else:
            require(path and path[-1] in NAMES and executable(mode), 'unexpected file or mode')
            parent = path[:-1]
            require(len(parent) <= 1 or (len(parent) == 2 and parent[1] == 'bin'),
                    'unexpected package directory')
            require(self.parent in (None, parent), 'binaries must be siblings')
            self.parent = parent
            self.files.add(path[-1])

    def result(self):
        p = self.parent or ()
        require(self.dirs <= {p[:i] for i in range(len(p) + 1)}, 'unexpected directory')
        return self.files


def check_tar(stream):
    # Inspect physical headers as well as decoded names. General-purpose readers
    # silently resolve PAX/GNU overrides and stop at the first end marker.
    layout = Layout()
    zero = bytes(512)
    while True:
        block = stream.read(512)
        if block == zero:
            require(stream.read(512) == zero, 'incomplete tar end marker')
            tail = stream.read(1024 * 1024 + 1)
            require(len(tail) <= 1024 * 1024 and not any(tail) and len(tail) % 512 == 0,
                    'unexpected trailing archive data')
            return layout.result()
        info = tarfile.TarInfo.frombuf(block, 'ascii', 'strict')
        require(info.type in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE)
                and not info.linkname, 'non-regular tar member or metadata extension')
        # Ordinary POSIX/GNU headers only; no hidden suffix after a name terminator.
        require(block[257:265] in (tarfile.POSIX_MAGIC, tarfile.GNU_MAGIC), 'unsupported tar header')
        for field in (block[:100], block[345:500]):
            require(not any(field.partition(b'\0')[2]), 'ambiguous tar path field')
        # frombuf normalizes trailing slashes on directories. Inspect original bytes.
        raw = block[:100].rstrip(b'\0').decode('ascii')
        prefix = block[345:500].rstrip(b'\0').decode('ascii')
        if prefix:
            require(block[257:265] == tarfile.POSIX_MAGIC, 'unsupported GNU extension')
            raw = prefix + '/' + raw
        require(0 <= info.mode <= 0o777 and 0 <= info.size <= MAX_FILE
                and (not info.isdir() or not info.size), 'invalid tar mode or size')
        layout.add(raw, info.isdir(), stat.S_IFREG | info.mode)
        remaining = ((info.size + 511) // 512) * 512
        while remaining:
            data = stream.read(min(remaining, 1024 * 1024))
            require(data, 'truncated tar member')
            remaining -= len(data)


def check_zip_extra(extra):
    # Accept ordinary Unix timestamp / uid-gid records only. Other extras can
    # override member names, type or link destination depending on the reader.
    while extra:
        require(len(extra) >= 4, 'truncated ZIP extra field')
        kind, size = struct.unpack_from('<HH', extra)
        require(kind in (0x5455, 0x7875) and size <= len(extra) - 4, 'unsupported ZIP extra field')
        extra = extra[4 + size:]


def check_zip(stream):
    layout = Layout()
    with zipfile.ZipFile(stream) as archive:
        end = 0
        for item in sorted(archive.infolist(), key=lambda m: m.header_offset):
            require(item.header_offset == end, 'unlisted ZIP data')
            mode = item.external_attr >> 16
            require(item.create_system == 3 and item.orig_filename == item.filename
                    and (stat.S_ISDIR(mode) if item.is_dir() else stat.S_ISREG(mode)),
                    'ZIP lacks unambiguous Unix file type')
            require(item.compress_type in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                    and item.flag_bits & ~0x806 == 0 and item.file_size <= MAX_FILE
                    and (not item.is_dir() or not item.file_size), 'unsupported ZIP flags or size')
            layout.add(item.orig_filename, item.is_dir(), mode)
            check_zip_extra(item.extra)
            # Both sets of metadata must describe the same bytes for streaming
            # readers (local headers) and indexed readers (central directory).
            stream.seek(item.header_offset)
            header = stream.read(30)
            require(len(header) == 30, 'truncated ZIP header')
            sig, _, flags, method, _, _, crc, size, usize, nl, xl = struct.unpack('<4s5H3I2H', header)
            require(sig == b'PK\x03\x04' and flags == item.flag_bits and method == item.compress_type
                    and (crc, size, usize) == (item.CRC, item.compress_size, item.file_size)
                    and stream.read(nl) == item.filename.encode('ascii'), 'conflicting ZIP header')
            check_zip_extra(stream.read(xl))
            end = stream.tell() + size
            # CRC check without extracting to disk.
            with archive.open(item) as payload:
                while payload.read(1024 * 1024):
                    pass
        require(end == archive.start_dir, 'unlisted ZIP member')
    return layout.result()


def inspect(path, build):
    with directory(path.parent) as parent:
        if path.name:
            st = os.stat(path.name, dir_fd=parent, follow_symlinks=False)
        else:
            st = os.fstat(parent)
        if stat.S_ISDIR(st.st_mode):
            with directory(path) as fd:
                return check_dir(fd, build)
        require(not build and stat.S_ISREG(st.st_mode), 'expected regular archive or directory')
        with os.fdopen(os.open(path.name, READ, dir_fd=parent), 'rb') as stream:
            require(stat.S_ISREG(os.fstat(stream.fileno()).st_mode), 'expected regular archive')
            if path.suffix == '.zip':
                return check_zip(stream)
            if path.name.endswith(('.tgz', '.tar.gz')):
                wrapper = gzip.GzipFile(fileobj=stream, mode='rb')
            elif path.name.endswith('.tar.bz2'):
                wrapper = bz2.BZ2File(stream)
            elif path.name.endswith('.tar.xz'):
                wrapper = lzma.LZMAFile(stream)
            else:
                require(path.suffix == '.tar', 'unsupported archive format')
                return check_tar(stream)
            with wrapper:
                return check_tar(wrapper)


def remove_owned(parent, name, original, is_dir=False):
    # Never recursively remove a path or someone else's replacement. If an
    # unexpected entry appears, rmdir fails and leaves it for the operator.
    try:
        current = os.stat(name, dir_fd=parent, follow_symlinks=False)
        if os.path.samestat(current, original):
            (os.rmdir if is_dir else os.unlink)(name, dir_fd=parent)
    except FileNotFoundError:
        pass


def stage(path):
    require(COMPONENT.fullmatch(path.name), 'invalid output directory name')
    archive_name = path.name + '.tar.gz'
    with directory('target/release') as build, directory(path.parent, create=True) as parent:
        require(check_dir(build, True) == list(NAMES), 'missing required build executable')
        try:
            os.stat(archive_name, dir_fd=parent, follow_symlinks=False)
        except FileNotFoundError:
            pass
        else:
            raise ValueError('archive output already exists')
        # mkdir is the exclusive reservation; never reuse even an empty directory.
        os.mkdir(path.name, 0o700, dir_fd=parent)
        fd = os.open(path.name, DIRECTORY, dir_fd=parent)
        with ExitStack() as resources, ExitStack() as rollback:
            resources.callback(os.close, fd)
            rollback.callback(remove_owned, parent, path.name, os.fstat(fd), True)
            for name in NAMES:
                with os.fdopen(os.open(name, READ, dir_fd=build), 'rb') as source:
                    require(executable(os.fstat(source.fileno()).st_mode), 'invalid source executable')
                    dest = os.open(name, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=fd)
                    with os.fdopen(dest, 'wb') as target:
                        rollback.callback(remove_owned, fd, name, os.fstat(dest))
                        shutil.copyfileobj(source, target)
                        os.fchmod(dest, 0o755)
            require(check_dir(fd) == list(NAMES), 'invalid staged package')
            # Exclusive output, never truncate an existing archive. On failure
            # roll back only entries reserved by this invocation, by inode.
            archive_fd = os.open(archive_name, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=parent)
            with os.fdopen(archive_fd, 'w+b') as output:
                rollback.callback(remove_owned, parent, archive_name, os.fstat(archive_fd))
                with tarfile.open(fileobj=output, mode='w:gz', format=tarfile.USTAR_FORMAT) as tar:
                    # Explicit headers + byte streams: no recursion, xattrs, resource forks or AppleDouble.
                    wrapper = tarfile.TarInfo(path.name)
                    wrapper.type, wrapper.mode = tarfile.DIRTYPE, 0o755
                    tar.addfile(wrapper)
                    for name in NAMES:
                        with os.fdopen(os.open(name, READ, dir_fd=fd), 'rb') as payload:
                            st = os.fstat(payload.fileno())
                            require(executable(st.st_mode) and st.st_nlink == 1, 'invalid staged file')
                            member = tarfile.TarInfo(path.name + '/' + name)
                            member.size, member.mode = st.st_size, 0o755
                            tar.addfile(member, payload)
                output.seek(0)
                with gzip.GzipFile(fileobj=output, mode='rb') as gz:
                    require(check_tar(gz) == set(NAMES), 'invalid generated archive')
            rollback.pop_all()
    print('staged directory and archive (not published)')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    check = commands.add_parser('check')
    check.add_argument('path', type=Path)
    check.add_argument('--json', action='store_true')
    check.add_argument('--build-dir', action='store_true', help='build preflight, NOT a package audit')
    commands.add_parser('stage').add_argument('path', type=Path)
    args = parser.parse_args()
    found, error = set(), None
    try:
        if args.command == 'stage':
            stage(args.path)
            return 0
        found = inspect(args.path, args.build_dir)
    except (OSError, ValueError, EOFError, tarfile.TarError, zipfile.BadZipFile,
            zlib.error, lzma.LZMAError) as exc:
        error = str(exc)
    if args.command == 'stage':
        print('package staging failed:', error, file=sys.stderr)
        return 1
    result = dict(package=str(args.path), required=NAMES, present=[n for n in NAMES if n in found],
                  missing=[n for n in NAMES if n not in found], mode='build' if args.build_dir else 'package')
    result.update(ok=not result['missing'] and not error, error=error)
    print(json.dumps(result) if args.json else f"{result['mode']} check: " +
          ('PASS' if result['ok'] else 'FAIL: ' + (error or 'missing ' + ', '.join(result['missing']))))
    return 0 if result['ok'] else 1


if __name__ == '__main__':
    sys.exit(main())
