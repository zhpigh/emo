"""Portable black-box release package tests. Payloads are synthetic, never run."""
import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
import warnings
import zipfile
from unittest.mock import patch

DEV = Path(__file__).resolve().parents[1]
NAMES = ('emo', 'emo-mcp', 'emo-daemon')


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.build = self.root / 'target/release'
        self.build.mkdir(parents=True)
        for name in NAMES:
            f = self.build / name
            f.write_bytes(('fixture:' + name).encode())
            f.chmod(0o755)
        (self.build / 'other-cargo-output').touch()
        self.out = self.root / 'dist/core'
        self.tar = self.root / 'dist/core.tar.gz'

    def cli(self, script, *args, ok=True):
        p = subprocess.run([DEV / (script + '.sh'), *args], cwd=self.root,
                           stdin=subprocess.DEVNULL, capture_output=True, text=True)
        self.assertEqual(p.returncode == 0, ok, (p.stdout, p.stderr, args))
        return p.stdout

    def stage(self, ok=True):
        self.cli('package-release', self.out, ok=ok)

    def check(self, path, ok=True, *args):
        result = json.loads(self.cli('check-release-package', path, '--json', *args, ok=ok))
        self.assertIs(result['ok'], ok)
        return result

    def test_new_stage_and_build_preflight(self):
        self.check(self.build, False)
        self.assertEqual(self.check(self.build, True, '--build-dir')['mode'], 'build')
        self.stage()
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o700)
        self.check(self.out)
        self.check(self.tar)
        with tarfile.open(self.tar) as archive:
            self.assertEqual(archive.getnames(), ['core'] + ['core/' + n for n in NAMES])
            for name in NAMES:
                self.assertEqual((self.out / name).read_bytes(), (self.build / name).read_bytes())
                self.assertEqual(archive.getmember('core/' + name).mode, 0o755)
        before = self.tar.read_bytes()
        self.stage(False)
        self.assertEqual(self.tar.read_bytes(), before)

    @unittest.skipUnless(sys.platform == 'darwin', 'resource forks are macOS-specific')
    def test_real_macos_resource_fork_not_packaged(self):
        # Set an actual fork, not just COPYFILE_DISABLE or a simulated filename.
        with open(str(self.build / 'emo') + '/..namedfork/rsrc', 'wb') as fork:
            fork.write(b'synthetic fork')
        self.stage()
        self.check(self.tar)
        self.assertEqual((self.out / 'emo').read_bytes(), b'fixture:emo')
        with contextlib.suppress(FileNotFoundError):
            self.assertEqual(Path(str(self.out / 'emo') + '/..namedfork/rsrc').read_bytes(), b'')

    def test_preexisting_outputs_never_reused(self):
        self.out.mkdir(parents=True)
        self.stage(False)  # even an empty prior directory is not ours
        (self.out / '.stale').write_bytes(b'keep')
        self.stage(False)
        self.assertEqual((self.out / '.stale').read_bytes(), b'keep')
        self.assertFalse(self.tar.exists())
        self.out.rename(self.out.with_name('previous'))
        self.tar.write_bytes(b'prior archive')
        self.stage(False)
        self.assertEqual(self.tar.read_bytes(), b'prior archive')
        self.assertFalse(self.out.exists())

    def test_reject_unsafe_parent_before_creating_anything(self):
        self.cli('package-release', self.root / 'new/../core', ok=False)
        self.assertFalse((self.root / 'new').exists())
        link = self.root / 'linked-parent'
        link.symlink_to(self.build)
        self.cli('package-release', link / 'core', ok=False)
        self.assertFalse((self.build / 'core').exists())

    def test_zip_rejects_trailing_bytes_and_ambiguous_end_records(self):
        # A valid archive followed by extra bytes must not be accepted: the
        # checker derives the end of the archive from its members and the
        # central directory, never from a scan for the end signature.
        path = self.root / 'trailing.zip'
        self.make_zip(path)
        with zipfile.ZipFile(path) as archive:
            self.assertTrue(all(info.compress_type == zipfile.ZIP_DEFLATED
                                for info in archive.infolist()))
        self.check(path)
        # Include bytes after a valid raw-deflate stream in the member's declared data.
        # This must be rejected by the member decompressor before checksum validation.
        with zipfile.ZipFile(path) as archive:
            info = archive.infolist()[-1]
        raw = bytearray(path.read_bytes())
        local = info.header_offset
        name_len, extra_len = struct.unpack_from('<HH', raw, local + 26)
        data_end = local + 30 + name_len + extra_len + info.compress_size
        member_trailing = b'trailing compressed bytes'
        raw[data_end:data_end] = member_trailing
        struct.pack_into('<I', raw, local + 18, info.compress_size + len(member_trailing))
        eocd = raw.rfind(b'PK\x05\x06')
        cd_start = struct.unpack_from('<I', raw, eocd + 16)[0]
        struct.pack_into('<I', raw, eocd + 16, cd_start + len(member_trailing))
        central = cd_start + len(member_trailing)
        while raw[central:central + 4] == b'PK\x01\x02':
            central_local = struct.unpack_from('<I', raw, central + 42)[0]
            if central_local == local:
                central_csize = struct.unpack_from('<I', raw, central + 20)[0]
                struct.pack_into('<I', raw, central + 20, central_csize + len(member_trailing))
                break
            central_nlen, central_xlen, central_clen = struct.unpack_from('<HHH', raw, central + 28)
            central += 46 + central_nlen + central_xlen + central_clen
        else:
            self.fail('missing central directory member')
        path.write_bytes(raw)
        self.check(path, False)

        self.make_zip(path)
        with path.open('ab') as f:
            f.write(b'trailing payload')
        self.check(path, False)
        with path.open('ab') as f:
            f.write(bytes(512))
        self.check(path, False)
        # A second end-of-central-directory record is ambiguous, not a comment.
        self.make_zip(path)
        raw = path.read_bytes()
        eocd = raw.rfind(b'PK\x05\x06')
        self.assertGreater(eocd, 0)
        path.write_bytes(raw + raw[eocd:])
        self.check(path, False)
        # A ZIP comment is legitimate but must be the last thing in the file.
        self.make_zip(path)
        with zipfile.ZipFile(path, 'a') as z:
            z.comment = b'a comment'
        self.check(path)
        raw = path.read_bytes()
        path.write_bytes(raw + b'after comment')
        self.check(path, False)

    def make_zip(self, path):
        with zipfile.ZipFile(path, 'w', zipfile.ZIP_DEFLATED) as z:
            for name in NAMES:
                info = zipfile.ZipInfo(name)
                info.compress_type = zipfile.ZIP_DEFLATED
                info.create_system, info.external_attr = 3, (stat.S_IFREG | 0o755) << 16
                with warnings.catch_warnings():
                    warnings.simplefilter('ignore', UserWarning)
                    z.writestr(info, b'fixture')

    def test_tar_and_compressed_tar_reject_trailing_bytes(self):
        tar = self.root / 'trailing.tar'
        with tarfile.open(tar, 'w', format=tarfile.USTAR_FORMAT) as t:
            for name in NAMES:
                member = tarfile.TarInfo('core/' + name)
                member.mode = 0o755
                t.addfile(member, io.BytesIO(b'fixture'))
        clean_tar = tar.read_bytes()
        self.check(tar)
        with tar.open('ab') as f:
            f.write(b'hidden trailing content')
        self.check(tar, False)
        for suffix, compress in (('.tar.gz', 'gzip'), ('.tgz', 'gzip'),
                                  ('.tar.bz2', 'bz2'), ('.tar.xz', 'xz')):
            path = self.root / ('core' + suffix)
            if compress == 'gzip':
                import gzip as gz
                with gz.open(path, 'wb') as f:
                    f.write(clean_tar)
            elif compress == 'bz2':
                import bz2 as bz
                with bz.open(path, 'wb') as f:
                    f.write(clean_tar)
            else:
                import lzma as lz
                with lz.open(path, 'wb') as f:
                    f.write(clean_tar)
            self.check(path)
            with path.open('ab') as f:
                f.write(b'trailing')
            self.check(path, False)

    def test_cleanup_never_deletes_a_concurrent_replacement(self):
        # Replace the entry after Rollback.remove's initial inode stat but
        # before its rename. The post-rename inode check must preserve it.
        package = runpy.run_path(str(DEV / 'lib/release-package.py'))
        self.out.mkdir(parents=True)
        (self.out / 'emo').write_bytes(b'owned entry')
        rollback = package['Rollback'](os.open(self.out.parent, package['DIRECTORY']))
        parent_fd = rollback.parent_fd
        entry_fd = os.open(self.out, package['DIRECTORY'])
        try:
            expected = os.stat('emo', dir_fd=entry_fd, follow_symlinks=False)
            real_rename = os.rename
            replaced = False

            def replace_after_rename(source, target, **kwargs):
                nonlocal replaced
                result = real_rename(source, target, **kwargs)
                if source == 'emo':
                    self.assertFalse(replaced)
                    (self.out / 'emo').write_bytes(b'foreign replacement')
                    replaced = True
                return result

            with patch('os.rename', side_effect=replace_after_rename):
                rollback.remove(entry_fd, 'emo', expected)
            self.assertTrue(replaced, 'replacement must follow the initial inode stat')
            survivor = self.out / 'emo'
            self.assertTrue(survivor.exists(), 'a replacement must not be deleted')
            self.assertEqual(survivor.read_bytes(), b'foreign replacement')
        finally:
            rollback.close()
            os.close(entry_fd)
            os.close(parent_fd)

    def test_cleanup_removes_only_entries_this_process_created(self):
        stage = runpy.run_path(str(DEV / 'lib/release-package.py'))['stage']
        cwd = Path.cwd()
        os.chdir(self.root)
        try:
            with patch('shutil.copyfileobj', side_effect=OSError('simulated failure')):
                with self.assertRaises(OSError):
                    stage(self.out)
            self.assertFalse(self.out.exists())
            self.assertFalse(self.tar.exists())
            leftovers = [p for p in self.out.parent.iterdir() if p.name.startswith('.emo-package-')]
            self.assertTrue(leftovers)
            self.assertTrue(all(p.is_dir() and not any(p.iterdir()) for p in leftovers),
                            'only a private empty quarantine may remain')
        finally:
            os.chdir(cwd)

    def test_links_and_special_files_not_followed(self):
        self.out.parent.mkdir()
        self.out.symlink_to(self.build)
        self.stage(False)
        self.check(self.out, False)
        self.assertTrue(self.out.is_symlink())
        self.out.unlink()
        self.tar.symlink_to(self.root / 'missing')
        self.stage(False)
        self.assertTrue(self.tar.is_symlink())
        self.assertFalse(self.out.exists())
        self.tar.unlink()
        ref = self.build / 'emo'
        ref.unlink()
        ref.symlink_to(self.build / 'emo-mcp')
        self.stage(False)
        self.assertTrue(ref.is_symlink())
        ref.unlink()
        os.mkfifo(ref)
        self.stage(False)
        self.assertFalse(self.out.exists())

    def test_cleanup_only_owned_entries_after_mid_copy_error(self):
        # Inject a write failure after exclusive reservations. Leave a replacement
        # and a foreign sibling to prove rollback is not a recursive delete.
        stage = runpy.run_path(str(DEV / 'lib/release-package.py'))['stage']
        def interrupt(source, target):
            f = self.out / 'emo'
            f.unlink()
            f.write_bytes(b'not ours')
            (self.out / 'foreign').touch()
            raise OSError('simulated staging fault')
        cwd = Path.cwd()
        os.chdir(self.root)
        try:
            with patch('shutil.copyfileobj', side_effect=OSError('simulated failure')):
                with self.assertRaises(OSError):
                    stage(self.out)
            self.assertFalse(self.out.exists())
            self.assertFalse(self.tar.exists())
            with patch('shutil.copyfileobj', side_effect=interrupt):
                with self.assertRaises(OSError):
                    stage(self.out)
            self.assertEqual((self.out / 'emo').read_bytes(), b'not ours')
            self.assertTrue((self.out / 'foreign').exists())
        finally:
            os.chdir(cwd)

    def test_directory_is_exact(self):
        self.stage()
        other = self.out / '.DS_Store'
        other.touch()
        self.check(self.out, False)
        other.unlink()
        f = self.out / 'emo'
        f.chmod(0o644)
        self.check(self.out, False)
        f.unlink()
        os.link(self.build / 'emo', f)
        self.check(self.out, False)
        self.assertEqual(self.build.joinpath('emo').read_bytes(), b'fixture:emo')

    def test_tar_allowed_types_paths_and_end(self):
        path = self.root / 'test.tar'
        def make(extra=None, fmt=tarfile.USTAR_FORMAT):
            with tarfile.open(path, 'w', format=fmt) as t:
                for name in NAMES:
                    m = tarfile.TarInfo('core/' + name)
                    m.mode = 0o755
                    t.addfile(m)
                if extra:
                    t.addfile(extra)
        for path_name, typ in [('core/extra', '0'), ('core/emo', '0'), ('./core/emo', '0'),
                               ('../emo', '0'), ('/emo', '0'), ('core//emo', '0'),
                               ('core/._emo', '0'), ('unused', '5'), ('other/bin/emo', '0'),
                               ('core/emo-mcp', '1'), ('core/emo-mcp', '2'), ('core/emo-mcp', '6')]:
            with self.subTest(path=path_name, type=typ):
                m = tarfile.TarInfo(path_name)
                m.type, m.mode = typ.encode(), 0o755
                make(m)
                self.check(path, False)
        m = tarfile.TarInfo('label')
        m.pax_headers = {'path': '../other'}
        make(m, tarfile.PAX_FORMAT)
        self.check(path, False)
        make()
        self.check(path)
        with path.open('ab') as f:
            f.write(path.read_bytes())
        self.check(path, False)

    def test_zip_directories_require_unix_directory_mode_and_empty_data(self):
        path = self.root / 'directory.zip'

        def make(mode, data=b''):
            with zipfile.ZipFile(path, 'w') as z:
                directory = zipfile.ZipInfo('core/')
                directory.create_system, directory.external_attr = 3, mode << 16
                z.writestr(directory, data)
                for name in NAMES:
                    info = zipfile.ZipInfo('core/' + name)
                    info.create_system, info.external_attr = 3, (stat.S_IFREG | 0o755) << 16
                    z.writestr(info, b'fixture')

        make(stat.S_IFDIR | 0o755)
        self.check(path)
        for mode, data in [(stat.S_IFREG | 0o755, b''),
                           (stat.S_IFLNK | 0o755, b''),
                           (stat.S_IFDIR | 0o1755, b''),
                           (stat.S_IFDIR | 0o755, b'payload')]:
            with self.subTest(mode=oct(mode), data=data):
                make(mode, data)
                self.check(path, False)

    def test_zip_checks_names_modes_duplicates_and_local_header(self):
        path = self.root / 'case.zip'
        def make(extra=None):
            with zipfile.ZipFile(path, 'w') as z:
                for name, mode in [(n, stat.S_IFREG | 0o755) for n in NAMES] + ([] if extra is None else [extra]):
                    info = zipfile.ZipInfo(name)
                    info.create_system, info.external_attr = 3, mode << 16
                    with warnings.catch_warnings():
                        warnings.simplefilter('ignore', UserWarning)
                        z.writestr(info, b'fixture')
        make()
        self.check(path)
        for extra in [('other', 0o100755), ('emo', 0o100755), ('../emo', 0o100755),
                      ('core/emo', 0o120755), ('other/emo', 0o100644)]:
            make(extra)
            self.check(path, False)
        make()
        raw = bytearray(path.read_bytes())
        raw[30:33] = b'bad'  # local entry no longer matches central name
        path.write_bytes(raw)
        self.check(path, False)


if __name__ == '__main__':
    unittest.main()
