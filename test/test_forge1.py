#!/usr/bin/env python3
"""The configuration deploy/forge1.py gives the pod."""
import hashlib
import pathlib
import sys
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
        self.assertEqual(channels, {'storm-rust', 'stormkernel', 'stormdesk', 'sqlair', 'baseos', 'appstream'})
        self.assertEqual([m['name'] for m in config['mirrors']], ['fedora-43'])
        *uploaders, release = config['tokens']
        self.assertEqual({c for t in uploaders for c in t['channels']}, channels)
        for token in uploaders:
            self.assertEqual(token['can'][0], 'upload')
            self.assertTrue(token['source_repos'] or token['name'] == 'stormcentral-build')
            self.assertEqual(token['sha256'], hashlib.sha256(uploads[token['name']].encode()).hexdigest())
        groups = [c for t in uploaders if 'groups' in t['can'] for c in t['channels']]
        self.assertEqual(sorted(groups), ['appstream', 'baseos', 'stormkernel'])
        self.assertEqual((release['can'], set(release['channels'])), (['promote'], channels))

    def test_a_shared_or_empty_token_is_refused(self):
        for uploads, promote in (({'sqlair': 'a'}, 'a'), ({'sqlair': ''}, 'b'), ({}, 'b'), ({'other': 'a'}, 'b')):
            with self.assertRaises(ValueError):
                forge1.server_config(uploads, promote)


if __name__ == '__main__':
    unittest.main()
