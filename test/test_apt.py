#!/usr/bin/python3
"""Upload and promote debs, then install each architecture with apt."""
import hashlib
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

BIN = pathlib.Path('/usr/local/bin/stormstar')
DEBS = pathlib.Path('/debs')
COMMIT = '0123456789abcdef0123456789abcdef01234567'


def run(*args):
    done = subprocess.run([str(a) for a in args], capture_output=True, text=True)
    if done.returncode:
        raise AssertionError(f"{' '.join(str(a) for a in args)}: {done.stdout[-1000:]} {done.stderr[-1000:]}")
    return done.stdout


def get(url):
    with urllib.request.urlopen(url, timeout=30) as response:
        return response.read()


def main():
    work = pathlib.Path(tempfile.mkdtemp(prefix='stormstar-apt-'))
    port = 18585
    base = f'http://127.0.0.1:{port}'
    upload_token = run(BIN, 'token', '--name', 'apt-build', '--can', 'upload').strip()
    promote_token = run(BIN, 'token', '--name', 'apt-release', '--can', 'promote').strip()
    config = work / 'stormstar.toml'
    config.write_text(
        f'listen = "127.0.0.1:{port}"\ndata_dir = "{work}/data"\n'
        '[[channels]]\nname = "storm-rust"\n'
        f'[[tokens]]\nname = "apt-build"\nsha256 = "{hashlib.sha256(upload_token.encode()).hexdigest()}"\n'
        'can = ["upload"]\n'
        f'[[tokens]]\nname = "apt-release"\nsha256 = "{hashlib.sha256(promote_token.encode()).hexdigest()}"\n'
        'can = ["promote"]\n'
    )
    log = open(work / 'server.log', 'w')
    server = subprocess.Popen([BIN, '--config', config, 'serve'], stdout=log, stderr=log)
    try:
        for _ in range(900):
            if server.poll() is not None:
                raise AssertionError((work / 'server.log').read_text()[-2000:])
            try:
                get(base + '/healthz')
                break
            except urllib.error.URLError:
                time.sleep(0.1)
        else:
            raise AssertionError('server did not start')
        print(json.dumps({'test': 'start', 'status': 'pass'}), flush=True)
        for deb in sorted(DEBS.glob('*.deb')):
            data = deb.read_bytes()
            query = urllib.parse.urlencode({
                'sha256': hashlib.sha256(data).hexdigest(), 'source_repo': 'glennswest/stormstar',
                'source_commit': COMMIT,
            })
            request = urllib.request.Request(
                f'{base}/api/v1/channels/storm-rust/deb/packages?{query}', data=data,
                headers={'Authorization': 'Bearer ' + upload_token}, method='POST',
            )
            get(request)
        print(json.dumps({'test': 'upload-debs', 'status': 'pass'}), flush=True)
        forbidden = urllib.request.Request(
            base + '/api/v1/channels/storm-rust/deb/promote',
            data=b'{"to":"test"}',
            headers={'Authorization': 'Bearer ' + upload_token, 'Content-Type': 'application/json'},
            method='POST',
        )
        try:
            get(forbidden)
            raise AssertionError('upload-only account promoted a deb channel')
        except urllib.error.HTTPError as error:
            assert error.code == 403, error.code
        print(json.dumps({'test': 'upload-account-scope', 'status': 'pass'}), flush=True)
        for env in ('test', 'prod'):
            request = urllib.request.Request(
                base + '/api/v1/channels/storm-rust/deb/promote',
                data=json.dumps({'to': env}).encode(),
                headers={'Authorization': 'Bearer ' + promote_token, 'Content-Type': 'application/json'},
                method='POST',
            )
            get(request)
        key = pathlib.Path('/usr/share/keyrings/storm-rust.asc')
        key.write_bytes(get(base + '/apt/channels/storm-rust/KEY.gpg'))
        sources = pathlib.Path('/etc/apt/sources.list.d/storm-rust.list')
        for old in pathlib.Path('/etc/apt/sources.list.d').glob('debian.*'):
            old.unlink()
        sources.write_text(''.join(
            f'deb [arch={debarch} signed-by={key}] {base}/apt/channels/storm-rust/prod/{arch} storm-rust main\n'
            for arch, debarch in (('x86_64', 'amd64'), ('aarch64', 'arm64'))
        ))
        run('dpkg', '--add-architecture', 'arm64')
        run('apt-get', 'update')
        for package, arch in (('storm-demo-amd64', 'amd64'), ('storm-demo-arm64', 'arm64')):
            run('apt-get', '-y', '--no-install-recommends', 'install', f'{package}:{arch}')
            status = run('dpkg-query', '-W', '-f=${Status} ${Architecture}', package + ':' + arch)
            assert status == f'install ok installed {arch}', status
            print(json.dumps({'test': f'apt-install-{arch}', 'status': 'pass'}), flush=True)
        for arch in ('x86_64', 'aarch64'):
            data = get(base + f'/api/v1/channels/storm-rust/deb/export/prod/{arch}')
            assert len(data) > 1024
        print(json.dumps({'test': 'apt-export', 'status': 'pass'}), flush=True)
        return 0
    finally:
        server.terminate()
        server.wait(timeout=20)
        log.close()
        shutil.rmtree(work)


if __name__ == '__main__':
    try:
        sys.exit(main())
    except Exception as exc:
        print(json.dumps({'test': 'apt-suite', 'status': 'fail', 'detail': str(exc)}), flush=True)
        sys.exit(1)
