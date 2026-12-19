#!/usr/bin/env python3
"""Install StormStar on forge1 through its apiserver, from an image digest.

The operator supplies the forge CA signed service pair and two scoped token
files. This program stores only their hashes in the pod's ConfigMap and never
prints a credential. It updates only the StormStar namespace.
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


def resource(kind, name, spec=None, data=None):
    body = {'apiVersion': 'v1', 'kind': kind, 'metadata': {'name': name, 'namespace': 'stormstar'}}
    if spec is not None:
        body['spec'] = spec
    if data is not None:
        body['data'] = data
    return body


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
    parser.add_argument('--upload-token-file', required=True, type=pathlib.Path)
    parser.add_argument('--promote-token-file', required=True, type=pathlib.Path)
    args = parser.parse_args()
    context = ssl.create_default_context(cafile=args.api_ca)
    token = args.api_token_file.read_text().strip() if args.api_token_file else None
    upload = args.upload_token_file.read_text().strip()
    promote = args.promote_token_file.read_text().strip()
    if not upload or not promote or upload == promote:
        parser.error('upload and promote tokens must be distinct and nonempty')
    cert = args.tls_cert.read_bytes()
    key = args.tls_key.read_bytes()
    ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).load_cert_chain(args.tls_cert, args.tls_key)
    subprocess.run(['openssl', 'verify', '-CAfile', str(args.service_ca), str(args.tls_cert)], check=True)
    subprocess.run(['openssl', 'x509', '-in', str(args.tls_cert), '-noout', '-checkip', '192.168.31.203'], check=True)
    config = f'''listen = "0.0.0.0:8585"
data_dir = "/var/lib/stormstar"
public_url = "https://192.168.31.203:8585"
organization = "StormCOS"
[tls]
cert = "/etc/stormstar/tls/tls.crt"
key = "/etc/stormstar/tls/tls.key"
[[channels]]
name = "storm-rust"
arches = ["x86_64", "aarch64"]
[[tokens]]
name = "stormcentral-build"
sha256 = "{hashlib.sha256(upload.encode()).hexdigest()}"
can = ["upload"]
channels = ["storm-rust"]
[[tokens]]
name = "stormstar-release"
sha256 = "{hashlib.sha256(promote.encode()).hexdigest()}"
can = ["promote"]
channels = ["storm-rust"]
'''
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
        'accessModes': ['ReadWriteOnce'], 'storageClassName': 'stormblock-fast',
        'resources': {'requests': {'storage': '10Gi'}},
    }))
    labels = {'app.kubernetes.io/name': 'stormstar'}
    pod = {
        'metadata': {'labels': labels},
        'spec': {
            'nodeSelector': {'kubernetes.io/hostname': 'forge1-p2'},
            'hostNetwork': True, 'dnsPolicy': 'ClusterFirstWithHostNet',
            'containers': [{
                'name': 'stormstar', 'image': args.image, 'imagePullPolicy': 'IfNotPresent',
                'args': ['--config', '/etc/stormstar/stormstar.toml', 'serve'],
                'ports': [{'containerPort': 8585, 'name': 'https'}],
                'readinessProbe': {'httpGet': {'path': '/healthz', 'port': 8585, 'scheme': 'HTTPS'}, 'periodSeconds': 10},
                'livenessProbe': {'httpGet': {'path': '/healthz', 'port': 8585, 'scheme': 'HTTPS'}, 'periodSeconds': 30},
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


if __name__ == '__main__':
    main()
