"""M4.3 check 4: run a qualification build in a disposable directory."""

import argparse
import base64
from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile


SECRETS = {'authorization': b'Bearer synthetic-export-token',
           'cookie': b'sid=synthetic-export-cookie', 'set-cookie': b'session=synthetic-set'}
BODIES = [(0, 'response', b'hello', 5), (1, 'request', b'\x00\xff\x80\x7f', 4),
          (1, 'response', b'\xde\xad\x00\xbe\xef', 64)]


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def check(exe, folder):
    project = folder / 'fixture.wbproj'
    output = folder / 'output'
    output.mkdir()
    run = subprocess.run([exe, '--create', project, '--smoke-traffic-export', output],
                         cwd=folder, capture_output=True, timeout=100)
    diagnostics = run.stdout + b'\n' + run.stderr
    forbidden = [*SECRETS.values(), *(body for _, _, body, _ in BODIES)]
    forbidden += [base64.b64encode(value) for value in forbidden]
    require(not any(value in diagnostics for value in forbidden), 'fixture data in diagnostics')
    if run.returncode:
        for line in diagnostics.splitlines():
            if line.startswith(b'workbench-desktop: traffic export failed: '):
                print(line.decode(errors='replace'))
        raise SystemExit(f'export smoke exited {run.returncode}')
    with closing(sqlite3.connect(project.as_uri() + '?mode=ro', uri=True)) as database:
        rows = database.execute('SELECT id, path FROM exchanges ORDER BY id').fetchall()
        require([path for _, path in rows] == ['/secret', '/upload', '/plain'], 'source selection')
        headers = dict(database.execute('SELECT lower(name), value FROM message_headers'))
        require(SECRETS.items() <= headers.items(), 'missing source secrets')
        chunks = database.execute('SELECT data FROM body_chunks ORDER BY body_id, offset').fetchall()
        require(chunks == [(body,) for _, _, body, _ in BODIES], 'source bytes')
    for name in ('default', 'binary'):
        raw = (output / f'{name}.json').read_bytes()
        digest = hashlib.sha256(raw).hexdigest()
        require(f'preview {name} sha256={digest}'.encode() in diagnostics, 'preview digest')
        require(not any(value in raw or base64.b64encode(value) in raw for value in SECRETS.values()),
                'secret in export')
        document = json.loads(raw)
        binary = name == 'binary'
        require(document['options']['include_bodies'] is binary and
                document['options']['include_sensitive_headers'] is False, 'incorrect options')
        exchanges = document['exchanges']
        require([(row['id'], row['path']) for row in exchanges] == rows[:2], 'wrong selection')
        fields = [field for row in exchanges for direction in ('request', 'response')
                  for field in row[direction]['headers'] if field['sensitive']]
        require(sorted(field['name'].lower() for field in fields) == sorted(SECRETS) and
                all(field['value'] is None and field['omitted'] == 'sensitive_header'
                    for field in fields), 'incorrect redaction')
        for index, direction, expected, length in BODIES:
            body = exchanges[index][direction]['body']
            span = {'start': 0, 'end': len(expected)}
            state = 'complete' if length == len(expected) else 'truncated'
            require(body['completeness'] == state and body['expected_len'] == length and
                    body['committed_range'] == span, 'incorrect completeness')
            label = (f'#{rows[index][0]} {direction} body: committed 0..{len(expected)}, '
                     f'expected {length}, {state}')
            require(diagnostics.count(label.encode()) == 2, 'missing body label')
            content = body['content']
            if binary:
                require(content['encoding'] == 'base64' and content['range'] == span and
                        base64.b64decode(content['data'], validate=True) == expected, 'wrong body')
            else:
                require(content == {'omitted': 'bodies_not_selected'}, 'default included body')
    require(diagnostics.count(b'PARTIAL: only the committed prefix exists') == 2, 'partial warning')
    require(b'traffic export keyboard passed' in diagnostics, 'keyboard path')
    print('GPUI accessibility active:', b'accessibility active=true' in diagnostics,
          '(not a platform screen reader verdict)')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('exe', type=Path)
    binary = parser.parse_args().exe.resolve(strict=True)
    print('Desktop SHA-256:', hashlib.sha256(binary.read_bytes()).hexdigest(), flush=True)
    with tempfile.TemporaryDirectory(prefix='m43-export-') as scratch:
        check(binary, Path(scratch).resolve())
    print('PASS: keyboard, selection, preview hashes, redaction, binary prefix, labels, diagnostics')
