"""Exercise the fork CLI and the relay with a deterministic Responses endpoint."""

import argparse
import base64
import contextlib
import http.server
import json
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.request


MODEL = "gpt-5.4"
ACCESS = "relay-synthetic-access"
OAUTH = "synthetic-oauth-token"
ACCOUNT = "synthetic-account"
UPSTREAM = '/backend-api/codex/responses'


def write_login(home, port, token=OAUTH, account=ACCOUNT):
    claims = {'https://api.openai.com/auth': {'chatgpt_user_id': 'fixture', 'chatgpt_account_id': account}}
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip('=')
    login = {'tokens': {'id_token': f'e30.{payload}.sig', 'access_token': token,
                        'refresh_token': 'fixture-refresh-' + token, 'account_id': account,
                        'oauth_provenance': {'issuer': f'http://127.0.0.1:{port}', 'client_id': 'fixture'}},
             'last_refresh': '2099-01-01T00:00:00Z'}
    tmp = home / 'auth.new'
    tmp.write_text(json.dumps(login))
    tmp.replace(home / 'auth.json')


class LocalEndpoint(http.server.BaseHTTPRequestHandler):
    # Terminate only the synthetic container's fixed HTTPS destination on loopback.
    def do_CONNECT(self):
        if self.path != 'chatgpt.com:443':
            self.send_error(403)
            return
        self.send_response_only(200, 'Connection established')
        self.end_headers()
        with self.server.tls.wrap_socket(self.connection, server_side=True) as stream:
            type(self)(stream, self.client_address, self.server)
            # Send TLS close_notify for EOF-delimited SSE bodies.
            with contextlib.suppress(OSError):
                stream.settimeout(1)
                stream.unwrap().close()
        self.close_connection = True


def configure_tls(server, root):
    key = root / 'test.key'
    cert = root / 'test.pem'
    subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                    '-subj', '/CN=chatgpt.com', '-addext', 'subjectAltName=DNS:chatgpt.com',
                    '-addext', 'basicConstraints=critical,CA:FALSE', '-keyout', key, '-out', cert],
                   check=True, stderr=subprocess.PIPE)
    server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    server.tls.load_cert_chain(cert, key)



class Responses(LocalEndpoint):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path != self.server.expected_path:
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.headers, body))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("x-codex-turn-state", f"synthetic-{len(self.server.requests)}")
        self.end_headers()
        step = len(self.server.requests)
        events = [{"type": "response.created", "response": {"id": f"resp_{step}"}}]
        if self.server.tools and step in (1, 2, 3, 5, 6):
            commands = {
                1: "cat sample.txt",
                2: "printf 'value=2\\n' > sample.txt",
                3: "grep -Fx value=2 sample.txt && git diff -- sample.txt",
                5: "printf 'value=3\\n' > sample.txt",
                6: "grep -Fx value=3 sample.txt && git diff -- sample.txt",
            }
            tool = next(t for t in body['tools'] if t.get('name') in ('exec_command', 'shell_command', 'shell'))
            name = tool['name']
            cmd = commands[step]
            arguments = {'cmd': cmd} if name == 'exec_command' else {'command': cmd}
            if name == 'shell':
                arguments = {'command': ['sh', '-c', cmd]}
            item = {'type': 'function_call', 'id': f'fc_{step}', 'name': name,
                    'call_id': f'call_{step}', 'arguments': json.dumps(arguments)}
        else:
            item = {'type': 'message', 'role': 'assistant', 'id': f'msg_{step}',
                    'content': [{'type': 'output_text', 'text': 'OK'}]}
        events.append({'type': 'response.output_item.done', 'item': item})
        events.append({'type': 'response.completed', 'response': {'id': f'resp_{step}', 'status': 'completed'}})
        for event in events:
            self.wfile.write(('data: ' + json.dumps(event) + '\n\n').encode())
            self.wfile.flush()
            if not self.server.tools and event['type'] == 'response.created':
                if not self.server.received.wait(10):
                    return
        if self.server.tools and item['type'] == 'function_call':
            time.sleep(5)


def cli_test(binary, root, endpoint, server, direct, cli_image):
    repo = root / 'repo'
    repo.mkdir()
    home = root / 'cli'
    home.mkdir()
    (home / 'config.toml').write_text(f'''model_provider = "relay"
model = "{MODEL}"
web_search = "disabled"
[model_providers.relay]
name = "Relay"
base_url = "{endpoint}/v1"
wire_api = "responses"
env_key = "RELAY_ACCESS_TOKEN"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
''')
    subprocess.run(['git', 'init', '-q'], cwd=repo, check=True)
    sample = repo / 'sample.txt'
    sample.write_text('value=1\n')
    subprocess.run(['git', 'add', 'sample.txt'], cwd=repo, check=True)
    env = dict(os.environ, CODEX_HOME=str(home), RELAY_ACCESS_TOKEN=ACCESS,
               NO_PROXY='127.0.0.1,localhost', no_proxy='127.0.0.1,localhost')
    for turn, value in enumerate((2, 3)):
        if cli_image:
            # The server disallows nested user namespaces. Docker restricts writes to the fixture.
            cmd = ['docker', 'run', '--rm', '--read-only', '--cap-drop=ALL',
                   '--security-opt=no-new-privileges', '--user', f'{os.getuid()}:{os.getgid()}',
                   '--network=host', '--tmpfs', '/tmp:rw,nosuid,nodev',
                   '-v', f'{repo}:/work:rw', '-v', f'{home}:/state:rw',
                   '-v', f'{binary}:/opt/codex:ro', '-v', '/usr/bin/git:/usr/bin/git:ro', '-w', '/work',
                   '-e', 'HOME=/state', '-e', 'CODEX_HOME=/state', '-e', 'RELAY_ACCESS_TOKEN',
                   cli_image, '/opt/codex', 'exec', '--sandbox', 'danger-full-access', '--json']
        else:
            cmd = [binary, 'exec', '--sandbox', 'workspace-write', '--json']
        if turn:
            cmd.extend(['resume', '--last'])
        cmd.append(f'Read sample.txt, set value={value} and verify the diff.')
        result = subprocess.run(cmd, cwd=repo, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=90)
        if result.returncode or sample.read_text() != f'value={value}\n':
            print('CLI exit', result.returncode, 'requests', len(server.requests))
            print(result.stderr[-750:], result.stdout[-1200:])
            print([str(b['input'][-1].get('output', ''))[-220:] for _, b in server.requests])
            raise AssertionError('CLI file change failed')
        print('CLI turn', turn + 1, 'verified', sample.read_text().strip())
    assert len(server.requests) == 7
    outputs = []
    for headers, body in server.requests:
        assert headers['Authorization'] == 'Bearer ' + (ACCESS if direct else OAUTH)
        assert body['stream'] and not body['store']
        last = body['input'][-1]
        if last['type'] == 'function_call_output':
            outputs.append(str(last['output']))
    assert len(outputs) == 5
    assert 'value=1' in outputs[0] and '+value=2' in outputs[2] and '+value=3' in outputs[4]
    if direct:
        headers, body = server.requests[0]
        print('Fields', sorted(body), 'tools', sorted(set(t['type'] for t in body['tools'])))
        print('Input', [(v.get('type'), v.get('role')) for v in body['input']])
        print('Encoding', headers.get('Content-Encoding', 'identity'))
        assert len({h['thread-id'] for h, _ in server.requests}) == 1 and headers['thread-id']
        turns = [json.loads(h['x-codex-turn-metadata'])['turn_id'] for h, _ in server.requests]
        assert turns[0] != turns[-1] and turns == [turns[0]] * 4 + [turns[-1]] * 3
    else:
        assert len({b['prompt_cache_key'] for _, b in server.requests}) == 1
        assert all(h['chatgpt-account-id'] == ACCOUNT for h, _ in server.requests)
        assert all(h['session-id'] == h['thread-id'] == b['prompt_cache_key'] for h, b in server.requests)
        states = [h['x-codex-turn-state'] for h, _ in server.requests]
        assert states == [None] + ['synthetic-1'] * 3 + [None] + ['synthetic-5'] * 2, states
        assert all('client_metadata' not in b for _, b in server.requests)
    print('PASS: 2 turns, 5 tool results, 7 requests, local git diff')


def smoke(endpoint, server):
    with urllib.request.urlopen(endpoint + '/readyz', timeout=5) as response:
        assert response.status == 200
    data = json.dumps(dict(model=MODEL, input='Reply OK', stream=True, store=False)).encode()
    request = urllib.request.Request(endpoint + '/v1/responses', data, {
        'Content-Type': 'application/json', 'Authorization': 'Bearer ' + ACCESS,
        'X-Relay-Session-Key': 'smoke'})
    with urllib.request.urlopen(request, timeout=6) as response:
        assert response.headers.get_content_type() == 'text/event-stream'
        assert 'x-codex-turn-state' not in response.headers
        assert b'response.created' in response.readline()
        server.received.set()
        assert b'response.completed' in response.read()
    headers, body = server.requests[0]
    assert headers['Authorization'] == 'Bearer ' + OAUTH
    assert headers['chatgpt-account-id'] == ACCOUNT and body['instructions'].strip()
    assert headers['session-id'] == headers['thread-id'] == body['prompt_cache_key']
    print('PASS: readiness, first event barrier, headers, completed')


@contextlib.contextmanager
def container(image, root, server, settings=()):
    configure_tls(server, root)
    home = root / 'codex'
    home.mkdir(mode=0o700)
    access = root / 'access'
    access.write_text(ACCESS)
    port = server.server_port
    options = ['--read-only', '--network=host', '--user', f'{os.getuid()}:{os.getgid()}',
               '-v', f'{access}:/access:ro', '-v', f'{home}:/data/codex:rw',
               '-v', f'{root / "test.pem"}:/test.pem:ro', '-e', 'CODEX_CA_CERTIFICATE=/test.pem',
               '-e', f'HTTPS_PROXY=http://127.0.0.1:{port}', '-e', 'NO_PROXY=127.0.0.1,localhost',
               '-e', 'RELAY_ACCESS_TOKEN_FILE=/access', '-e', 'LISTEN_ADDR=127.0.0.1:0',
               '-e', 'ALLOWED_MODELS=' + MODEL, '-e', 'OPENAI_API_KEY=forbidden-fixture-key',
               '-e', 'CODEX_API_KEY=forbidden-fixture-key']
    if not settings and not server.tools:
        (home / 'auth.json').write_text(json.dumps({'OPENAI_API_KEY': 'forbidden-fixture-key'}))
        result = subprocess.run(['docker', 'run', '--rm', *options, image], capture_output=True,
                                text=True, timeout=15)
        assert result.returncode and 'ChatGPT OAuth login required' in result.stderr, result.stderr
        assert not server.requests
        print('PASS: API key alone rejected')
    write_login(home, port)
    cmd = ['docker', 'run', '-d', *options]
    for setting in settings:
        cmd.extend(['-e', setting])
    cmd.append(image)
    cid = subprocess.check_output(cmd, text=True).strip()
    completed = False
    try:
        for _ in range(50):
            logs = subprocess.check_output(['docker', 'logs', cid], stderr=subprocess.STDOUT, text=True)
            for line in logs.splitlines():
                if line.startswith('{') and 'listening' in line:
                    yield 'http://' + json.loads(line)['listening']
                    completed = True
                    return
            time.sleep(.2)
        raise RuntimeError('Relay startup failed: ' + logs[-500:])
    finally:
        subprocess.run(['docker', 'stop', '-t', '8', cid], check=True, stdout=subprocess.DEVNULL)
        logs = subprocess.check_output(['docker', 'logs', cid], stderr=subprocess.STDOUT, text=True)
        subprocess.run(['docker', 'rm', cid], check=True, stdout=subprocess.DEVNULL)
        assert OAUTH not in logs and ACCESS not in logs
        records = [json.loads(line) for line in logs.splitlines() if line.startswith('{')]
        transfers = [r for r in records if r.get('status') == 200]
        if not completed:
            print(logs[-1200:])
        elif settings:
            if transfers:
                assert sum(r.get('event') == 'oauth_refreshed' for r in records) == 2
            assert all(r.get('upstream_attempts', 0) <= 2 for r in records)
        elif len(transfers) > 1:
            assert [r['turn_generation'] for r in transfers] == [1] * 4 + [2] * 3
            assert len({r['session'] for r in transfers}) == 1
            assert [r['state_sent'] for r in transfers] == [False, True, True, True, False, True, True]
            assert all(r['end_reason'] == 'completed' for r in transfers)
            print('PASS: single session, expected turn generations and terminal events')
        else:
            assert len(transfers) == 1 and transfers[0]['end_reason'] == 'completed'


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--cli', type=Path)
    parser.add_argument('--image')
    parser.add_argument('--cli-image', help='Read-only Linux image with git and CLI runtime libraries')
    args = parser.parse_args()
    if not args.cli and not args.image:
        parser.error('Specify --cli or --image')
    with tempfile.TemporaryDirectory() as directory, http.server.ThreadingHTTPServer(('127.0.0.1', 0), Responses) as server:
        root = Path(directory)
        server.tools = bool(args.cli)
        server.expected_path = UPSTREAM if args.image else '/v1/responses'
        server.requests = []
        server.received = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        target = container(args.image, root, server) if args.image else contextlib.nullcontext(f'http://127.0.0.1:{server.server_port}')
        with target as endpoint:
            if args.cli:
                cli_test(args.cli.resolve(), root, endpoint, server, not args.image, args.cli_image)
            else:
                smoke(endpoint, server)
        server.shutdown()
