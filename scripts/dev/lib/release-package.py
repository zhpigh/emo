"""Offline Unix release packager. No archive extraction or payload execution."""
import argparse
import bz2
import json
import lzma
import os
import re
import secrets
import shutil
import stat
import struct
import sys
import tarfile
import zlib
from contextlib import ExitStack, contextmanager
from pathlib import Path

NAMES = ('emo', 'emo-mcp', 'emo-daemon')
DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
READ = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
COMPONENT = re.compile(r'[A-Za-z0-9][A-Za-z0-9._ -]{0,79}\Z')
# Generous package-format limits, not product size or performance targets.
MAX_FILE = 512 * 1024 * 1024
CHUNK = 1024 * 1024
ZIP_LOCAL = b'PK\x03\x04'
ZIP_CENTRAL = b'PK\x01\x02'
ZIP_END = b'PK\x05\x06'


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


class Blocks:
    """Read a decompressed byte stream from an iterator of blocks."""
    def __init__(self, blocks):
        self.blocks = iter(blocks)
        self.buffer = b''

    def read(self, size=-1):
        while size < 0 or len(self.buffer) < size:
            try:
                chunk = next(self.blocks)
            except StopIteration:
                break
            self.buffer += chunk
        if size < 0:
            out, self.buffer = self.buffer, b''
            return out
        out, self.buffer = self.buffer[:size], self.buffer[size:]
        return out


def check_tar(stream):
    # Inspect physical headers as well as decoded names. General-purpose readers
    # silently resolve PAX/GNU overrides and stop at the first end marker.
    layout = Layout()
    zero = bytes(512)
    while True:
        block = stream.read(512)
        if block == zero:
            require(stream.read(512) == zero, 'incomplete tar end marker')
            tail = stream.read(CHUNK + 1)
            require(len(tail) <= CHUNK and not any(tail) and len(tail) % 512 == 0,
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
            data = stream.read(min(remaining, CHUNK))
            require(data, 'truncated tar member')
            remaining -= len(data)


def gzip_stream(stream):
    """Exactly one gzip member, then the end of the file."""
    decompressor = zlib.decompressobj(31)
    while True:
        chunk = stream.read(CHUNK)
        if not chunk:
            break
        while True:
            out = decompressor.decompress(chunk, CHUNK)
            chunk = decompressor.unconsumed_tail
            if out:
                yield out
            if not chunk or decompressor.eof:
                break
        require(not decompressor.unused_data, 'trailing bytes after the gzip member')
        if decompressor.eof:
            break
    require(decompressor.eof, 'truncated gzip member')
    # Bytes after the member are not part of this archive.
    require(not stream.read(1), 'trailing bytes after the gzip member')


def bounded_decompress(decompressor, chunk):
    """Yield decompressor output in bounded blocks, never accumulating it."""
    while True:
        out = decompressor.decompress(chunk, CHUNK)
        require(len(out) <= CHUNK, 'decompressor output exceeds chunk limit')
        if out:
            yield out
        if decompressor.needs_input or decompressor.eof:
            return
        chunk = b''


def bzip2_stream(stream):
    """Exactly one bzip2 stream, then the end of the file."""
    decompressor = bz2.BZ2Decompressor()
    while True:
        chunk = stream.read(CHUNK)
        if not chunk:
            break
        yield from bounded_decompress(decompressor, chunk)
        require(not decompressor.unused_data, 'trailing bytes after the bzip2 stream')
        if decompressor.eof:
            break
    require(decompressor.eof, 'truncated bzip2 stream')
    require(not stream.read(1), 'trailing bytes after the bzip2 stream')


def xz_stream(stream):
    """Exactly one xz stream, then the end of the file."""
    decompressor = lzma.LZMADecompressor(format=lzma.FORMAT_AUTO)
    while True:
        chunk = stream.read(CHUNK)
        if not chunk:
            break
        yield from bounded_decompress(decompressor, chunk)
        require(not decompressor.unused_data, 'trailing bytes after the xz stream')
        if decompressor.eof:
            break
    require(decompressor.eof, 'truncated xz stream')
    require(not stream.read(1), 'trailing bytes after the xz stream')


def check_zip_extra(extra):
    # Accept ordinary Unix timestamp / uid-gid records only. Other extras can
    # override member names, type or link destination depending on the reader.
    while extra:
        require(len(extra) >= 4, 'truncated ZIP extra field')
        kind, size = struct.unpack_from('<HH', extra)
        require(kind in (0x5455, 0x7875) and size <= len(extra) - 4, 'unsupported ZIP extra field')
        extra = extra[4 + size:]


def zip_read(stream, offset, size):
    stream.seek(offset)
    data = stream.read(size)
    require(len(data) == size, 'truncated ZIP structure')
    return data


def zip_member_data(stream, entry):
    """Verify one member's bytes and checksum without writing them anywhere."""
    stream.seek(entry['data'])
    remaining = entry['csize']
    decompressor = zlib.decompressobj(-zlib.MAX_WBITS) if entry['method'] == 8 else None
    checksum, plain = 0, 0
    while remaining:
        chunk = stream.read(min(remaining, CHUNK))
        require(chunk, 'truncated ZIP member')
        remaining -= len(chunk)
        if decompressor is None:
            checksum = zlib.crc32(chunk, checksum)
            plain += len(chunk)
            continue
        out = decompressor.decompress(chunk, CHUNK)
        require(not decompressor.unused_data, 'trailing bytes after the ZIP member')
        checksum = zlib.crc32(out, checksum)
        plain += len(out)
        while decompressor.unconsumed_tail:
            out = decompressor.decompress(decompressor.unconsumed_tail, CHUNK)
            require(not decompressor.unused_data, 'trailing bytes after the ZIP member')
            checksum = zlib.crc32(out, checksum)
            plain += len(out)
    if decompressor is not None:
        out = decompressor.flush()
        checksum = zlib.crc32(out, checksum)
        plain += len(out)
        require(decompressor.eof, 'truncated ZIP member')
        require(not decompressor.unused_data, 'trailing bytes after the ZIP member')
    require(checksum == entry['crc'] and plain == entry['usize'], 'ZIP member checksum mismatch')


def check_zip(stream):
    """Parse one ZIP deterministically: local members, central directory, EOCD.

    The end of the archive is derived from the members and the central
    directory, never from a backwards scan for an end-of-central-directory
    signature. Trailing bytes and a second end record are therefore rejected
    instead of being read past.
    """
    total = os.fstat(stream.fileno()).st_size
    layout = Layout()
    locals_ = {}
    offset = 0
    while True:
        signature = zip_read(stream, offset, 4)
        if signature in (ZIP_CENTRAL, ZIP_END):
            break
        require(signature == ZIP_LOCAL, 'unexpected ZIP structure')
        header = zip_read(stream, offset + 4, 26)
        (_, flags, method, _, _, crc, csize, usize, nlen, xlen) = struct.unpack('<5H3I2H', header)
        name = zip_read(stream, offset + 30, nlen)
        extra = zip_read(stream, offset + 30 + nlen, xlen)
        require(not flags & 0x9, 'unsupported ZIP flags')
        require(method in (0, 8), 'unsupported ZIP compression method')
        require(csize != 0xFFFFFFFF and usize != 0xFFFFFFFF, 'ZIP64 archives are not supported')
        require(csize <= MAX_FILE and usize <= MAX_FILE, 'invalid ZIP size')
        check_zip_extra(extra)
        locals_[offset] = dict(name=name, flags=flags, method=method, crc=crc, csize=csize,
                               usize=usize, data=offset + 30 + nlen + xlen)
        offset += 30 + nlen + xlen + csize
    cd_start = offset
    central = []
    while True:
        signature = zip_read(stream, offset, 4)
        if signature == ZIP_END:
            break
        require(signature == ZIP_CENTRAL, 'unexpected ZIP central directory')
        header = zip_read(stream, offset + 4, 42)
        (made_by, _, flags, method, _, _, crc, csize, usize,
         nlen, xlen, clen, disk, internal, external, local_offset) = struct.unpack('<6H3I5H2I', header)
        name = zip_read(stream, offset + 46, nlen)
        extra = zip_read(stream, offset + 46 + nlen, xlen)
        central_comment = zip_read(stream, offset + 46 + nlen + xlen, clen)
        require(made_by >> 8 == 3, 'ZIP lacks unambiguous Unix file type')
        require(not flags & 0x9 and method in (0, 8), 'unsupported ZIP flags')
        require(csize != 0xFFFFFFFF and usize != 0xFFFFFFFF, 'ZIP64 archives are not supported')
        require(csize <= MAX_FILE and usize <= MAX_FILE, 'invalid ZIP size')
        require(disk == 0, 'ambiguous ZIP central directory entry')
        require(ZIP_END not in central_comment, 'ambiguous ZIP end record')
        check_zip_extra(extra)
        require(local_offset in locals_, 'ZIP member without a local header')
        local = locals_[local_offset]
        require(local['name'] == name and local['flags'] == flags and local['method'] == method
                and local['crc'] == crc and local['csize'] == csize and local['usize'] == usize,
                'conflicting ZIP header')
        mode = external >> 16
        is_dir = name.endswith(b'/')
        if is_dir:
            require(stat.S_ISDIR(mode) and not mode & 0o7000,
                    'invalid ZIP directory mode')
            require(method == 0 and csize == usize == crc == 0,
                    'invalid ZIP directory contents')
        central.append((name, is_dir, mode))
        offset += 46 + nlen + xlen + clen
    cd_end = offset
    end = zip_read(stream, cd_end, 22)
    require(end[:4] == ZIP_END, 'missing ZIP end record')
    (disk, cd_disk, here, count, cd_size, cd_offset, comment_len) = struct.unpack('<4H2IH', end[4:])
    require(disk == 0 and cd_disk == 0, 'ambiguous ZIP end record')
    require(here == count == len(central) == len(locals_), 'ambiguous ZIP entry count')
    require(cd_offset == cd_start and cd_size == cd_end - cd_start, 'ambiguous ZIP directory')
    # The archive ends at the end record plus its declared comment. Anything
    # after that is not part of this archive and is refused. A comment may not
    # carry an end-of-central-directory signature, which would make the real
    # end of the archive ambiguous.
    require(cd_end + 22 + comment_len == total, 'unexpected trailing bytes after the ZIP archive')
    if comment_len:
        comment = zip_read(stream, cd_end + 22, comment_len)
        require(ZIP_END not in comment, 'ambiguous ZIP end record')
    for name, is_dir, mode in central:
        layout.add(name.decode('ascii'), is_dir, mode)
    for entry in locals_.values():
        zip_member_data(stream, entry)
    return layout.result()


def inspect(path, build):
    with directory(path.parent) as parent:
        # Open once and decide from the descriptor: a path that is replaced
        # between a stat and an open cannot change what is inspected.
        if path.name:
            fd = os.open(path.name, READ, dir_fd=parent)
        else:
            fd = os.dup(parent)
        try:
            st = os.fstat(fd)
            if stat.S_ISDIR(st.st_mode):
                return check_dir(fd, build)
            require(not build and stat.S_ISREG(st.st_mode), 'expected regular archive or directory')
            with os.fdopen(fd, 'rb', closefd=False) as stream:
                if path.suffix == '.zip':
                    return check_zip(stream)
                if path.name.endswith(('.tgz', '.tar.gz')):
                    blocks = gzip_stream(stream)
                elif path.name.endswith('.tar.bz2'):
                    blocks = bzip2_stream(stream)
                elif path.name.endswith('.tar.xz'):
                    blocks = xz_stream(stream)
                else:
                    require(path.suffix == '.tar', 'unsupported archive format')
                    return check_tar(stream)
                return check_tar(Blocks(blocks))
        finally:
            os.close(fd)


class Rollback:
    """Undo only the entries this process created, verified by inode.

    A name is never removed directly. It is first renamed into a private
    quarantine directory, and only a renamed inode that still matches the
    descriptor this process opened is unlinked. A path that was replaced in
    the meantime is restored or left for the operator; it is never deleted.
    """

    def __init__(self, parent_fd):
        self.parent_fd = parent_fd
        self.quarantine_fd = None
        self.quarantine_name = None
        self.leftovers = []

    def quarantine(self):
        if self.quarantine_fd is None:
            for _ in range(16):
                name = '.emo-package-rollback-' + secrets.token_hex(8)
                try:
                    os.mkdir(name, 0o700, dir_fd=self.parent_fd)
                except FileExistsError:
                    continue
                self.quarantine_name = name
                self.quarantine_fd = os.open(name, DIRECTORY, dir_fd=self.parent_fd)
                return self.quarantine_fd
            raise OSError('cannot create a private rollback directory')
        return self.quarantine_fd

    def remove(self, parent_fd, name, expected, is_dir=False):
        try:
            current = os.stat(name, dir_fd=parent_fd, follow_symlinks=False)
        except FileNotFoundError:
            return
        if not os.path.samestat(current, expected):
            # The path was replaced after this process created it.
            return
        try:
            quarantine_fd = self.quarantine()
        except OSError:
            return
        for _ in range(16):
            target = 'entry-' + secrets.token_hex(8)
            try:
                os.stat(target, dir_fd=quarantine_fd)
            except FileNotFoundError:
                break
        else:
            return
        try:
            os.rename(name, target, src_dir_fd=parent_fd, dst_dir_fd=quarantine_fd)
        except OSError:
            return
        try:
            moved = os.stat(target, dir_fd=quarantine_fd, follow_symlinks=False)
        except FileNotFoundError:
            return
        if not os.path.samestat(moved, expected):
            # Replaced between the identity check and the rename. Restore the
            # foreign entry instead of deleting it.
            try:
                os.stat(name, dir_fd=parent_fd, follow_symlinks=False)
            except FileNotFoundError:
                try:
                    os.rename(target, name, src_dir_fd=quarantine_fd, dst_dir_fd=parent_fd)
                except OSError:
                    self.leftovers.append(target)
            else:
                self.leftovers.append(target)
            return
        try:
            if is_dir:
                os.rmdir(target, dir_fd=quarantine_fd)
            else:
                os.unlink(target, dir_fd=quarantine_fd)
        except OSError:
            # Never leave the original path missing merely because a foreign
            # child or transient filesystem error prevented cleanup. Restore
            # the verified inode when the name is still free; otherwise retain
            # the quarantined inode for the operator.
            try:
                os.stat(name, dir_fd=parent_fd, follow_symlinks=False)
            except FileNotFoundError:
                try:
                    os.rename(target, name, src_dir_fd=quarantine_fd, dst_dir_fd=parent_fd)
                except OSError:
                    self.leftovers.append(target)
            else:
                self.leftovers.append(target)

    def close(self):
        if self.quarantine_fd is None:
            return
        # Do not stat-then-rmdir the quarantine path: an attacker could replace
        # that name between the check and removal. The private directory is
        # deliberately retained on a failed transaction; its contents have
        # already been removed only by verified inode, and an operator can
        # inspect or remove this newly-owned empty directory later.
        os.close(self.quarantine_fd)
        self.quarantine_fd = None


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
        rollback = Rollback(parent)
        with ExitStack() as resources, ExitStack() as undo:
            resources.callback(os.close, fd)
            resources.callback(rollback.close)
            undo.callback(rollback.remove, parent, path.name, os.fstat(fd), True)
            for name in NAMES:
                with os.fdopen(os.open(name, READ, dir_fd=build), 'rb') as source:
                    require(executable(os.fstat(source.fileno()).st_mode), 'invalid source executable')
                    dest = os.open(name, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=fd)
                    with os.fdopen(dest, 'wb') as target:
                        undo.callback(rollback.remove, fd, name, os.fstat(dest))
                        shutil.copyfileobj(source, target)
                        os.fchmod(dest, 0o755)
            require(check_dir(fd) == list(NAMES), 'invalid staged package')
            # Exclusive output, never truncate an existing archive. On failure
            # roll back only entries reserved by this invocation, by inode.
            archive_fd = os.open(archive_name, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=parent)
            with os.fdopen(archive_fd, 'w+b') as output:
                undo.callback(rollback.remove, parent, archive_name, os.fstat(archive_fd))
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
                require(check_tar(Blocks(gzip_stream(output))) == set(NAMES), 'invalid generated archive')
            undo.pop_all()
    if rollback.leftovers:
        raise ValueError('cleanup left entries in ' + str(rollback.quarantine_name))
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
    except (OSError, ValueError, EOFError, tarfile.TarError, struct.error,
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
