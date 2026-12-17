"""Exercise the installed desktop with an isolated Firefox NSS profile."""

import argparse
import base64
import hashlib
import http.server
import os
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import closing
from pathlib import Path
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'trial/m3-1-profile-trust'))
import profile_trust_check as trust


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


class Origin(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'm43 local http'
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def browse(firefox, folder, control):
    proxy = (control / 'ready').read_text()
    host, port = proxy.split(':')
    require(host == '127.0.0.1' and 0 < int(port) <= 65535, 'unexpected listener')
    der = (control / 'ca.der').read_bytes()
    cert = [base64.b64encode(der).decode('ascii')]
    fingerprint = trust.fp_colon(der)
    browser = trust.Firefox(firefox, folder / 'profile', True)
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Origin) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            environment = os.environ.copy()
            if sys.platform == 'win32':
                for key in ('USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'HOME'):
                    native = environment.pop('M43_FIREFOX_' + key, None)
                    if native:
                        environment[key] = native
            try:
                client = browser.start(environment=environment)
            except Exception:
                print('Firefox startup:', trust._sanitize_subprocess_error(browser.stderr_tail()), flush=True)
                raise
            pac = ('function FindProxyForURL(url,host){return '
                   '(host==="127.0.0.1" || host==="app.m32.test") ? '
                   f'"PROXY {proxy}" : "DIRECT";}}')
            client.chrome('''
                Services.prefs.setBoolPref('network.proxy.allow_hijacking_localhost', true);
                Services.prefs.setStringPref('network.proxy.no_proxies_on', '');
                Services.prefs.setStringPref('network.proxy.autoconfig_url', arguments[0]);
                Services.prefs.setIntPref('network.proxy.type', 2);
            ''', ['data:application/x-ns-proxy-autoconfig,' + quote(pac)])
            require(not client.chrome(trust.JS_FIND, cert)['ssl_trusted'], 'CA already trusted')
            added = client.chrome(trust.JS_ADD, cert)
            try:
                require(added['fp'] == fingerprint and added['ssl_trusted'], 'CA import failed')
                for url, body in [
                    (f'http://127.0.0.1:{server.server_port}/m43/http', 'm43 local http'),
                    ('https://app.m32.test:8443/m43/https', 'm3.2 owned https origin: synthetic response body'),
                ]:
                    client.cmd('WebDriver:Navigate', {'url': url})
                    require(client.content('return document.body.textContent.trim()') == body, 'fixture response mismatch')
                    if url.startswith('https:'):
                        require(fingerprint in client.chrome(trust.JS_TAB).get('chain', []), 'unexpected HTTPS chain')
            finally:
                require(client.chrome(trust.JS_DELETE, cert), 'CA removal failed')
                require(not client.chrome(trust.JS_FIND, cert)['ssl_trusted'], 'CA still trusted')
            print('Firefox profile CA added, verified and removed:', fingerprint, flush=True)
        finally:
            browser.stop()
            server.shutdown()
            worker.join()


def snapshot(project):
    with closing(sqlite3.connect(project.as_uri() + '?mode=ro', uri=True)) as database:
        rows = database.execute('''
            SELECT e.id, e.path, a.note, e.authority FROM exchanges e
            JOIN exchange_annotations a ON a.exchange_id = e.id
            WHERE e.method = 'GET' AND e.state = 'complete' AND e.status_code = 200
            ORDER BY e.id
        ''').fetchall()
        require(len(rows) == 2 and {row[1] for row in rows} == {'/m43/http', '/m43/https'}, 'missing fixture rows')
        order = [row[0] for row in database.execute('SELECT id FROM exchanges ORDER BY seq DESC')]
        selections = []
        for exchange, path, note, authority in rows:
            require(note == 'fixture ' + path, 'incorrect annotation')
            require(authority == 'app.m32.test:8443' if path.endswith('https') else authority.startswith('127.0.0.1:'), 'incorrect fixture host')
            messages = database.execute('''
                SELECT direction, body_id FROM message_revisions
                WHERE exchange_id = ? AND source_revision_id IS NULL ORDER BY direction
            ''', (exchange,)).fetchall()
            require([item[0] for item in messages] == ['request', 'response'], 'missing message')
            chunks = database.execute('SELECT data FROM body_chunks WHERE body_id = ? ORDER BY offset',
                                      (messages[1][1],)).fetchall()
            expected = (b'm43 local http' if path == '/m43/http' else
                        b'm3.2 owned https origin: synthetic response body\n')
            require(b''.join(chunk[0] for chunk in chunks) == expected, 'stored response mismatch')
            selections.append((order.index(exchange), exchange))
        return selections, [database.execute(f'SELECT * FROM {table} ORDER BY 1, 2').fetchall()
                for table in ('exchanges', 'exchange_annotations', 'message_revisions', 'message_headers', 'bodies', 'body_chunks')]


def check(exe, firefox, folder):
    project = folder / 'test.wbproj'
    control = folder / 'control'
    with subprocess.Popen([exe, '--create', project, '--smoke-external-browser', control], cwd=folder) as app:
        try:
            deadline = time.monotonic() + 60
            while not (control / 'ready').exists():
                require(app.poll() is None and time.monotonic() < deadline, 'listener did not start')
                time.sleep(0.1)
            browse(firefox, folder, control)
        finally:
            if control.is_dir():
                (control / 'done').touch()
            try:
                app.wait(45)
            except subprocess.TimeoutExpired:
                app.kill()
                raise
        require(app.returncode == 0, 'capture failed')
    before = snapshot(project)
    for row, exchange in before[0]:
        reopened = subprocess.run([exe, '--open', project, '--smoke-browser-reopen', '--smoke-row', str(row)],
                                  check=True, timeout=60, cwd=folder, stderr=subprocess.PIPE)
        log = reopened.stderr.decode('utf-8', errors='replace').splitlines()
        require(any(line.startswith(f'workbench-desktop: selected row={row} ')
                    and f' exchange={exchange} method=GET ' in line for line in log), 'wrong reopened exchange')
        require('workbench-desktop: browser: reopened fixture body and note verified' in log,
                'missing app verification')
        print(f'Offline: verified exchange {exchange}, response bytes and note', flush=True)
    require(before == snapshot(project), 'evidence changed on offline reopen')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('exe', type=Path)
    parser.add_argument('--firefox')
    args = parser.parse_args()
    binary = args.exe.resolve(strict=True)
    print('Desktop SHA-256:', hashlib.sha256(binary.read_bytes()).hexdigest(), flush=True)
    with tempfile.TemporaryDirectory(prefix='m43-browser-') as scratch:
        check(binary, trust.find_firefox(args.firefox), Path(scratch).resolve())
    print('PASS: HTTP, inspected HTTPS, offline evidence and notes, disposable profile removed')
