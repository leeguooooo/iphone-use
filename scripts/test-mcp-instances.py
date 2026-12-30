#!/usr/bin/env python3
"""Real stdio MCP routing against two isolated mock daemons; never opens a phone."""
import base64
import hashlib
import hmac
import http.server
import json
import os
from pathlib import Path
import plistlib
import selectors
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlsplit, parse_qs

binary = str(Path(sys.argv[1]).resolve())
seen = []
seen_lock = threading.Lock()
servers = []
progress = []
refuse_status = False
ax_failure = None
blocked = False
inventory_gate = threading.Barrier(2, timeout=1.5)
inventory_active = threading.Event()
probe_key = {'A': b'key-A', 'B': b'key-B'}

class Daemon(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.respond()

    def do_POST(self):
        self.respond()

    def respond(self):
        body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
        with seen_lock:
            seen.append((self.server.name, self.command, self.path, self.headers.get('Authorization'), body, self.headers.get('X-Phone-Control')))
        if inventory_active.is_set() and self.path == '/agent/status':
            # Both status requests must start before either one finishes.
            try:
                inventory_gate.wait()
            except threading.BrokenBarrierError:
                self.send_error(503, 'inventory probes did not overlap')
                return
        code = 200
        if self.path.startswith('/pair/probe'):
            nonce = parse_qs(urlsplit(self.path).query)['n'][0]
            proof = hmac.new(probe_key[self.server.name], nonce.encode(), hashlib.sha256).digest()
            value = {'ok': True, 'proof': base64.urlsafe_b64encode(proof).rstrip(b'=').decode()}
        elif self.path.startswith('/agent/elements') and ax_failure:
            code, value = ax_failure
        elif self.path.startswith('/agent/metrics'):
            owner = parse_qs(urlsplit(self.path).query).get('owner', [''])[0]
            value = {'ok':True, 'open':[{'key':{'kind':'inferred','owner':owner,'incarnation':1},
                'started_ms':1,'ended_ms':2,'tool_calls':2,'dropped_events':1,
                'outcome_unknown':1,'model_round_trips':None}], 'recent':[]}
        elif self.path.startswith('/agent/capabilities'):
            value = {'ok': True, 'operations': {'single': ['tap', 'type'],
                'batch': {'max': 24}}, 'limits': {'nested': {'value': 'x' * 300}}}
        elif self.path.startswith('/agent/value'):
            text = 'value-' + self.server.name
            value = {'ok': True, 'value': text, 'source': 'ax_value_attribute',
                'utf16_length': len(text), 'returned_utf16_length': len(text),
                'limit_utf16': 8192, 'complete': True, 'truncated': False}
        elif self.path.startswith('/agent/ocr'):
            value = {'ok':True, 'source':'vision', 'rows':[{'text':'Fixture', 'x':0.25, 'y':0.4}]}
        elif self.path == '/agent/thumbnail':
            if self.server.name == 'B':
                code, value = 423, {'error': 'private_screen'}
            else:
                value = {'available': True, 'drivable': False, 'owner': 'another',
                         'human_handoff': False, 'released': False, 'source': 'live-frame',
                         'frame': {'data': base64.b64encode((Path(__file__).resolve().parents[1] / 'crates/server/tests/fixtures/privacy-old.png').read_bytes()).decode(), 'mime_type': 'image/png', 'captured_at_ms': 123}}
        elif self.path.startswith('/agent/screenshot'):
            data = b'\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x10\0\0\0\x20'
            self.send_response(200)
            self.send_header('Content-Type', 'image/png')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        elif self.path.startswith('/agent/elements'):
            value = {'ok': True, 'snapshot': self.server.name, 'elements': []}
        elif self.command == 'POST' and self.path.startswith('/agent/input') and json.loads(body).get('name') == 'save_screenshot':
            value = {'ok': True, 'system_capture': {'requested': True, 'saved_verified': False, 'destination': 'iPhone Photos'}}
        elif self.command == 'POST':
            value = {'ok': True, 'snapshot': self.server.name + '2', 'elements': []}
        else:
            value = {'ok': True, 'runner': True, 'drivable': True, 'released': False,
                     'device': {'name': self.server.name},
                     'target_configured': self.server.name != 'B',
                     'recovery_owner': 'unconfigured' if self.server.name == 'B' else 'daemon',
                     'recovery': {'cause': 'target_unconfigured', 'actor': 'agent'} if self.server.name == 'B' else None}
        if self.path == '/agent/status' and refuse_status:
            code, value = 401, {'error': 'unauthorized'}
        if self.path == '/agent/status' and blocked:
            value['human_handoff'] = True
        encoded = json.dumps(value).encode()
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

for name in ('A', 'B', 'unexpected-proxy'):
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Daemon)
    server.daemon_threads = True
    server.name = name
    threading.Thread(target=server.serve_forever, daemon=True).start()
    servers.append(server)

try:
    with tempfile.TemporaryDirectory(prefix='ipu-mcp-instances-') as home:
        agents = Path(home) / 'Library/LaunchAgents'
        agents.mkdir(parents=True)
        def config(name, server, token):
            label = 'com.leeguoo.iphone-use' + ('' if name == 'default' else '.' + name)
            path = agents / (label + '.plist')
            path.write_bytes(plistlib.dumps({'Label': label, 'EnvironmentVariables': {
                'IPHONE_USE_PORT': str(server.server_port), 'IPHONE_USE_AGENT_TOKEN': token,
                'IPHONE_USE_PASSWORD': 'must-not-use-password',
                'IPHONE_USE_URL': 'https://must-not-contact.invalid'}}))
            path.chmod(0o600)
            return path
        config('default', servers[0], 'token-A')
        path_b = config('i13', servers[1], 'token-B')
        env = {'HOME': home, 'PATH': os.environ['PATH'], 'NO_PROXY': '', 'no_proxy': '', 'HTTP_PROXY': f'http://127.0.0.1:{servers[2].server_port}', 'http_proxy': f'http://127.0.0.1:{servers[2].server_port}', 'HTTPS_PROXY': f'http://127.0.0.1:{servers[2].server_port}',
               'IPHONE_USE_URL': f'http://127.0.0.1:{servers[0].server_port}',
               'IPHONE_USE_TOKEN': 'ambient-token', 'IPHONE_USE_MCP_TOOLS': 'all',
               'IPHONE_USE_MCP_PREWARM': '0'}
        process = subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, env=env)
        selector = selectors.DefaultSelector()
        selector.register(process.stdout, selectors.EVENT_READ)
        buffer = b''
        next_id = 0
        def rpc(method, params=None):
            global buffer, next_id
            next_id += 1
            process.stdin.write((json.dumps({'jsonrpc': '2.0', 'id': next_id,
                'method': method, 'params': params or {}}) + '\n').encode())
            process.stdin.flush()
            until = time.monotonic() + 15
            while time.monotonic() < until:
                while b'\n' in buffer:
                    line, buffer = buffer.split(b'\n', 1)
                    if line.strip():
                        message = json.loads(line)
                        if message.get('method') == 'notifications/progress':
                            progress.append(message['params'])
                        if message.get('id') == next_id:
                            return message
                if selector.select(min(0.2, max(0, until - time.monotonic()))):
                    chunk = os.read(process.stdout.fileno(), 65536)
                    assert chunk, 'MCP exited before response'
                    buffer += chunk
            raise AssertionError('bounded MCP request did not return')
        def call(tool_name, **args):
            return rpc('tools/call', {'name': tool_name, 'arguments': args})
        try:
            initial = rpc('initialize', {'protocolVersion': '2025-03-26',
                'capabilities': {}, 'clientInfo': {'name': 'instance-routing-test', 'version': '1'}})
            assert "tools['mcp__iphone-use__phone_instances']({})" in initial['result']['instructions']
            process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            process.stdin.flush()
            tools = rpc('tools/list')['result']['tools']
            expected = json.loads((Path(__file__).resolve().parent / 'fixtures/mcp-tools.json').read_text())
            assert sorted(t['name'] for t in tools) == expected
            assert all('instance' in t['inputSchema'].get('properties', {})
                       for t in tools if t['name'] not in ('phone_instances', 'phone_thumbnails'))
            inventory_active.set()
            inventory = call('phone_instances')['result']['structuredContent']
            inventory_active.clear()
            assert not inventory_gate.broken, 'inventory serialized independent daemons'
            assert inventory['scope'] == 'installed_daemon_instances'
            assert inventory['paired_device_discovery_command'] == 'xcrun devicectl list devices'
            catalog = inventory['instances']
            assert [r['instance'] for r in catalog] == ['default', 'i13']
            assert all(r['available'] for r in catalog)
            unconfigured = next(r for r in catalog if r['instance'] == 'i13')
            assert unconfigured['target_configured'] is False
            assert unconfigured['recovery_owner'] == 'unconfigured'
            assert unconfigured['recovery']['cause'] == 'target_unconfigured'
            assert not any(r[1] == 'POST' for r in seen), 'inventory must stay read-only'
            ax_failure = (504, {'error':'runner_source_timeout'})
            start = len(seen)
            reply = call('phone_elements', ocr='auto')['result']['structuredContent']
            assert reply['source'] == 'vision' and reply['ax_error'] == 'runner_source_timeout'
            assert not reply['complete'] and not reply['elements'] and 'snapshot' not in reply
            assert sum(r[2] == '/agent/ocr' for r in seen[start:]) == 1
            start = len(seen)
            for params in ({}, {'ocr':'auto','query':'filtered'}):
                assert call('phone_elements', **params)['result']['isError']
            blocked = True
            assert call('phone_elements', ocr='auto')['result']['isError']
            blocked = False
            ax_failure = (409, {'error':'foreground_unproven','foreground_check':'system_auth_prompt',
                                'blocked_by':'system_auth_prompt'})
            assert call('phone_elements', ocr='auto')['result']['isError']
            assert not any(r[2] == '/agent/ocr' or r[1] == 'POST' for r in seen[start:])
            ax_failure = None
            result = rpc('tools/call', {'name':'phone_reconnect', 'arguments':{'wait_secs':3},
                         '_meta':{'progressToken':'probe'}})['result']
            wait = json.loads(result['content'][0]['text'])['wait']
            assert wait['observed_phases'][-1]['phase'] == 'ready' and wait['elapsed_ms'] >= 0
            assert len(progress) >= 2 and all(p['progressToken'] == 'probe' for p in progress), progress
            start = len(seen)
            watch = call('phone_status', fields=['drivable'], wait_secs=2)['result']
            data = json.loads(watch['content'][0]['text'])
            assert data['drivable'] and data['wait']['outcome'] == 'drivable'
            assert list(sorted(data)) == ['drivable', 'wait']
            assert [r[1] for r in seen[start:]] == ['GET']
            refuse_status = True
            start = len(seen)
            watch = call('phone_status', fields=['drivable'], wait_secs=4)['result']
            data = json.loads(watch['content'][0]['text'])
            assert data['wait']['outcome'] == 'refused' and not data['drivable']
            assert len(seen) == start + 1, 'do not poll an authorization refusal'
            refuse_status = False
            # No explicit instance keeps startup configuration and ambient credentials.
            assert 'result' in call('phone_status')
            assert seen[-1][0] == 'A' and seen[-1][3] == 'Bearer ambient-token'
            projected = call("phone_status", instance="default", fields=["drivable"])["result"]
            assert json.loads(projected["content"][0]["text"]) == {"drivable":True}, projected
            shot = call("phone_screenshot", instance="default", inline=False)["result"]
            assert len(shot["content"]) == 1 and shot["content"][0]["type"] == "text", shot
            metadata = json.loads(shot["content"][0]["text"])
            assert metadata["width"] == 16 and metadata["height"] == 32 and Path(metadata["path"]).is_file()
            words = call("phone_ocr", instance="default")["result"]
            assert json.loads(words["content"][0]["text"])["rows"][0]["text"] == "Fixture"
            for instance, marker, token in [('i13', 'B', 'token-B'), ('default', 'A', 'token-A')]:
                result = call('phone_status', instance=instance)['result']
                assert result['_meta']['iphone-use/instance'] == instance
                assert result['_meta']['openai/widgetSessionId'].endswith(instance)
                assert seen[-1][0] == marker and seen[-1][3] == 'Bearer ' + token
                assert 'result' in call('phone_elements', instance=instance)
            for instance, marker, token in [('i13','B','token-B'),('default','A','token-A')]:
                reply = call('phone_read_value', instance=instance, identifier='field-a')['result']
                assert not reply.get('isError'), reply
                decoded = next(json.loads(item['text']) for item in reply['content']
                    if item.get('type') == 'text' and item.get('text','').startswith('{'))
                assert decoded['value'] == 'value-' + marker
                assert seen[-1][0] == marker and seen[-1][3] == 'Bearer ' + token
                assert seen[-1][1] == 'POST' and seen[-1][5] is None, 'read must not claim control'
            capabilities = call('phone_capabilities', instance='i13')['result']
            assert capabilities['structuredContent'] == {'ok': True,
                'operations': {'single': ['tap', 'type'], 'batch': {'max': 24}},
                'limits': {'nested': {'value': 'x' * 300}}}, 'named capabilities must preserve the full nested contract'
            for instance, marker, token in [('i13','B','token-B'),('default','A','token-A')]:
                reply = call('phone_metrics', instance=instance, limit=1)['result']
                assert reply.get('isError') is not True, reply
                request = seen[-1]
                assert request[0] == marker and request[3] == 'Bearer ' + token
                assert request[1] == 'GET' and urlsplit(request[2]).path == '/agent/metrics'
                assert request[5] is None, 'metrics must not claim control'
                report = reply['structuredContent']
                assert report['owner'] == parse_qs(urlsplit(request[2]).query)['owner'][0]
                assert report['open'][0]['outcome_unknown'] == 1
                assert report['open'][0]['model_round_trips'] is None
            # Interleaved reads must keep separate observation baselines.
            for instance, marker in [('i13', 'B'), ('default', 'A')]:
                response = call('phone_tap', instance=instance, x=0.5, y=0.5, observe=True)
                assert not response.get('error'), response
                requests = [r for r in seen if r[0] == marker and r[1] == 'POST']
                assert requests
                assert parse_qs(urlsplit(requests[-1][2]).query).get('since') == [marker]
            for instance, marker, token in [('i13','B','token-B'),('default','A','token-A')]:
                for name in ['volume_up', 'volume_down']:
                    response = call('phone_shortcut', instance=instance, name=name, observe=False)
                    assert not response.get('error'), response
                    request = seen[-1]
                    assert request[0] == marker and request[3] == 'Bearer ' + token
                    assert request[1] == 'POST' and urlsplit(request[2]).path == '/agent/input'
                    body = json.loads(request[4])
                    assert body['type'] == 'shortcut' and body['name'] == name
                    assert request[5], 'button mutation must claim the selected instance control'
                    response = call('phone_run_steps', instance=instance,
                        steps=[{'kind': 'shortcut', 'name': name}], observe=False)
                    assert not response.get('error'), response
                    request = seen[-1]
                    assert request[0] == marker and request[3] == 'Bearer ' + token
                    assert request[1] == 'POST' and urlsplit(request[2]).path == '/agent/actions'
                    body = json.loads(request[4])
                    assert body['steps'][0]['action']['name'] == name
                    assert request[5], 'batch must claim only the selected instance control'

            # The new Photos mutation follows the selected instance and token,
            # including with observe:false (no ambient/default fallback).
            for instance, marker, token in [('i13', 'B', 'token-B'), ('default', 'A', 'token-A')]:
                before = len(seen)
                response = call('phone_shortcut', instance=instance, name='save_screenshot', observe=False)['result']
                assert response.get('isError') is not True, response
                assert response['structuredContent']['system_capture']['saved_verified'] is False
                calls = seen[before:]
                assert calls and all(row[0] == marker and row[3] == 'Bearer ' + token for row in calls)
                posts = [row for row in calls if row[1] == 'POST']
                assert len(posts) == 1 and posts[0][5] == '1'
                assert json.loads(posts[0][4]) == {'type': 'shortcut', 'name': 'save_screenshot'}
            # Missing, malformed and symlinked configuration must not touch any daemon.
            count = len(seen)
            for instance in ['missing', '../i13', 'runner']:
                assert 'error' in call('phone_tap', instance=instance, x=0.1, y=0.1)
            path_b.unlink()
            path_b.symlink_to(agents / 'com.leeguoo.iphone-use.plist')
            assert 'error' in call('phone_status', instance='i13')
            assert len(seen) == count, 'unsafe selection fell back or sent a request'
            path_b.unlink()
            config('i13', servers[1], 'rotated-B')
            assert 'result' in call('phone_status', instance='i13')
            assert seen[-1][0] == 'B' and seen[-1][3] == 'Bearer rotated-B'
            # Phones on another computer: host/instance, from the private hosts file.
            store = Path(home) / '.iphone-use/hosts.json'
            store.parent.mkdir(exist_ok=True)
            address = f'http://127.0.0.1:{servers[1].server_port}'
            def remote(key=b'key-B', urls=None, token='grant-B', mode=0o600):
                store.write_text(json.dumps({'hosts': [{'label': 'mini', 'computer': 'Mini', 'phones': [{
                    'instance': 'i13', 'urls': urls or ['http://127.0.0.1:1', address], 'token': token,
                    'key': base64.urlsafe_b64encode(key).rstrip(b'=').decode()}]}]}))
                store.chmod(mode)
            remote()
            rows = call('phone_instances')['result']['structuredContent']['instances']
            assert [r['instance'] for r in rows] == ['default', 'i13', 'mini/i13'], rows
            assert rows[2]['available'] and rows[2]['device']['name'] == 'B', rows
            before = len(seen)
            for names in ([], ['i13', 'i13'], [str(i) for i in range(17)]):
                assert call('phone_thumbnails', instances=names)['result']['isError']
            assert 'error' in call('phone_thumbnails', instances=['default'], instance='i13')
            assert len(seen) == before
            names = ['mini/i13', 'missing', 'default']
            result = call('phone_thumbnails', instances=names)['result']
            rows = result['structuredContent']['instances']
            assert [r['instance'] for r in rows] == names
            assert rows[0]['error'] == 'private_screen' and rows[0]['image_index'] is None
            assert not rows[1]['available'] and rows[1]['image_index'] is None
            assert rows[2]['image_index'] == 0 and rows[2]['captured_at_ms'] == 123
            assert not rows[2]['drivable'] and rows[2]['owner'] == 'another'
            assert [c['type'] for c in result['content']] == ['text', 'image']
            assert sorted((r[0], r[1], r[2], r[3]) for r in seen[before:] if not r[2].startswith('/pair/probe')) == [
                ('A', 'GET', '/agent/thumbnail', 'Bearer token-A'),
                ('B', 'GET', '/agent/thumbnail', 'Bearer grant-B')]
            result = call('phone_status', instance='mini/i13')['result']
            assert result['_meta']['iphone-use/instance'] == 'mini/i13'
            assert seen[-1][0] == 'B' and seen[-1][3] == 'Bearer grant-B'
            assert 'result' in call('phone_elements', instance='mini/i13')
            call('phone_tap', instance='mini/i13', x=0.5, y=0.5, observe=True)
            post = [r for r in seen if r[1] == 'POST'][-1]
            assert post[0] == 'B' and post[3] == 'Bearer grant-B'
            assert parse_qs(urlsplit(post[2]).query).get('since') == ['B'], 'a remote phone keeps its own baseline'
            def refused(reason, name='mini/i13'):
                start = len(seen)
                reply = call('phone_tap', instance=name, x=0.1, y=0.1)['result']
                assert reply['isError'], reply
                assert reason in json.dumps(reply), reply
                assert not any(r[1] == 'POST' or r[3] for r in seen[start:]), 'a refused call reached a daemon'
            refused('unknown_remote_phone', 'mini/ix')
            remote(urls=['http://127.0.0.1:1'])
            refused('host_unreachable')
            # Another daemon at the saved address never sees the credential.
            remote(key=b'someone-else', token='grant-new')
            refused('host_not_paired')
            remote(mode=0o644)
            refused('hosts_unavailable')
            assert 'hosts_error' in call('phone_instances')['result']['structuredContent']
            assert 'error' in call('phone_tap', instance='../i13', x=0.1, y=0.1)
            assert not any(row[0] == 'unexpected-proxy' for row in seen), 'a local daemon request reached the environment proxy'
            # IPHONE_USE_INSTANCE=mini/i13: the server starts with that phone
            # offline, never uses the local one, and picks it up when it is back.
            remote_env = {k: v for k, v in env.items() if k not in ('IPHONE_USE_URL', 'IPHONE_USE_TOKEN')}
            remote_env['IPHONE_USE_INSTANCE'] = 'mini/i13'
            def as_default(*messages):
                lines = [{'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {'protocolVersion': '2025-06-18',
                    'capabilities': {}, 'clientInfo': {'name': 'test', 'version': '1'}}},
                    {'jsonrpc': '2.0', 'method': 'notifications/initialized'}]
                child = subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                    env=remote_env, text=True)
                try:
                    for line in lines: child.stdin.write(json.dumps(line) + '\n')
                    child.stdin.flush()
                    assert 'result' in json.loads(child.stdout.readline())
                    for number, (before, tool) in enumerate(messages, 2):
                        before()
                        child.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': number, 'method': 'tools/call',
                            'params': {'name': tool, 'arguments': {}}}) + '\n')
                        child.stdin.flush()
                        yield json.loads(child.stdout.readline())['result']
                finally:
                    child.stdin.close()
                    child.wait(timeout=15)
            start = len(seen)
            offline, online = as_default((lambda: remote(urls=['http://127.0.0.1:1']), 'phone_status'), (remote, 'phone_status'))
            assert 'host_unreachable' in json.dumps(offline), offline
            assert online['_meta']['iphone-use/instance'] == 'mini/i13', online
            assert all(row[0] == 'B' and row[3] in (None, 'Bearer grant-B') for row in seen[start:]), seen[start:]
            # An offline command does not need the phone; a phone command refuses.
            remote(urls=['http://127.0.0.1:1'])
            flow = Path(home) / 'flow.json'
            flow.write_text(json.dumps({'version': 1, 'name': 'x', 'description': 'x',
                'steps': [{'kind': 'shortcut', 'name': 'home'}]}))
            start = len(seen)
            for action, code in [('validate', 0), ('run', 1)]:
                done = subprocess.run([binary, 'flow', action, str(flow)], env=remote_env,
                    capture_output=True, text=True, timeout=30)
                assert done.returncode == code, (action, done.stdout, done.stderr)
            assert len(seen) == start, 'a command for an offline remote phone reached a daemon'
            print('MCP instances: discovery, credential isolation, snapshots, fail-closed routing and token rotation passed')
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            selector.close()
finally:
    for server in servers:
        server.shutdown()
        server.server_close()
