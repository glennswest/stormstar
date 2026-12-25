#!/usr/bin/env python3
"""Install StormStar on forge1 through its apiserver, from an image digest.

The operator supplies the forge CA signed service pair, an upload token file for
each project that publishes and one promotion token file. This program stores
only the tokens' hashes in the pod's ConfigMap and never prints a credential.
The channels are those of deploy/stormstar.toml. It updates only the StormStar
namespace.
"""
import argparse
import base64
import hashlib
import json
import pathlib
import subprocess
import ssl
import urllib.error
import urllib.parse
import urllib.request


# The names it answers to, each a Route of its own. The first is the one in the
# repository files.
HOSTS = ('stormstar.g8.lo', 'stormstar.storm1.g8.lo')
ADDRESS = '192.168.31.203'
URL = f'https://{HOSTS[0]}'
SHIPPED = pathlib.Path(__file__).resolve().parent / 'stormstar.toml'
# Who uploads: the channels, and the source repositories its packages may name.
# The kernel's build packages the modules of its sibling repositories. Several
# projects fill `baseos` and `appstream`, each with a token of its own.
UPLOADERS = {
    'stormcentral-build': (['storm-rust'], []),
    'stormkernel': (['stormkernel'], ['glennswest/stormkernel*']),
    'stormdesk': (['stormdesk'], ['glennswest/stormdesk*']),
    'sqlair': (['sqlair'], ['glennswest/sqlair']),
    'stormcos-lite': (['baseos', 'appstream', 'benchmark'], ['glennswest/stormcos-lite']),
    'stormshell': (['baseos'], ['glennswest/stormshell']),
    'stormdnf': (['baseos'], ['glennswest/stormdnf']),
    'stormshell-admin': (['baseos', 'appstream'], ['glennswest/stormshell-admin']),
    'tinycloudinit': (['appstream'], ['glennswest/tinycloudinit']),
    'hwutils': (['appstream'], ['glennswest/hwutils']),
}
# Who also says what the package groups of its channels are: one a channel.
GROUPS = {'stormkernel', 'stormcos-lite'}


def server_config(uploads, promote):
    """The pod's stormstar.toml. `uploads` is uploader name -> token."""
    if not uploads:
        raise ValueError('no upload token')
    for name in uploads:
        if name not in UPLOADERS:
            raise ValueError(f"unknown uploader '{name}': {', '.join(UPLOADERS)}")
    tokens = [*uploads.values(), promote]
    if not all(tokens) or len(set(tokens)) != len(tokens):
        raise ValueError('every token must be nonempty and different from the others')
    out = [
        f'public_url = "{URL}"', SHIPPED.read_text(),
        '[tls]', 'cert = "/etc/stormstar/tls/tls.crt"', 'key = "/etc/stormstar/tls/tls.key"',
    ]

    def token(name, value, rights, channels, repos):
        out.extend([
            '[[tokens]]', f'name = "{name}"', f'sha256 = "{hashlib.sha256(value.encode()).hexdigest()}"',
            f'can = {json.dumps(rights)}', f'channels = {json.dumps(channels)}', f'source_repos = {json.dumps(repos)}',
        ])

    for name, value in uploads.items():
        channels, repos = UPLOADERS[name]
        token(name, value, ['upload', 'groups'] if name in GROUPS else ['upload'], channels, repos)
    channels = list(dict.fromkeys(channel for listed, _ in UPLOADERS.values() for channel in listed))
    token('stormstar-release', promote, ['promote'], channels, [])
    return '\n'.join(out) + '\n'


def upload_token(value):
    name, separator, path = value.partition('=')
    if not separator or name not in UPLOADERS:
        raise argparse.ArgumentTypeError(f"NAME=FILE, NAME one of {', '.join(UPLOADERS)}")
    return name, pathlib.Path(path)


def resource(kind, name, spec=None, data=None):
    body = {'apiVersion': 'v1', 'kind': kind, 'metadata': {'name': name, 'namespace': 'stormstar'}}
    if spec is not None:
        body['spec'] = spec
    if data is not None:
        body['data'] = data
    return body


def routes():
    """One OpenShift Route a name. The router passes TLS through, so clients see
    StormStar's own certificate and not the router's."""
    return [{
        'apiVersion': 'route.openshift.io/v1', 'kind': 'Route',
        'metadata': {'name': host.replace('.', '-'), 'namespace': 'stormstar'},
        'spec': {
            'host': host, 'to': {'kind': 'Service', 'name': 'stormstar', 'weight': 100},
            'port': {'targetPort': 'https'},
            'tls': {'termination': 'passthrough', 'insecureEdgeTerminationPolicy': 'None'},
        },
    } for host in HOSTS]


def check_names(cert):
    """Clients see this certificate, so it has to have every name."""
    for option, name in [*(('-checkhost', host) for host in HOSTS), ('-checkip', ADDRESS)]:
        done = subprocess.run(['openssl', 'x509', '-in', str(cert), '-noout', option, name],
                              capture_output=True, text=True)
        if done.returncode != 0 or 'does match certificate' not in done.stdout:
            raise ValueError(f'{cert} is not for {name}')


def apply(base, context, token, collection, item):
    name = item['metadata']['name']
    path = f'{base}{collection}'
    headers = {'Content-Type': 'application/json'}
    if token:
        headers['Authorization'] = 'Bearer ' + token
    check = urllib.request.Request(path + '/' + urllib.parse.quote(name), headers=headers)
    try:
        with urllib.request.urlopen(check, context=context) as response:
            old = json.load(response)
    except urllib.error.HTTPError as error:
        if error.code != 404:
            raise
        old = None
    if old:
        item['metadata']['resourceVersion'] = old['metadata']['resourceVersion']
        method, url = 'PUT', path + '/' + urllib.parse.quote(name)
    else:
        method, url = 'POST', path
    request = urllib.request.Request(url, data=json.dumps(item).encode(), headers=headers, method=method)
    with urllib.request.urlopen(request, context=context) as response:
        result = json.load(response)
    print(f"{result['kind']}/{result['metadata']['name']}: {method.lower()}")


def digest(value):
    if '@sha256:' not in value or len(value.rsplit('@sha256:', 1)[1]) != 64 or not all(
        c in '0123456789abcdef' for c in value.rsplit('@sha256:', 1)[1]
    ):
        raise argparse.ArgumentTypeError('image must be a registry reference pinned by sha256 digest')
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', required=True, type=digest)
    parser.add_argument('--api', default='https://192.168.31.203:6443')
    parser.add_argument('--api-ca', required=True, type=pathlib.Path)
    parser.add_argument('--service-ca', required=True, type=pathlib.Path)
    parser.add_argument('--api-token-file', type=pathlib.Path)
    parser.add_argument('--tls-cert', required=True, type=pathlib.Path)
    parser.add_argument('--tls-key', required=True, type=pathlib.Path)
    parser.add_argument('--upload-token', required=True, action='append', type=upload_token, metavar='NAME=FILE',
                        help=f"once for each project that publishes: {', '.join(UPLOADERS)}")
    parser.add_argument('--promote-token-file', required=True, type=pathlib.Path)
    args = parser.parse_args()
    context = ssl.create_default_context(cafile=args.api_ca)
    token = args.api_token_file.read_text().strip() if args.api_token_file else None
    if len({name for name, _ in args.upload_token}) != len(args.upload_token):
        parser.error('an uploader is named twice')
    try:
        config = server_config(
            {name: path.read_text().strip() for name, path in args.upload_token},
            args.promote_token_file.read_text().strip(),
        )
    except ValueError as error:
        parser.error(str(error))
    cert = args.tls_cert.read_bytes()
    key = args.tls_key.read_bytes()
    ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).load_cert_chain(args.tls_cert, args.tls_key)
    subprocess.run(['openssl', 'verify', '-CAfile', str(args.service_ca), str(args.tls_cert)], check=True)
    try:
        check_names(args.tls_cert)
    except ValueError as error:
        parser.error(str(error))
    base = args.api.rstrip('/')
    apply(base, context, token, '/api/v1/namespaces', {'apiVersion': 'v1', 'kind': 'Namespace', 'metadata': {'name': 'stormstar'}})
    namespace = '/api/v1/namespaces/stormstar'
    apply(base, context, token, namespace + '/configmaps', resource('ConfigMap', 'stormstar-config', data={'stormstar.toml': config}))
    apply(base, context, token, namespace + '/secrets', {
        **resource('Secret', 'stormstar-tls', data={
            'tls.crt': base64.b64encode(cert).decode(),
            'tls.key': base64.b64encode(key).decode(),
        }), 'type': 'kubernetes.io/tls',
    })
    apply(base, context, token, namespace + '/persistentvolumeclaims', resource('PersistentVolumeClaim', 'stormstar-data', {
        'accessModes': ['ReadWriteOnce'], 'storageClassName': 'stormblock',
        'resources': {'requests': {'storage': '64Gi'}},
    }))
    labels = {'app.kubernetes.io/name': 'stormstar'}
    pod = {
        'metadata': {'labels': labels},
        'spec': {
            'nodeSelector': {'kubernetes.io/hostname': 'forge1-p2'},
            'containers': [{
                'name': 'stormstar', 'image': args.image, 'imagePullPolicy': 'IfNotPresent',
                'args': ['--config', '/etc/stormstar/stormstar.toml', 'serve'],
                'ports': [{'containerPort': 8585, 'name': 'https'}],
                'readinessProbe': {'httpGet': {'path': '/healthz', 'port': 8585, 'scheme': 'HTTPS'}, 'periodSeconds': 10},
                'livenessProbe': {'httpGet': {'path': '/healthz', 'port': 8585, 'scheme': 'HTTPS'},
                                  # The first start makes a 4096-bit key for every channel.
                                  'initialDelaySeconds': 300, 'periodSeconds': 30},
                'volumeMounts': [
                    {'name': 'config', 'mountPath': '/etc/stormstar/stormstar.toml', 'subPath': 'stormstar.toml', 'readOnly': True},
                    {'name': 'tls', 'mountPath': '/etc/stormstar/tls', 'readOnly': True},
                    {'name': 'data', 'mountPath': '/var/lib/stormstar'},
                ],
            }],
            'volumes': [
                {'name': 'config', 'configMap': {'name': 'stormstar-config'}},
                {'name': 'tls', 'secret': {'secretName': 'stormstar-tls'}},
                {'name': 'data', 'persistentVolumeClaim': {'claimName': 'stormstar-data'}},
            ],
        },
    }
    deployment = {'apiVersion': 'apps/v1', 'kind': 'Deployment', 'metadata': {'name': 'stormstar', 'namespace': 'stormstar'},
                  'spec': {'replicas': 1, 'selector': {'matchLabels': labels}, 'template': pod}}
    apply(base, context, token, '/apis/apps/v1/namespaces/stormstar/deployments', deployment)
    apply(base, context, token, namespace + '/services', resource('Service', 'stormstar', {
        'selector': labels, 'ports': [{'name': 'https', 'port': 8585, 'targetPort': 8585}], 'type': 'ClusterIP',
    }))
    for route in routes():
        apply(base, context, token, '/apis/route.openshift.io/v1/namespaces/stormstar/routes', route)


if __name__ == '__main__':
    main()
