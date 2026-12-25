#!/usr/bin/env python3
"""The configuration deploy/forge1.py gives the pod."""
import hashlib
import pathlib
import subprocess
import sys
import tempfile
import tomllib
import unittest

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent / 'deploy'))
import forge1  # noqa: E402


class ServerConfig(unittest.TestCase):
    def test_every_channel_has_an_uploader_of_its_own(self):
        uploads = {name: f'{name}-EXAMPLE' for name in forge1.UPLOADERS}
        text = forge1.server_config(uploads, 'release-EXAMPLE')
        self.assertNotIn('EXAMPLE', text)
        config = tomllib.loads(text)
        self.assertEqual(config['public_url'], forge1.URL)
        self.assertEqual(config['data_dir'], '/var/lib/stormstar')
        self.assertEqual(config['tls']['cert'], '/etc/stormstar/tls/tls.crt')
        channels = {c['name'] for c in config['channels']}
        self.assertEqual(channels, {'storm-rust', 'stormkernel', 'stormdesk', 'sqlair', 'baseos', 'appstream', 'benchmark'})
        self.assertEqual([m['name'] for m in config['mirrors']], ['fedora-43'])
        *uploaders, release = config['tokens']
        self.assertEqual({c for t in uploaders for c in t['channels']}, channels)
        for token in uploaders:
            self.assertEqual(token['can'][0], 'upload')
            self.assertTrue(token['source_repos'] or token['name'] == 'stormcentral-build')
            self.assertEqual(token['sha256'], hashlib.sha256(uploads[token['name']].encode()).hexdigest())
        groups = [c for t in uploaders if 'groups' in t['can'] for c in t['channels']]
        self.assertEqual(sorted(groups), ['appstream', 'baseos', 'benchmark', 'stormkernel'])
        self.assertEqual((release['can'], set(release['channels'])), (['promote'], channels))

    def test_a_shared_or_empty_token_is_refused(self):
        for uploads, promote in (({'sqlair': 'a'}, 'a'), ({'sqlair': ''}, 'b'), ({}, 'b'), ({'other': 'a'}, 'b')):
            with self.assertRaises(ValueError):
                forge1.server_config(uploads, promote)

    def test_a_route_a_name_passes_tls_through(self):
        routes = forge1.routes()
        self.assertEqual([r['spec']['host'] for r in routes], ['stormstar.g8.lo', 'stormstar.storm1.g8.lo'])
        self.assertEqual(forge1.URL, 'https://stormstar.g8.lo')
        self.assertEqual(len({r['metadata']['name'] for r in routes}), 2)
        for route in routes:
            self.assertEqual(route['spec']['tls']['termination'], 'passthrough')

    def test_a_certificate_without_a_name_is_refused(self):
        names = [*(f'DNS:{host}' for host in forge1.HOSTS), f'IP:{forge1.ADDRESS}']
        with tempfile.TemporaryDirectory() as work:
            cert = pathlib.Path(work, 'tls.crt')
            for left_out in (None, *names):
                sans = ','.join(n for n in names if n != left_out)
                subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1',
                                '-nodes', '-days', '1', '-subj', '/CN=test', '-addext', f'subjectAltName={sans}',
                                '-keyout', f'{work}/tls.key', '-out', str(cert)], check=True, capture_output=True)
                if left_out:
                    with self.assertRaises(ValueError):
                        forge1.check_names(cert)
                else:
                    forge1.check_names(cert)


if __name__ == '__main__':
    unittest.main()
