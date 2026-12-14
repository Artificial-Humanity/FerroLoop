#!/usr/bin/env python3
"""Fail closed when a source snapshot would silently omit new inputs."""
import os
import shutil
import stat
import subprocess
import sys
import tempfile

SOURCE_ROOTS = (
    'crates/', 'components/', 'ferrohost/', 'scripts/', 'tests/', 'src/',
    'benches/', 'examples/', 'ui/', 'contrib/', 'docs/',
)
BUILD_INPUTS = {'Cargo.toml', 'Cargo.lock', 'build.rs', '.cargo/config', '.cargo/config.toml'}
RUNTIME_DIRS = {'target', 'node_modules', 'dist', '.vite', '.git', '.fl', '.cache', '.codex', '.venv'}
LEGACY_FERROHOST = 'submodules/FerroHost'

def git_files(root, *args):
    raw = subprocess.check_output(['git', '-C', root, 'ls-files', '-z', *args])
    return [os.fsdecode(p) for p in raw.split(b'\0') if p]

def missing_inputs(root):
    # All non-ignored untracked files could be test fixtures or build inputs.
    untracked = git_files(root, '--others', '--exclude-standard')
    # Ignored files in source/test trees may also be intentional inputs. Skip
    # known runtime/build directories without descending into their contents.
    ignored = git_files(root, '--others', '--ignored', '--exclude-standard', '--',
        *(prefix.rstrip('/') for prefix in SOURCE_ROOTS), '.cargo',
        'Cargo.toml', 'Cargo.lock', 'build.rs',
        ':(exclude,glob)**/target/**', ':(exclude,glob)**/node_modules/**',
        ':(exclude,glob)**/dist/**', ':(exclude,glob)**/.vite/**',
        ':(exclude,glob)**/.git/**', ':(exclude,glob)**/.fl/**',
        ':(exclude,glob)**/.cache/**', ':(exclude,glob)**/.codex/**',
        ':(exclude,glob)**/.venv/**')
    relevant_ignored = [p for p in ignored
        if not (set(p.split('/')) & RUNTIME_DIRS)
        and (p in BUILD_INPUTS or p.startswith(SOURCE_ROOTS))]
    return sorted(set(untracked + relevant_ignored))

def source_path(raw):
    name = os.fsdecode(raw)
    if any(part in ('', '.', '..', '.git', 'target') for part in name.split('/')):
        raise RuntimeError('unsafe tracked source path: ' + name)
    return name

def copy_ferrohost(root, destination, oid):
    child = os.path.join(root, LEGACY_FERROHOST)
    if os.path.realpath(child) != child or not os.path.isdir(child):
        raise RuntimeError('initialize the pinned checkout: git submodule update --init -- ' + LEGACY_FERROHOST)
    env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    env.update(GIT_NO_REPLACE_OBJECTS='1', GIT_NO_LAZY_FETCH='1',
               GIT_ALLOW_PROTOCOL='', GIT_OPTIONAL_LOCKS='0',
               GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull)

    def git(*args):
        return subprocess.check_output(['git', '-C', child, *args], env=env)

    if os.fsdecode(git('rev-parse', '--show-toplevel').rstrip(b'\n')) != child:
        raise RuntimeError('initialize the pinned checkout: git submodule update --init -- ' + LEGACY_FERROHOST)
    try:
        object_type = git('cat-file', '-t', oid).rstrip()
    except subprocess.CalledProcessError as error:
        raise RuntimeError('FerroHost checkout is missing pinned commit ' + oid) from error
    if object_type != b'commit':
        raise RuntimeError('FerroHost gitlink does not name a commit')
    entries = git('ls-tree', '-r', '-z', oid).split(b'\0')
    for entry in filter(None, entries):
        metadata, raw = entry.split(b'\t', 1)
        mode, kind, blob = metadata.split()
        path = os.path.join(destination, source_path(raw))
        if kind != b'blob':
            raise RuntimeError('unexpected gitlink in FerroHost source: ' + path)
        if mode not in (b'100644', b'100755', b'120000'):
            raise RuntimeError('unsupported FerroHost source mode: ' + os.fsdecode(mode))
        data = git('cat-file', 'blob', os.fsdecode(blob))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if mode == b'120000':
            os.symlink(os.fsdecode(data), path)
        else:
            with open(path, 'xb') as output:
                output.write(data)
            if mode == b'100755':
                os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)

def copy_snapshot(root, destination):
    raw = subprocess.check_output(['git', '-C', root, 'ls-files', '--stage', '-z'])
    for record in filter(None, raw.split(b'\0')):
        metadata, raw_path = record.split(b'\t', 1)
        mode, oid, stage = metadata.split()
        if stage != b'0':
            raise RuntimeError('unmerged source entry')
        name = source_path(raw_path)
        target = os.path.join(destination, name)
        if mode == b'160000':
            if name == LEGACY_FERROHOST:
                copy_ferrohost(root, target, os.fsdecode(oid))
            continue
        parts = name.split('/')
        if any(os.path.islink(os.path.join(root, *parts[:i]))
               for i in range(1, len(parts))):
            raise RuntimeError('symlinked parent of tracked source: ' + name)
        source = os.path.join(root, name)
        try:
            info = os.lstat(source)
        except FileNotFoundError:
            continue  # A tracked deletion is intentional.
        os.makedirs(os.path.dirname(target), exist_ok=True)
        if stat.S_ISLNK(info.st_mode):
            os.symlink(os.readlink(source), target)
        elif stat.S_ISREG(info.st_mode):
            shutil.copy2(source, target, follow_symlinks=False)
        else:
            raise RuntimeError('unsupported tracked source entry: ' + name)

def self_test():
    with tempfile.TemporaryDirectory(prefix='sandbox-source-fixture-') as fixture:
        root = os.path.realpath(fixture)

        def git(*args):
            subprocess.run(['git', '-C', root, '-c', 'user.name=Test',
                            '-c', 'user.email=test@example.invalid', '-c', 'commit.gpgsign=false',
                            *args], check=True, stdout=subprocess.DEVNULL)
        def put(path, data):
            full = os.path.join(root, path)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, 'w') as f: f.write(data)
        git('init', '-q', '-b', 'legacy')
        fixture_ignore = 'target/\n*.generated.rs\n*.fls\n'
        put('.gitignore', fixture_ignore)
        git('add', '.gitignore')
        put('crates/example/src/new.rs', 'source')
        put('crates/example/target/runtime.fls', 'runtime')
        assert missing_inputs(root) == ['crates/example/src/new.rs']
        git('add', 'crates/example/src/new.rs')
        assert not missing_inputs(root)
        put('crates/example/src/hidden.generated.rs', 'source')
        assert missing_inputs(root) == ['crates/example/src/hidden.generated.rs']
        git('add', '-f', 'crates/example/src/hidden.generated.rs')
        assert not missing_inputs(root)
        tracked_host = 'components/FerroHost/host/src/lib.rs'
        ignored_host = 'components/FerroHost/host/src/hidden.generated.rs'
        put(tracked_host, 'tracked host source')
        put(ignored_host, 'ignored host source')
        put('components/FerroHost/target/runtime.fls', 'runtime')
        assert missing_inputs(root) == [ignored_host, tracked_host]
        git('add', tracked_host)
        git('add', '-f', ignored_host)
        assert not missing_inputs(root)
        put(tracked_host, 'edited tracked host source')

        child = os.path.join(root, LEGACY_FERROHOST)
        put(LEGACY_FERROHOST + '/host/src/lib.rs', 'pinned child source')
        git('-C', child, 'init', '-q')
        git('-C', child, 'add', '.')
        git('-C', child, 'commit', '-qm', 'pinned')
        git('submodule', 'add', child, LEGACY_FERROHOST)
        git('submodule', 'absorbgitdirs', LEGACY_FERROHOST)
        git('commit', '-qm', 'Legacy checkout with pinned FerroHost')
        assert not missing_inputs(root)
        put(LEGACY_FERROHOST + '/host/src/lib.rs', 'dirty child source')
        put(LEGACY_FERROHOST + '/host/src/local.rs', 'untracked child source')
        put('crates/example/src/new.rs', 'edited parent source')
        with tempfile.TemporaryDirectory(prefix='sandbox-source-copy-') as destination:
            copy_snapshot(root, destination)
            with open(os.path.join(destination, tracked_host)) as copied:
                assert copied.read() == 'edited tracked host source'
            assert not os.path.lexists(os.path.join(destination, 'components/FerroHost/target'))
            with open(os.path.join(destination, LEGACY_FERROHOST, 'host/src/lib.rs')) as copied:
                assert copied.read() == 'pinned child source'
            with open(os.path.join(destination, 'crates/example/src/new.rs')) as copied:
                assert copied.read() == 'edited parent source'
            assert not os.path.lexists(os.path.join(destination, LEGACY_FERROHOST, '.git'))
            assert not os.path.lexists(os.path.join(destination, LEGACY_FERROHOST, 'host/src/local.rs'))

        # Record the new layout, then fast-forward the initialized legacy checkout.
        git('switch', '-qc', 'migrated')
        git('rm', '--cached', LEGACY_FERROHOST)
        git('rm', '.gitmodules')
        project_ignore = os.path.join(os.path.dirname(os.path.realpath(__file__)), '..', '.gitignore')
        with open(project_ignore) as ignore:
            put('.gitignore', ignore.read() + '\n' + fixture_ignore)
        git('add', '.gitignore')
        git('commit', '-qm', 'Migrate out of the legacy submodule layout')
        git('switch', '-q', '--no-recurse-submodules', 'legacy')
        git('-c', 'submodule.recurse=false', 'merge', '--ff-only', 'migrated')

        assert not git_files(root, '--', LEGACY_FERROHOST)
        assert os.path.isfile(os.path.join(child, '.git'))
        assert os.path.isfile(os.path.join(child, 'host/src/local.rs'))
        assert not missing_inputs(root)
        with tempfile.TemporaryDirectory(prefix='sandbox-source-copy-') as destination:
            copy_snapshot(root, destination)
            assert not os.path.lexists(os.path.join(destination, 'submodules'))

        unrelated = 'fixtures/submodules/input.txt'
        ignored_source = 'components/FerroHost/host/src/new.generated.rs'
        put(unrelated, 'untracked input')
        put(ignored_source, 'ignored source')
        assert missing_inputs(root) == [ignored_source, unrelated]
    print('PASS: tracked component, pinned submodule, and migration source fixtures')

if __name__ == '__main__':
    if sys.argv[1:] == ['--self-test']:
        self_test()
    elif len(sys.argv) == 3 and sys.argv[1] == '--check':
        missing = missing_inputs(sys.argv[2])
        if missing:
            print('test-sandboxed: source snapshot would omit untracked inputs:', file=sys.stderr)
            for path in missing: print('  ' + repr(path), file=sys.stderr)
            raise SystemExit('Stage intended source/test/build files (git add; use -f only after reviewing ignored files), or move unrelated files outside the checkout. Never stage secrets or runtime data. Ignored runtime data is never copied.')
    elif len(sys.argv) == 4 and sys.argv[1] == '--copy':
        copy_snapshot(os.path.realpath(sys.argv[2]), sys.argv[3])
    else:
        raise SystemExit('usage: test-sandbox-source.py --check ROOT | --copy ROOT DEST | --self-test')
