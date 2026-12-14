"""Run bounded error, lease, and OAuth refresh checks against the packaged relay."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
from http.client import HTTPConnection, IncompleteRead
from http.server import ThreadingHTTPServer
import json
import ssl
from pathlib import Path
import tempfile
import threading
import time
from urllib.parse import urlsplit

from smoke import ACCESS, ACCOUNT, MODEL, OAUTH, UPSTREAM, LocalEndpoint, container, write_login


END = b'data: {"type":"response.completed","response":{"id":"resp_test"}}\r\n\r\n'
FIRST = b': comment\r\n\r\ndata: {"type":"response.created"}\n\n'


class Fixture(ThreadingHTTPServer):
    request_queue_size = 128

    def __init__(self, root):
        super().__init__(('127.0.0.1', 0), Faults)
        self.home = root / 'codex'
        self.seen = []
        self.barrier = threading.Barrier(32, timeout=10)
        self.paused = threading.Event()
        self.release = threading.Event()
        self.cancelled = threading.Event()
        self.refreshes = []


class Faults(LocalEndpoint):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if self.path == '/oauth/token':
            self.server.refreshes.append(body['refresh_token'])
            replacement = {OAUTH: 'second', 'second': 'third'}.get(body['refresh_token'].removeprefix('fixture-refresh-'))
            self.send_response(200 if replacement else 400)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            reply = {'access_token': replacement, 'refresh_token': 'fixture-refresh-' + replacement} if replacement else {'error': 'invalid_grant'}
            self.wfile.write(json.dumps(reply).encode())
            return
        assert self.path == UPSTREAM and self.headers['chatgpt-account-id'] == ACCOUNT
        auth = self.headers['Authorization']
        self.server.seen.append((auth, body))
        mode = body['input'][-1].get('content')
        if mode == 'rotate' and auth == 'Bearer ' + OAUTH:
            self.server.barrier.wait()
            self.send_response(401)
        elif mode == 'invalid':
            self.send_response(401)
            self.send_header('Retry-After', '2')
        elif mode == 'unavailable-upstream':
            self.send_response(503)
        elif mode == 'unchanged':
            self.send_response(401)
        elif mode == 'limited':
            self.send_response(429)
            self.send_header('Retry-After', '8')
        elif mode in ('untyped', 'untyped-json'):
            self.send_response(200)
        elif mode == 'html':
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
        else:
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Set-Cookie', 'fixture=value')
        self.end_headers()
        if mode == 'untyped':
            self.wfile.write(b'da')
            self.wfile.flush()
            self.wfile.write(END[2:])
            return
        if mode == 'untyped-json':
            self.wfile.write(b'{}')
            return
        if mode == 'slow':
            time.sleep(5)
            return
        if mode in ('empty', 'html', 'invalid', 'limited') or (mode == 'rotate' and auth != 'Bearer second'):
            return
        if mode == 'pause':
            self.server.paused.set()
            self.server.release.wait(3)
        if mode == 'cancel':
            try:
                for _ in range(60):
                    self.wfile.write(FIRST)
                    time.sleep(.05)
            except (BrokenPipeError, ConnectionResetError, ssl.SSLEOFError):
                self.server.cancelled.set()
            return
        if mode == 'broken':
            self.wfile.write(FIRST)
            time.sleep(1.6)
            return
        self.wfile.write(FIRST + END)


def check(endpoint, server, strict=False):
    url = urlsplit(endpoint)

    def send(mode, key='test', turn=None, extra=None, status=200, override=None):
        headers = {'Content-Type': 'application/json', 'Authorization': 'Bearer ' + ACCESS,
                   'X-Relay-Session-Key': key}
        if turn:
            headers['x-codex-turn-metadata'] = json.dumps({'turn_id': turn})
        headers.update(override or {})
        payload = json.dumps(dict(model=MODEL, input=mode, **(extra or {})))
        with contextlib.closing(HTTPConnection(url.hostname, url.port, timeout=15)) as conn:
            conn.request('POST', '/v1/responses', body=payload, headers=headers)
            response = conn.getresponse()
            assert response.status == status, (mode, response.status, status, response.read()[:300])
            assert response.getheader('X-Request-ID') and not response.getheader('Set-Cookie')
            if mode == 'cancel':
                assert response.readline().startswith(b': comment')
                response.close()
                return
            if mode == 'broken':
                try:
                    response.read()
                except IncompleteRead:
                    return
                raise AssertionError('truncated stream appeared complete')
            raw = response.read()
            if status == 200:
                assert response.getheader('Content-Type') == 'text/event-stream'
                assert raw == (END if mode == 'untyped' else FIRST + END)
            else:
                assert json.loads(raw)['error']['code']
            return response.headers

    def ready():
        with contextlib.closing(HTTPConnection(url.hostname, url.port, timeout=3)) as conn:
            conn.request('GET', '/readyz')
            return conn.getresponse().status

    if strict:
        send('unknown', extra={'new_optional_field': True}, status=400)
        assert not server.seen
        print('PASS: strict field validation')
        return
    send('auth', status=401, override={'Authorization': 'Bearer wrong'})
    send('compression', status=415, override={'Content-Encoding': 'gzip'})
    send('size' * 1500, status=413)
    send('blocked-word', status=400)
    send('unknown', extra={'previous_response_id': 'resp_other'}, status=400)
    send('token=synthetic-fixture-value', status=400)
    send([{'type': 'function_call_output', 'call_id': '', 'output': 'ok'}], status=400)
    assert not server.seen
    send([{'type': 'function_call_output', 'call_id': 'truncated', 'output': 'ok'}])
    assert server.seen[-1][1]['instructions'] == 'default'
    send([{'role': 'developer', 'content': 'original'},
          {'type': 'reasoning', 'encrypted_content': 'blocked-word', 'summary': []},
          {'role': 'user', 'content': '/fixture/home/a'}], extra={'stream': False, 'store': True,
              'prompt_cache_key': 'untrusted', 'new_optional_field': True})
    data = server.seen[-1][1]
    assert data['stream'] and not data['store'] and 'instructions' not in data
    assert data['prompt_cache_key'] != 'untrusted' and 'new_optional_field' not in data
    assert data['input'][1]['encrypted_content'] == 'blocked-word'
    assert data['input'][-1]['content'] == '/fixture/home/a'
    print('PASS: access, encoding, size, policy, instructions, opaque content, tool history')
    send('unavailable-upstream', key='unavailable-upstream', status=503)
    send('empty', key='empty', status=502)
    send('html', key='html', status=502)
    send('untyped-json', key='untyped-json', status=502)
    send('untyped', key='untyped')
    send([{'type': 'additional_tools', 'role': 'developer', 'tools': [
              {'type': 'namespace', 'name': 'functions', 'tools': [{'type': 'function', 'name': 'read'}]}]},
          {'role': 'user', 'content': 'verify'}], key='additional-tools')
    send('repeat', key='repeat')
    initial = server.seen[-1][1]['prompt_cache_key']
    send('repeat', key='repeat')
    assert server.seen[-1][1]['prompt_cache_key'] == initial
    send('slow', key='slow', status=504)
    send('repeat', key='repeat')
    assert server.seen[-1][1]['prompt_cache_key'] != initial
    calls = [{'role': 'user', 'content': 'parallel'},
             {'type': 'function_call', 'call_id': 'a', 'name': 'read', 'arguments': '{}'},
             {'type': 'custom_tool_call', 'call_id': 'b', 'name': 'edit', 'input': 'patch'},
             {'type': 'custom_tool_call_output', 'call_id': 'b', 'output': 'done'},
             {'type': 'function_call_output', 'call_id': 'a', 'output': 'ok'}]
    send(calls, key='parallel', turn='p')
    send(calls + [calls[-1]], key='parallel', turn='p', status=400)
    print('PASS: repeated turn, TTL, parallel tool outputs, duplicate rejection')
    send('broken', key='broken')
    send('cancel', key='cancel')
    assert server.cancelled.wait(2)
    send('again', key='cancel', turn='next')
    limited = send('limited', key='limits', status=429)
    assert limited['Retry-After'] == '8' and limited['X-Relay-Account-Health'] == 'rate_limited'
    print('PASS: empty body, non-SSE, first byte timeout, idle timeout, cancellation, 429')
    with ThreadPoolExecutor(max_workers=32) as pool:
        active = pool.submit(send, 'pause', 'same', 'a')
        assert server.paused.wait(3)
        send('busy', key='same', turn='a', status=409)
        server.release.set()
        active.result()
        send('new', key='same', turn='b')
        send('revisit', key='same', turn='a')
        send('next', key='same', turn='b')
        start = len(server.seen)
        list(pool.map(lambda i: send('rotate', key=f'rotate-{i}'), range(32)))
        calls = server.seen[start:]
        assert server.refreshes == ['fixture-refresh-' + OAUTH]
        assert len(calls) == 64
        assert sum(h == 'Bearer second' for h, _ in calls) == 32
        assert len({body['prompt_cache_key'] for _, body in calls}) == 32
    print('PASS: session exclusion, turn ID changes, 32 concurrent 401s and 32 retries')
    failure = send('invalid', key='invalid', status=502)
    assert failure['X-Relay-Account-Health'] == 'auth_invalid' and failure['Retry-After'] == '2'
    assert ready() == 503
    count = len(server.seen)
    send('unavailable', key='unavailable', status=503)
    assert len(server.seen) == count
    write_login(server.home, server.server_port, 'recovered', account='other')
    assert ready() == 503
    write_login(server.home, server.server_port, 'recovered')
    assert ready() == 200
    send('recovered', key='recovered')
    assert server.seen[-1][0] == 'Bearer recovered'
    before = len(server.seen)
    send('unchanged', key='unchanged', status=502)
    send('unchanged', key='unchanged', status=503)
    assert len(server.seen) == before + 1 and ready() == 503
    assert server.refreshes == ['fixture-refresh-' + OAUTH, 'fixture-refresh-second', 'fixture-refresh-recovered']
    print('PASS: second 401, unhealthy readiness, account pinning, re-login and failed refresh')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--image', required=True)
    args = parser.parse_args()
    settings = ['MAX_IN_FLIGHT=36', 'MAX_BODY_BYTES=4096', 'DEFAULT_INSTRUCTIONS=default',
                'SESSION_TTL_SECS=2', 'FIRST_BYTE_TIMEOUT_SECS=4', 'STREAM_IDLE_SECS=1', 'RELOAD_COOLDOWN_SECS=1',
                'BLOCKED_TERMS=blocked-word']
    with tempfile.TemporaryDirectory() as directory, Fixture(Path(directory)) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with container(args.image, Path(directory), server, settings) as endpoint:
            check(endpoint, server)
        server.shutdown()
    with tempfile.TemporaryDirectory() as directory, Fixture(Path(directory)) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with container(args.image, Path(directory), server, ['STRICT_FIELDS=true']) as endpoint:
            check(endpoint, server, strict=True)
        server.shutdown()
